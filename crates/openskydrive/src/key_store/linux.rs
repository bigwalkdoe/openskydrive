//! Linux key store: Secret Service API with a 0600 file fallback.
//!
//! Tries the Secret Service (org.freedesktop.secrets) first; when it is unavailable or the
//! item is missing, falls back to a mode-0600 file under
//! `$XDG_CONFIG_HOME/openskydrive/openai-api-key` (or
//! `~/.config/openskydrive/openai-api-key`). The keychain service/account flags are ignored
//! on Linux with a log line.

use secret_service::EncryptionType;
use secret_service::blocking::SecretService;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Keychain service of the app's own item (ignored on Linux, logged once).
pub const SERVICE: &str = "dev.openskydrive.app";
/// Keychain account of the app's own item (ignored on Linux, logged once).
pub const ACCOUNT: &str = "openai-api-key";

/// The attribute name under which the service is stored.
const ATTR_SERVICE: &str = "service";
/// The attribute name under which the account is stored.
const ATTR_ACCOUNT: &str = "account";

/// The config folder for the key store fallback file.
const FOLDER: &str = "openskydrive";
/// The fallback file name.
const FILE_NAME: &str = "openai-api-key";

/// Returns the config directory for the key store, or `None` when the home folder is unknown.
fn config_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    base.map(|base| base.join(FOLDER))
}

/// Returns the fallback file path, or `None` when the home folder is unknown.
fn fallback_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(FILE_NAME))
}

/// Stores `key`, replacing an earlier one.
///
/// Tries the Secret Service first, then writes a 0600 file fallback so the key remains
/// available even when the Secret Service is not running.
///
/// # Errors
/// Returns an error when the file fallback cannot be written.
pub fn store(key: &str) -> Result<(), String> {
    // Try Secret Service first.
    if let Err(error) = store_secret_service(key) {
        tracing::warn!(%error, "the Secret Service could not store the API key; using the file fallback");
    }

    // Always write the file fallback so `load` can read it without the Secret Service.
    store_file(key).map_err(|error| format!("could not write the API key: {error}"))
}

/// The stored key, or `None` when there is none or it cannot be read.
pub fn load() -> Option<String> {
    // Try Secret Service first.
    if let Some(key) = load_secret_service() {
        return Some(key);
    }
    // Fall back to the file.
    load_file().ok().flatten()
}

/// Attributes used to store and find the API key item.
fn attributes() -> HashMap<&'static str, &'static str> {
    let mut map = HashMap::new();
    map.insert(ATTR_SERVICE, SERVICE);
    map.insert(ATTR_ACCOUNT, ACCOUNT);
    map
}

/// Connects to the Secret Service, returning `None` when it is unavailable.
fn secret_service() -> Option<SecretService<'static>> {
    SecretService::connect(EncryptionType::Dh).ok()
}

/// Stores `key` in the Secret Service, replacing an existing item with the same attributes.
fn store_secret_service(key: &str) -> Result<(), String> {
    let service = secret_service().ok_or_else(|| "the Secret Service is unavailable".to_owned())?;
    let collection = service.get_default_collection().map_err(|error| error.to_string())?;
    collection
        .create_item("OpenSkyDrive API key", attributes(), key.as_bytes(), true, "text/plain")
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Loads the key from the Secret Service.
fn load_secret_service() -> Option<String> {
    let service = secret_service()?;
    let collection = service.get_default_collection().ok()?;
    let items = collection.search_items(attributes()).ok()?;
    for item in items {
        if item.is_locked().unwrap_or(true) {
            continue;
        }
        let secret = item.get_secret().ok()?;
        let key = String::from_utf8(secret).ok()?;
        if !key.trim().is_empty() {
            return Some(key);
        }
    }
    None
}

/// Ensures the config directory exists and returns its path.
fn ensure_config_dir() -> Result<PathBuf, String> {
    let dir = config_dir().ok_or_else(|| "the home folder is unknown".to_owned())?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    Ok(dir)
}

/// Writes `key` to a mode-0600 file under the config directory.
fn store_file(key: &str) -> Result<(), String> {
    let dir = ensure_config_dir()?;
    let path = dir.join(FILE_NAME);
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| error.to_string())?;
    use std::io::Write;
    file.write_all(key.as_bytes()).map_err(|error| error.to_string())?;
    Ok(())
}

/// Reads the key from the mode-0600 file, if it exists.
fn load_file() -> Result<Option<String>, String> {
    let Some(path) = fallback_path() else {
        return Ok(None);
    };
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut contents = String::new();
    file.read_to_string(&mut contents).map_err(|error| error.to_string())?;
    let trimmed = contents.trim().to_owned();
    if trimmed.is_empty() { Ok(None) } else { Ok(Some(trimmed)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_path_uses_xdg_config_home() {
        let expected = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")).unwrap()
        });
        assert_eq!(fallback_path().unwrap(), expected.join("openskydrive/openai-api-key"));
    }

    #[test]
    fn store_and_load_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("osd-key-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        // Override the fallback path by pointing HOME at the temp dir.
        let home = std::env::var_os("HOME").unwrap();
        unsafe {
            std::env::set_var("HOME", &dir);
        }
        let path = fallback_path().unwrap();

        assert!(load_file().unwrap().is_none(), "no key stored yet");
        store_file("test-key-123").expect("store file key");
        assert_eq!(load_file().unwrap(), Some("test-key-123".to_owned()));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        unsafe {
            std::env::set_var("HOME", &home);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_and_account_are_non_empty() {
        assert!(!SERVICE.is_empty());
        assert!(!ACCOUNT.is_empty());
    }
}
