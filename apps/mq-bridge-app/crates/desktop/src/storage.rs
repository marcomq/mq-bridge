//! Config encryption, storage-security reporting and recovery from a config
//! that can no longer be opened.

use crate::key_store::{
    desktop_key_account, desktop_key_store_available, load_or_create_desktop_config_key,
    load_or_create_desktop_message_key,
};
use anyhow::Context;
use mq_bridge_app::config::{AppConfig, ConfigSecurityMode, SecretStore, load_config_at_path};
use mq_bridge_app::encrypted_config::{
    clear_process_config_master_key, config_file_format_from_path,
    read_config_security_mode_from_str, set_process_config_master_key_hex,
    uses_encrypted_config_mode_label,
};
use mq_bridge_app::ui_app::{
    ConfigRecoveryResetResponse, ConfigRecoveryStatusResponse, StorageSecurityInfoResponse,
    ephemeral_message_key,
};
use std::path::{Path, PathBuf};
use tracing::warn;

pub(crate) fn prepare_desktop_encryption_for_mode(
    config: &AppConfig,
    config_path: &Path,
    service: &str,
) -> anyhow::Result<()> {
    if matches!(
        config.security_mode(),
        ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable
    ) {
        let config_key = load_or_create_desktop_config_key(config_path, service)
            .context("Failed to load or create desktop config encryption key")?;
        set_process_config_master_key_hex(config_key);
    } else {
        clear_process_config_master_key();
    }
    Ok(())
}

fn classify_desktop_config_recovery_reason(error: &anyhow::Error) -> &'static str {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("decrypt") || message.contains("ciphertext") || message.contains("nonce") {
        "decrypt-failed"
    } else if message.contains("key")
        || message.contains("keyring")
        || message.contains("credential")
    {
        "key-store-unavailable"
    } else {
        "load-failed"
    }
}

fn config_recovery_message_for_mode(mode: Option<&str>, reason: &str) -> String {
    match (mode.unwrap_or_default(), reason) {
        (_, "key-store-unavailable") => {
            "The encrypted config could not be opened because the OS key store is unavailable."
                .to_string()
        }
        ("durable" | "sensitive", "decrypt-failed") => {
            "The encrypted config could not be decrypted with the available key.".to_string()
        }
        _ => "The saved encrypted config could not be opened.".to_string(),
    }
}

fn build_desktop_config_recovery_status(
    mode: Option<String>,
    error: &anyhow::Error,
) -> ConfigRecoveryStatusResponse {
    let reason = classify_desktop_config_recovery_reason(error).to_string();
    ConfigRecoveryStatusResponse {
        message: config_recovery_message_for_mode(mode.as_deref(), &reason),
        mode,
        reason,
        detail: Some(error.to_string()),
    }
}

fn backup_path_for_recovery(config_path: &Path) -> PathBuf {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let file_name = config_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("config.yml");
    config_path.with_file_name(format!("{file_name}.recovery-{timestamp}.bak"))
}

pub(crate) fn reset_desktop_config_with_backup(
    config_path: &Path,
    config: &AppConfig,
    secret_store: &dyn SecretStore,
) -> anyhow::Result<ConfigRecoveryResetResponse> {
    let backup_path = backup_path_for_recovery(config_path);
    if config_path.exists() {
        std::fs::rename(config_path, &backup_path).with_context(|| {
            format!(
                "Failed to back up broken config '{}' to '{}'",
                config_path.display(),
                backup_path.display()
            )
        })?;
    }
    config
        .save_with_secret_store(config_path_str(config_path)?, secret_store)
        .context("Failed to write reset desktop config")?;
    Ok(ConfigRecoveryResetResponse {
        backup_path: backup_path.display().to_string(),
    })
}

fn config_path_str(config_path: &Path) -> anyhow::Result<&str> {
    config_path
        .to_str()
        .context("Desktop config path contains invalid UTF-8")
}

/// The default config, plus the recovery status the UI shows, for a saved config
/// that could not be opened.
fn recovery_fallback(
    config_path: &Path,
    saved_mode: Option<String>,
    error: &anyhow::Error,
) -> (AppConfig, String, Option<ConfigRecoveryStatusResponse>) {
    let mut fallback = AppConfig::default();
    fallback.migrate_legacy_security_mode();
    (
        fallback,
        config_path.display().to_string(),
        Some(build_desktop_config_recovery_status(saved_mode, error)),
    )
}

pub(crate) fn load_desktop_config_with_recovery(
    config_path: &Path,
    service: &str,
) -> anyhow::Result<(AppConfig, String, Option<ConfigRecoveryStatusResponse>)> {
    let saved_mode = read_saved_config_security_mode(config_path)?;
    let encrypted = saved_mode
        .as_deref()
        .is_some_and(uses_encrypted_config_mode_label);
    if encrypted {
        match load_or_create_desktop_config_key(config_path, service)
            .context("Failed to load or create desktop config encryption key")
        {
            Ok(config_key) => set_process_config_master_key_hex(config_key),
            Err(error) => {
                warn!("failed to prepare desktop encrypted config key: {error}");
                clear_process_config_master_key();
                return Ok(recovery_fallback(config_path, saved_mode, &error));
            }
        }
    } else {
        clear_process_config_master_key();
    }

    match load_config_at_path(config_path_str(config_path)?.to_string()) {
        Ok((config, path)) => Ok((config, path, None)),
        Err(error) if encrypted => {
            warn!("failed to load encrypted desktop config: {error}");
            Ok(recovery_fallback(config_path, saved_mode, &error))
        }
        Err(error) => Err(error).context("Failed to load desktop configuration"),
    }
}

pub(crate) fn resolve_desktop_storage_security(
    config: &AppConfig,
    config_path: &Path,
    service: &str,
) -> StorageSecurityInfoResponse {
    let key_store_available = desktop_key_store_available(config_path, service);
    if !matches!(config.security_mode(), ConfigSecurityMode::Durable) {
        let reason = (!key_store_available).then(|| "key-store-unavailable".to_string());
        return storage_security_for_desktop(config, key_store_available, None, reason);
    }
    match load_or_create_desktop_message_key(config_path, service) {
        Ok(message_key_hex) => {
            let kid = desktop_key_account("message-history-key", config_path);
            storage_security_for_desktop(
                config,
                key_store_available,
                Some((message_key_hex, kid)),
                None,
            )
        }
        Err(error) => {
            warn!("failed to provision persistent desktop message history key: {error}");
            let reason = if key_store_available {
                "key-store-write-failed"
            } else {
                "key-store-unavailable"
            };
            storage_security_for_desktop(config, false, None, Some(reason.to_string()))
        }
    }
}

/// `durable_message_key` is the persistent `(key hex, kid)` of the durable mode;
/// without it that mode falls back to the process-lifetime key.
fn storage_security_for_desktop(
    config: &AppConfig,
    key_store_available: bool,
    durable_message_key: Option<(String, String)>,
    reason: Option<String>,
) -> StorageSecurityInfoResponse {
    let ephemeral = || Some(ephemeral_message_key().clone());
    let (key_source, message_key, config_encrypted, reason) = match config.security_mode() {
        ConfigSecurityMode::Unencrypted => ("none", None, false, None),
        ConfigSecurityMode::Balanced if key_store_available => ("os-key-store", None, false, None),
        ConfigSecurityMode::Balanced => ("none", None, false, None),
        ConfigSecurityMode::EnvTemporaryMessages | ConfigSecurityMode::TemporaryMessages => (
            "ephemeral-process",
            ephemeral(),
            false,
            reason.filter(|_| !key_store_available),
        ),
        ConfigSecurityMode::Durable if durable_message_key.is_some() => {
            ("os-key-store", durable_message_key, true, reason)
        }
        ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable => {
            ("ephemeral-process", ephemeral(), true, reason)
        }
    };
    let messages_encrypted = message_key.is_some();
    let messages_persistent = key_source != "ephemeral-process";
    let (message_key_hex, kid) = message_key.unzip();
    StorageSecurityInfoResponse {
        target: "desktop".to_string(),
        encrypted: messages_encrypted,
        persistent: messages_persistent,
        key_source: key_source.to_string(),
        key_store_available,
        encrypted_config_available: key_store_available,
        persistent_messages_available: key_store_available,
        config_encrypted,
        messages_encrypted,
        messages_persistent,
        reason,
        message_key_hex,
        kid,
    }
}

fn read_saved_config_security_mode(config_path: &Path) -> anyhow::Result<Option<String>> {
    if !config_path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(config_path).with_context(|| {
        format!(
            "Failed to read desktop config file '{}' for security mode detection",
            config_path.display()
        )
    })?;
    let format = config_file_format_from_path(config_path_str(config_path)?);
    Ok(read_config_security_mode_from_str(&content, format))
}
