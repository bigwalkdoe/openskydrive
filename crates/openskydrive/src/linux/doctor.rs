//! The `doctor` subcommand on Linux: reports backend availability and permissions.

use crate::session_log;
use osd_capture::ScreenCapturer;
use osd_input::ScreenPoint;
use osd_input::linux::LinuxEventSink;
use osd_overlay::install;
use std::io::Write;

/// Whether `/dev/uinput` can be opened for reading and writing.
fn uinput_available() -> bool {
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/uinput").is_ok()
}

/// Whether the Secret Service can be reached.
fn secret_service_available() -> bool {
    secret_service::blocking::SecretService::connect(secret_service::EncryptionType::Dh).is_ok()
}

/// The config folder for the key store fallback file.
const KEY_STORE_FOLDER: &str = "openskydrive";

/// The fallback file name.
const KEY_STORE_FILE_NAME: &str = "openai-api-key";

/// Returns the fallback key file path, or `None` when the home folder is unknown.
fn key_store_fallback_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")));
    base.map(|base| base.join(KEY_STORE_FOLDER).join(KEY_STORE_FILE_NAME))
}

/// Reports which backends are available on this Linux machine.
///
/// # Errors
/// Returns an error if standard output cannot be written.
pub fn report() -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();

    // Capture: can the portal open a capturer?
    let capture = ScreenCapturer::new(1280, |_| false).is_ok();
    writeln!(out, "Screen capture (ScreenCast portal): {}", if capture { "available" } else { "missing" })?;
    if !capture {
        writeln!(out, "  The ScreenCast portal is not available; screen pictures will fail.")?;
    }

    // Input portal: can the RemoteDesktop sink open?
    let centre = ScreenPoint { x: 640.0, y: 360.0 };
    let portal_input = LinuxEventSink::new(centre, (1280, 720)).is_ok();
    writeln!(out, "Input portal (RemoteDesktop): {}", if portal_input { "available" } else { "missing" })?;
    if !portal_input {
        writeln!(out, "  The input portal is not available; the portal backend cannot carry out commands.")?;
    }

    // Input uinput: is /dev/uinput accessible?
    let uinput = uinput_available();
    writeln!(out, "Input uinput (/dev/uinput): {}", if uinput { "available" } else { "missing" })?;
    if !uinput {
        writeln!(
            out,
            "  /dev/uinput is not accessible; run `scripts/setup-uinput.sh` to use the uinput backend."
        )?;
    }

    // Overlay: can GTK4 layer-shell install an overlay?
    let overlay = install(1.0).is_some();
    writeln!(out, "Overlay (GTK4 layer-shell): {}", if overlay { "available" } else { "missing" })?;
    if !overlay {
        writeln!(out, "  The overlay could not be installed; is GTK4 layer-shell available?")?;
    }

    // Key store: Secret Service or file fallback?
    let secret_service = secret_service_available();
    let fallback = key_store_fallback_path();
    writeln!(
        out,
        "Key store (Secret Service): {}",
        if secret_service { "available" } else { "unavailable; using 0600 file fallback" }
    )?;
    if let Some(path) = fallback.as_ref().and_then(|p| p.to_str()) {
        writeln!(out, "  API key will be stored in {path} (mode 0600).")?;
    }

    // Session log directory.
    match session_log::directory() {
        Some(dir) => {
            writeln!(out, "Session log directory: {}", dir.display())?;
        }
        None => {
            writeln!(out, "Session log directory: missing (home folder unknown)")?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uinput_available_is_a_bool() {
        // Just checks the function compiles and returns a bool.
        let _ = uinput_available();
    }

    #[test]
    fn fallback_path_uses_xdg_config_home() {
        let expected =
            std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| std::path::PathBuf::from(home).join(".config"))
                    .expect("HOME is set when XDG_CONFIG_HOME is unset")
            });
        assert_eq!(
            key_store_fallback_path().expect("fallback path should exist"),
            expected.join("openskydrive/openai-api-key")
        );
    }
}
