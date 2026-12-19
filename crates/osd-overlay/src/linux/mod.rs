//! Linux on-screen overlay using GTK4 layer-shell and Cairo.
//!
//! A click-through layer-shell surface covers the primary display. Every scene change
//! paints to a Cairo image surface and the result is blitted to the window on the GTK main
//! thread. The agent cursor is drawn with Cairo on top.
//!
//! All GTK widget calls happen on the GTK main thread; [`OverlayHandle`] methods marshal
//! work there from any thread.

use crate::cursor::Mood;
use crate::linux::window::OverlayWindow;
use glib::MainContext;
use osd_command::{Command, Point};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How long to wait for the main thread to render a snapshot.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

/// The GTK main thread's main context, captured when [`install`] runs. Used by
/// [`OverlayHandle`] to marshal drawing calls to the main thread from any thread.
static MAIN_CONTEXT: OnceLock<Mutex<Option<MainContext>>> = OnceLock::new();

thread_local! {
    static OVERLAY: std::cell::RefCell<Option<OverlayWindow>> =
        const { std::cell::RefCell::new(None) };
}

/// Creates the overlay layer-shell window on the GTK main thread and shows it.
///
/// `points_per_pixel` is how many screen pixels one picture pixel covers. Returns `None`
/// when there is no screen to draw on.
pub fn install(points_per_pixel: f64) -> Option<OverlayHandle> {
    let window = OverlayWindow::new(points_per_pixel)?;
    OVERLAY.with(|overlay| overlay.replace(Some(window)));
    MAIN_CONTEXT.get_or_init(|| Mutex::new(Some(MainContext::default())));
    Some(OverlayHandle)
}

/// A handle for drawing on the overlay from any thread.
///
/// Every call is forwarded to the GTK main thread and returns immediately.
#[derive(Debug, Clone, Copy)]
pub struct OverlayHandle;

impl OverlayHandle {
    /// Applies a drawing command. Commands that are not annotations are ignored.
    pub fn apply(&self, command: Command) {
        Self::on_main(move |overlay| overlay.apply(&command));
    }

    /// Glides the agent cursor to a picture position.
    pub fn set_cursor(&self, point: Point) {
        Self::on_main(move |overlay| overlay.set_cursor(point));
    }

    /// Takes the agent cursor off the screen until it is next given a position.
    pub fn hide_cursor(&self) {
        Self::on_main(OverlayWindow::hide_cursor);
    }

    /// Shows a click where the agent cursor is.
    pub fn click_cursor(&self) {
        Self::on_main(OverlayWindow::click_cursor);
    }

    /// Shows on the agent cursor what the assistant is doing.
    pub fn set_cursor_mood(&self, mood: Mood) {
        Self::on_main(move |overlay| overlay.set_cursor_mood(mood));
    }

    /// Turns the agent cursor on or off. Drawings are not affected.
    pub fn set_cursor_enabled(&self, is_enabled: bool) {
        Self::on_main(move |overlay| overlay.set_cursor_enabled(is_enabled));
    }

    /// Lets screen recordings see the drawings. Hidden is the default.
    pub fn set_visible_in_recordings(&self, is_visible: bool) {
        Self::on_main(move |overlay| overlay.set_visible_in_recordings(is_visible));
    }

    /// Updates how many screen pixels one picture pixel covers.
    pub fn set_points_per_pixel(&self, points_per_pixel: f64) {
        Self::on_main(move |overlay| overlay.set_points_per_pixel(points_per_pixel));
    }

    /// Renders the overlay to a PNG file, with every drawing complete, and waits until
    /// it is written.
    ///
    /// Must not be called from the main thread, which is where the rendering happens.
    ///
    /// # Errors
    /// Returns a description of the failure, including the main thread not answering.
    pub fn snapshot_png(&self, path: PathBuf) -> Result<(), String> {
        Self::snapshot(path, false)
    }

    /// As [`OverlayHandle::snapshot_png`], but of this very instant: animations are shown
    /// part-way through, as they are on screen.
    ///
    /// # Errors
    /// Returns a description of the failure, including the main thread not answering.
    pub fn snapshot_moment_png(&self, path: PathBuf) -> Result<(), String> {
        Self::snapshot(path, true)
    }

    fn snapshot(path: PathBuf, is_in_motion: bool) -> Result<(), String> {
        let (sender, receiver) = mpsc::channel();
        Self::on_main(move |overlay| {
            // The receiver only disappears if the caller gave up waiting.
            let _ = sender.send(overlay.snapshot_png(&path, is_in_motion));
        });
        receiver
            .recv_timeout(SNAPSHOT_TIMEOUT)
            .map_err(|_| "the main thread did not render the snapshot in time".to_owned())?
    }

    fn on_main(work: impl FnOnce(&mut OverlayWindow) + Send + 'static) {
        let context = MAIN_CONTEXT.get().and_then(|cell| cell.lock().ok().and_then(|guard| guard.clone()));
        if let Some(context) = context {
            context.invoke(move || {
                OVERLAY.with(|overlay| match overlay.borrow_mut().as_mut() {
                    Some(window) => work(window),
                    None => tracing::warn!("overlay command dropped: the overlay is not installed"),
                });
            });
        } else {
            tracing::warn!("overlay command dropped: the overlay is not installed");
        }
    }
}

mod cursor_layer;
mod window;

/// Converts picture pixels (origin top-left) to overlay surface pixels (origin bottom-left).
pub(super) fn to_overlay(point: Point, points_per_pixel: f64, height: f64) -> (f64, f64) {
    (point.x * points_per_pixel, height - point.y * points_per_pixel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_overlay_flips_y_and_scales() {
        let (x, y) = to_overlay(Point::new(100.0, 200.0), 2.0, 1080.0);
        assert!((x - 200.0).abs() < 1e-9);
        assert!((y - 680.0).abs() < 1e-9);
    }
}
