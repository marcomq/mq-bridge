//! What the UI is told about how config and captured messages are stored.

use super::*;

pub(super) fn generate_ephemeral_message_key() -> (String, String) {
    use aes_gcm::aead::Generate;
    let bytes = <[u8; 32]>::generate();
    let kid = Uuid::new_v4().to_string();
    (hex::encode(bytes), kid)
}

pub(super) static EPHEMERAL_MESSAGE_KEY: LazyLock<(String, String)> =
    LazyLock::new(generate_ephemeral_message_key);

/// The `(key hex, kid)` that encrypts messages kept only for this process's lifetime.
pub fn ephemeral_message_key() -> &'static (String, String) {
    &EPHEMERAL_MESSAGE_KEY
}

pub(super) const RUNTIME_STATUS_CACHE_TTL: Duration = Duration::from_secs(2);
pub(super) const RUNTIME_STATUS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub fn storage_security_for_cli(config: &AppConfig) -> StorageSecurityInfoResponse {
    let plain = StorageSecurityInfoResponse {
        target: "cli".to_string(),
        encrypted: false,
        persistent: true,
        key_source: "none".to_string(),
        key_store_available: false,
        encrypted_config_available: has_config_master_key(),
        persistent_messages_available: false,
        config_encrypted: false,
        messages_encrypted: false,
        messages_persistent: true,
        reason: Some("cli-mode".to_string()),
        message_key_hex: None,
        kid: None,
    };
    let config_encrypted = match config.security_mode() {
        ConfigSecurityMode::Unencrypted => return plain,
        ConfigSecurityMode::Balanced => {
            return StorageSecurityInfoResponse {
                key_source: "env".to_string(),
                ..plain
            };
        }
        ConfigSecurityMode::EnvTemporaryMessages | ConfigSecurityMode::TemporaryMessages => false,
        ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable => has_config_master_key(),
    };
    let (message_key_hex, kid) = &*EPHEMERAL_MESSAGE_KEY;
    StorageSecurityInfoResponse {
        encrypted: true,
        persistent: false,
        key_source: "ephemeral-process".to_string(),
        config_encrypted,
        messages_encrypted: true,
        messages_persistent: false,
        message_key_hex: Some(message_key_hex.clone()),
        kid: Some(kid.clone()),
        ..plain
    }
}
