//! Watches the person's own key presses and pointer movement on Linux.
//!
//! Reads the keyboard and pointer devices under `/dev/input` without grabbing
//! them: every event still reaches the compositor and the applications, so the
//! portal and uinput backends keep working. Only devices that look like real
//! hardware are watched, so events the assistant injects are never mistaken for
//! the person. The devices are rescanned periodically, so a keyboard or pointer
//! plugged in during the session is watched too.
//!
//! A key press or a real pointer movement means the person has taken over, so
//! the watcher reports it to the session and ends the running batch.
//!
//! Reading `/dev/input/event*` needs membership of the `input` group (or root).
//! When no device can be read at all, [`monitor_physical_input`] returns `None`
//! and the session runs without a takeover monitor, as documented in SECURITY.md.

use evdev::{Device, EventSummary, KeyCode};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long to wait before looking again when no event is pending.
const POLL: Duration = Duration::from_millis(50);
/// How often to look for devices that appeared or went away.
const RESCAN: Duration = Duration::from_secs(2);

/// A running watcher of the person's key presses and pointer movement. The
/// watching threads stop when it is dropped.
pub struct PhysicalInputMonitor {
    stop: Arc<AtomicBool>,
}

impl Drop for PhysicalInputMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// What kind of real hardware a device is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DeviceKind {
    Keyboard,
    Pointer,
}

/// What kind of real hardware a device is, or `None` if it is injected or is
/// neither a keyboard nor a pointer.
///
/// Injected devices are made through uinput by the injecting program: their
/// physical path is empty and their name is the program's. Real keyboards and
/// pointers have a physical path such as `usb-0000:00:14.0-3/inputN`, so
/// requiring one keeps the assistant's own events out. A device that does not
/// clearly look like the person's keyboard or pointer is never watched: missing
/// a takeover is the documented limitation, while mistaking the assistant's own
/// input for the person's would end every batch it runs.
fn classify(name: &str, physical_path: Option<&str>, is_keyboard: bool) -> Option<DeviceKind> {
    if name.contains("OpenSkyDrive") {
        return None;
    }
    if !physical_path.is_some_and(|path| !path.is_empty()) {
        return None;
    }
    Some(if is_keyboard { DeviceKind::Keyboard } else { DeviceKind::Pointer })
}

/// Watches the person's own keyboards and pointers and calls `on_press` for each
/// key press and `on_pointer_move` for each real pointer movement, on the
/// watching threads. Keyboards and pointers plugged in later are picked up by a
/// periodic rescan. Returns `None` when no input device could be read at all,
/// which happens without membership of the `input` group.
pub fn monitor_physical_input(
    on_press: impl Fn() + Send + Sync + 'static,
    on_pointer_move: impl Fn() + Send + Sync + 'static,
) -> Option<PhysicalInputMonitor> {
    let on_press = Arc::new(on_press);
    let on_pointer_move = Arc::new(on_pointer_move);
    let stop = Arc::new(AtomicBool::new(false));
    let watched: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    // A session with no `/dev/input` access is not going to gain it later, so the
    // caller is told once, at the start, and no rescan thread is kept.
    if !scan(&stop, &watched, &on_press, &on_pointer_move) {
        return None;
    }
    let scanner_stop = Arc::clone(&stop);
    let scanner_on_press = Arc::clone(&on_press);
    let scanner_on_pointer_move = Arc::clone(&on_pointer_move);
    std::thread::spawn(move || {
        while !scanner_stop.load(Ordering::SeqCst) {
            std::thread::sleep(RESCAN);
            if scanner_stop.load(Ordering::SeqCst) {
                return;
            }
            scan(&scanner_stop, &watched, &scanner_on_press, &scanner_on_pointer_move);
        }
    });
    Some(PhysicalInputMonitor { stop })
}

/// Starts watching every matching device not watched already. Returns whether
/// any input device could be opened, which tells a permission problem apart.
fn scan(
    stop: &Arc<AtomicBool>,
    watched: &Arc<Mutex<HashSet<PathBuf>>>,
    on_press: &Arc<impl Fn() + Send + Sync + 'static>,
    on_pointer_move: &Arc<impl Fn() + Send + Sync + 'static>,
) -> bool {
    let mut opened_any = false;
    for (path, device) in evdev::enumerate() {
        opened_any = true;
        let name = device.name().unwrap_or_default().to_owned();
        // A keyboard has the letter keys; any other device with a physical path
        // is a pointer (mouse, trackpad) and is watched for movement.
        let is_keyboard = device.supported_keys().is_some_and(|keys| keys.contains(KeyCode::KEY_A));
        let Some(kind) = classify(&name, device.physical_path(), is_keyboard) else {
            continue;
        };
        {
            let mut watched = watched.lock().expect("the watched-device lock is poisoned");
            if !watched.insert(path.clone()) {
                continue;
            }
        }
        if device.set_nonblocking(true).is_err() {
            watched.lock().expect("the watched-device lock is poisoned").remove(&path);
            continue;
        }
        let stop = Arc::clone(stop);
        let watched_thread = Arc::clone(watched);
        match kind {
            DeviceKind::Keyboard => {
                let on_press = Arc::clone(on_press);
                std::thread::spawn(move || {
                    watch_keys(device, &stop, on_press.as_ref());
                    // Gone, or the monitor stopped: a rescan may pick the path up again.
                    watched_thread.lock().expect("the watched-device lock is poisoned").remove(&path);
                });
            }
            DeviceKind::Pointer => {
                let on_pointer_move = Arc::clone(on_pointer_move);
                std::thread::spawn(move || {
                    watch_pointer(device, &stop, on_pointer_move.as_ref());
                    watched_thread.lock().expect("the watched-device lock is poisoned").remove(&path);
                });
            }
        }
    }
    opened_any
}

/// Reads one keyboard until the monitor is dropped or the device goes away,
/// calling `on_press` for each key press.
fn watch_keys(mut device: Device, stop: &AtomicBool, on_press: &(dyn Fn() + Sync)) {
    while !stop.load(Ordering::SeqCst) {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(POLL);
                continue;
            }
            // The device was unplugged.
            Err(_) => return,
        };
        for event in events {
            if let EventSummary::Key(_, _, value) = event.destructure() {
                // 1 is a press; 0 is a release and 2 a repeat.
                if value == 1 {
                    on_press();
                }
            }
        }
    }
}

/// Reads one pointer until the monitor is dropped or the device goes away,
/// calling `on_pointer_move` for each real movement of the person's pointer.
///
/// The assistant's own moves go through the portal (or an injected uinput
/// device, which is never watched), not this physical device, so they never
/// reach here and cannot be mistaken for the person.
fn watch_pointer(mut device: Device, stop: &AtomicBool, on_pointer_move: &(dyn Fn() + Sync)) {
    while !stop.load(Ordering::SeqCst) {
        let events = match device.fetch_events() {
            Ok(events) => events,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(POLL);
                continue;
            }
            // The device was unplugged.
            Err(_) => return,
        };
        for event in events {
            match event.destructure() {
                // Any relative or absolute axis movement is the person moving the
                // pointer; there is no position to trust, so any real motion is a
                // takeover, exactly as a key press is.
                EventSummary::RelativeAxis(_, _, _) | EventSummary::AbsoluteAxis(_, _, _) => {
                    on_pointer_move();
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_keyboards_and_pointers_are_watched() {
        // The assistant's own uinput devices must never count as the person.
        assert_eq!(classify("OpenSkyDrive Keyboard", Some("usb-1/input0"), true), None);
        assert_eq!(classify("OpenSkyDrive Pointer", Some("usb-1/input0"), false), None);
        // Injected devices made by other programs have no physical path.
        assert_eq!(classify("ydotool", None, true), None);
        assert_eq!(classify("RemoteDesktop", Some(""), true), None);
        // A real keyboard is watched for key presses; a real pointer for movement.
        assert_eq!(
            classify("AT Translated Set 2 keyboard", Some("isa0060/serio0/input0"), true),
            Some(DeviceKind::Keyboard)
        );
        assert_eq!(
            classify("Logitech USB Mouse", Some("usb-0000:00:14.0-3/input1"), false),
            Some(DeviceKind::Pointer)
        );
    }
}
