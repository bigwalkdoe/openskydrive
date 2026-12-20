//! Linux key store: reads the API key from the Secret Service (org.freedesktop.secrets)
//! with a 0600 file fallback under `$XDG_CONFIG_HOME/openskydrive/openai-api-key` (or
//! `~/.config/openskydrive/openai-api-key`). There is no built-in Linux writer yet: paste
//! the key into the file or store it in Secret Service yourself. The service and account
//! names are used as Secret Service attributes.

use secret_service::EncryptionType;
use secret_service::blocking::SecretService;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
#[cfg(test)]
use std::io::Write;
#[cfg(test)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

/// Secret Service attribute for the app's item (the macOS keychain service name).
pub const SERVICE: &str = "dev.openskydrive.app";
/// Secret Service attribute for the app's item (the macOS keychain account name).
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

/// The stored key, or `None` when there is none or it cannot be read.
pub fn load() -> Option<String> {
    // Try Secret Service first.
    if let Some(key) = load_secret_service() {
        return Some(key);
    }
    // Fall back to the file.
    load_file().ok().flatten()
}

/// Attributes used to find the API key item.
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
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")).expect("HOME is set")
        });
        assert_eq!(fallback_path().expect("config path"), expected.join("openskydrive/openai-api-key"));
    }

    #[test]
    fn load_file_reads_a_0600_key() {
        let dir = std::env::temp_dir().join(format!("osd-key-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        // Override the fallback path by pointing HOME at the temp dir.
        let home = std::env::var_os("HOME").expect("HOME is set");
        unsafe {
            std::env::set_var("HOME", &dir);
        }
        let path = fallback_path().expect("config path");
        std::fs::create_dir_all(path.parent().expect("config folder")).expect("create config folder");

        assert!(load_file().expect("read empty key store").is_none(), "no key stored yet");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .expect("create key file");
        file.write_all(b"test-key-123").expect("write key file");
        assert_eq!(load_file().expect("read stored key"), Some("test-key-123".to_owned()));
        assert_eq!(std::fs::metadata(&path).expect("key file metadata").permissions().mode() & 0o777, 0o600);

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
