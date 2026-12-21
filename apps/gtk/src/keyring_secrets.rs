//! The Secret Service (GNOME Keyring) implementation of the core secret store.

use std::io;

use viewer_core::secrets::{SecretError, SecretStore};

const SERVICE: &str = "onvif-viewer";

pub struct KeyringSecrets;

fn secret_error() -> SecretError {
    io::Error::other(
        "Cannot access the password store. Unlock GNOME Keyring and check that Secret Service is running",
    )
    .into()
}

impl KeyringSecrets {
    fn entry(key: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, key).map_err(|_| secret_error())
    }
}

impl SecretStore for KeyringSecrets {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        match Self::entry(key)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(secret_error()),
        }
    }

    fn set(&self, key: &str, password: &str) -> Result<(), SecretError> {
        Self::entry(key)?
            .set_password(password)
            .map_err(|_| secret_error())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(secret_error()),
        }
    }
}
