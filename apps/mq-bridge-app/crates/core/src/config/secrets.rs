//! Secrets: where they are stored, the `${MQB__...}` references that replace them, masking and saving.

use super::*;

#[derive(Debug, serde::Serialize, serde::Deserialize, JsonSchema, Clone, Default)]
pub struct SecretReferenceSummary {
    #[serde(default)]
    pub routes: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub consumers: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub publishers: HashMap<String, Vec<String>>,
}

/// Secrets a host loaded for this process, such as the desktop app from the OS key
/// store. Config loading reads them after the environment, so a set variable wins.
/// Kept here instead of in the environment, which is not safe to change while
/// other threads run and which child processes inherit.
static PROCESS_SECRETS: std::sync::LazyLock<
    std::sync::RwLock<HashMap<String, zeroize::Zeroizing<String>>>,
> = std::sync::LazyLock::new(Default::default);

pub fn set_process_secret(key: String, value: String) {
    let mut secrets = PROCESS_SECRETS.write().unwrap_or_else(|e| e.into_inner());
    secrets.insert(key, zeroize::Zeroizing::new(value));
}

pub fn remove_process_secret(key: &str) {
    let mut secrets = PROCESS_SECRETS.write().unwrap_or_else(|e| e.into_inner());
    secrets.remove(key);
}

/// An environment variable, else a process secret of that name.
pub(crate) fn env_or_process_secret(key: &str) -> Option<String> {
    std::env::var(key).ok().or_else(|| {
        let secrets = PROCESS_SECRETS.read().unwrap_or_else(|e| e.into_inner());
        secrets.get(key).map(|value| value.to_string())
    })
}

/// The environment plus every process secret whose name it does not set.
pub(super) fn env_and_process_secrets() -> HashMap<String, String> {
    let mut vars: HashMap<String, String> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let secrets = PROCESS_SECRETS.read().unwrap_or_else(|e| e.into_inner());
    for (key, value) in secrets.iter() {
        vars.entry(key.clone()).or_insert_with(|| value.to_string());
    }
    vars
}

pub trait SecretStore: Send + Sync {
    fn store(&self, secrets: &HashMap<String, String>) -> Result<()>;

    /// Drops secrets an encrypted config now holds itself. Optional.
    fn remove(&self, _keys: &HashSet<String>) -> Result<()> {
        Ok(())
    }
}

/// Renders a secret as a double-quoted `.env` value so it survives a dotenvy
/// reload. Newlines, `#`, leading/trailing spaces and `$` substitution all
/// corrupt or truncate a bare value.
pub(super) fn quote_env_value(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '$' => quoted.push_str("\\$"),
            '\n' => quoted.push_str("\\n"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Writes `contents` to `path` atomically and, on Unix, owner-only: the file is
/// built beside the target and renamed over it, so a crash mid-write cannot
/// leave a truncated config or secret file behind.
pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;

    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} has no file name", path.display()))?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temp_path = match directory {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    };

    let write_temp = || -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp_path)?;
        file.write_all(contents)?;
        file.sync_all()
    };

    if let Err(error) = write_temp() {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error.into());
    }
    // Windows rejects a rename onto an existing file.
    #[cfg(windows)]
    let _ = std::fs::remove_file(path);
    std::fs::rename(&temp_path, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp_path);
    })?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct EnvFileSecretStore {
    path: PathBuf,
}

impl EnvFileSecretStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl SecretStore for EnvFileSecretStore {
    fn store(&self, secrets: &HashMap<String, String>) -> Result<()> {
        if secrets.is_empty() {
            return Ok(());
        }

        let existing_content = if self.path.exists() {
            std::fs::read_to_string(&self.path)?
        } else {
            String::new()
        };

        let mut new_lines = Vec::new();
        let mut processed_keys = HashSet::new();

        for line in existing_content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                new_lines.push(line.to_string());
                continue;
            }

            if let Some((key, _)) = line.split_once('=') {
                let key = key.trim();
                if let Some(new_value) = secrets.get(key) {
                    new_lines.push(format!("{}={}", key, quote_env_value(new_value)));
                    processed_keys.insert(key.to_string());
                } else {
                    new_lines.push(line.to_string());
                }
            } else {
                new_lines.push(line.to_string());
            }
        }

        for (key, value) in secrets {
            if !processed_keys.contains(key) {
                new_lines.push(format!("{}={}", key, quote_env_value(value)));
            }
        }

        let mut final_content = new_lines.join("\n");
        if !final_content.ends_with('\n') {
            final_content.push('\n');
        }
        write_private_file(&self.path, final_content.as_bytes())?;
        Ok(())
    }

    fn remove(&self, keys: &HashSet<String>) -> Result<()> {
        if keys.is_empty() || !self.path.exists() {
            return Ok(());
        }
        let existing_content = std::fs::read_to_string(&self.path)?;
        let is_stale = |line: &str| {
            line.split_once('=')
                .is_some_and(|(key, _)| keys.contains(key.trim()))
        };
        if !existing_content.lines().any(is_stale) {
            return Ok(());
        }
        let mut kept: String = existing_content
            .lines()
            .filter(|line| !is_stale(line))
            .collect::<Vec<_>>()
            .join("\n");
        if !kept.is_empty() {
            kept.push('\n');
        }
        write_private_file(&self.path, kept.as_bytes())
    }
}

/// How the config API shows a secret: `${KEY}`, the key the secret is stored under.
pub(super) const SECRET_REFERENCE_START: &str = "${MQB__";

/// The password of a `scheme://user:password@host` URL, as a byte range.
pub(super) fn url_password_range(url: &str) -> Option<std::ops::Range<usize>> {
    let authority_start = url.find("://")? + 3;
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |offset| authority_start + offset);
    let at = authority_start + url[authority_start..authority_end].rfind('@')?;
    let colon = authority_start + url[authority_start..at].find(':')?;
    Some(colon + 1..at)
}

/// A URL keeps everything but its password, so host and path stay editable.
pub(super) fn reference_secret(key: &str, value: &str) -> String {
    let reference = format!("${{{key}}}");
    match url_password_range(value) {
        Some(password) => format!(
            "{}{reference}{}",
            &value[..password.start],
            &value[password.end..]
        ),
        None if value.contains("://") && !value.contains('@') => value.to_string(),
        None => reference,
    }
}

/// The `${KEY}` reference in a submitted value, as a byte range.
pub(super) fn secret_reference_range(value: &str) -> Option<std::ops::Range<usize>> {
    let start = value.find(SECRET_REFERENCE_START)?;
    let end = start + value[start..].find('}')? + 1;
    Some(start..end)
}

/// A submitted value with its reference replaced by the secret it names.
pub(super) fn resolve_secret_reference(
    submitted: &str,
    reference: std::ops::Range<usize>,
    known: &str,
) -> String {
    // Inside a URL the reference stands for the password only.
    let secret = match url_password_range(known) {
        Some(password) if reference.len() < submitted.len() => &known[password],
        _ => known,
    };
    format!(
        "{}{secret}{}",
        &submitted[..reference.start],
        &submitted[reference.end..]
    )
}

pub(super) fn is_entity_secret_key(key: &str, include_routes: bool) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with("MQB__CONSUMERS__")
        || key.starts_with("MQB__PUBLISHERS__")
        || (include_routes && key.starts_with("MQB__ROUTES__"))
}

/// Keys come from [`AppConfig::extract_secrets`]: `ENTITY__{name|id}__PATH__TO__FIELD`.
pub(super) fn entity_secrets(
    secrets: &HashMap<String, String>,
    entity_type: &str,
    name: &str,
    id: Option<&str>,
) -> Vec<(String, String)> {
    let mut parts = vec![sanitize_name_for_env(name)];
    parts.extend(id.map(sanitize_id_for_env));
    let mut matched = Vec::new();
    // Id-keyed entries come last so they win over a stale name key.
    for part in parts {
        let prefix = format!("MQB__{entity_type}__{part}__");
        let mut found: Vec<(String, String)> = secrets
            .iter()
            .filter_map(|(key, value)| {
                let suffix = key.to_ascii_uppercase().strip_prefix(&prefix)?.to_string();
                Some((suffix, value.clone()))
            })
            .collect();
        found.sort();
        matched.extend(found);
    }
    matched
}

pub(super) fn apply_secrets_to<T: serde::Serialize + serde::de::DeserializeOwned>(
    target: &mut T,
    secrets: &[(String, String)],
    label: &str,
) {
    if secrets.is_empty() {
        return;
    }
    let result = serde_json::to_value(&*target).and_then(|mut value| {
        for (suffix, secret) in secrets {
            let segments: Vec<&str> = suffix.split("__").collect();
            set_secret_at_path(&mut value, &segments, secret);
        }
        serde_json::from_value(value)
    });
    match result {
        Ok(updated) => *target = updated,
        Err(error) => eprintln!("WARN: Could not apply stored secrets to '{label}': {error}"),
    }
}

/// Mirrors how the `config` env source maps `A__B__0` onto nested fields.
pub(super) fn set_secret_at_path(node: &mut serde_json::Value, segments: &[&str], secret: &str) {
    let Some((segment, rest)) = segments.split_first() else {
        *node = serde_json::Value::String(secret.to_string());
        return;
    };
    let child = if let serde_json::Value::Array(items) = node {
        let Ok(index) = segment.parse::<usize>() else {
            return;
        };
        if items.len() <= index {
            items.resize(index + 1, serde_json::Value::Null);
        }
        &mut items[index]
    } else {
        if !node.is_object() {
            *node = serde_json::Value::Object(serde_json::Map::new());
        }
        let serde_json::Value::Object(map) = node else {
            return;
        };
        let key = map
            .keys()
            .find(|key| sanitize_name_for_env(key) == *segment)
            .cloned()
            // The engine writes a header name as hex, which keeps its case and dashes.
            .or_else(|| String::from_utf8(hex::decode(segment).ok()?).ok())
            .unwrap_or_else(|| segment.to_ascii_lowercase());
        map.entry(key).or_insert(serde_json::Value::Null)
    };
    if child.is_null()
        && rest
            .first()
            .is_some_and(|next| next.parse::<usize>().is_ok())
    {
        *child = serde_json::Value::Array(Vec::new());
    }
    set_secret_at_path(child, rest, secret);
}

impl AppConfig {
    pub fn save(&self, path: &str) -> Result<()> {
        let env_store = EnvFileSecretStore::new(".env");
        self.save_with_secret_store(path, &env_store)
    }

    pub fn save_with_secret_store(&self, path: &str, secret_store: &dyn SecretStore) -> Result<()> {
        let mut config_to_save = self.clone();
        config_to_save.migrate_legacy_routes();

        let trimmed_routes: HashMap<String, RouteConfig> = config_to_save
            .routes
            .drain()
            .map(|(k, v)| (k.trim().to_string(), v))
            .collect();
        config_to_save.routes = trimmed_routes;

        for consumer in &mut config_to_save.consumers {
            consumer.name = consumer.name.trim().to_string();
        }

        for pub_client in &mut config_to_save.publishers {
            pub_client.name = pub_client.name.trim().to_string();
        }

        let mode = config_to_save.security_mode();
        if matches!(
            mode,
            ConfigSecurityMode::Balanced | ConfigSecurityMode::EnvTemporaryMessages
        ) {
            config_to_save.check_secret_keys()?;
            // Extract secrets from config_to_save (modifies it) and store them externally.
            let secrets_to_store = config_to_save.extract_secrets();
            secret_store.store(&secrets_to_store)?;
        }
        config_to_save.config_security = Some(ConfigSecurity { mode });
        config_to_save.extract_secrets = false;

        let mut config_value = serde_json::to_value(&config_to_save)?;
        strip_nulls(&mut config_value);
        if let Some(parent) = Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let format = config_file_format_from_path(path);
        let output = if Self::uses_encrypted_config_mode(mode) {
            let plaintext = match format {
                config::FileFormat::Json => serde_json::to_string_pretty(&config_value)?,
                _ => serde_yaml_ng::to_string(&config_value)?,
            };
            encode_sensitive_config_file(&plaintext, format, Self::security_mode_label(mode))?
        } else {
            match format {
                config::FileFormat::Json => serde_json::to_string_pretty(&config_value)?,
                _ => serde_yaml_ng::to_string(&config_value)?,
            }
        };
        write_private_file(Path::new(path), output.as_bytes())?;
        if Self::uses_encrypted_config_mode(mode) {
            // The encrypted file holds these now; a copy left in the store would
            // stay readable and override the file on the next start.
            let stale = config_to_save.extract_secrets().into_keys().collect();
            secret_store.remove(&stale)?;
        }
        Ok(())
    }

    pub(super) fn extract_secrets_to_all(
        name: &str,
        id: &str,
        entity_type: &str,
        endpoint: &mut Endpoint,
        all_secrets: &mut HashMap<String, String>,
    ) {
        let mut endpoint_secrets = HashMap::new();
        let id_part = sanitize_id_for_env(id);
        let final_prefix = format!("MQB__{}__{}__", entity_type, id_part);
        extract_all_secrets_from_endpoint(endpoint, &final_prefix, &mut endpoint_secrets);

        if !endpoint_secrets.is_empty() {
            let name_part = sanitize_name_for_env(name);

            for (k, v) in endpoint_secrets {
                let suffix = k.strip_prefix(&final_prefix).unwrap();
                all_secrets.insert(
                    format!("MQB__{}__{}{}", entity_type, name_part, suffix),
                    v.clone(),
                );
                all_secrets.insert(format!("MQB__{}__{}{}", entity_type, id_part, suffix), v);
            }
        }
    }

    /// Fails when two names would store their secrets under one key (`a-b` and `a_b`).
    pub(crate) fn check_secret_keys(&self) -> Result<()> {
        use mq_bridge::models::check_secret_key_names;
        check_secret_key_names("route", self.routes.keys().map(String::as_str))?;
        check_secret_key_names("consumer", self.consumers.iter().map(|c| c.name.as_str()))?;
        check_secret_key_names("publisher", self.publishers.iter().map(|p| p.name.as_str()))?;
        for route in self.routes.values() {
            route.route.check_secret_keys()?;
        }
        let endpoints = self.consumers.iter().map(|c| &c.endpoint);
        for endpoint in endpoints.chain(self.publishers.iter().map(|p| &p.endpoint)) {
            endpoint.check_secret_keys()?;
        }
        Ok(())
    }

    pub(crate) fn extract_secrets(&mut self) -> HashMap<String, String> {
        let mut all_secrets = HashMap::new();
        for (name, route) in &mut self.routes {
            let prefix = format!("MQB__ROUTES__{}__", sanitize_name_for_env(name));
            route.route.extract_secrets(&prefix, &mut all_secrets);
            extract_http_header_secrets_from_route(&mut route.route, &prefix, &mut all_secrets);
        }
        for consumer in &mut self.consumers {
            Self::extract_secrets_to_all(
                &consumer.name,
                &consumer.id,
                "CONSUMERS",
                &mut consumer.endpoint,
                &mut all_secrets,
            );
        }
        for publisher in &mut self.publishers {
            Self::extract_secrets_to_all(
                &publisher.name,
                &publisher.id,
                "PUBLISHERS",
                &mut publisher.endpoint,
                &mut all_secrets,
            );
            Self::extract_publisher_header_secrets(publisher, &mut all_secrets);
        }
        all_secrets
    }

    /// Whether the config API hides secrets: every mode that keeps them out of the
    /// plain config file.
    pub fn masks_secrets(&self) -> bool {
        !matches!(
            self.security_mode(),
            ConfigSecurityMode::Unencrypted | ConfigSecurityMode::TemporaryMessages
        )
    }

    /// The config with every secret replaced by a `${KEY}` reference to its stored
    /// value. A URL keeps everything but its password.
    pub fn masked(&self) -> AppConfig {
        let mut masked = self.clone();
        let references = masked
            .extract_secrets()
            .into_iter()
            .map(|(key, value)| {
                let reference = reference_secret(&key, &value);
                (key, reference)
            })
            .collect();
        masked.apply_stored_secrets(&references, true);
        masked
    }

    /// The config for export, whatever the security mode: every secret and every `env_vars`
    /// value is a `${KEY}` reference, returned with the sorted names a run needs as environment
    /// variables.
    pub fn without_secrets(&self) -> (AppConfig, Vec<String>) {
        let mut masked = self.masked();
        let mut names: Vec<String> = masked
            .clone()
            .extract_secrets()
            .values()
            .filter_map(|value| {
                secret_reference_range(value)
                    .map(|range| value[range.start + 2..range.end - 1].to_string())
            })
            .collect();
        for (name, value) in &mut masked.env_vars {
            *value = format!("${{{name}}}");
            names.push(name.clone());
        }
        names.sort();
        names.dedup();
        (masked, names)
    }

    /// Replaces the `${KEY}` references this config carries by the secrets of `current`.
    /// A reference names its secret, so a renamed or copied endpoint resolves too.
    pub fn restore_masked(&mut self, current: &AppConfig) -> Result<(), String> {
        let submitted = self.clone().extract_secrets();
        if !submitted
            .values()
            .any(|value| value.contains(SECRET_REFERENCE_START))
        {
            return Ok(());
        }
        let known = current.clone().extract_secrets();
        let mut restored = HashMap::new();
        let mut unresolved = Vec::new();
        for (key, value) in &submitted {
            let Some(reference) = secret_reference_range(value) else {
                continue;
            };
            let name = &value[reference.start + 2..reference.end - 1];
            match known.get(name) {
                Some(secret) => {
                    let resolved = resolve_secret_reference(value, reference, secret);
                    restored.insert(key.clone(), resolved);
                }
                None => unresolved.push(name.to_string()),
            }
        }
        if !unresolved.is_empty() {
            unresolved.sort();
            unresolved.dedup();
            return Err(format!(
                "The configuration refers to secrets that are not stored here; enter them again: {}",
                unresolved.join(", ")
            ));
        }
        self.apply_stored_secrets(&restored, true);
        Ok(())
    }

    /// Reverses [`Self::extract_secrets`] for existing entities; unknown keys are ignored.
    pub(super) fn apply_stored_secrets(
        &mut self,
        secrets: &HashMap<String, String>,
        include_routes: bool,
    ) {
        if secrets.is_empty() {
            return;
        }
        for consumer in &mut self.consumers {
            let found = entity_secrets(secrets, "CONSUMERS", &consumer.name, Some(&consumer.id));
            apply_secrets_to(&mut consumer.endpoint, &found, &consumer.name);
        }
        for publisher in &mut self.publishers {
            let mut found =
                entity_secrets(secrets, "PUBLISHERS", &publisher.name, Some(&publisher.id));
            found.retain(|(suffix, value)| {
                let env_suffix = format!("__{suffix}");
                if !env_suffix.starts_with("__HEADERS__") {
                    return true;
                }
                if let Some(row) = publisher
                    .headers
                    .iter_mut()
                    .find(|row| publisher_header_env_suffix(&row.key) == env_suffix)
                {
                    row.value = value.clone();
                }
                false
            });
            apply_secrets_to(&mut publisher.endpoint, &found, &publisher.name);
        }
        if include_routes {
            for (name, route) in &mut self.routes {
                let found = entity_secrets(secrets, "ROUTES", name, None);
                apply_secrets_to(route, &found, name);
            }
        }
    }

    /// A publisher's request headers are rows beside the endpoint, not inside it,
    /// so `extract_secrets_to_all` never reaches them. Without this an
    /// `Authorization: Bearer …` row is exported verbatim by
    /// [`crate::cli_command::inline_config_command`].
    pub(super) fn extract_publisher_header_secrets(
        publisher: &mut PublisherClient,
        all_secrets: &mut HashMap<String, String>,
    ) {
        let name_part = sanitize_name_for_env(&publisher.name);
        let id_part = sanitize_id_for_env(&publisher.id);
        for header in &mut publisher.headers {
            if header.value.is_empty() || !is_sensitive_http_header(&header.key) {
                continue;
            }
            let suffix = publisher_header_env_suffix(&header.key);
            let value = std::mem::take(&mut header.value);
            all_secrets.insert(
                format!("MQB__PUBLISHERS__{name_part}{suffix}"),
                value.clone(),
            );
            all_secrets.insert(format!("MQB__PUBLISHERS__{id_part}{suffix}"), value);
        }
    }

    pub fn referenced_secret_keys(&self) -> SecretReferenceSummary {
        let mut routes = HashMap::new();
        for (name, route_config) in &self.routes {
            let prefix = format!("MQB__ROUTES__{}__", sanitize_name_for_env(name));
            let mut route = route_config.route.clone();
            let mut secrets = HashMap::new();
            route.extract_secrets(&prefix, &mut secrets);
            extract_http_header_secrets_from_route(&mut route, &prefix, &mut secrets);
            if !secrets.is_empty() {
                let mut keys: Vec<String> = secrets.into_keys().collect();
                keys.sort();
                routes.insert(name.clone(), keys);
            }
        }

        let mut consumers = HashMap::new();
        for consumer in &self.consumers {
            let keys = self.get_referenced_keys_for_entity(
                &consumer.name,
                &consumer.id,
                "CONSUMERS",
                &consumer.endpoint,
            );
            if !keys.is_empty() {
                consumers.insert(consumer.name.clone(), keys);
            }
        }

        let mut publishers = HashMap::new();
        for publisher in &self.publishers {
            let mut keys = self.get_referenced_keys_for_entity(
                &publisher.name,
                &publisher.id,
                "PUBLISHERS",
                &publisher.endpoint,
            );
            keys.extend(Self::publisher_header_secret_keys(publisher));
            keys.sort();
            if !keys.is_empty() {
                publishers.insert(publisher.name.clone(), keys);
            }
        }

        SecretReferenceSummary {
            routes,
            consumers,
            publishers,
        }
    }

    pub(super) fn get_referenced_keys_for_entity(
        &self,
        name: &str,
        id: &str,
        entity_type: &str,
        endpoint: &Endpoint,
    ) -> Vec<String> {
        let mut endpoint = endpoint.clone();
        let mut endpoint_secrets = HashMap::new();
        let temp_prefix = "SECRET__";
        extract_all_secrets_from_endpoint(&mut endpoint, temp_prefix, &mut endpoint_secrets);

        let name_part = sanitize_name_for_env(name);
        let id_part = sanitize_id_for_env(id);
        let mut keys = Vec::new();
        for k in endpoint_secrets.keys() {
            let suffix = k.strip_prefix(temp_prefix).unwrap();
            keys.push(format!("MQB__{}__{}{}", entity_type, name_part, suffix));
            keys.push(format!("MQB__{}__{}{}", entity_type, id_part, suffix));
        }
        keys.sort();
        keys
    }

    /// The env keys [`Self::extract_publisher_header_secrets`] would produce.
    pub(super) fn publisher_header_secret_keys(publisher: &PublisherClient) -> Vec<String> {
        let name_part = sanitize_name_for_env(&publisher.name);
        let id_part = sanitize_id_for_env(&publisher.id);
        let mut keys = Vec::new();
        for header in &publisher.headers {
            if header.value.is_empty() || !is_sensitive_http_header(&header.key) {
                continue;
            }
            let suffix = publisher_header_env_suffix(&header.key);
            keys.push(format!("MQB__PUBLISHERS__{name_part}{suffix}"));
            keys.push(format!("MQB__PUBLISHERS__{id_part}{suffix}"));
        }
        keys
    }
}

pub(super) fn publisher_header_env_suffix(key: &str) -> String {
    format!("__HEADERS__{}", key.trim().replace('-', "_").to_uppercase())
}

pub(super) fn is_sensitive_http_header(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "api-key" | "x-auth-token" | "proxy-authorization"
    )
}

pub(super) fn sanitize_name_for_env(name: &str) -> String {
    // Everything that is not ASCII alphanumeric becomes `_`, so a name like
    // "kafka-to-nats" yields a portable `MQB__ROUTES__KAFKA_TO_NATS__…` key
    // that a shell can actually set and that matches what the loader derives.
    name.trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub(super) fn sanitize_id_for_env(id: &str) -> String {
    id.trim().replace('-', "_").to_uppercase()
}

pub(super) fn extract_all_secrets_from_endpoint(
    endpoint: &mut Endpoint,
    prefix: &str,
    secrets: &mut HashMap<String, String>,
) {
    endpoint.extract_secrets(prefix, secrets);
    extract_http_header_secrets_from_endpoint(endpoint, prefix, secrets);
}

pub(super) fn extract_http_header_secrets_from_route(
    route: &mut Route,
    prefix: &str,
    secrets: &mut HashMap<String, String>,
) {
    extract_http_header_secrets_from_endpoint(
        &mut route.input,
        &format!("{}__INPUT", prefix),
        secrets,
    );
    extract_http_header_secrets_from_endpoint(
        &mut route.output,
        &format!("{}__OUTPUT", prefix),
        secrets,
    );
}

pub(super) fn extract_http_header_secrets_from_endpoint(
    endpoint: &mut Endpoint,
    prefix: &str,
    secrets: &mut HashMap<String, String>,
) {
    for (index, middleware) in endpoint.middlewares.iter_mut().enumerate() {
        if let Middleware::Dlq(cfg) = middleware {
            extract_http_header_secrets_from_endpoint(
                &mut cfg.endpoint,
                &format!("{}__MIDDLEWARES__{}__DLQ__ENDPOINT", prefix, index),
                secrets,
            );
        }
    }

    match &mut endpoint.endpoint_type {
        EndpointType::Http(cfg) => {
            let keys: Vec<String> = cfg.custom_headers.keys().cloned().collect();
            for key in keys {
                if !is_sensitive_http_header(&key) {
                    continue;
                }
                if let Some(value) = cfg.custom_headers.remove(&key) {
                    secrets.insert(
                        format!(
                            "{}__HTTP__CUSTOM_HEADERS__{}",
                            prefix,
                            key.trim().replace('-', "_").to_uppercase()
                        ),
                        value,
                    );
                }
            }
        }
        EndpointType::Fanout(endpoints) => {
            for (index, nested) in endpoints.iter_mut().enumerate() {
                extract_http_header_secrets_from_endpoint(
                    nested,
                    &format!("{}__FANOUT__{}", prefix, index),
                    secrets,
                );
            }
        }
        EndpointType::Switch(cfg) => {
            for (case_name, nested) in &mut cfg.cases {
                extract_http_header_secrets_from_endpoint(
                    nested,
                    &format!("{}__SWITCH__CASES__{}", prefix, case_name.to_uppercase()),
                    secrets,
                );
            }
            if let Some(default) = &mut cfg.default {
                extract_http_header_secrets_from_endpoint(
                    default,
                    &format!("{}__SWITCH__DEFAULT", prefix),
                    secrets,
                );
            }
        }
        EndpointType::Reader(nested) => {
            extract_http_header_secrets_from_endpoint(
                nested,
                &format!("{}__READER", prefix),
                secrets,
            );
        }
        _ => {}
    }
}

pub(super) fn strip_nulls(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for v in map.values_mut() {
                strip_nulls(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                strip_nulls(v);
            }
        }
        _ => {}
    }
}
