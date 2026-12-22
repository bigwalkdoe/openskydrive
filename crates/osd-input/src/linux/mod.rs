//! Linux mouse and keyboard input.
//!
//! Two backends implement [`EventSink`]: [`portal`] through the xdg-desktop-portal
//! RemoteDesktop interface (the default, no extra privileges), and [`uinput`]
//! through a virtual keyboard and pointer in `/dev/uinput` (opt-in, needs the
//! setup script and udev rule). The executor is unchanged; it only sees the
//! trait.

pub mod frontmost;
pub mod keymap;
pub mod physical;
pub mod portal;
pub mod uinput;

pub use physical::{PhysicalInputMonitor, monitor_physical_input};
pub use portal::LinuxEventSink;
pub use uinput::UinputEventSink;

/// The portal is the default backend on Linux.
pub type DefaultEventSink = LinuxEventSink;
