//! Linux on-screen overlay using GTK4 layer-shell and Cairo.
//!
//! A click-through layer-shell surface covers the primary display. Every scene change
//! paints to a Cairo image surface and the result is blitted to the window on the GTK main
//! thread. The agent cursor is drawn with Cairo on top.
//!
//! All GTK widget calls happen on the GTK main thread; [`OverlayHandle`] methods marshal
//! work there from any thread.

use crate::cursor::Mood;
use crate::linux::confirm::ConfirmChip;
use crate::linux::window::OverlayWindow;
use glib::MainContext;
use gtk4 as gtk;
use osd_command::{Command, Point};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long to wait for the main thread to render a snapshot.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the chip to hide before going on.
const HIDE_WAIT: Duration = Duration::from_secs(1);
/// How often the answer is checked for while waiting.
const ASK_POLL: Duration = Duration::from_millis(250);

/// The GTK main thread's main context, captured when [`install`] runs. Used by
/// [`OverlayHandle`] to marshal drawing calls to the main thread from any thread.
static MAIN_CONTEXT: OnceLock<Mutex<Option<MainContext>>> = OnceLock::new();

thread_local! {
    static OVERLAY: std::cell::RefCell<Option<OverlayWindow>> =
        const { std::cell::RefCell::new(None) };
    static CHIP: std::cell::RefCell<Option<ConfirmChip>> =
        const { std::cell::RefCell::new(None) };
}

/// Creates the overlay layer-shell window on the GTK main thread and shows it.
///
/// `points_per_pixel` is how many screen pixels one picture pixel covers. Returns `None`
/// when there is no screen to draw on.
pub fn install(points_per_pixel: f64) -> Option<OverlayHandle> {
    // GTK must be initialized before the display/monitor lookup and the main
    // loop; without it `gdk::Display::default()` is `None` and there is no
    // screen to draw on. The caller runs the loop returned by
    // `run_event_loop` on the thread that called this.
    if gtk::init().is_err() {
        return None;
    }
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

    /// Shows the confirm chip with `question` and waits up to `timeout` for the person to
    /// click Allow or Don't. Any other outcome is no: the time running out, `should_stop`
    /// turning true, no screen, or the main thread not answering. Blocks the calling
    /// thread, never the main one.
    pub fn ask(&self, question: &str, timeout: Duration, should_stop: &dyn Fn() -> bool) -> bool {
        let (sender, receiver) = mpsc::channel();
        let deadline = std::time::Instant::now() + timeout;
        let text = crate::chip_text::chip_text(question, timeout.as_secs());
        Self::on_chip(move |chip| chip.show(&text, sender));
        let answer = loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || should_stop() {
                break false;
            }
            let shown_seconds = left.as_secs();
            match receiver.recv_timeout(left.min(ASK_POLL)) {
                Ok(answer) => break answer,
                Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let seconds_left =
                        deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
                    if seconds_left != shown_seconds {
                        let text = crate::chip_text::chip_text(question, seconds_left);
                        Self::on_chip(move |chip| chip.set_text(&text));
                    }
                }
            }
        };
        // Gone before the step goes on: it would otherwise be read, or clicked, as part of
        // the app under it. No chip (no screen) drops the sender at once.
        let (hidden, is_hidden) = mpsc::channel::<()>();
        Self::on_chip(move |chip| {
            chip.hide();
            let _ = hidden.send(());
        });
        let _ = is_hidden.recv_timeout(HIDE_WAIT);
        answer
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

    fn on_chip(work: impl FnOnce(&ConfirmChip) + Send + 'static) {
        let context = MAIN_CONTEXT.get().and_then(|cell| cell.lock().ok().and_then(|guard| guard.clone()));
        if let Some(context) = context {
            context.invoke(move || {
                CHIP.with(|chip| {
                    let mut chip = chip.borrow_mut();
                    if chip.is_none() {
                        *chip = Some(ConfirmChip::new());
                    }
                    match chip.as_ref() {
                        Some(chip) => work(chip),
                        None => tracing::warn!("the confirm chip could not be made"),
                    }
                });
            });
        } else {
            tracing::warn!("the confirm chip could not be made: the overlay is not installed");
        }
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

mod confirm;
mod cursor_layer;
mod window;

static MAIN_LOOP: OnceLock<Mutex<Option<Arc<glib::MainLoop>>>> = OnceLock::new();
static EXIT_CODE: AtomicI32 = AtomicI32::new(0);
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

/// Asks the GTK main loop to stop and records the exit code to use when it does.
/// Safe to call from any thread; the loop is quit on its own thread.
pub fn request_shutdown(code: i32) {
    EXIT_CODE.store(code, Ordering::SeqCst);
    let context = MainContext::default();
    context.invoke(|| {
        if let Some(loop_) =
            MAIN_LOOP.get().and_then(|cell| cell.lock().ok()).as_mut().and_then(|slot| slot.take())
        {
            loop_.quit();
        }
    });
}

/// Blocks up to `timeout` until [`request_shutdown`] has stopped the GTK loop.
pub fn wait_shutdown_timeout(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !SHUTDOWN_DONE.load(Ordering::SeqCst) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Runs the GTK main loop on this thread until a failure shuts it down, then exits
/// with the recorded code. Without a shutdown it never returns.
pub fn run_event_loop() -> ! {
    let context = MainContext::default();
    let main_loop = Arc::new(glib::MainLoop::new(Some(&context), false));
    *MAIN_LOOP.get_or_init(|| Mutex::new(None)).lock().expect("main loop mutex poisoned") =
        Some(Arc::clone(&main_loop));
    main_loop.run();
    SHUTDOWN_DONE.store(true, Ordering::SeqCst);
    std::process::exit(EXIT_CODE.load(Ordering::SeqCst))
}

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
