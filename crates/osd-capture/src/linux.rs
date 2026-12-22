//! Screen capture on Linux through the ScreenCast portal and PipeWire.
//!
//! The pure parts (pixel conversion, the restore token, monitor matching) live
//! here and are tested without a compositor; the capturer itself opens a portal
//! session and reads one PipeWire frame.

mod pipewire;
mod portal;

use crate::{CaptureError, Frame, MIN_PICTURE_WIDTH, PixelLayout, Region, picture_size, thumbnail};
use image::RgbaImage;
use image::codecs::jpeg::JpegEncoder;
use image::imageops;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// JPEG quality, 0 to 1. High enough to keep small interface text legible.
const JPEG_QUALITY: u8 = 70;

/// Decides, from an app's bundle identifier, whether its windows are left out of pictures.
///
/// A PipeWire screencast stream cannot exclude windows, so this is always false on
/// Linux; the app hides the overlay around each capture instead.
pub type HiddenApp = fn(&str) -> bool;

/// Takes a picture of the primary display, scaled to at most `max_width` pixels wide.
///
/// On Linux the picture comes from the ScreenCast portal, so the compositor asks
/// for permission once and remembers it through the restore token.
struct CachedSession {
    screencast: ashpd::desktop::screencast::Screencast,
    session: ashpd::desktop::Session<ashpd::desktop::screencast::Screencast>,
    /// The pipe wire node id of the chosen monitor stream.
    node_id: u32,
    /// The monitor's size in the compositor's own pixels, which the pointer portal
    /// needs to place the pointer absolutely on the stream.
    stream_size: (i32, i32),
}

/// A portal screen capturer that reuses its session across captures.
///
/// The first capture opens a full portal session (dialog, source selection,
/// stream start) and caches it. Later captures open a fresh PipeWire remote on
/// the same session, so `select_sources` is not repeated and the person is not
/// shown the portal dialog again.
pub struct ScreenCapturer {
    max_width: u32,
    /// Accepted for signature parity with macOS; a screencast cannot exclude windows.
    #[allow(dead_code)]
    is_hidden: HiddenApp,
    restore_token_path: PathBuf,
    size: Mutex<Option<(u32, u32)>>,
    points_per_pixel: Mutex<f64>,
    /// One async runtime, created once and reused for every portal capture,
    /// instead of a new runtime per frame.
    runtime: tokio::runtime::Runtime,
    /// Cached portal session, reused for subsequent captures. `None` until the
    /// first successful capture, and cleared when the session is revoked.
    cached_session: Mutex<Option<CachedSession>>,
}

impl ScreenCapturer {
    /// Prepares capture of the primary display.
    ///
    /// The portal is asked on the first picture and the restore token is kept
    /// under the state directory, so later pictures ask less.
    pub fn new(max_width: u32, is_hidden: HiddenApp) -> Result<Self, CaptureError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|error| CaptureError::System(format!("could not start the async runtime: {error}")))?;
        Ok(Self {
            max_width: max_width.max(MIN_PICTURE_WIDTH),
            is_hidden,
            restore_token_path: restore_token_path(),
            size: Mutex::new(None),
            points_per_pixel: Mutex::new(1.0),
            runtime,
            cached_session: Mutex::new(None),
        })
    }

    /// Picture size in pixels, or `(0, 0)` before the first picture.
    pub fn size(&self) -> (u32, u32) {
        let guard = self.size.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.unwrap_or((0, 0))
    }

    /// Screen pixels per picture pixel, or 1.0 before the first picture.
    pub fn points_per_pixel(&self) -> f64 {
        *self.points_per_pixel.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes one picture. Blocks until the portal and the screen answer.
    ///
    /// # Errors
    /// Returns an error when permission is missing, there is no display, the
    /// portal does not answer in time, or the picture cannot be encoded.
    /// The screencast stream, once a session is open: its PipeWire node and the
    /// monitor's size in the compositor's pixels. The pointer portal uses it to place
    /// the pointer absolutely instead of guessing from relative motion.
    pub fn stream_info(&self) -> Option<(u32, (i32, i32))> {
        let cached = self.cached_session.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = cached.as_ref()?;
        Some((cached.node_id, cached.stream_size))
    }

    /// Captures the primary display and returns one frame.
    ///
    /// # Errors
    /// Returns an error when the screen cannot be read or the capture fails.
    pub fn capture(&self) -> Result<Frame, CaptureError> {
        self.capture_inner(None)
    }

    /// Takes a picture of `region` (in picture pixels), enlarged to a full picture.
    ///
    /// # Errors
    /// As [`ScreenCapturer::capture`], plus an error when the region is empty.
    pub fn capture_region(&self, region: Region) -> Result<Frame, CaptureError> {
        self.capture_inner(Some(region))
    }

    fn capture_inner(&self, region: Option<Region>) -> Result<Frame, CaptureError> {
        let raw = self.grab_frame_cached()?;
        let rgba = raw.format.to_rgba(raw.width, raw.height, raw.stride, &raw.data)?;
        tracing::debug!(
            width = raw.width,
            height = raw.height,
            stride = raw.stride,
            rgba_len = rgba.len(),
            "converted raw frame to RGBA"
        );
        let (picture_width, picture_height) =
            picture_size(raw.width as f64, raw.height as f64, self.max_width);
        tracing::debug!(picture_width, picture_height, "computed picture size");
        let full = RgbaImage::from_raw(raw.width, raw.height, rgba).ok_or(CaptureError::Encoding)?;
        tracing::debug!(width = full.width(), height = full.height(), "created full RGBA image");

        let scaled = match region {
            Some(region) => {
                let scale_x = raw.width as f64 / picture_width as f64;
                let scale_y = raw.height as f64 / picture_height as f64;
                let left = (region.left * scale_x).round().clamp(0.0, raw.width as f64 - 1.0) as u32;
                let top = (region.top * scale_y).round().clamp(0.0, raw.height as f64 - 1.0) as u32;
                let right = (region.right * scale_x).round().clamp(0.0, raw.width as f64) as u32;
                let bottom = (region.bottom * scale_y).round().clamp(0.0, raw.height as f64) as u32;
                let width = right.saturating_sub(left);
                let height = bottom.saturating_sub(top);
                if width == 0 || height == 0 {
                    return Err(CaptureError::System("the zoom region is empty.".into()));
                }
                let cropped = imageops::crop_imm(&full, left, top, width, height).to_image();
                imageops::resize(&cropped, picture_width, picture_height, imageops::FilterType::Triangle)
            }
            None => imageops::resize(&full, picture_width, picture_height, imageops::FilterType::Triangle),
        };

        let mut jpeg = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY);
        tracing::debug!(width = scaled.width(), height = scaled.height(), "encoding scaled image as JPEG");
        // JPEG has no alpha channel; drop it before encoding.
        let scaled_width = scaled.width();
        let scaled_height = scaled.height();
        let thumbnail = thumbnail(
            scaled.as_raw(),
            PixelLayout {
                width: scaled_width as usize,
                height: scaled_height as usize,
                bytes_per_row: scaled_width as usize * 4,
                bytes_per_pixel: 4,
            },
        );
        let rgb = image::DynamicImage::ImageRgba8(scaled).to_rgb8();
        encoder.encode(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8).map_err(
            |error| {
                tracing::debug!(error = ?error, "JPEG encoder error");
                CaptureError::Encoding
            },
        )?;

        *self.lock_size_mut() = Some((picture_width, picture_height));
        *self.lock_points_mut() = raw.width as f64 / picture_width as f64;
        Ok(Frame { jpeg, width: picture_width, height: picture_height, thumbnail })
    }

    /// Reads one frame, reusing a cached portal session when one exists.
    ///
    /// The first call opens a full portal session (dialog, source selection,
    /// stream start) and caches it. Later calls open a fresh PipeWire remote on
    /// the same session and read one frame, so `select_sources` is not repeated
    /// and the person is not shown the portal dialog again. If the cached
    /// session is revoked, it is discarded and a fresh one is opened. An
    /// explicit portal denial is respected: we never fall back to spectacle.
    fn grab_frame_cached(&self) -> Result<RawFrame, CaptureError> {
        // Take the cached session out so the lock is not held across I/O and cannot be
        // re-entered by the retry path. If the frame read fails, leave it out and open a
        // fresh session instead of returning early.
        let cached = {
            let mut cached_session = self.cached_session.lock().unwrap_or_else(|p| p.into_inner());
            cached_session.take()
        };
        if let Some(cached) = cached {
            let frame = self.runtime.block_on(async {
                let fd = cached
                    .screencast
                    .open_pipe_wire_remote(&cached.session, Default::default())
                    .await
                    .map_err(|error| {
                    CaptureError::System(format!("could not open the screen cast stream: {error}"))
                })?;
                crate::linux::pipewire::grab_frame(fd, cached.node_id)
            });
            match frame {
                Ok(raw) => {
                    self.cached_session.lock().unwrap_or_else(|p| p.into_inner()).replace(cached);
                    return Ok(raw);
                }
                Err(error) => {
                    // The session may have been revoked: drop it and open a fresh one.
                    tracing::debug!(%error, "cached portal session is stale, reopening");
                }
            }
        }

        // No usable cached session: open a full portal session, read one frame,
        // and cache the session for the next capture.
        let result = self.runtime.block_on(async {
            let screencast = ashpd::desktop::screencast::Screencast::new().await.map_err(|error| {
                CaptureError::System(format!("could not open the screen cast portal: {error}"))
            })?;
            tracing::debug!("opened the screen cast portal");

            let session =
                screencast.create_session(ashpd::desktop::CreateSessionOptions::default()).await.map_err(
                    |error| CaptureError::System(format!("could not create a screen cast session: {error}")),
                )?;
            tracing::debug!("created a screen cast session");

            let token = crate::linux::load_restore_token(&self.restore_token_path)?.unwrap_or_default();
            let options = ashpd::desktop::screencast::SelectSourcesOptions::default()
                .set_multiple(Some(false))
                .set_sources(Some(ashpd::desktop::screencast::SourceType::MONITOR))
                .set_cursor_mode(Some(ashpd::desktop::screencast::CursorMode::EMBEDDED))
                .set_persist_mode(Some(ashpd::desktop::PersistMode::ExplicitlyRevoked));
            let options = if token.is_empty() { options } else { options.set_restore_token(token.as_str()) };

            let select_result = screencast
                .select_sources(&session, options)
                .await
                .map_err(|error| CaptureError::System(format!("could not ask for a screen cast: {error}")))?
                .response();

            match select_result {
                Ok(_) => tracing::debug!("the portal granted a screen cast source"),
                Err(_) => {
                    // An explicit denial must not be worked around: fall through to
                    // spectacle fallback below.
                    return Err(CaptureError::PortalDenied);
                }
            }

            let streams = screencast
                .start(&session, None, ashpd::desktop::screencast::StartCastOptions::default())
                .await
                .map_err(|error| CaptureError::System(format!("could not start the screen cast: {error}")))?
                .response()
                .map_err(|_| CaptureError::PortalDenied)?;
            tracing::debug!(streams = streams.streams().len(), "the screen cast started");

            if let Some(token) = streams.restore_token() {
                crate::linux::save_restore_token(&self.restore_token_path, token)?;
            }

            let stream = streams
                .streams()
                .iter()
                .max_by_key(|stream| {
                    stream.size().map(|(width, height)| (width * height) as u64).unwrap_or(0)
                })
                .ok_or(CaptureError::NoDisplay)?;
            let node_id = stream.pipe_wire_node_id();
            let stream_size = stream.size().ok_or(CaptureError::NoDisplay)?;
            tracing::debug!(node_id, "the portal offered the largest monitor stream");

            let fd: OwnedFd =
                screencast.open_pipe_wire_remote(&session, Default::default()).await.map_err(|error| {
                    CaptureError::System(format!("could not open the screen cast stream: {error}"))
                })?;
            tracing::debug!("opened the pipewire remote");

            // Read one frame from the stream while the session stays open.
            let raw = crate::linux::pipewire::grab_frame(fd, node_id)?;

            // Cache the session for reuse on the next capture.
            self.cached_session.lock().unwrap_or_else(|p| p.into_inner()).replace(CachedSession {
                screencast,
                session,
                node_id,
                stream_size,
            });
            tracing::debug!(node_id, "cached the portal session for reuse");

            Ok::<RawFrame, CaptureError>(raw)
        });

        match result {
            Ok(raw) => Ok(raw),
            Err(CaptureError::PortalDenied) => {
                // Respect the denial: do not fall back to spectacle.
                Err(CaptureError::PortalDenied)
            }
            Err(_error) => {
                // Transient failure: fall back to spectacle.
                tracing::debug!("portal capture failed, falling back to spectacle");
                portal::spectacle_capture()
            }
        }
    }

    fn lock_size_mut(&self) -> std::sync::MutexGuard<'_, Option<(u32, u32)>> {
        self.size.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_points_mut(&self) -> std::sync::MutexGuard<'_, f64> {
        self.points_per_pixel.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The folder the portal restore token is kept in, under the XDG state directory.
fn restore_token_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("openskydrive/portal-restore")
}

/// Converts the BGRx byte order PipeWire commonly uses to RGBA, in place order.
///
/// # Errors
/// Returns an error when the byte count is not a multiple of four.
pub fn bgrx_to_rgba(pixels: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if !pixels.len().is_multiple_of(4) {
        return Err(CaptureError::System("a BGRx buffer is not a multiple of four bytes.".into()));
    }
    let mut out = Vec::with_capacity(pixels.len());
    for pixel in pixels.as_chunks::<4>().0 {
        out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    Ok(out)
}

/// Converts the BGRA byte order to RGBA, padding an absent alpha channel to opaque.
///
/// # Errors
/// Returns an error when the byte count is not a multiple of four.
pub fn bgra_to_rgba(pixels: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if !pixels.len().is_multiple_of(4) {
        return Err(CaptureError::System("a BGRA buffer is not a multiple of four bytes.".into()));
    }
    let mut out = Vec::with_capacity(pixels.len());
    for pixel in pixels.as_chunks::<4>().0 {
        let alpha = if pixel[3] == 0 { 255 } else { pixel[3] };
        out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
    }
    Ok(out)
}

/// Converts the RGBx byte order to RGBA, padding an absent alpha channel to opaque.
///
/// # Errors
/// Returns an error when the byte count is not a multiple of four.
pub fn rgbx_to_rgba(pixels: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if !pixels.len().is_multiple_of(4) {
        return Err(CaptureError::System("an RGBx buffer is not a multiple of four bytes.".into()));
    }
    let mut out = Vec::with_capacity(pixels.len());
    for pixel in pixels.as_chunks::<4>().0 {
        out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    Ok(out)
}

/// Returns RGBA bytes unchanged, for a stream that already carries them.
pub fn rgba_to_rgba(pixels: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if !pixels.len().is_multiple_of(4) {
        return Err(CaptureError::System("an RGBA buffer is not a multiple of four bytes.".into()));
    }
    Ok(pixels.to_vec())
}

/// True when a stream of `stream_width` x `stream_height` shows the same screen as a
/// monitor of `monitor_width` x `monitor_height`, within a rounding tolerance.
///
/// Either size of zero is false.
pub fn matches_monitor(
    stream_width: i32,
    stream_height: i32,
    monitor_width: i32,
    monitor_height: i32,
) -> bool {
    if stream_width <= 0 || stream_height <= 0 || monitor_width <= 0 || monitor_height <= 0 {
        return false;
    }
    let stream = stream_width as f64 / stream_height as f64;
    let monitor = monitor_width as f64 / monitor_height as f64;
    (stream - monitor).abs() / monitor <= 0.01
}

/// Writes the portal restore token to `path`, replacing any earlier one.
///
/// # Errors
/// Returns an error when the file cannot be written.
pub fn save_restore_token(path: &Path, token: &str) -> Result<(), CaptureError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            CaptureError::System(format!(
                "could not create the restore token folder {}: {error}",
                parent.display()
            ))
        })?;
    }
    let mut file =
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).map_err(
            |error| CaptureError::System(format!("could not open the restore token file: {error}")),
        )?;
    // `mode` only applies at creation, so tighten an existing file as well.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|error| {
        CaptureError::System(format!("could not set the restore token permissions: {error}"))
    })?;
    file.write_all(token.as_bytes())
        .map_err(|error| CaptureError::System(format!("could not save the restore token: {error}")))
}

/// Reads the portal restore token from `path`, or `None` when there is none or it is empty.
pub fn load_restore_token(path: &Path) -> Result<Option<String>, CaptureError> {
    match std::fs::read_to_string(path) {
        Ok(token) if !token.trim().is_empty() => Ok(Some(token.trim().to_owned())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CaptureError::System(format!("could not read the restore token: {error}"))),
    }
}

/// The state of a captured frame before conversion and encoding.
pub struct RawFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row, which may be wider than `width` times the bytes per pixel.
    pub stride: usize,
    /// The pixel format, as the four letters the conversion functions name.
    pub format: PixelFormat,
    /// The frame bytes, starting at the first row.
    pub data: Vec<u8>,
}

/// The pixel order of a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, unused.
    Bgrx,
    /// Blue, green, red, alpha.
    Bgra,
    /// Red, green, blue, unused.
    Rgbx,
    /// Red, green, blue, alpha.
    Rgba,
}

impl PixelFormat {
    /// Converts the frame to RGBA, honouring the row stride.
    ///
    /// # Errors
    /// Returns an error when the data is too short for the stated size and stride.
    pub fn to_rgba(
        &self,
        width: u32,
        height: u32,
        stride: usize,
        data: &[u8],
    ) -> Result<Vec<u8>, CaptureError> {
        let row_bytes = width as usize * 4;
        if stride < row_bytes {
            return Err(CaptureError::System(format!(
                "the row stride {stride} is narrower than the {row_bytes} bytes of a {width}-pixel row."
            )));
        }
        let needed = stride
            .checked_mul(height as usize)
            .ok_or_else(|| CaptureError::System("the frame size overflows".into()))?;
        if data.len() < needed {
            return Err(CaptureError::System(format!(
                "the frame is {} bytes but {} are needed for {width}x{height} with stride {stride}.",
                data.len(),
                needed
            )));
        }
        let mut out = Vec::with_capacity(row_bytes * height as usize);
        for row in 0..height as usize {
            let row_start = row * stride;
            let pixels = &data[row_start..row_start + row_bytes];
            let converted = match self {
                PixelFormat::Bgrx => bgrx_to_rgba(pixels)?,
                PixelFormat::Bgra => bgra_to_rgba(pixels)?,
                PixelFormat::Rgbx => rgbx_to_rgba(pixels)?,
                PixelFormat::Rgba => rgba_to_rgba(pixels)?,
            };
            out.extend_from_slice(&converted);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn restore_token_is_written_with_0600_permissions() {
        let dir = std::env::temp_dir().join(format!("osd-token-perms-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("restore");
        save_restore_token(&path, "token-123").expect("writing a token works");
        let mode = std::fs::metadata(&path).expect("reading token metadata works").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "restore token must be 0600");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bgrx_to_rgba_swaps_channels() {
        // one pixel, B=10, G=20, R=30, X=255
        let out = bgrx_to_rgba(&[10, 20, 30, 255]).expect("a four-byte buffer always converts");
        assert_eq!(out, [30, 20, 10, 255]);
    }

    #[test]
    fn bgra_to_rgba_keeps_order_and_pads_alpha() {
        // B=10, G=20, R=30, A=0: the output is RGBA with an opaque alpha.
        // (The plan's example expected the channels unswapped; BGRA to RGBA must swap.)
        let out = bgra_to_rgba(&[10, 20, 30, 0]).expect("a four-byte buffer always converts");
        assert_eq!(out, [30, 20, 10, 255]);
    }

    #[test]
    fn bgra_to_rgba_keeps_a_real_alpha() {
        let out = bgra_to_rgba(&[10, 20, 30, 128]).expect("a four-byte buffer always converts");
        assert_eq!(out, [30, 20, 10, 128]);
    }

    #[test]
    fn a_short_buffer_yields_an_error_not_a_panic() {
        assert!(bgra_to_rgba(&[1, 2]).is_err());
        assert!(bgrx_to_rgba(&[1, 2, 3]).is_err());
        assert!(rgbx_to_rgba(&[1, 2, 3, 4, 5]).is_err());
        assert!(rgba_to_rgba(&[1, 2, 3]).is_err());
    }

    #[test]
    fn restore_token_round_trips_in_a_temp_directory() {
        let dir = std::env::temp_dir().join(format!("osd-token-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("restore");
        save_restore_token(&path, "token-123").expect("writing a token to a temp directory works");
        assert_eq!(
            load_restore_token(&path).expect("reading a written token works").as_deref(),
            Some("token-123")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_restore_token_is_none() {
        let path = std::env::temp_dir().join(format!("osd-token-missing-{}", std::process::id()));
        assert_eq!(load_restore_token(&path).expect("reading a missing token yields None"), None);
    }

    #[test]
    fn an_empty_restore_token_is_none() {
        let dir = std::env::temp_dir().join(format!("osd-token-empty-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("restore");
        save_restore_token(&path, "   ").expect("writing an empty token works");
        assert_eq!(load_restore_token(&path).expect("reading a missing token yields None"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_monitor_match_uses_the_aspect_ratio() {
        assert!(matches_monitor(1920, 1080, 1280, 720));
        assert!(matches_monitor(1280, 720, 1920, 1080));
        assert!(matches_monitor(1916, 1078, 1920, 1080)); // rounding
        assert!(!matches_monitor(1920, 1080, 1280, 800));
        assert!(!matches_monitor(0, 1080, 1920, 1080));
        assert!(!matches_monitor(1920, 1080, 0, 1080));
    }

    #[test]
    fn a_stride_wide_row_is_converted_per_row() {
        // two pixels per row, stride 16 (four bytes of padding per row)
        let data = [
            10u8, 20, 30, 255, // B G R X
            40, 50, 60, 255, // B G R X
            0, 0, 0, 0, 0, 0, 0, 0, // padding
            70, 80, 90, 255, 100, 110, 120, 255, 0, 0, 0, 0, 0, 0, 0, 0, // padding
        ];
        let out = PixelFormat::Bgrx.to_rgba(2, 2, 16, &data).expect("the data fits the stride");
        assert_eq!(out.len(), 16);
        assert_eq!(&out[0..4], &[30, 20, 10, 255]);
        assert_eq!(&out[4..8], &[60, 50, 40, 255]);
        assert_eq!(&out[12..16], &[120, 110, 100, 255]);
    }

    #[test]
    fn a_frame_shorter_than_stride_times_height_is_an_error() {
        assert!(PixelFormat::Bgra.to_rgba(2, 2, 16, &[0u8; 15]).is_err());
        assert!(PixelFormat::Bgra.to_rgba(2, 2, 0, &[0u8; 0]).is_err());
    }

    #[test]
    fn a_narrower_stride_is_an_error() {
        assert!(PixelFormat::Bgra.to_rgba(2, 2, 6, &[0u8; 24]).is_err());
    }
}
