//! Credential access behind a trait, so storage logic does not depend on a
//! platform keyring. Each frontend supplies its own implementation: Secret
//! Service on Linux, Keychain on macOS and Credential Manager on Windows.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// The error type secret stores report. Implementations choose the message, so
/// it can name the platform's password store and how to unlock it.
pub type SecretError = Box<dyn std::error::Error + Send + Sync>;

/// Stores one secret per key.
///
/// Keys are opaque identifiers chosen by the caller. An absent key is not an
/// error: `get` reports it as `Ok(None)` and `delete` succeeds.
pub trait SecretStore: Send {
    /// Returns the secret saved under `key`, or `None` when there is none.
    fn get(&self, key: &str) -> Result<Option<String>, SecretError>;

    /// Saves `secret` under `key`, replacing any previous secret.
    fn set(&self, key: &str, secret: &str) -> Result<(), SecretError>;

    /// Removes the secret saved under `key`. Removing a missing secret succeeds.
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

/// A secret store that keeps secrets in memory. Clones share the same secrets.
#[derive(Clone, Debug, Default)]
pub struct MemorySecretStore {
    secrets: Arc<Mutex<HashMap<String, String>>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of secrets currently saved.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        // The map has no invariant a panicking holder could break.
        self.secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        Ok(self.lock().get(key).cloned())
    }

    fn set(&self, key: &str, secret: &str) -> Result<(), SecretError> {
        self.lock().insert(key.into(), secret.into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.lock().remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MemorySecretStore, SecretStore};

    #[test]
    fn missing_secret_reads_as_none() {
        let store = MemorySecretStore::new();
        assert_eq!(store.get("absent").unwrap(), None);
        assert!(store.is_empty());
    }

    #[test]
    fn set_then_get_round_trips_and_replaces() {
        let store = MemorySecretStore::new();
        store.set("camera", "first").unwrap();
        assert_eq!(store.get("camera").unwrap().as_deref(), Some("first"));
        store.set("camera", "second").unwrap();
        assert_eq!(store.get("camera").unwrap().as_deref(), Some("second"));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn secrets_are_kept_per_key() {
        let store = MemorySecretStore::new();
        store.set("a", "one").unwrap();
        store.set("b", "two").unwrap();
        store.delete("a").unwrap();
        assert_eq!(store.get("a").unwrap(), None);
        assert_eq!(store.get("b").unwrap().as_deref(), Some("two"));
    }

    #[test]
    fn deleting_a_missing_secret_succeeds() {
        let store = MemorySecretStore::new();
        store.delete("absent").unwrap();
        store.set("camera", "secret").unwrap();
        store.delete("camera").unwrap();
        store.delete("camera").unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn clones_share_secrets() {
        let store = MemorySecretStore::new();
        let clone = store.clone();
        store.set("camera", "secret").unwrap();
        assert_eq!(clone.get("camera").unwrap().as_deref(), Some("secret"));
    }

    #[test]
    fn works_as_a_boxed_trait_object() {
        let store: Box<dyn SecretStore> = Box::new(MemorySecretStore::new());
        store.set("camera", "secret").unwrap();
        assert_eq!(store.get("camera").unwrap().as_deref(), Some("secret"));
    }
}
