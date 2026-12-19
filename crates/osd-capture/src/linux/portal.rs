//! The ScreenCast portal session that provides one frame.
//!
//! The portal asks the compositor for a monitor and hands back a PipeWire
//! remote. The session stays open until the frame has been read, because the
//! stream belongs to it.
//!
//! When the portal dialog cannot appear (e.g. a CLI process without a desktop
//! file), `start` hangs waiting for user interaction. In that case we fall
//! back to `spectacle` (KDE's screenshot tool) which works without a dialog.

use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType, StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use crate::CaptureError;
use crate::linux::RawFrame;

/// How long to wait for the portal to answer before falling back.
const PORTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Opens a screencast session and reads one frame from the largest monitor.
///
/// On the first call the portal shows a source-selection dialog. When that
/// dialog cannot appear (CLI process without a desktop file), `start` hangs;
/// after the timeout we fall back to `spectacle`.
///
/// The restore token is saved, so the next call asks for the same monitor with
/// fewer questions.
///
/// # Errors
/// Returns an error when the portal cannot be reached, the session is refused,
/// no monitor stream is offered, or the frame cannot be read.
pub fn grab_frame(token_path: &Path) -> Result<RawFrame, CaptureError> {
    let runtime = tokio::runtime::Runtime::new().map_err(|error| CaptureError::System(error.to_string()))?;
    let portal_result = runtime.block_on(async {
        match tokio::time::timeout(PORTAL_TIMEOUT, grab(token_path)).await {
            Ok(result) => result,
            Err(_) => Err(CaptureError::TimedOut),
        }
    });
    if portal_result.is_ok() {
        return portal_result;
    }
    tracing::debug!("portal capture timed out, falling back to spectacle");
    spectacle_capture()
}

/// Fallback: capture the screen using `spectacle` (KDE's screenshot tool).
///
/// Writes a full-screen JPEG to a temp file, decodes it, and returns the
/// RGBA pixels. This works without any portal dialog.
fn spectacle_capture() -> Result<RawFrame, CaptureError> {
    // `spectacle` stays running after capturing, so wrap it in `timeout` so
    // `output()` returns once the picture has been written.
    let output = std::process::Command::new("timeout")
        .args(["5", "spectacle", "-b", "-o", "/tmp/osd-spectacle-capture.jpg"])
        .output()
        .map_err(|error| CaptureError::System(format!("could not run spectacle: {error}")))?;
    // timeout exits 124 when it kills the child; that just means spectacle
    // kept running after writing the file, which is fine.
    if !output.status.success() && output.status.code() != Some(124) {
        return Err(CaptureError::System(format!(
            "spectacle failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let path = PathBuf::from("/tmp/osd-spectacle-capture.jpg");
    tracing::debug!(path = ?path, "reading spectacle JPEG");
    let img = image::ImageReader::open(&path)
        .map_err(|error| CaptureError::System(format!("could not open spectacle JPEG: {error}")))?
        .decode()
        .map_err(|_| CaptureError::System("could not decode spectacle JPEG".into()))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    tracing::debug!(width, height, "decoded spectacle JPEG");
    let stride = width as usize * 4;
    let _ = std::fs::remove_file(&path);
    Ok(RawFrame { width, height, stride, format: crate::linux::PixelFormat::Rgba, data: rgba.into_raw() })
}

/// Opens a screencast session and reads one frame from the largest monitor.
///
/// The restore token is saved, so the next call asks for the same monitor with
/// fewer questions.
async fn grab(token_path: &Path) -> Result<RawFrame, CaptureError> {
    let screencast = Screencast::new()
        .await
        .map_err(|error| CaptureError::System(format!("could not open the screen cast portal: {error}")))?;
    tracing::debug!("opened the screen cast portal");

    let session = screencast
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(|error| CaptureError::System(format!("could not create a screen cast session: {error}")))?;
    tracing::debug!("created a screen cast session");

    let token = crate::linux::load_restore_token(token_path)?.unwrap_or_default();
    let options = SelectSourcesOptions::default()
        .set_multiple(Some(false))
        .set_sources(Some(SourceType::MONITOR))
        .set_cursor_mode(Some(CursorMode::EMBEDDED))
        .set_persist_mode(Some(PersistMode::ExplicitlyRevoked));
    // An empty token is not sent: the portal rejects it, and the first run has none yet.
    let options = if token.is_empty() { options } else { options.set_restore_token(token.as_str()) };

    screencast
        .select_sources(&session, options)
        .await
        .map_err(|error| CaptureError::System(format!("could not ask for a screen cast: {error}")))?
        .response()
        .map_err(|_| CaptureError::PortalDenied)?;
    tracing::debug!("the portal granted a screen cast source");

    let streams = screencast
        .start(&session, None, StartCastOptions::default())
        .await
        .map_err(|error| CaptureError::System(format!("could not start the screen cast: {error}")))?
        .response()
        .map_err(|_| CaptureError::PortalDenied)?;
    tracing::debug!(streams = streams.streams().len(), "the screen cast started");

    if let Some(token) = streams.restore_token() {
        crate::linux::save_restore_token(token_path, token)?;
    }

    let stream = streams
        .streams()
        .iter()
        .max_by_key(|stream| stream.size().map(|(width, height)| (width * height) as u64).unwrap_or(0))
        .ok_or(CaptureError::NoDisplay)?;
    let (width, height) = stream.size().ok_or(CaptureError::NoDisplay)?;
    tracing::debug!(
        width,
        height,
        node_id = stream.pipe_wire_node_id(),
        "the portal offered the largest monitor stream"
    );
    let node_id = stream.pipe_wire_node_id();

    let fd: OwnedFd = screencast
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .map_err(|error| CaptureError::System(format!("could not open the screen cast stream: {error}")))?;
    tracing::debug!("opened the pipewire remote");

    // Read the frame while the session is still open: the stream node belongs to it.
    let raw = tokio::task::spawn_blocking(move || crate::linux::pipewire::grab_frame(fd, node_id))
        .await
        .map_err(|error| CaptureError::System(format!("the screen read thread failed: {error}")))??;

    let _ = session.close().await;
    tracing::debug!(width, height, node_id, "took one frame from the screen cast portal");
    Ok(raw)
}
