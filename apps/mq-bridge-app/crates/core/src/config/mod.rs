use crate::encrypted_config::{
    config_file_format_from_path, encode_sensitive_config_file, maybe_decrypt_config_source,
};
use anyhow::Result;
use config::Config;
use mq_bridge::{
    Route,
    models::{Endpoint, EndpointType, Middleware, SecretExtractor},
};
use schemars::JsonSchema;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use uuid::Uuid;

mod load;
mod schema;
mod secrets;
#[cfg(test)]
mod tests;

pub use load::*;
pub use schema::*;
pub use secrets::*;

fn default_log_level() -> String {
    "info".to_string()
}

fn default_route_enabled() -> bool {
    true
}

fn default_consumer_capture_enabled() -> bool {
    true
}

fn default_consumer_capture_keep_last() -> usize {
    100
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_route_migrated_capture() -> ConsumerMessageCaptureConfig {
    ConsumerMessageCaptureConfig {
        enabled: false,
        keep_last: default_consumer_capture_keep_last(),
    }
}

/// The id of an entity that has none in the config: derived from its kind and name, so a
/// restart finds the stores (deduplication, aggregate, ...) named after it again.
fn stable_config_id(kind: &str, name: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("mq-bridge-app:{kind}:{}", name.trim()));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// A stable id for `name`; when another entity already has it, the next free one of a
/// counted series, so a collision resolves to the same id on every load.
fn unused_config_id(kind: &str, name: &str, known_ids: &HashSet<String>) -> String {
    let mut id = stable_config_id(kind, name);
    let mut attempt = 1u32;
    while known_ids.contains(&id) {
        attempt += 1;
        id = stable_config_id(kind, &format!("{}#{attempt}", name.trim()));
    }
    id
}

/// Gives every `(id, name)` entity a unique id. Explicit ids are reserved up front, so a
/// derived id never takes one from an entity further down the list.
fn assign_entity_ids<'a>(kind: &str, entities: impl Iterator<Item = (&'a mut String, &'a str)>) {
    let entities: Vec<_> = entities.collect();
    let mut reserved_ids: HashSet<String> = entities
        .iter()
        .filter(|(id, _)| !id.trim().is_empty())
        .map(|(id, _)| id.to_string())
        .collect();
    let mut explicit_ids = HashSet::new();
    for (id, name) in entities {
        if id.trim().is_empty() || !explicit_ids.insert(id.to_string()) {
            *id = unused_config_id(kind, name, &reserved_ids);
            reserved_ids.insert(id.to_string());
        }
    }
}

#[derive(
    Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSecurityMode {
    Unencrypted,
    #[default]
    Balanced,
    EnvTemporaryMessages,
    TemporaryMessages,
    Sensitive,
    Durable,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Default)]
pub struct ConfigSecurity {
    /// Configuration security.
    /// balanced: Extract secrets to the target secret store and keep message history plain.
    /// env_temporary_messages: Extract secrets to env or placeholders and encrypt message history temporarily.
    /// temporary_messages: Keep config plain and encrypt message history temporarily.
    /// sensitive: Encrypt config and encrypt message history temporarily.
    /// durable: Encrypt config and keep encrypted message history between restarts when supported.
    #[serde(default)]
    pub mode: ConfigSecurityMode,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Default)]
pub struct AppConfig {
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default)]
    pub logger: String,
    /// Optional url of the ui endpoint. For example "0.0.0.0:9090".
    #[serde(default)]
    pub ui_addr: String,
    /// Optional url of a standalone metrics endpoint. For example "0.0.0.0:9091".
    /// If set, a standalone metrics server will be started on this address.
    /// If it matches `ui_addr`, the standalone server is skipped as the UI handles it.
    #[serde(default)]
    pub metrics_addr: String,
    /// Native plugin libraries to load before starting anything. Each provides
    /// an endpoint (and possibly a middleware) usable by name in routes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub routes: HashMap<String, RouteConfig>,
    #[serde(default)]
    pub consumers: Vec<ConsumerConfig>,
    #[serde(default)]
    pub publishers: Vec<PublisherClient>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub history: HashMap<String, serde_json::Value>,
    #[serde(default, alias = "envVars")]
    pub env_vars: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_security: Option<ConfigSecurity>,
    /// Legacy compatibility flag. Prefer config_security.mode instead.
    #[serde(default, skip_serializing_if = "is_false")]
    pub extract_secrets: bool,
    /// The default tab to show in the UI upon loading.
    #[serde(default)]
    pub default_tab: String,
}

/// Route concurrency wherever the app runs a route that leaves it out: config
/// files, the UI, `copy`, MCP. One per CPU the process may use, as DuckDB,
/// Polars and DataFusion do; 4 if that is unknown. The library's
/// `RouteOptions::default()` is 1.
pub fn default_concurrency() -> usize {
    std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
}

/// Batch size wherever the app runs a route that leaves it out, unless the sink
/// asks for another. The library's `RouteOptions::default()` is 512.
pub const DEFAULT_BATCH_SIZE: usize = 1024;

/// The batch size for a route that names none: what the sink's schema asks for
/// (`x-mqb-default-batch-size`), else [`DEFAULT_BATCH_SIZE`].
pub fn default_batch_size(output: &Endpoint) -> usize {
    let name = match &output.endpoint_type {
        EndpointType::Custom { name, .. } => name,
        named => named.name(),
    };
    mq_bridge::extensions::endpoint_default_batch_size(name)
        .or_else(|| typed_endpoint_batch_sizes().get(name).copied())
        .unwrap_or(DEFAULT_BATCH_SIZE)
}

/// `x-mqb-default-batch-size` of each typed endpoint variant, read once from the
/// `Endpoint` schema; registered factories answer through `extensions` instead.
fn typed_endpoint_batch_sizes() -> &'static HashMap<String, usize> {
    static SIZES: OnceLock<HashMap<String, usize>> = OnceLock::new();
    SIZES.get_or_init(|| {
        let schema = serde_json::to_value(schemars::schema_for!(Endpoint)).unwrap_or_default();
        let variants = schema["oneOf"].as_array().into_iter().flatten();
        variants
            .filter_map(|variant| {
                let name = variant["required"][0].as_str()?;
                let reference = variant["properties"][name]["$ref"].as_str()?;
                let definition = &schema["$defs"][reference.rsplit('/').next()?];
                let size = definition["x-mqb-default-batch-size"].as_u64()?;
                Some((name.to_string(), usize::try_from(size).ok()?))
            })
            .collect()
    })
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Default)]
pub struct HeaderRow {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default = "default_route_enabled")]
    pub enabled: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone)]
pub struct RouteConfig {
    #[serde(default = "default_route_enabled")]
    pub enabled: bool,
    #[serde(flatten)]
    pub route: Route,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone)]
pub struct ConsumerConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Whether this consumer starts at boot; carries a migrated route's `enabled`
    /// flag. A disabled one still starts on demand from the UI.
    #[serde(default = "default_route_enabled", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub endpoint: Endpoint,
    #[serde(default)]
    pub comment: String,
    /// Read only from configs older than `output`, and moved there on load.
    #[serde(default, skip_serializing)]
    pub response: Option<ConsumerResponseConfig>,
    #[serde(default, skip_serializing_if = "consumer_output_is_none")]
    pub output: ConsumerOutputConfig,
    #[serde(default)]
    pub message_capture: ConsumerMessageCaptureConfig,
    #[serde(flatten, default)]
    pub options: mq_bridge::models::RouteOptions,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Default)]
pub struct ConsumerResponseConfig {
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub payload: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ConsumerOutputConfig {
    #[default]
    None,
    Publisher {
        publisher: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        publisher_id: Option<String>,
    },
    Response {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<ConsumerResponseConfig>,
    },
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone)]
pub struct ConsumerMessageCaptureConfig {
    #[serde(default = "default_consumer_capture_enabled")]
    pub enabled: bool,
    #[serde(default = "default_consumer_capture_keep_last", alias = "keepLast")]
    pub keep_last: usize,
}

impl Default for ConsumerMessageCaptureConfig {
    fn default() -> Self {
        Self {
            enabled: default_consumer_capture_enabled(),
            keep_last: default_consumer_capture_keep_last(),
        }
    }
}

fn consumer_output_is_none(output: &ConsumerOutputConfig) -> bool {
    matches!(output, ConsumerOutputConfig::None)
}

#[derive(Debug, serde::Deserialize, serde::Serialize, JsonSchema, Clone)]
pub struct PublisherClient {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub endpoint: Endpoint,
    #[serde(default)]
    pub comment: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payload: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<HeaderRow>,
    #[serde(default, alias = "sortOrder", skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i32>,
}

fn next_unique_name(base: &str, existing: &HashSet<String>) -> String {
    if !existing.contains(base) {
        return base.to_string();
    }

    let mut index = 1;
    loop {
        let candidate = format!("{base}_{index}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn endpoint_value(endpoint: &Endpoint) -> serde_json::Value {
    serde_json::to_value(endpoint).unwrap_or(serde_json::Value::Null)
}

impl AppConfig {
    /// Sets the app's `concurrency` and `batch_size` on every route and consumer
    /// whose source, `written`, leaves them out. Read off the deserialized
    /// options, a left-out value would be indistinguishable from a written 1.
    pub fn apply_app_route_defaults(&mut self, written: &serde_json::Value) {
        let has = |entry: Option<&serde_json::Value>, key: &str| {
            entry.and_then(|entry| entry.get(key)).is_some()
        };
        for (name, route) in &mut self.routes {
            let entry = written.get("routes").and_then(|routes| routes.get(name));
            if !has(entry, "concurrency") {
                route.route.options.concurrency = default_concurrency();
            }
            if !has(entry, "batch_size") {
                route.route.options.batch_size = default_batch_size(&route.route.output);
            }
        }
        for (index, consumer) in self.consumers.iter_mut().enumerate() {
            let entry = written
                .get("consumers")
                .and_then(|consumers| consumers.get(index));
            if !has(entry, "concurrency") {
                consumer.options.concurrency = default_concurrency();
            }
            if !has(entry, "batch_size") {
                let sink = match &consumer.output {
                    ConsumerOutputConfig::Publisher {
                        publisher,
                        publisher_id,
                    } => (publisher_id.as_deref().filter(|id| !id.is_empty()))
                        .and_then(|id| self.publishers.iter().find(|c| c.id == id))
                        .or_else(|| {
                            let name = publisher.trim();
                            self.publishers.iter().find(|c| c.name == name)
                        }),
                    _ => None,
                };
                consumer.options.batch_size = sink.map_or(DEFAULT_BATCH_SIZE, |sink| {
                    default_batch_size(&sink.endpoint)
                });
            }
        }
    }

    /// Refuses two consumers with one name: each runs as a route of that name, and
    /// dedup stores, aggregate stores and subscriptions are named after it.
    pub fn check_unique_consumer_names(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for consumer in &self.consumers {
            let name = consumer.name.trim();
            if !name.is_empty() && !seen.insert(name) {
                anyhow::bail!(
                    "two consumers are named '{name}'; consumer names must be unique, as each runs as a route of that name"
                );
            }
        }
        Ok(())
    }

    pub fn ensure_entity_ids(&mut self) {
        assign_entity_ids(
            "publisher",
            self.publishers
                .iter_mut()
                .map(|publisher| (&mut publisher.id, publisher.name.as_str())),
        );
        assign_entity_ids(
            "consumer",
            self.consumers
                .iter_mut()
                .map(|consumer| (&mut consumer.id, consumer.name.as_str())),
        );
    }

    fn normalize_consumer_publisher_outputs(&mut self) {
        let publishers_by_id: HashMap<String, String> = self
            .publishers
            .iter()
            .map(|publisher| (publisher.id.clone(), publisher.name.clone()))
            .collect();
        let publisher_ids_by_name: HashMap<String, String> = self
            .publishers
            .iter()
            .map(|publisher| (publisher.name.clone(), publisher.id.clone()))
            .collect();

        for consumer in &mut self.consumers {
            if let ConsumerOutputConfig::Publisher {
                publisher,
                publisher_id,
            } = &mut consumer.output
            {
                let trimmed_name = publisher.trim().to_string();
                let resolved_by_id = publisher_id
                    .as_ref()
                    .and_then(|id| publishers_by_id.get(id).cloned());

                if let Some(name) = resolved_by_id {
                    *publisher = name;
                    continue;
                }

                if let Some(id) = publisher_ids_by_name.get(&trimmed_name) {
                    *publisher = trimmed_name;
                    *publisher_id = Some(id.clone());
                } else {
                    *publisher = trimmed_name;
                    *publisher_id = None;
                }
            }
        }
    }

    fn uses_encrypted_config_mode(mode: ConfigSecurityMode) -> bool {
        matches!(
            mode,
            ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable
        )
    }

    fn security_mode_label(mode: ConfigSecurityMode) -> &'static str {
        match mode {
            ConfigSecurityMode::Unencrypted => "unencrypted",
            ConfigSecurityMode::Balanced => "balanced",
            ConfigSecurityMode::EnvTemporaryMessages => "env_temporary_messages",
            ConfigSecurityMode::TemporaryMessages => "temporary_messages",
            ConfigSecurityMode::Sensitive => "sensitive",
            ConfigSecurityMode::Durable => "durable",
        }
    }

    pub fn security_mode(&self) -> ConfigSecurityMode {
        self.config_security
            .as_ref()
            .map(|security| security.mode)
            .unwrap_or_else(|| {
                if self.extract_secrets {
                    ConfigSecurityMode::Balanced
                } else {
                    ConfigSecurityMode::Unencrypted
                }
            })
    }

    pub fn migrate_legacy_security_mode(&mut self) {
        let mode = self.security_mode();
        self.config_security = Some(ConfigSecurity { mode });
        // Keep the legacy flag read-compatible, but normalize runtime state onto
        // config_security.mode so the UI and save path have a single source of truth.
        self.extract_secrets = false;
    }

    pub fn migrate_legacy_consumer_response(&mut self) {
        for consumer in &mut self.consumers {
            if matches!(consumer.output, ConsumerOutputConfig::None)
                && let Some(response) = consumer.response.take()
            {
                consumer.output = ConsumerOutputConfig::Response {
                    response: Some(response),
                };
            }
        }
    }

    pub fn migrate_legacy_routes(&mut self) {
        self.migrate_legacy_security_mode();
        self.migrate_legacy_consumer_response();

        if self.default_tab.trim() == "routes" {
            self.default_tab = "consumers".to_string();
        }

        if !self.routes.is_empty() {
            let mut existing_publisher_names: HashSet<String> = self
                .publishers
                .iter()
                .map(|publisher| publisher.name.clone())
                .collect();
            let mut existing_consumer_names: HashSet<String> = self
                .consumers
                .iter()
                .map(|consumer| consumer.name.trim().to_string())
                .collect();
            // Sorted, so colliding names get the same suffix on every start.
            let mut routes: Vec<_> = std::mem::take(&mut self.routes).into_iter().collect();
            routes.sort_by(|a, b| a.0.cmp(&b.0));

            for (route_name, route_config) in routes {
                let normalized_route_name = route_name.trim().to_string();
                // A `null` output that carries middlewares still runs them, so it stays a publisher.
                let output =
                    if matches!(route_config.route.output.endpoint_type, EndpointType::Null)
                        && route_config.route.output.middlewares.is_empty()
                    {
                        ConsumerOutputConfig::None
                    } else if let Some(existing) = self.publishers.iter().find(|publisher| {
                        endpoint_value(&publisher.endpoint)
                            == endpoint_value(&route_config.route.output)
                    }) {
                        ConsumerOutputConfig::Publisher {
                            publisher: existing.name.clone(),
                            publisher_id: Some(existing.id.clone()),
                        }
                    } else {
                        let publisher_name = next_unique_name(
                            &format!("{normalized_route_name}_publisher"),
                            &existing_publisher_names,
                        );
                        existing_publisher_names.insert(publisher_name.clone());
                        let publisher = PublisherClient {
                            id: String::new(),
                            name: publisher_name.clone(),
                            endpoint: route_config.route.output.clone(),
                            comment: String::new(),
                            payload: String::new(),
                            headers: Vec::new(),
                            sort_order: None,
                        };
                        self.publishers.push(publisher);
                        ConsumerOutputConfig::Publisher {
                            publisher: publisher_name,
                            publisher_id: None,
                        }
                    };

                let consumer_name =
                    next_unique_name(&normalized_route_name, &existing_consumer_names);
                existing_consumer_names.insert(consumer_name.clone());
                self.consumers.push(ConsumerConfig {
                    id: String::new(),
                    name: consumer_name,
                    enabled: route_config.enabled,
                    endpoint: route_config.route.input,
                    comment: String::new(),
                    response: None,
                    output,
                    message_capture: default_route_migrated_capture(),
                    options: route_config.route.options,
                });
            }
        }

        self.ensure_entity_ids();
        self.normalize_consumer_publisher_outputs();
    }
}
