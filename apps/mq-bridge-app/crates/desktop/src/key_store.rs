//! Secrets and encryption keys in the OS key store (macOS Keychain, Windows
//! Credential Manager, Secret Service on Linux).

use anyhow::Context;
use mq_bridge_app::config::{SecretReferenceSummary, SecretStore};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::warn;

pub(crate) const DESKTOP_SECRET_SERVICE: &str = "com.marcomq.mqbridgeapp";

#[derive(Serialize)]
struct DesktopSecretStatusItem {
    key: String,
    extracted: bool,
    stored: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Default)]
pub(crate) struct DesktopSecretStatusSummary {
    routes: HashMap<String, Vec<DesktopSecretStatusItem>>,
    consumers: HashMap<String, Vec<DesktopSecretStatusItem>>,
    publishers: HashMap<String, Vec<DesktopSecretStatusItem>>,
}

#[derive(Debug, Clone)]
pub(crate) struct DesktopKeyringSecretStore {
    service: String,
    metadata_path: PathBuf,
}

impl DesktopKeyringSecretStore {
    pub(crate) fn new(service: impl Into<String>, metadata_path: impl Into<PathBuf>) -> Self {
        Self {
            service: service.into(),
            metadata_path: metadata_path.into(),
        }
    }
}

impl SecretStore for DesktopKeyringSecretStore {
    fn store(&self, secrets: &HashMap<String, String>) -> anyhow::Result<()> {
        for (key, value) in secrets {
            let entry = keyring::Entry::new(&self.service, key)
                .with_context(|| format!("Failed to open desktop keyring entry for '{key}'"))?;
            entry
                .set_password(value)
                .with_context(|| format!("Failed to store secret '{key}' in desktop keyring"))?;
            let stored_value = entry.get_password().with_context(|| {
                format!("Failed to verify stored secret '{key}' in desktop keyring")
            })?;
            if stored_value != *value {
                anyhow::bail!("Stored secret verification failed for '{key}'");
            }
        }
        // Keys of earlier saves stay listed, so "delete secrets" still reaches the
        // entry of an endpoint that was renamed or removed since.
        let mut keys = read_desktop_secret_metadata(&self.metadata_path);
        keys.extend(secrets.keys().cloned());
        write_desktop_secret_metadata(&self.metadata_path, keys.iter())?;
        Ok(())
    }
}

/// Generates a 32-byte key as hex, filled directly from the OS CSPRNG.
fn generate_random_key_hex() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).context("OS CSPRNG is required to generate encryption keys")?;
    Ok(hex::encode(bytes))
}

pub(crate) fn desktop_key_account(kind: &str, config_path: &Path) -> String {
    format!("{kind}:{}", config_path.display())
}

fn load_or_create_desktop_hex_key(
    config_path: &Path,
    service: &str,
    kind: &str,
) -> anyhow::Result<String> {
    let account = desktop_key_account(kind, config_path);
    let entry = keyring::Entry::new(service, &account)
        .with_context(|| format!("Failed to open desktop config key entry '{account}'"))?;

    match entry.get_password() {
        Ok(value) => Ok(value),
        Err(keyring::Error::NoEntry) => {
            let value = generate_random_key_hex()?;
            entry
                .set_password(&value)
                .with_context(|| format!("Failed to store desktop config key '{account}'"))?;
            Ok(value)
        }
        Err(error) => Err(anyhow::anyhow!(
            "Failed to load desktop config key '{}': {}",
            account,
            error
        )),
    }
}

pub(crate) fn load_or_create_desktop_config_key(
    config_path: &Path,
    service: &str,
) -> anyhow::Result<String> {
    load_or_create_desktop_hex_key(config_path, service, "config-key")
}

pub(crate) fn load_or_create_desktop_message_key(
    config_path: &Path,
    service: &str,
) -> anyhow::Result<String> {
    load_or_create_desktop_hex_key(config_path, service, "message-history-key")
}

/// The macOS Keychain and the Windows Credential Manager always exist, so only
/// Linux, where a Secret Service may be missing, is probed. A probe write on
/// macOS asks for the login password whenever the app's signature changed.
pub(crate) fn desktop_key_store_available(config_path: &Path, service: &str) -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        return true;
    }
    probe_desktop_key_store_available(config_path, service)
}

fn probe_desktop_key_store_available(config_path: &Path, service: &str) -> bool {
    // Stable, so repeated probes overwrite one entry instead of leaving a new
    // orphan behind every time the delete below fails.
    let account = desktop_key_account("key-store-probe", config_path);
    let entry = match keyring::Entry::new(service, &account) {
        Ok(entry) => entry,
        Err(error) => {
            warn!("failed to open desktop key-store probe entry '{account}': {error}");
            return false;
        }
    };
    if let Err(error) = entry.set_password("probe") {
        warn!("failed to write desktop key-store probe entry '{account}': {error}");
        return false;
    }
    if let Err(error) = entry.delete_credential() {
        warn!("failed to delete desktop key-store probe entry '{account}': {error}");
    }
    true
}

pub(crate) fn desktop_secret_metadata_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("secret_refs.json")
}

fn read_desktop_secret_metadata(metadata_path: &Path) -> HashSet<String> {
    let Ok(content) = std::fs::read_to_string(metadata_path) else {
        return HashSet::new();
    };
    serde_json::from_str::<Vec<String>>(&content)
        .map(|keys| keys.into_iter().collect())
        .unwrap_or_default()
}

fn write_desktop_secret_metadata<'a>(
    metadata_path: &Path,
    keys: impl IntoIterator<Item = &'a String>,
) -> anyhow::Result<()> {
    let mut keys: Vec<String> = keys.into_iter().cloned().collect();
    keys.sort();
    keys.dedup();
    let content = serde_json::to_string_pretty(&keys)?;
    std::fs::write(metadata_path, content).with_context(|| {
        format!(
            "Failed to write desktop secret metadata '{}'",
            metadata_path.display()
        )
    })?;
    Ok(())
}

fn keyring_secret_status(service: &str, key: &str) -> (bool, Option<String>) {
    let entry = match keyring::Entry::new(service, key) {
        Ok(entry) => entry,
        Err(error) => {
            warn!("failed to open desktop keyring entry for '{key}': {error}");
            return (false, Some(format!("open failed: {error}")));
        }
    };

    match entry.get_password() {
        Ok(_) => (true, None),
        Err(keyring::Error::NoEntry) => (false, None),
        Err(error) => {
            warn!("failed to verify secret '{key}' in desktop keyring: {error}");
            (false, Some(error.to_string()))
        }
    }
}

pub(crate) fn summarize_desktop_secret_status(
    summary: SecretReferenceSummary,
    metadata_path: &Path,
    service: &str,
) -> DesktopSecretStatusSummary {
    let extracted_keys = read_desktop_secret_metadata(metadata_path);
    let map_status = |entries: HashMap<String, Vec<String>>| {
        entries
            .into_iter()
            .map(|(name, keys)| {
                let items = keys
                    .into_iter()
                    .map(|key| {
                        let extracted = extracted_keys.contains(&key);
                        let (stored, error) = if extracted {
                            keyring_secret_status(service, &key)
                        } else {
                            (false, None)
                        };
                        DesktopSecretStatusItem {
                            key,
                            extracted,
                            stored,
                            error,
                        }
                    })
                    .collect();
                (name, items)
            })
            .collect()
    };

    DesktopSecretStatusSummary {
        routes: map_status(summary.routes),
        consumers: map_status(summary.consumers),
        publishers: map_status(summary.publishers),
    }
}

pub(crate) fn load_desktop_secrets_into_env(
    metadata_path: &Path,
    service: &str,
) -> anyhow::Result<()> {
    for key in read_desktop_secret_metadata(metadata_path) {
        if std::env::var_os(&key).is_some() {
            continue;
        }

        let entry = keyring::Entry::new(service, &key)
            .with_context(|| format!("Failed to open desktop keyring entry for '{key}'"))?;

        match entry.get_password() {
            Ok(value) => {
                // Desktop startup happens before worker threads spin up, which keeps
                // this process-wide env injection aligned with the config loader.
                unsafe {
                    std::env::set_var(&key, value);
                }
            }
            Err(keyring::Error::NoEntry) => {}
            Err(error) => {
                warn!("failed to load secret '{key}' from desktop keyring: {error}");
            }
        }
    }

    Ok(())
}

pub(crate) fn delete_desktop_secrets_for_metadata(
    metadata_path: &Path,
    service: &str,
) -> anyhow::Result<usize> {
    let mut deleted = 0usize;
    let mut remaining_keys = Vec::new();
    for key in read_desktop_secret_metadata(metadata_path) {
        let entry = keyring::Entry::new(service, &key)
            .with_context(|| format!("Failed to open desktop keyring entry for '{key}'"))?;

        match entry.delete_credential() {
            Ok(()) => deleted += 1,
            Err(keyring::Error::NoEntry) => {}
            Err(error) => {
                warn!("failed to delete secret '{key}' from desktop keyring: {error}");
                remaining_keys.push(key);
                continue;
            }
        }

        // Desktop secret cleanup is triggered via user action and this app context
        // controls subsequent config loads, so clearing env vars here is expected.
        unsafe {
            std::env::remove_var(&key);
        }
    }

    write_desktop_secret_metadata(metadata_path, remaining_keys.iter())?;
    Ok(deleted)
}
