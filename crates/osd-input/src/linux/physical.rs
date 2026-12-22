//! Watches the person's own key presses on Linux.
//!
//! Reads the keyboard devices under `/dev/input` without grabbing them: every
//! event still reaches the compositor and the applications, so the portal and
//! uinput backends keep working. Only devices that look like real hardware are
//! watched, so events the assistant injects are never mistaken for the person.
//! The devices are rescanned periodically, so a keyboard plugged in during the
//! session is watched too.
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

/// A running watcher of the person's key presses. The watching threads stop when
/// it is dropped.
pub struct PhysicalInputMonitor {
    stop: Arc<AtomicBool>,
}

impl Drop for PhysicalInputMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Whether a device is the person's own hardware rather than one that injects.
///
/// Injected devices are made through uinput by the injecting program: their
/// physical path is empty and their name is the program's. Real keyboards have a
/// physical path such as `usb-0000:00:14.0-3/input0` or `hci0`, so requiring one
/// keeps the assistant's own events out. A device that does not clearly look like
/// hardware is never watched: missing a takeover is the documented limitation,
/// while mistaking the assistant's own input for the person's would end every
/// batch it runs.
fn is_watched(name: &str, physical_path: Option<&str>, is_keyboard: bool) -> bool {
    if name.contains("OpenSkyDrive") {
        return false;
    }
    is_keyboard && physical_path.is_some_and(|path| !path.is_empty())
}

/// Watches the person's own keyboards and calls `on_press` for each key press, on
/// the watching thread. Keyboards plugged in later are picked up by a periodic
/// rescan. Returns `None` when no input device could be read at all, which
/// happens without membership of the `input` group.
pub fn monitor_physical_input(on_press: impl Fn() + Send + Sync + 'static) -> Option<PhysicalInputMonitor> {
    let on_press = Arc::new(on_press);
    let stop = Arc::new(AtomicBool::new(false));
    let watched: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    // A session with no `/dev/input` access is not going to gain it later, so the
    // caller is told once, at the start, and no rescan thread is kept.
    if !scan(&stop, &watched, &on_press) {
        return None;
    }
    let scanner_stop = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !scanner_stop.load(Ordering::SeqCst) {
            std::thread::sleep(RESCAN);
            if scanner_stop.load(Ordering::SeqCst) {
                return;
            }
            scan(&scanner_stop, &watched, &on_press);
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
) -> bool {
    let mut opened_any = false;
    for (path, device) in evdev::enumerate() {
        opened_any = true;
        let name = device.name().unwrap_or_default().to_owned();
        // A keyboard has the letter keys; a pointer alone is left to the
        // pointer-drift checks of the executor.
        let is_keyboard = device.supported_keys().is_some_and(|keys| keys.contains(KeyCode::KEY_A));
        if !is_watched(&name, device.physical_path(), is_keyboard) {
            continue;
        }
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
        let on_press = Arc::clone(on_press);
        let watched_thread = Arc::clone(watched);
        std::thread::spawn(move || {
            watch(device, &stop, on_press.as_ref());
            // Gone, or the monitor stopped: a rescan may pick the path up again.
            watched_thread.lock().expect("the watched-device lock is poisoned").remove(&path);
        });
    }
    opened_any
}

/// Reads one device until the monitor is dropped or the device goes away.
fn watch(mut device: Device, stop: &AtomicBool, on_press: &(dyn Fn() + Sync)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_keyboards_are_watched() {
        // The assistant's own uinput devices must never count as the person.
        assert!(!is_watched("OpenSkyDrive Keyboard", Some("usb-1/input0"), true));
        assert!(!is_watched("OpenSkyDrive Pointer", Some("usb-1/input0"), true));
        // Injected devices made by other programs have no physical path.
        assert!(!is_watched("ydotool", None, true));
        assert!(!is_watched("RemoteDesktop", Some(""), true));
        // A real keyboard is watched; a mouse alone is left to pointer checks.
        assert!(is_watched("AT Translated Set 2 keyboard", Some("isa0060/serio0/input0"), true));
        assert!(!is_watched("Logitech USB Mouse", Some("usb-0000:00:14.0-3/input1"), false));
    }
}
