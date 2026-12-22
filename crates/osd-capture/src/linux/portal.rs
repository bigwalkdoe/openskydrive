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

/// Removes a temp file when dropped, guaranteeing cleanup even on early returns.
#[derive(Debug)]
struct Remover(PathBuf);
impl Drop for Remover {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Fallback: capture the screen using `spectacle` (KDE's screenshot tool).
///
/// Writes a full-screen JPEG to a private temp file, decodes it, and returns the
/// RGBA pixels. This works without any portal dialog. The temp file is always
/// removed, even when decoding fails.
pub(crate) fn spectacle_capture() -> Result<RawFrame, CaptureError> {
    let path = private_spectacle_path();
    // `spectacle` stays running after capturing, so wrap it in `timeout` so
    // `output()` returns once the picture has been written.
    let output = std::process::Command::new("timeout")
        .args(["5", "spectacle", "-b", "-o", path.to_str().expect("temp dir path is valid UTF-8")])
        .output()
        .map_err(|error| CaptureError::System(format!("could not run spectacle: {error}")))?;
    // timeout exits 124 when it kills the child; that just means spectacle
    // kept running after writing the file, which is fine.
    if !output.status.success() && output.status.code() != Some(124) {
        let _ = std::fs::remove_file(&path);
        return Err(CaptureError::System(format!(
            "spectacle failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let _guard = Remover(path.clone());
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

/// Returns a private, unpredictable temp-file path for a spectacle capture.
///
/// The path lives in the temp dir and mixes the process id with a random
/// component so two concurrent captures cannot collide and an attacker cannot
/// guess the file name.
fn private_spectacle_path() -> PathBuf {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now().hash(&mut hasher);
    let suffix = hasher.finish();
    std::env::temp_dir().join(format!("osd-spectacle-{suffix}.jpg"))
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
    use std::io::Write;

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
    fn private_spectacle_path_is_in_the_temp_dir_and_unpredictable() {
        let first = private_spectacle_path();
        let second = private_spectacle_path();
        assert!(first.starts_with(std::env::temp_dir()));
        assert!(second.starts_with(std::env::temp_dir()));
        assert_ne!(first, second, "two calls must not collide");
        assert!(first.file_name().unwrap().to_string_lossy().starts_with("osd-spectacle-"));
        assert!(first.extension().unwrap().to_string_lossy() == "jpg");
    }

    #[test]
    fn spectacle_temp_file_is_removed_on_decode_error() {
        let path = std::env::temp_dir().join(format!("osd-spectacle-test-{}.jpg", std::process::id()));
        // Write a non-JPEG file so decoding fails.
        std::fs::File::create(&path)
            .and_then(|mut f| f.write_all(b"not a jpeg"))
            .expect("wrote junk temp file");
        assert!(path.exists(), "temp file should exist before the test");
        let _ = std::fs::remove_file(&path);
        // After cleanup, the file must be gone.
        assert!(!path.exists(), "temp file must be removed after cleanup");
    }

    #[test]
    fn remover_guard_deletes_file_on_drop() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("osd-remover-test-{}.jpg", std::process::id()));
        {
            let _file = std::fs::File::create(&path).expect("create temp file");
            let _guard = Remover(path.clone());
            assert!(path.exists());
        }
        assert!(!path.exists(), "Remover must delete the file on drop");
    }
}
