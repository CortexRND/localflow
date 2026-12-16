//! Injectable secret store backed by `lf_core::secrets` in production and an
//! in-memory fake in tests so tests never touch the OS keyring or real env.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::models::AgentError;

pub trait SecretStore: Send + Sync {
    /// Resolve a secret: `LOCALFLOW_<NAME>` env, legacy env (e.g. `DEVIN_API_KEY`),
    /// then OS keyring. Returns empty string if unset or keyring unavailable.
    fn get_secret(&self, name: &str) -> String;

    /// Keyring-only lookup (no environment override), used for HTTP profile
    /// tokens saved via the API (`secret_source == "keyring"`).
    fn get_keyring_secret(&self, name: &str) -> String;

    /// Persist a secret in the keyring; returns `AgentError::SecretsUnavailable`
    /// if the keyring cannot be written.
    fn set_secret(&self, name: &str, value: &str) -> Result<(), AgentError>;

    /// Delete a secret from the keyring; returns `AgentError::SecretsUnavailable`
    /// if the keyring fails.
    fn delete_secret(&self, name: &str) -> Result<(), AgentError>;
}

/// Production secret store backed by `lf_core::secrets` (macOS Keychain /
/// Windows Credential Manager / Linux Secret Service + env overrides).
#[derive(Debug, Default)]
pub struct CoreSecretStore;

impl SecretStore for CoreSecretStore {
    fn get_secret(&self, name: &str) -> String {
        lf_core::secrets::get_secret(name)
    }

    fn get_keyring_secret(&self, name: &str) -> String {
        lf_core::secrets::get_keyring_secret(name)
    }

    fn set_secret(&self, name: &str, value: &str) -> Result<(), AgentError> {
        lf_core::secrets::set_secret(name, value).map_err(|_| {
            AgentError::SecretsUnavailable(
                "The keyring is unavailable; the key was not saved.".into(),
            )
        })
    }

    fn delete_secret(&self, name: &str) -> Result<(), AgentError> {
        lf_core::secrets::delete_secret(name).map_err(|_| {
            AgentError::SecretsUnavailable(
                "The keyring is unavailable; the key was not saved.".into(),
            )
        })
    }
}

/// In-memory secret store for tests (never touches real OS keychain or `std::env`).
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    keyring: Mutex<HashMap<String, String>>,
    env: Mutex<HashMap<String, String>>,
    unavailable: AtomicBool,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_env(&self, key: impl Into<String>, value: impl Into<String>) {
        self.env
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.into(), value.into());
    }

    pub fn remove_env(&self, key: &str) {
        self.env
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(key);
    }

    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    pub fn stored_value(&self, name: &str) -> Option<String> {
        self.keyring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
            .cloned()
    }
}

impl SecretStore for MemorySecretStore {
    fn get_secret(&self, name: &str) -> String {
        let env_map = self.env.lock().unwrap_or_else(|p| p.into_inner());
        let env_key = lf_core::secrets::env_name(name);
        if let Some(val) = env_map.get(&env_key) {
            return val.clone();
        }
        if name == "agent_devin_api_key" {
            if let Some(val) = env_map.get("DEVIN_API_KEY") {
                return val.clone();
            }
        }
        drop(env_map);
        self.get_keyring_secret(name)
    }

    fn get_keyring_secret(&self, name: &str) -> String {
        if self.unavailable.load(Ordering::SeqCst) {
            return String::new();
        }
        self.keyring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    fn set_secret(&self, name: &str, value: &str) -> Result<(), AgentError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(AgentError::SecretsUnavailable(
                "The keyring is unavailable; the key was not saved.".into(),
            ));
        }
        self.keyring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string(), value.to_string());
        Ok(())
    }

    fn delete_secret(&self, name: &str) -> Result<(), AgentError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(AgentError::SecretsUnavailable(
                "The keyring is unavailable; the key was not saved.".into(),
            ));
        }
        self.keyring
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        Ok(())
    }
}
