//! Reading one frame from a PipeWire screencast stream.
//!
//! This is the sync half of the Linux capture: the portal hands over a file
//! descriptor for the stream and the node id, and this module opens it, asks
//! for a video format and copies one frame. It runs on a blocking thread.

use pipewire as pw;
use pw::properties::properties;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use crate::CaptureError;
use crate::linux::{PixelFormat, RawFrame};

/// How long to wait for one frame after connecting.
const FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// An error while reading a frame, without the details of where it happened.
fn internal(error: impl std::fmt::Display) -> CaptureError {
    CaptureError::System(format!("could not read the screen stream: {error}"))
}

/// Reads one frame from the PipeWire node `node_id` over the remote `fd`.
///
/// The stream is connected for a single frame and the loop is left as soon as
/// that frame arrives, or when the timeout fires.
///
/// # Errors
/// Returns an error when the stream cannot be opened, no format is negotiated,
/// no frame arrives in time, or the buffer cannot be read.
pub fn grab_frame(fd: OwnedFd, node_id: u32) -> Result<RawFrame, CaptureError> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(internal)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(internal)?;
    let core = context.connect_fd(fd, None).map_err(internal)?;

    let format: Arc<Mutex<Option<pw::spa::param::video::VideoInfoRaw>>> = Arc::new(Mutex::new(None));
    let (sender, receiver) = std::sync::mpsc::channel::<RawFrame>();

    let stream = pw::stream::StreamBox::new(
        &core,
        "openskydrive",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(internal)?;

    let loop_for_callback = mainloop.clone();
    let format_for_process = Arc::clone(&format);
    let format_for_param = Arc::clone(&format);

    let listener = stream
        .add_local_listener_with_user_data(())
        .param_changed(move |_, _, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = pw::spa::param::format_utils::parse_format(param) else {
                return;
            };
            if media_type != pw::spa::param::format::MediaType::Video
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            let mut info = pw::spa::param::video::VideoInfoRaw::new();
            if info.parse(param).is_ok()
                && matches!(
                    info.format(),
                    pw::spa::param::video::VideoFormat::BGRx
                        | pw::spa::param::video::VideoFormat::BGRA
                        | pw::spa::param::video::VideoFormat::RGBx
                        | pw::spa::param::video::VideoFormat::RGBA
                )
            {
                if let Ok(mut slot) = format_for_param.lock() {
                    *slot = Some(info);
                }
                tracing::debug!(
                    format = ?info.format(),
                    width = info.size().width,
                    height = info.size().height,
                    "negotiated the screen stream format"
                );
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let info = match format_for_process.lock() {
                Ok(guard) => *guard,
                Err(poisoned) => *poisoned.into_inner(),
            };
            let Some(info) = info else { return };
            let stride = data.chunk().stride().max(0) as usize;
            let Some(data_slice) = data.data() else { return };
            let width = info.size().width;
            let height = info.size().height;
            if width == 0 || height == 0 || stride == 0 {
                return;
            }
            let needed = stride.saturating_mul(height as usize);
            let end = data_slice.len().min(needed);
            if end == 0 {
                return;
            }
            let pixels = data_slice[..end].to_vec();
            let format = match info.format() {
                pw::spa::param::video::VideoFormat::BGRx => PixelFormat::Bgrx,
                pw::spa::param::video::VideoFormat::BGRA => PixelFormat::Bgra,
                pw::spa::param::video::VideoFormat::RGBx => PixelFormat::Rgbx,
                pw::spa::param::video::VideoFormat::RGBA => PixelFormat::Rgba,
                other => {
                    tracing::warn!(format = ?other, "the screen stream asked for an unsupported format");
                    return;
                }
            };
            if sender.send(RawFrame { width, height, stride, format, data: pixels }).is_err() {
                // The reader went away; leave the loop.
                loop_for_callback.quit();
                return;
            }
            tracing::debug!(width, height, stride, "received a screen frame");
            loop_for_callback.quit();
        })
        .register()
        .map_err(internal)?;

    // A timer so a stream that never delivers a frame cannot block the caller forever.
    let loop_for_timer = mainloop.clone();
    let timeout = mainloop.loop_().add_timer(move |_| loop_for_timer.quit());
    let _ = timeout.update_timer(Some(FRAME_TIMEOUT), None);

    let bytes = format_bytes()?;
    let pod = pw::spa::pod::Pod::from_bytes(&bytes)
        .ok_or_else(|| CaptureError::System("could not read the stream format".into()))?;
    let mut params: [&pw::spa::pod::Pod; 1] = [pod];
    stream
        .connect(
            pw::spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(internal)?;

    mainloop.run();
    drop(listener);
    drop(timeout);

    receiver.recv_timeout(FRAME_TIMEOUT).map_err(|_| CaptureError::TimedOut)
}

/// Builds the serialized format parameter: video raw, one of the four
/// little-endian RGBA orders, any size and any framerate.
fn format_bytes() -> Result<Vec<u8>, CaptureError> {
    let object = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::BGRx,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::RGBx,
            pw::spa::param::video::VideoFormat::RGBA
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle { width: 640, height: 480 },
            pw::spa::utils::Rectangle { width: 1, height: 1 },
            pw::spa::utils::Rectangle { width: 16384, height: 16384 }
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 30, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction { num: 1000, denom: 1 }
        ),
    );
    let serialized = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(object),
    )
    .map_err(|error| CaptureError::System(format!("could not build the stream format: {error}")))?;
    let bytes = serialized.0.into_inner();
    Ok(bytes)
}
