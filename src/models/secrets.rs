//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Collecting the secrets out of a configuration so they can be redacted or
//! resolved: the `SecretExtractor` trait, its impls, and the shared helpers.

use super::*;
use std::fmt;

/// Trait for extracting secrets from configuration structures.
pub trait SecretExtractor {
    /// Extracts secrets into the provided map using the given prefix, and clears them from self.
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>);
}

fn extract_sensitive_string_map_entries(
    values: &mut HashMap<String, String>,
    prefix: &str,
    field_name: &str,
    secrets: &mut HashMap<String, String>,
) {
    let secret_keys = values
        .keys()
        .filter(|key| is_sensitive_map_key(key) || decode_sensitive_map_key(key).is_some())
        .cloned()
        .collect::<Vec<_>>();

    for key in secret_keys {
        if let Some(value) = values.remove(&key) {
            // A key that came back from the environment is encoded already.
            let key = decode_sensitive_map_key(&key).unwrap_or(key);
            secrets.insert(
                sanitize_secret_key(&format!(
                    "{}__{}__{}",
                    prefix,
                    field_name,
                    encode_secret_map_key(&key)
                )),
                value,
            );
        }
    }
}

/// `key` and `auth` count only as whole words, so `X-Author` and `X-Keyboard` stay in place.
pub(super) fn is_sensitive_map_key(key: &str) -> bool {
    const CONTAINS: [&str; 4] = ["token", "secret", "password", "cookie"];
    const WORDS: [&str; 5] = ["key", "apikey", "auth", "authorization", "authentication"];
    let key = key.to_ascii_lowercase();
    CONTAINS.iter().any(|needle| key.contains(needle))
        || key
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| WORDS.contains(&word))
}

/// Fails when two of `names` map to one secret env key (`a-b` and `a_b`), where one secret
/// would overwrite the other. `kind` names what is checked, e.g. `route`.
pub fn check_secret_key_names<'a>(
    kind: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<()> {
    let mut seen: HashMap<String, &str> = HashMap::new();
    for name in names {
        if let Some(other) = seen.insert(sanitize_secret_key(name), name) {
            if other != name {
                anyhow::bail!(
                    "{kind} names '{other}' and '{name}' map to the same secret key. \
                     Rename one of them."
                );
            }
        }
    }
    Ok(())
}

/// Checks the route names of `config` with [`check_secret_key_names`], and every route with
/// [`Route::check_secret_keys`]. Call it before [`extract_config_secrets`].
pub fn check_config_secret_keys(config: &Config) -> anyhow::Result<()> {
    check_secret_key_names("route", config.keys().map(String::as_str))?;
    for route in config.values() {
        route.check_secret_keys()?;
    }
    Ok(())
}

/// Fails when a name and its encoded form, as read back from the environment, hold different
/// values in one map: both are extracted under the same key.
fn check_string_map_secret_keys(
    field: &str,
    values: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let mut seen: HashMap<String, (&str, &str)> = HashMap::new();
    for (key, value) in values {
        let name = decode_sensitive_map_key(key).unwrap_or_else(|| key.clone());
        if let Some((other, other_value)) = seen.insert(name, (key, value)) {
            if other_value != value {
                anyhow::bail!(
                    "{field} names '{other}' and '{key}' map to the same secret key. \
                     Remove one of them."
                );
            }
        }
    }
    Ok(())
}

impl Route {
    /// Checks this route with [`Endpoint::check_secret_keys`].
    pub fn check_secret_keys(&self) -> anyhow::Result<()> {
        self.input.check_secret_keys()?;
        self.output.check_secret_keys()
    }
}

impl Endpoint {
    /// Fails when two secrets of this endpoint tree would be extracted under one key: `switch`
    /// cases such as `a-b` and `a_b`, or a header and its encoded form.
    pub fn check_secret_keys(&self) -> anyhow::Result<()> {
        for middleware in &self.middlewares {
            if let Middleware::Metadata(cfg) = middleware {
                check_string_map_secret_keys("metadata", &cfg.set)?;
            }
        }
        match &self.endpoint_type {
            EndpointType::Switch(cfg) => {
                check_secret_key_names("switch case", cfg.cases.keys().map(String::as_str))?
            }
            EndpointType::Http(cfg) => check_string_map_secret_keys("header", &cfg.custom_headers)?,
            EndpointType::HttpBulk(cfg) => check_string_map_secret_keys("header", &cfg.headers)?,
            EndpointType::Grpc(cfg) => check_string_map_secret_keys("metadata", &cfg.metadata)?,
            EndpointType::LlmAgent(cfg) => {
                for server in &cfg.mcp_servers {
                    check_string_map_secret_keys("env", &server.env)?;
                }
            }
            _ => {}
        }
        (self.nested().into_iter()).try_for_each(Endpoint::check_secret_keys)
    }
}

fn extract_binary_map_entries(
    values: &mut HashMap<String, Vec<u8>>,
    prefix: &str,
    field_name: &str,
    secrets: &mut HashMap<String, String>,
) {
    for (key, value) in std::mem::take(values) {
        secrets.insert(
            sanitize_secret_key(&format!(
                "{}__{}__{}",
                prefix,
                field_name,
                encode_secret_map_key(&key)
            )),
            serde_json::to_string(&value).expect("serializing bytes cannot fail"),
        );
    }
}

fn url_has_userinfo(url: &str) -> bool {
    let Some(authority_start) = url.find("://").map(|idx| idx + 3) else {
        return false;
    };
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map(|idx| authority_start + idx)
        .unwrap_or(url.len());
    url[authority_start..authority_end].contains('@')
}

fn sanitize_secret_key(key: &str) -> String {
    key.chars()
        .map(|ch| {
            let ch = ch.to_ascii_uppercase();
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Reverses [`encode_secret_map_key`]. A map key that round-tripped through
/// `extract_secrets` and back in from the environment arrives hex-encoded, so a
/// consumer has to decode it before using it as the original name.
pub(crate) fn decode_secret_map_key(key: &str) -> Option<String> {
    if key.is_empty() || !key.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = key
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect();
    String::from_utf8(bytes?).ok()
}

/// The name of a string map key that `extract_sensitive_string_map_entries` encoded, if it is one.
pub(crate) fn decode_sensitive_map_key(key: &str) -> Option<String> {
    decode_secret_map_key(key).filter(|key| is_sensitive_map_key(key))
}

/// `values` under the names they were configured with, see [`decode_sensitive_map_key`]. A
/// value that came back from the environment wins over one under the plain name.
#[cfg_attr(
    not(any(feature = "http", feature = "http-bulk", feature = "grpc")),
    allow(dead_code)
)]
pub(crate) fn decode_string_map_keys(values: &HashMap<String, String>) -> HashMap<String, String> {
    let mut decoded = values.clone();
    for (key, value) in values {
        if let Some(name) = decode_sensitive_map_key(key) {
            decoded.remove(key);
            decoded.insert(name, value.clone());
        }
    }
    decoded
}

/// [`decode_string_map_keys`] for header names, which are the same in any case.
#[cfg_attr(
    not(any(feature = "http", feature = "http-bulk", feature = "grpc")),
    allow(dead_code)
)]
pub(crate) fn decode_header_map_keys(values: &HashMap<String, String>) -> HashMap<String, String> {
    let names: Vec<String> = (values.keys())
        .filter_map(|key| decode_sensitive_map_key(key))
        .collect();
    let mut decoded = decode_string_map_keys(values);
    decoded.retain(|key, _| {
        names.contains(key) || !names.iter().any(|name| name.eq_ignore_ascii_case(key))
    });
    decoded
}

fn encode_secret_map_key(key: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(key.len() * 2);
    for byte in key.bytes() {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn extract_sensitive_url(
    url: &mut String,
    prefix: &str,
    field_name: &str,
    secrets: &mut HashMap<String, String>,
) {
    if !url.is_empty() && url_has_userinfo(url) {
        secrets.insert(
            sanitize_secret_key(&format!("{}__{}", prefix, field_name)),
            std::mem::take(url),
        );
    }
}

fn extract_sensitive_optional_url(
    url: &mut Option<String>,
    prefix: &str,
    field_name: &str,
    secrets: &mut HashMap<String, String>,
) {
    if url.as_ref().is_some_and(|url| url_has_userinfo(url)) {
        if let Some(url) = url.take() {
            secrets.insert(
                sanitize_secret_key(&format!("{}__{}", prefix, field_name)),
                url,
            );
        }
    }
}

/// Narrower than the header heuristic: `key` and `max_tokens` are ordinary connector fields.
fn is_sensitive_custom_field(key: &str) -> bool {
    const CONTAINS: [&str; 4] = ["password", "passphrase", "secret", "credentials"];
    const SUFFIXES: [&str; 7] = [
        "token",
        "apikey",
        "api_key",
        "access_key",
        "account_key",
        "private_key",
        "connection_string",
    ];
    CONTAINS.iter().any(|needle| key.contains(needle))
        || SUFFIXES.iter().any(|suffix| key.ends_with(suffix))
}

/// Whether an env-variable segment maps back onto exactly this key.
fn is_env_restorable_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('_')
        && !key.ends_with('_')
        && !key.contains("__")
        && key.parse::<usize>().is_err()
        && key
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}

fn is_credential_url(value: &str) -> bool {
    !value.contains(char::is_whitespace) && url_has_userinfo(value)
}

/// An env override of an untyped field comes back as a bool or number if it parses as one.
fn env_keeps_string(value: &str) -> bool {
    value.to_ascii_lowercase().parse::<bool>().is_err() && value.parse::<f64>().is_err()
}

fn is_custom_secret(key: &str, value: &str) -> bool {
    // A `${…}` value is a reference, not the secret itself.
    !value.is_empty()
        && !value.starts_with("${")
        && env_keeps_string(value)
        && (is_sensitive_custom_field(key)
            || is_credential_url(value)
            || (key == "dsn" && value.contains('@')))
}

/// Extracts credentials from a custom endpoint's or middleware's free-form config.
/// Keys an environment variable cannot name are left in place, with their subtree.
fn extract_custom_config_secrets(
    value: &mut serde_json::Value,
    prefix: &str,
    secrets: &mut HashMap<String, String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            let keys: Vec<String> = map
                .keys()
                .filter(|key| is_env_restorable_key(key))
                .cloned()
                .collect();
            for key in keys {
                let path = format!("{}__{}", prefix, key.to_ascii_uppercase());
                let is_secret = matches!(
                    map.get(&key),
                    Some(serde_json::Value::String(value)) if is_custom_secret(&key, value)
                );
                if is_secret {
                    if let Some(serde_json::Value::String(secret)) = map.remove(&key) {
                        secrets.insert(path, secret);
                    }
                } else if let Some(child) = map.get_mut(&key) {
                    extract_custom_config_secrets(child, &path, secrets);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                let path = format!("{}__{}", prefix, i);
                match item {
                    serde_json::Value::String(url) if is_credential_url(url) => {
                        secrets.insert(path, std::mem::take(url));
                    }
                    _ => extract_custom_config_secrets(item, &path, secrets),
                }
            }
        }
        _ => {}
    }
}

impl SecretExtractor for Route {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        self.input
            .extract_secrets(&format!("{}__{}", prefix, "INPUT"), secrets);
        self.output
            .extract_secrets(&format!("{}__{}", prefix, "OUTPUT"), secrets);
    }
}

impl SecretExtractor for Endpoint {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        for (i, middleware) in self.middlewares.iter_mut().enumerate() {
            middleware.extract_secrets(&format!("{}__{}__{}", prefix, "MIDDLEWARES", i), secrets);
        }
        self.endpoint_type.extract_secrets(prefix, secrets);
    }
}

impl SecretExtractor for EndpointType {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        match self {
            EndpointType::Aws(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "AWS"), secrets)
            }
            EndpointType::Kafka(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "KAFKA"), secrets)
            }
            EndpointType::Nats(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "NATS"), secrets)
            }
            EndpointType::Amqp(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "AMQP"), secrets)
            }
            EndpointType::MongoDb(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "MONGODB"), secrets)
            }
            EndpointType::Mqtt(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "MQTT"), secrets)
            }
            EndpointType::Http(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "HTTP"), secrets)
            }
            EndpointType::WebSocket(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "WEBSOCKET"), secrets)
            }
            EndpointType::IbmMq(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "IBMMQ"), secrets)
            }
            EndpointType::ZeroMq(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "ZEROMQ"), secrets)
            }
            EndpointType::RedisStreams(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "REDIS_STREAMS"), secrets)
            }
            EndpointType::Sqlx(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "SQLX"), secrets)
            }
            EndpointType::ClickHouse(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "CLICKHOUSE"), secrets)
            }
            EndpointType::HttpBulk(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "HTTP_BULK"), secrets)
            }
            EndpointType::PostgresCdc(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "POSTGRES_CDC"), secrets)
            }
            EndpointType::Elasticsearch(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__ELASTICSEARCH"), secrets)
            }
            EndpointType::Meilisearch(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__MEILISEARCH"), secrets)
            }
            EndpointType::OpenAiChat(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__OPENAI_CHAT"), secrets)
            }
            EndpointType::LlmHostedAgent(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__LLM_HOSTED_AGENT"), secrets)
            }
            EndpointType::LlmAgent(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__LLM_AGENT"), secrets)
            }
            EndpointType::OpenAiEmbeddings(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__OPENAI_EMBEDDINGS"), secrets)
            }
            EndpointType::Qdrant(cfg) => cfg.extract_secrets(&format!("{prefix}__QDRANT"), secrets),
            EndpointType::Typesense(cfg) => {
                cfg.extract_secrets(&format!("{prefix}__TYPESENSE"), secrets)
            }
            EndpointType::Grpc(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "GRPC"), secrets)
            }
            EndpointType::Fanout(endpoints) => {
                for (i, ep) in endpoints.iter_mut().enumerate() {
                    ep.extract_secrets(&format!("{}__{}__{}", prefix, "FANOUT", i), secrets);
                }
            }
            EndpointType::Switch(cfg) => {
                for (key, ep) in cfg.cases.iter_mut() {
                    ep.extract_secrets(
                        &format!(
                            "{}__{}__{}",
                            prefix,
                            "SWITCH__CASES",
                            sanitize_secret_key(key)
                        ),
                        secrets,
                    );
                }
                for (i, case) in cfg.when.iter_mut().enumerate() {
                    case.to
                        .extract_secrets(&format!("{prefix}__SWITCH__WHEN__{i}__TO"), secrets);
                }
                if let Some(default) = &mut cfg.default {
                    default.extract_secrets(&format!("{}__{}", prefix, "SWITCH__DEFAULT"), secrets);
                }
            }
            EndpointType::Sequence(cfg) => {
                let prefix = format!("{}__{}", prefix, "SEQUENCE");
                for (i, ep) in cfg.endpoints.iter_mut().enumerate() {
                    ep.extract_secrets(&format!("{}__{}__{}", prefix, "ENDPOINTS", i), secrets);
                }
                extract_sensitive_optional_url(
                    &mut cfg.checkpoint_store,
                    &prefix,
                    "CHECKPOINT_STORE",
                    secrets,
                );
            }
            EndpointType::Reader(ep) => {
                ep.extract_secrets(&format!("{}__{}", prefix, "READER"), secrets)
            }
            EndpointType::Request(cfg) => {
                cfg.to
                    .extract_secrets(&format!("{}__{}", prefix, "REQUEST__TO"), secrets);
                cfg.forward_to
                    .extract_secrets(&format!("{}__{}", prefix, "REQUEST__FORWARD_TO"), secrets);
            }
            EndpointType::File(cfg) => {
                if let Some(enc) = &mut cfg.encryption {
                    enc.extract_secrets(&format!("{}__{}", prefix, "FILE__ENCRYPTION"), secrets);
                }
            }
            EndpointType::ObjectStore(cfg) => {
                if let Some(enc) = &mut cfg.encryption {
                    enc.extract_secrets(
                        &format!("{}__{}", prefix, "OBJECT_STORE__ENCRYPTION"),
                        secrets,
                    );
                }
            }
            EndpointType::Custom { config, .. } => extract_custom_config_secrets(
                config,
                &format!("{}__{}", prefix, "CUSTOM__CONFIG"),
                secrets,
            ),
            _ => {}
        }
    }
}

impl SecretExtractor for Middleware {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        match self {
            Middleware::Dlq(cfg) => {
                cfg.endpoint
                    .extract_secrets(&format!("{}__{}__{}", prefix, "DLQ", "ENDPOINT"), secrets);
            }
            Middleware::Encryption(cfg) => {
                cfg.extract_secrets(&format!("{}__{}", prefix, "ENCRYPTION"), secrets);
            }
            Middleware::Lookup(cfg) => {
                let prefix = format!("{}__{}", prefix, "LOOKUP");
                if let Some(from) = &mut cfg.from {
                    from.extract_secrets(&format!("{}__{}", prefix, "FROM"), secrets);
                }
                for (i, entry) in cfg.entries.iter_mut().enumerate() {
                    entry
                        .from
                        .extract_secrets(&format!("{}__ENTRIES__{}__FROM", prefix, i), secrets);
                }
            }
            Middleware::Deduplication(cfg) => extract_sensitive_optional_url(
                &mut cfg.store,
                &format!("{}__{}", prefix, "DEDUPLICATION"),
                "STORE",
                secrets,
            ),
            Middleware::Aggregate(cfg) => extract_sensitive_optional_url(
                &mut cfg.store,
                &format!("{}__{}", prefix, "AGGREGATE"),
                "STORE",
                secrets,
            ),
            Middleware::Metadata(cfg) => extract_sensitive_string_map_entries(
                &mut cfg.set,
                &format!("{}__{}", prefix, "METADATA"),
                "SET",
                secrets,
            ),
            Middleware::Custom { config, .. } => extract_custom_config_secrets(
                config,
                &format!("{}__{}", prefix, "CUSTOM__CONFIG"),
                secrets,
            ),
            _ => {}
        }
    }
}

impl SecretExtractor for EncryptionConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        if !self.key.is_empty() {
            secrets.insert(
                sanitize_secret_key(&format!("{}__{}", prefix, "KEY")),
                std::mem::take(&mut self.key),
            );
        }
        for (id, k) in std::mem::take(&mut self.decrypt_keys) {
            secrets.insert(
                sanitize_secret_key(&format!(
                    "{}__{}__{}",
                    prefix,
                    "DECRYPT_KEYS",
                    encode_secret_map_key(&id)
                )),
                k,
            );
        }
    }
}

impl SecretExtractor for AwsConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "ACCESS_KEY", &mut self.access_key);
        take_secret(secrets, prefix, "SECRET_KEY", &mut self.secret_key);
        take_secret(secrets, prefix, "SESSION_TOKEN", &mut self.session_token);
        extract_sensitive_optional_url(&mut self.queue_url, prefix, "QUEUE_URL", secrets);
        extract_sensitive_optional_url(&mut self.endpoint_url, prefix, "ENDPOINT_URL", secrets);
    }
}

impl SecretExtractor for MongoDbConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        take_secret(secrets, prefix, "USERNAME", &mut self.username);
        take_secret(secrets, prefix, "PASSWORD", &mut self.password);
        // The checkpoint store URL may embed connection credentials.
        extract_sensitive_optional_url(
            &mut self.checkpoint_store,
            prefix,
            "CHECKPOINT_STORE",
            secrets,
        );
        self.tls
            .extract_secrets(&format!("{}__{}", prefix, "TLS"), secrets);
    }
}

impl SecretExtractor for HttpConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        if let Some((u, p)) = self.basic_auth.take() {
            secrets.insert(format!("{}__{}__{}", prefix, "BASIC_AUTH", 0), u);
            secrets.insert(format!("{}__{}__{}", prefix, "BASIC_AUTH", 1), p);
        }
        extract_sensitive_string_map_entries(
            &mut self.custom_headers,
            prefix,
            "CUSTOM_HEADERS",
            secrets,
        );
        self.tls
            .extract_secrets(&format!("{}__{}", prefix, "TLS"), secrets);
        if let Some(endpoint) = &mut self.stream_response_to {
            endpoint.extract_secrets(&format!("{}__{}", prefix, "STREAM_RESPONSE_TO"), secrets);
        }
    }
}

impl SecretExtractor for WebSocketConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        if let Some((u, p)) = self.basic_auth.take() {
            secrets.insert(format!("{}__{}__{}", prefix, "BASIC_AUTH", 0), u);
            secrets.insert(format!("{}__{}__{}", prefix, "BASIC_AUTH", 1), p);
        }
        self.tls
            .extract_secrets(&format!("{}__{}", prefix, "TLS"), secrets);
    }
}

impl SecretExtractor for ZeroMqConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        if let Some(curve) = &mut self.curve
            && !curve.secret_key.is_empty()
        {
            secrets.insert(
                sanitize_secret_key(&format!("{prefix}__CURVE__SECRET_KEY")),
                std::mem::take(&mut curve.secret_key),
            );
        }
    }
}

fn take_secret(
    secrets: &mut HashMap<String, String>,
    prefix: &str,
    name: &str,
    value: &mut Option<String>,
) {
    if let Some(value) = value.take() {
        secrets.insert(format!("{prefix}__{}", name.to_ascii_uppercase()), value);
    }
}

/// The named `http_bulk` endpoints keep their secrets in these optional fields.
macro_rules! named_endpoint_secrets {
    ($($config:ident { $($field:ident),* })*) => {$(
        impl SecretExtractor for $config {
            fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
                $(take_secret(secrets, prefix, stringify!($field), &mut self.$field);)*
            }
        }
    )*};
}

/// Broker and database configs: a `url` that may carry credentials, optional secret
/// fields and `tls`.
macro_rules! connection_secrets {
    ($($config:ident { $($field:ident),* })*) => {$(
        impl SecretExtractor for $config {
            fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
                extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
                $(take_secret(secrets, prefix, stringify!($field), &mut self.$field);)*
                self.tls.extract_secrets(&format!("{prefix}__TLS"), secrets);
            }
        }
    )*};
}

connection_secrets! {
    KafkaConfig { username, password }
    NatsConfig { username, password, token }
    AmqpConfig { username, password }
    MqttConfig { username, password }
    IbmMqConfig { username, password }
    RedisStreamsConfig { username, password }
    SqlxConfig { username, password }
    ClickHouseConfig { username, password, checkpoint_store }
    PostgresCdcConfig { checkpoint_store }
}

/// The secrets of an untyped `auth`, at the paths of `HttpBulkConfig`.
fn take_auth_secrets(
    auth: &mut Option<serde_json::Value>,
    prefix: &str,
    secrets: &mut HashMap<String, String>,
) {
    if let Some(serde_json::Value::String(text)) = auth.as_ref() {
        if let Ok(parsed @ serde_json::Value::Object(_)) = serde_json::from_str(text) {
            *auth = Some(parsed);
        }
    }
    for (kind, field) in [
        ("oauth2", "client_secret"),
        ("login", "body"),
        ("aws_sigv4", "secret_key"),
        ("aws_sigv4", "session_token"),
    ] {
        let section = auth.as_mut().and_then(|auth| auth.get_mut(kind));
        let Some(section) = section.and_then(serde_json::Value::as_object_mut) else {
            continue;
        };
        if !section.get(field).is_some_and(serde_json::Value::is_string) {
            continue;
        }
        if let Some(serde_json::Value::String(value)) = section.remove(field) {
            let path = format!("AUTH__{kind}__{field}").to_ascii_uppercase();
            secrets.insert(format!("{prefix}__{path}"), value);
        }
    }
}

impl SecretExtractor for ElasticsearchConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "API_KEY", &mut self.api_key);
        take_auth_secrets(&mut self.auth, prefix, secrets);
    }
}

named_endpoint_secrets! {
    MeilisearchConfig { api_key, checkpoint_store }
    OpenAiEmbeddingsConfig { api_key }
    QdrantConfig { api_key, checkpoint_store }
    TypesenseConfig { api_key }
}

impl SecretExtractor for LlmHostedAgentConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "API_KEY", &mut self.api_key);
        take_auth_secrets(&mut self.auth, prefix, secrets);
        for (i, server) in self.mcp_servers.iter_mut().enumerate() {
            take_secret(
                secrets,
                &format!("{prefix}__MCP_SERVERS__{i}"),
                "TOKEN",
                &mut server.token,
            );
        }
    }
}

impl SecretExtractor for LlmAgentConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "API_KEY", &mut self.api_key);
        take_auth_secrets(&mut self.auth, prefix, secrets);
        for (i, tool) in self.tools.iter_mut().enumerate() {
            tool.endpoint
                .extract_secrets(&format!("{prefix}__TOOLS__{i}__ENDPOINT"), secrets);
        }
        for (i, server) in self.mcp_servers.iter_mut().enumerate() {
            let prefix = format!("{prefix}__MCP_SERVERS__{i}");
            take_secret(secrets, &prefix, "TOKEN", &mut server.token);
            extract_sensitive_string_map_entries(&mut server.env, &prefix, "ENV", secrets);
        }
    }
}

impl SecretExtractor for OpenAiChatConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "API_KEY", &mut self.api_key);
        if let Some(endpoint) = &mut self.stream_to {
            endpoint.extract_secrets(&format!("{prefix}__STREAM_TO"), secrets);
        }
        if let Some(endpoint) = &mut self.cancel_from {
            endpoint.extract_secrets(&format!("{prefix}__CANCEL_FROM"), secrets);
        }
    }
}

impl SecretExtractor for HttpBulkConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        extract_sensitive_string_map_entries(&mut self.headers, prefix, "HEADERS", secrets);
        if let Some(oauth2) = self.auth.as_mut().and_then(|auth| auth.oauth2.as_mut()) {
            secrets.insert(
                format!("{prefix}__AUTH__OAUTH2__CLIENT_SECRET"),
                std::mem::take(&mut oauth2.client_secret),
            );
        }
        if let Some(login) = self.auth.as_mut().and_then(|auth| auth.login.as_mut()) {
            secrets.insert(
                format!("{prefix}__AUTH__LOGIN__BODY"),
                std::mem::take(&mut login.body),
            );
        }
        if let Some(aws) = self.auth.as_mut().and_then(|auth| auth.aws_sigv4.as_mut()) {
            for (name, value) in [
                ("SECRET_KEY", &mut aws.secret_key),
                ("SESSION_TOKEN", &mut aws.session_token),
            ] {
                take_secret(secrets, prefix, &format!("AUTH__AWS_SIGV4__{name}"), value);
            }
        }
        if let Some(read) = self.read.as_mut() {
            extract_sensitive_optional_url(
                &mut read.checkpoint_store,
                prefix,
                "READ__CHECKPOINT_STORE",
                secrets,
            );
        }
        if let Some(query) = self.query.as_mut() {
            if let Some(endpoint) = &mut query.stream_to {
                endpoint.extract_secrets(&format!("{prefix}__QUERY__STREAM_TO"), secrets);
            }
            if let Some(endpoint) = &mut query.cancel_from {
                endpoint.extract_secrets(&format!("{prefix}__QUERY__CANCEL_FROM"), secrets);
            }
        }
        self.tls
            .extract_secrets(&format!("{}__{}", prefix, "TLS"), secrets);
    }
}

impl SecretExtractor for GrpcConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        extract_sensitive_url(&mut self.url, prefix, "URL", secrets);
        extract_sensitive_string_map_entries(&mut self.metadata, prefix, "METADATA", secrets);
        extract_binary_map_entries(
            &mut self.binary_metadata,
            prefix,
            "BINARY_METADATA",
            secrets,
        );
        take_secret(secrets, prefix, "BEARER_TOKEN", &mut self.bearer_token);
        take_secret(secrets, prefix, "API_KEY", &mut self.api_key);
        self.tls
            .extract_secrets(&format!("{}__{}", prefix, "TLS"), secrets);
    }
}

impl SecretExtractor for TlsConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        take_secret(secrets, prefix, "CERT_PASSWORD", &mut self.cert_password);
    }
}

impl SecretExtractor for IbmTlsConfig {
    fn extract_secrets(&mut self, prefix: &str, secrets: &mut HashMap<String, String>) {
        // Wire/env name matches the serde rename (`cert_password`), so the config
        // crate's env override resolves back to this field.
        take_secret(
            secrets,
            prefix,
            "CERT_PASSWORD",
            &mut self.key_repository_password,
        );
    }
}

const REDACTED: &str = "***";

/// [`mask_secrets`] for the field or map entry `key`. A secret such as a `Cookie` header is
/// hidden whole, even with a URL in it.
fn mask_field(key: &str, shown: &mut serde_json::Value, stripped: Option<&serde_json::Value>) {
    if shown.is_string() && stripped != Some(&*shown) && is_sensitive_map_key(key) {
        *shown = REDACTED.into();
    } else {
        mask_secrets(shown, stripped);
    }
}

/// Replaces in `shown` whatever `extract_secrets` removed or changed in `stripped`.
fn mask_secrets(shown: &mut serde_json::Value, stripped: Option<&serde_json::Value>) {
    use serde_json::Value;
    match (shown, stripped) {
        (Value::Object(shown), Some(Value::Object(stripped))) => {
            for (key, value) in shown.iter_mut() {
                mask_field(key, value, stripped.get(key));
            }
        }
        (Value::Array(shown), Some(Value::Array(stripped))) if shown.len() == stripped.len() => {
            for (value, stripped) in shown.iter_mut().zip(stripped) {
                mask_secrets(value, Some(stripped));
            }
        }
        (Value::Null, _) => {}
        (shown, stripped) if stripped != Some(&*shown) => {
            let url = shown.as_str().map(crate::support::redact::url_password);
            *shown = match url {
                Some(url) if Some(url.as_ref()) != shown.as_str() => Value::String(url.into()),
                _ => Value::String(REDACTED.to_string()),
            };
        }
        _ => {}
    }
}

/// Prints a JSON value the way a derived `Debug` prints the struct it came from.
struct ShownValue<'a>(&'a serde_json::Value);

impl fmt::Debug for ShownValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use serde_json::Value;
        match self.0 {
            Value::Null => f.write_str("None"),
            Value::Bool(value) => write!(f, "{value}"),
            Value::Number(value) => write!(f, "{value}"),
            Value::String(value) => write!(f, "{value:?}"),
            Value::Array(values) => f
                .debug_list()
                .entries(values.iter().map(ShownValue))
                .finish(),
            Value::Object(fields) => {
                let mut out = f.debug_map();
                for (key, value) in fields {
                    out.entry(&format_args!("{key}"), &ShownValue(value));
                }
                out.finish()
            }
        }
    }
}

/// `Debug` for a config that holds secrets: every extracted secret prints as `***`.
fn fmt_redacted<T>(name: &str, config: &T, f: &mut fmt::Formatter<'_>) -> fmt::Result
where
    T: Clone + Serialize + SecretExtractor,
{
    let mut stripped = config.clone();
    stripped.extract_secrets("", &mut HashMap::new());
    let (Ok(serde_json::Value::Object(mut shown)), Ok(stripped)) = (
        serde_json::to_value(config),
        serde_json::to_value(&stripped),
    ) else {
        return f.debug_struct(name).finish_non_exhaustive();
    };
    let mut out = f.debug_struct(name);
    for (key, value) in shown.iter_mut() {
        mask_field(key, value, stripped.get(key.as_str()));
        out.field(key, &ShownValue(value));
    }
    out.finish()
}

macro_rules! redacted_debug {
    ($($config:ident),+ $(,)?) => {$(
        impl fmt::Debug for $config {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt_redacted(stringify!($config), self, f)
            }
        }
    )+};
}

redacted_debug!(
    AwsConfig,
    KafkaConfig,
    NatsConfig,
    AmqpConfig,
    MongoDbConfig,
    MqttConfig,
    HttpConfig,
    WebSocketConfig,
    IbmMqConfig,
    ZeroMqConfig,
    RedisStreamsConfig,
    SqlxConfig,
    ClickHouseConfig,
    HttpBulkConfig,
    PostgresCdcConfig,
    GrpcConfig,
    TlsConfig,
    IbmTlsConfig,
);

impl fmt::Debug for HttpBulkOAuth2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpBulkOAuth2")
            .field(
                "token_url",
                &crate::support::redact::url_password(&self.token_url),
            )
            .field("client_id", &self.client_id)
            .field("client_secret", &REDACTED)
            .field("scope", &self.scope)
            .finish()
    }
}

impl fmt::Debug for HttpBulkLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpBulkLogin")
            .field("url", &crate::support::redact::url_password(&self.url))
            .field("body", &REDACTED)
            .field("token", &self.token)
            .field("expires_at", &self.expires_at)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

impl fmt::Debug for HttpBulkAwsSigV4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpBulkAwsSigV4")
            .field("region", &self.region)
            .field("service", &self.service)
            .field("access_key", &self.access_key)
            .field("secret_key", &self.secret_key.as_ref().map(|_| REDACTED))
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| REDACTED),
            )
            .finish()
    }
}

/// Extracts sensitive values (passwords, keys, tokens) from the configuration
/// and returns them as a map of environment variables (key-value pairs).
/// The extracted fields in the configuration are set to `None`.
///
/// The keys in the returned map follow the `MQB__{ROUTE}__{ENDPOINT}__{FIELD}` pattern
/// compatible with the `config` crate's environment variable override mechanism.
///
/// Two names that differ only in non-alphanumeric characters share a key, and one secret
/// overwrites the other. [`check_config_secret_keys`] reports that case.
pub fn extract_config_secrets(config: &mut Config) -> HashMap<String, String> {
    let mut secrets = HashMap::new();
    for (route_name, route) in config.iter_mut() {
        let prefix = sanitize_secret_key(&format!("MQB__{}", route_name));
        route.extract_secrets(&prefix, &mut secrets);
    }
    secrets
}
