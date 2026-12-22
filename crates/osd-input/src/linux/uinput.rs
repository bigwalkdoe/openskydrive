//! Linux input through `/dev/uinput`, the opt-in backend.
//!
//! The sink creates a virtual keyboard and pointer in `/dev/uinput` and writes
//! input events into the kernel input subsystem. It needs write access to the
//! device, which `scripts/setup-uinput.sh` arranges via a udev rule. The portal
//! backend is the default; this one avoids a portal dialog when set up.

use crate::linux::keymap::{linux_event_code_for_keycode, stroke_for_character};
use crate::{EventSink, InputError, MouseAction, MouseButton, ScreenPoint};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode,
    UinputAbsSetup, uinput::VirtualDevice,
};
use osd_command::Modifiers;
use std::time::Duration;

/// The node the virtual devices are created in.
const UINPUT_NODE: &str = "/dev/uinput";

/// A picture position as an absolute device position, clamped to the picture.
pub(crate) fn absolute_position(at: ScreenPoint, picture: (u32, u32)) -> (i32, i32) {
    let axis = |value: f64, length: u32| {
        let max = length.saturating_sub(1);
        (value.round().max(0.0) as u32).min(max) as i32
    };
    (axis(at.x, picture.0), axis(at.y, picture.1))
}

/// Tracks the pointer position the sink has sent.
#[derive(Debug)]
pub(crate) struct PointerTracker {
    current: ScreenPoint,
}

impl PointerTracker {
    pub(crate) fn new(start: ScreenPoint) -> Self {
        Self { current: start }
    }
    pub(crate) fn current(&self) -> ScreenPoint {
        self.current
    }
    pub(crate) fn absolutely_to(&mut self, point: ScreenPoint) {
        self.current = point;
    }
}

/// The uinput-backed event sink: a virtual keyboard and pointer in `/dev/uinput`.
pub struct UinputEventSink {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    pointer_tracker: PointerTracker,
    /// The picture the sink addresses; absolute positions are clamped to it.
    picture: (u32, u32),
}

impl UinputEventSink {
    /// Creates the virtual keyboard and pointer in `/dev/uinput`.
    ///
    /// # Errors
    /// Returns [`InputError::EventCreation`] naming the uinput backend when the
    /// device cannot be opened or created (missing permission, or no rule).
    pub fn new(start: ScreenPoint, picture: (u32, u32)) -> Result<Self, InputError> {
        let keyboard = build_keyboard()?;
        let pointer = build_pointer(picture)?;
        Ok(Self { keyboard, pointer, pointer_tracker: PointerTracker::new(start), picture })
    }

    /// Emits one or more events on a device, followed by a sync report.
    fn emit(device: &mut VirtualDevice, events: &[InputEvent]) -> Result<(), InputError> {
        device.emit(events).map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not write to uinput device: {error}").into_boxed_str(),
            ))
        })
    }
}

/// Linux event codes the virtual keyboard announces.
fn keyboard_codes() -> Vec<u16> {
    vec![
        28,  // KEY_ENTER
        15,  // KEY_TAB
        57,  // KEY_SPACE
        14,  // KEY_BACKSPACE
        1,   // KEY_ESC
        111, // KEY_DELETE
        105, // KEY_LEFT
        106, // KEY_RIGHT
        103, // KEY_UP
        108, // KEY_DOWN
        102, // KEY_HOME
        107, // KEY_END
        104, // KEY_PAGEUP
        110, // KEY_PAGEDOWN
        42,  // KEY_LEFTSHIFT
        29,  // KEY_LEFTCTRL
        56,  // KEY_LEFTALT
        125, // KEY_LEFTMETA
        // The common printable range.
        2, 3, 4, 5, 6, 7, 8, 9, 10, 11, // 1..=0
        16, 17, 18, 19, 20, 21, 22, 23, 24, 25, // q..p
        30, 31, 32, 33, 34, 35, 36, 37, 38, // a..l
        44, 45, 46, 47, 48, 49, 50, // z..m
        12, 13, 26, 27, 39, 40, 41, 43, 51, 52, 53, // - = [ ] ; ' ` , . /
    ]
}

/// Linux event codes the virtual pointer announces as buttons.
fn pointer_button_codes() -> Vec<u16> {
    vec![
        272, // BTN_LEFT
        273, // BTN_RIGHT
        274,
    ] // BTN_MIDDLE
}

/// Linux relative axis codes the virtual pointer announces: the wheel only, since
/// the pointer itself is absolute.
fn pointer_axis_codes() -> Vec<u16> {
    vec![
        6, // REL_HWHEEL
        8,
    ] // REL_WHEEL
}

fn build_keyboard() -> Result<VirtualDevice, InputError> {
    let keyset: AttributeSet<KeyCode> = keyboard_codes().into_iter().map(KeyCode).collect();
    VirtualDevice::builder()
        .map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not open {UINPUT_NODE}: {error}. Run `scripts/setup-uinput.sh` to allow writing to /dev/uinput.").into_boxed_str(),
            ))
        })?
        .name("OpenSkyDrive Keyboard")
        .with_keys(&keyset)
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the keyboard device: {error}").into_boxed_str()))
        })?
        .build()
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the keyboard device: {error}").into_boxed_str()))
        })
}

fn build_pointer(picture: (u32, u32)) -> Result<VirtualDevice, InputError> {
    let keyset: AttributeSet<KeyCode> = pointer_button_codes().into_iter().map(KeyCode).collect();
    let axiset: AttributeSet<RelativeAxisCode> =
        pointer_axis_codes().into_iter().map(RelativeAxisCode).collect();
    // Absolute axes over the picture, so a position means the same pixel the model saw,
    // whatever the screen's real size or pointer acceleration.
    let max = |length: u32| i32::try_from(length.saturating_sub(1)).unwrap_or(i32::MAX);
    let x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, AbsInfo::new(0, 0, max(picture.0), 0, 0, 0));
    let y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, 0, max(picture.1), 0, 0, 0));
    VirtualDevice::builder()
        .map_err(|error| {
            InputError::EventCreation(Box::leak(
                format!("could not open {UINPUT_NODE}: {error}. Run `scripts/setup-uinput.sh` to allow writing to /dev/uinput.").into_boxed_str(),
            ))
        })?
        .name("OpenSkyDrive Pointer")
        .with_keys(&keyset)
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the pointer device: {error}").into_boxed_str()))
        })?
        .with_absolute_axis(&x)
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the pointer device: {error}").into_boxed_str()))
        })?
        .with_absolute_axis(&y)
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the pointer device: {error}").into_boxed_str()))
        })?
        .with_relative_axes(&axiset)
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the pointer device: {error}").into_boxed_str()))
        })?
        .build()
        .map_err(|error| {
            InputError::EventCreation(Box::leak(format!("could not create the pointer device: {error}").into_boxed_str()))
        })
}

impl EventSink for UinputEventSink {
    fn pointer_position(&mut self) -> Result<ScreenPoint, InputError> {
        Ok(self.pointer_tracker.current())
    }

    fn mouse(
        &mut self,
        action: MouseAction,
        button: MouseButton,
        at: ScreenPoint,
        _click_count: u8,
        _modifiers: Modifiers,
    ) -> Result<(), InputError> {
        match action {
            MouseAction::Move | MouseAction::Drag => {
                let (x, y) = absolute_position(at, self.picture);
                UinputEventSink::emit(
                    &mut self.pointer,
                    &[
                        InputEvent::new(EventType::ABSOLUTE.0, 0, x),
                        InputEvent::new(EventType::ABSOLUTE.0, 1, y),
                    ],
                )?;
                self.pointer_tracker.absolutely_to(at);
            }
            MouseAction::Down | MouseAction::Up => {
                let code = match button {
                    MouseButton::Left => 272,
                    MouseButton::Right => 273,
                    MouseButton::Middle => 274,
                };
                let value = if matches!(action, MouseAction::Down | MouseAction::Drag) { 1 } else { 0 };
                UinputEventSink::emit(&mut self.pointer, &[InputEvent::new(EventType::KEY.0, code, value)])?;
            }
        }
        Ok(())
    }

    fn key(&mut self, keycode: u16, is_down: bool, modifiers: Modifiers) -> Result<(), InputError> {
        let send = |device: &mut VirtualDevice, code: u16, down: bool| -> Result<(), InputError> {
            UinputEventSink::emit(
                device,
                &[InputEvent::new(EventType::KEY.0, code, if down { 1 } else { 0 })],
            )
        };

        let held = linux_modifier_codes(modifiers);
        if is_down {
            for &code in &held {
                send(&mut self.keyboard, code, true)?;
            }
            let code = linux_event_code_for_keycode(keycode)
                .ok_or_else(|| InputError::UnmappedKey(char::from(keycode as u8)))?;
            send(&mut self.keyboard, code, true)?;
        } else {
            let code = linux_event_code_for_keycode(keycode)
                .ok_or_else(|| InputError::UnmappedKey(char::from(keycode as u8)))?;
            send(&mut self.keyboard, code, false)?;
            for &code in held.iter().rev() {
                send(&mut self.keyboard, code, false)?;
            }
        }
        Ok(())
    }

    fn type_character(&mut self, character: char) -> Result<(), InputError> {
        let (keycode, needs_shift) =
            stroke_for_character(character).ok_or(InputError::UnmappedKey(character))?;
        let code = linux_event_code_for_keycode(keycode).ok_or(InputError::UnmappedKey(character))?;

        if needs_shift {
            UinputEventSink::emit(&mut self.keyboard, &[InputEvent::new(EventType::KEY.0, 42, 1)])?;
        }
        UinputEventSink::emit(&mut self.keyboard, &[InputEvent::new(EventType::KEY.0, code, 1)])?;
        UinputEventSink::emit(&mut self.keyboard, &[InputEvent::new(EventType::KEY.0, code, 0)])?;
        if needs_shift {
            UinputEventSink::emit(&mut self.keyboard, &[InputEvent::new(EventType::KEY.0, 42, 0)])?;
        }
        Ok(())
    }

    fn scroll(&mut self, dy: i32, dx: i32, _modifiers: Modifiers) -> Result<(), InputError> {
        let vertical = dy / 120;
        let horizontal = dx / 120;
        if vertical != 0 || horizontal != 0 {
            let _ = UinputEventSink::emit(
                &mut self.pointer,
                &[
                    InputEvent::new(EventType::RELATIVE.0, 8, vertical),
                    InputEvent::new(EventType::RELATIVE.0, 6, horizontal),
                ],
            );
        }
        Ok(())
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// The Linux input event codes for the held modifiers, in press order.
fn linux_modifier_codes(modifiers: Modifiers) -> Vec<u16> {
    let mut codes = Vec::new();
    if modifiers.control {
        codes.push(29); // KEY_LEFTCTRL
    }
    if modifiers.option {
        codes.push(56); // KEY_LEFTALT
    }
    if modifiers.shift {
        codes.push(42); // KEY_LEFTSHIFT
    }
    if modifiers.command {
        codes.push(125); // KEY_LEFTMETA
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_in_the_command_language_has_a_linux_code() {
        // Named keycodes from osd_input's keymap.
        for code in [0x24u16, 0x30, 0x31, 0x33, 0x35, 0x73, 0x74, 0x75, 0x77, 0x79, 0x7B, 0x7C, 0x7D, 0x7E] {
            assert!(linux_event_code_for_keycode(code).is_some(), "keycode 0x{code:x} has no Linux code");
        }
        // Printable ASCII.
        for (_, code) in crate::linux::keymap::PLAIN {
            assert!(linux_event_code_for_keycode(*code).is_some(), "keycode 0x{code:x} has no Linux code");
        }
    }

    #[test]
    fn absolute_positions_stay_inside_the_picture() {
        let picture = (1280, 720);
        assert_eq!(absolute_position(ScreenPoint { x: 0.0, y: 0.0 }, picture), (0, 0));
        assert_eq!(absolute_position(ScreenPoint { x: 100.4, y: 200.6 }, picture), (100, 201));
        // Off the picture is clamped, never sent out of the device's range.
        assert_eq!(absolute_position(ScreenPoint { x: 5000.0, y: -3.0 }, picture), (1279, 0));
    }

    #[test]
    fn stroke_and_linux_code_agree() {
        assert_eq!(stroke_for_character('a'), Some((0x00, false)));
        assert_eq!(linux_event_code_for_keycode(0x00), Some(30));
        assert_eq!(stroke_for_character('A'), Some((0x00, true)));
        assert_eq!(stroke_for_character('!'), Some((0x12, true)));
        assert_eq!(linux_event_code_for_keycode(0x12), Some(2));
        assert_eq!(stroke_for_character('é'), None);
    }

    #[test]
    fn pointer_advertises_mouse_buttons_and_keyboard_does_not() {
        // Regression: button events must go to the pointer device, which advertises
        // BTN_LEFT/RIGHT/MIDDLE; the keyboard device must not.
        assert!(pointer_button_codes().contains(&272)); // BTN_LEFT
        assert!(pointer_button_codes().contains(&273)); // BTN_RIGHT
        assert!(pointer_button_codes().contains(&274)); // BTN_MIDDLE
        assert!(keyboard_codes().iter().all(|code| ![272, 273, 274].contains(code)));
    }
}
