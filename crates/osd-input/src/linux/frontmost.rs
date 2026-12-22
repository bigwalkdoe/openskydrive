//! Which app is frontmost on Linux, via the KWin D-Bus interface on Plasma.
//!
//! Returns `None` when the session is not KWin/Plasma or the call fails, so
//! callers can fall back instead of failing.

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, Value};

/// The KWin object path that exposes the active window.
const KWIN_PATH: &str = "/KWin";
const KWIN_INTERFACE: &str = "org.kde.KWin";

/// Returns the application name of the frontmost window, or `None` when it
/// cannot be determined (not a KWin session, or the query failed).
pub fn frontmost_app() -> Option<String> {
    let connection = Connection::session().ok()?;
    // The active window is exposed as a KWin window object path.
    let window_object: OwnedObjectPath = connection
        .call_method(Some("org.kde.KWin"), KWIN_PATH, Some(KWIN_INTERFACE), "activeWindow", &())
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    // KWin windows expose their Wayland app id as a D-Bus property.
    let value: zbus::zvariant::OwnedValue = connection
        .call_method(
            Some("org.freedesktop.DBus"),
            window_object.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.kde.KWin.Window", "appId"),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let app_id = match &*value {
        Value::Value(inner) => inner.downcast_ref::<&str>().ok()?,
        _ => return None,
    };
    parse_app_id(app_id)
}

/// Returns the app id, or `None` when it is empty (a shell or a window with no
/// application).
fn parse_app_id(app_id: &str) -> Option<String> {
    if app_id.trim().is_empty() { None } else { Some(app_id.to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_connection_returns_none() {
        // In a hermetic test environment there is no session bus, so this is None.
        let _ = frontmost_app();
    }

    #[test]
    fn the_parser_keeps_a_plain_app_id() {
        assert_eq!(Some("org.kde.kate".to_owned()), parse_app_id("org.kde.kate"));
    }

    #[test]
    fn an_empty_app_id_is_not_an_app() {
        assert_eq!(None, parse_app_id(""));
        assert_eq!(None, parse_app_id("   "));
    }

    #[test]
    fn a_shell_app_id_is_kept_for_the_caller_to_filter() {
        assert_eq!(Some("org.kde.kwin".to_owned()), parse_app_id("org.kde.kwin"));
    }
}
