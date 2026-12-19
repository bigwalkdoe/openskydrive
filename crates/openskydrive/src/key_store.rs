//! The API key the app keeps for itself.
//!
//! On macOS the item is written and read through Security.framework; on Linux through the
//! Secret Service API with a 0600 file fallback under `$XDG_CONFIG_HOME/openskydrive` (or
//! `~/.config/openskydrive`). The keychain service/account flags are ignored on Linux with a
//! log line.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::load;
#[cfg(all(target_os = "linux", test))]
pub use linux::{ACCOUNT, SERVICE};
#[cfg(all(target_os = "macos", test))]
pub use macos::{ACCOUNT, SERVICE};
#[cfg(target_os = "macos")]
pub use macos::{load, store};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_and_account_are_non_empty() {
        assert!(!SERVICE.is_empty());
        assert!(!ACCOUNT.is_empty());
    }
}
