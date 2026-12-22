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

/// How long to wait for the portal to answer before falling back. The first call
/// can show a source-selection dialog, which needs more than a moment to answer;
/// ten seconds leaves it room without hanging the capture.
const PORTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Opens a screencast session and reads one frame from the largest monitor.
///
/// On the first call the portal shows a source-selection dialog. When that
/// dialog cannot appear (CLI process without a desktop file), `start` hangs;
/// after the timeout (ten seconds, to allow for the first-run dialog) we fall
/// back to `spectacle`.
///
/// The restore token is saved, so the next call asks for the same monitor with
/// fewer questions.
///
/// # Errors
/// Returns an error when the portal cannot be reached, the session is refused,
/// no monitor stream is offered, or the frame cannot be read.
#[allow(dead_code)]
pub fn grab_frame(runtime: &tokio::runtime::Runtime, token_path: &Path) -> Result<RawFrame, CaptureError> {
    let portal_result = runtime.block_on(async {
        match tokio::time::timeout(PORTAL_TIMEOUT, grab(token_path)).await {
            Ok(result) => result,
            Err(_) => Err(CaptureError::TimedOut),
        }
    });
    match portal_result {
        Ok(frame) => return Ok(frame),
        Err(CaptureError::PortalDenied) => {
            // An explicit denial must not be worked around by falling back to
            // spectacle: the person (or the compositor) said no, and we respect it.
            return Err(CaptureError::PortalDenied);
        }
        Err(_) => {
            tracing::debug!("portal capture failed, falling back to spectacle");
        }
    }
    spectacle_capture()
}

/// True when a portal error should be worked around by falling back to spectacle.
///
/// An explicit `PortalDenied` is respected: the person or the compositor said no,
/// and we must not bypass that decision. Timeouts and transient failures may fall back.
#[allow(dead_code)]
fn should_fallback_to_spectacle(error: &CaptureError) -> bool {
    !matches!(error, CaptureError::PortalDenied)
}

/// The directory a fallback capture writes into: private (0700), under
/// `$XDG_RUNTIME_DIR` when that is set and absolute, else the system temp dir.
fn private_spectacle_base() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Creates a private directory for a fallback capture.
///
/// The mode is tightened to 0700 before anything is written into it, and dropping
/// the returned guard removes the directory and everything in it, so a capture
/// that fails (including a decode failure) leaves no file.
fn private_spectacle_dir() -> Result<tempfile::TempDir, CaptureError> {
    let dir =
        tempfile::Builder::new().prefix("osd-spectacle-").tempdir_in(private_spectacle_base()).map_err(
            |error| CaptureError::System(format!("could not create a private capture directory: {error}")),
        )?;
    make_private_dir(dir.path())?;
    Ok(dir)
}

/// Tightens `path` to owner-only access (0700 on Unix). The directory is empty
/// when this runs, so nothing is exposed before the mode is applied.
#[cfg(unix)]
fn make_private_dir(path: &std::path::Path) -> Result<(), CaptureError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| CaptureError::System(format!("could not make {} private: {error}", path.display())))
}

#[cfg(not(unix))]
fn make_private_dir(_path: &std::path::Path) -> Result<(), CaptureError> {
    Ok(())
}

/// Fallback: capture the screen using `spectacle` (KDE's screenshot tool).
///
/// Writes a full-screen JPEG into a private 0700 directory under
/// `$XDG_RUNTIME_DIR` (or the system temp directory), decodes it, and returns the
/// RGBA pixels. This works without any portal dialog. The directory is removed on
/// every path, including a decode failure, so no screenshot is left behind.
pub(crate) fn spectacle_capture() -> Result<RawFrame, CaptureError> {
    let dir = private_spectacle_dir()?;
    let path = dir.path().join("screenshot.jpg");
    // `spectacle` stays running after capturing, so wrap it in `timeout` so
    // `output()` returns once the picture has been written.
    let output = std::process::Command::new("timeout")
        .args(["5", "spectacle", "-b", "-o", path.to_str().expect("temp dir path is valid UTF-8")])
        .output()
        .map_err(|error| CaptureError::System(format!("could not run spectacle: {error}")))?;
    // timeout exits 124 when it kills the child; that just means spectacle
    // kept running after writing the file, which is fine. `dir` removes the
    // partial file on this path too.
    if !output.status.success() && output.status.code() != Some(124) {
        return Err(CaptureError::System(format!(
            "spectacle failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    tracing::debug!(path = ?path, "reading spectacle JPEG");
    let img = image::ImageReader::open(&path)
        .map_err(|error| CaptureError::System(format!("could not open spectacle JPEG: {error}")))?
        .decode()
        .map_err(|_| CaptureError::System("could not decode spectacle JPEG".into()))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    tracing::debug!(width, height, "decoded spectacle JPEG");
    let stride = width as usize * 4;
    Ok(RawFrame { width, height, stride, format: crate::linux::PixelFormat::Rgba, data: rgba.into_raw() })
}

/// Opens a screencast session and reads one frame from the largest monitor.
///
/// The restore token is saved, so the next call asks for the same monitor with
/// fewer questions.
#[allow(dead_code)]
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portal_denial_is_not_worked_around_with_spectacle() {
        assert!(!should_fallback_to_spectacle(&CaptureError::PortalDenied));
    }

    #[test]
    fn transient_errors_do_fall_back_to_spectacle() {
        assert!(should_fallback_to_spectacle(&CaptureError::TimedOut));
        assert!(should_fallback_to_spectacle(&CaptureError::System("boom".into())));
    }

    #[test]
    fn private_spectacle_dir_is_private_and_unique() {
        let dir = private_spectacle_dir().expect("dir");
        assert!(dir.path().starts_with(private_spectacle_base()), "dir should be under its base");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(dir.path()).expect("metadata should succeed").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "capture dir must be private");
        }
        let dir2 = private_spectacle_dir().expect("dir2");
        assert_ne!(dir.path(), dir2.path(), "two captures must not collide");
    }

    #[test]
    fn private_spectacle_dir_removes_contents_on_drop() {
        let dir = private_spectacle_dir().expect("dir");
        let probe = dir.path().join("screenshot.jpg");
        std::fs::write(&probe, b"not a jpeg").expect("write probe");
        assert!(probe.exists());
        drop(dir);
        assert!(!probe.exists(), "temp dir and its file must be removed on drop");
    }
}
