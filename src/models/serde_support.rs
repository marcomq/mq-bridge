//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Hand-written `Deserialize`, `Serialize`, `JsonSchema` and `Debug` impls, plus the
//! `deserialize_*` and `*_schema_transform` helpers named from attributes in the parent
//! module. Everything here exists because a derive cannot express the shape we accept.

use super::*;

/// Every name `EndpointType` deserializes from, including its serde aliases, but not
/// `custom` (which is the fallback itself).
///
/// A name listed here keeps the original field error when its config fails to parse;
/// anything else is treated as a custom endpoint. Omitting a built-in would turn a typo
/// in, say, a `clickhouse` block into an opaque unknown-custom-endpoint failure instead
/// of naming the offending field. The named `http_bulk` endpoints such as `qdrant` are
/// left out: a plugin may serve the name with fields of its own, and their factory
/// names the offending field when the route starts.
pub(crate) fn is_known_endpoint_name(name: &str) -> bool {
    matches!(
        name,
        "aws"
            | "kafka"
            | "nats"
            | "file"
            | "dir_spool"
            | "spool"
            | "dirspool"
            | "object_store"
            | "objectstore"
            | "s3"
            | "static"
            | "memory"
            | "sled"
            | "amqp"
            | "mongodb"
            | "mqtt"
            | "http"
            | "websocket"
            | "ibmmq"
            | "zeromq"
            | "redis_streams"
            | "redis"
            | "grpc"
            | "http_bulk"
            | "sequence"
            | "fanout"
            | "stream_buffer"
            | "ref"
            | "switch"
            | "response"
            | "reader"
            | "request"
            | "null"
            | "sqlx"
            | "sqlite"
            | "postgres"
            | "postgresql"
            | "mysql"
            | "mariadb"
            | "clickhouse"
            | "click_house"
            | "postgres_cdc"
            | "postgres-cdc"
    )
}

/// `FileConfig` flattens its mode, which rules out serde's `deny_unknown_fields`.
const FILE_CONFIG_KEYS: &[&str] = &[
    "path",
    "name_by",
    "idempotency",
    "delimiter",
    "mode",
    "delete",
    "group_id",
    "read_from_tail",
    "format",
    "compression",
    "encryption",
    "csv",
    "source_metadata",
    "fsync",
    "fsync_interval_ms",
];

pub(crate) fn reject_unknown_file_keys(
    file: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    match file
        .keys()
        .find(|key| !FILE_CONFIG_KEYS.contains(&key.as_str()))
    {
        Some(key) => Err(format!(
            "unknown field `{key}` in file endpoint, expected one of {}",
            FILE_CONFIG_KEYS.join(", ")
        )),
        None if file.get("format").and_then(|f| f.as_str()) == Some("parquet") => Err(
            "file 'format: parquet' is not supported (a Parquet file can't be appended to); \
             use object_store with a directory url, e.g. {object_store: {url: \"file:///dir/\", format: parquet}}"
                .to_string(),
        ),
        None => Ok(()),
    }
}

pub(crate) fn is_known_middleware_name(name: &str) -> bool {
    matches!(
        name,
        "id" | "deduplication"
            | "metrics"
            | "dlq"
            | "retry"
            | "random_panic"
            | "delay"
            | "timeout"
            | "weak_join"
            | "limiter"
            | "buffer"
            | "cookie_jar"
            | "metadata"
            | "filter"
            | "otel"
            | "lookup"
            | "aggregate"
            | "transform"
            | "encryption"
            | "compression"
            | "pack"
            | "unpack"
            | "custom"
    )
}

// Hand-written schema: the `Deserialize` impl below accepts either a bare string
// or a map where only `body` is required, so the derived all-fields-required
// object schema would reject valid configs.
#[cfg(feature = "schema")]
impl schemars::JsonSchema for StaticConfig {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "StaticConfig".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "Configuration for the `static` endpoint. Accepts either a bare string (the response body, JSON-encoded for backward compatibility) or a map where only `body` is required and `raw` / `metadata` are optional.",
            "oneOf": [
                {
                    "type": "string",
                    "description": "The response body, JSON-encoded as a string."
                },
                {
                    "type": "object",
                    "properties": {
                        "body": {
                            "type": "string",
                            "description": "The static response body."
                        },
                        "raw": {
                            "type": "boolean",
                            "description": "Send the body verbatim instead of JSON-encoding it as a string.",
                            "default": false
                        },
                        "metadata": {
                            "type": "object",
                            "description": "Extra metadata entries attached to the produced message.",
                            "additionalProperties": { "type": "string" }
                        }
                    },
                    "required": ["body"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

impl Serialize for StaticConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // Backward-compatible: when no extra options are set, serialize as a bare
        // string exactly like the historical `Static(String)` so configs written
        // by this version remain readable by older versions.
        if !self.raw && self.metadata.is_empty() {
            return serializer.serialize_str(&self.body);
        }
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("StaticConfig", 3)?;
        state.serialize_field("body", &self.body)?;
        state.serialize_field("raw", &self.raw)?;
        state.serialize_field("metadata", &self.metadata)?;
        state.end()
    }
}

impl From<String> for StaticConfig {
    fn from(body: String) -> Self {
        StaticConfig {
            body,
            raw: false,
            metadata: std::collections::HashMap::new(),
        }
    }
}

impl From<&str> for StaticConfig {
    fn from(body: &str) -> Self {
        StaticConfig::from(body.to_string())
    }
}

impl<'de> Deserialize<'de> for StaticConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            Map {
                body: String,
                #[serde(default)]
                raw: bool,
                #[serde(default)]
                metadata: std::collections::HashMap<String, String>,
            },
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Str(body) => StaticConfig {
                body,
                raw: false,
                metadata: std::collections::HashMap::new(),
            },
            Repr::Map {
                body,
                raw,
                metadata,
            } => StaticConfig {
                body,
                raw,
                metadata,
            },
        })
    }
}

// Hand-written like `StaticConfig`: a bare expression string or a map.
#[cfg(feature = "schema")]
impl schemars::JsonSchema for FilterMiddleware {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FilterMiddleware".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "The `filter` middleware. Accepts either a bare expression string or a map with `expression` and an optional `on_error`.",
            "oneOf": [
                {
                    "type": "string",
                    "description": "Expression over payload fields and `meta.<key>`, e.g. `amount > 100`."
                },
                {
                    "type": "object",
                    "properties": {
                        "expression": {
                            "type": "string",
                            "description": "Expression over payload fields and `meta.<key>`, e.g. `amount > 100`."
                        },
                        "on_error": {
                            "type": "string",
                            "enum": ["fail", "drop"],
                            "description": "What to do with a message the expression cannot evaluate.",
                            "default": "fail"
                        }
                    },
                    "required": ["expression"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

impl Serialize for FilterMiddleware {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // A bare string unless `on_error` is set, so older versions read the config.
        if self.on_error == InputErrorPolicy::Fail {
            return serializer.serialize_str(&self.expression);
        }
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("FilterMiddleware", 2)?;
        state.serialize_field("expression", &self.expression)?;
        state.serialize_field("on_error", &self.on_error)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for FilterMiddleware {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Map {
            expression: String,
            #[serde(default = "default_on_error_fail")]
            on_error: InputErrorPolicy,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Str(String),
            Map(Map),
        }
        let filter = match Repr::deserialize(deserializer)? {
            Repr::Str(expression) => FilterMiddleware::from(expression),
            Repr::Map(Map {
                expression,
                on_error,
            }) => FilterMiddleware {
                expression,
                on_error,
            },
        };
        #[cfg(feature = "filter")]
        crate::middleware::filter::CompiledFilter::new(&filter.expression).map_err(|error| {
            serde::de::Error::custom(format!("invalid filter expression: {error}"))
        })?;
        Ok(filter)
    }
}

pub(crate) fn deserialize_null_as_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<bool>::deserialize(deserializer)?;
    Ok(opt.unwrap_or(false))
}

/// A nested endpoint, or the JSON text of one as a URI query spells it.
pub(crate) fn deserialize_nested_endpoint<'de, D>(
    deserializer: D,
) -> Result<Option<Box<Endpoint>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = match Option::<serde_json::Value>::deserialize(deserializer)? {
        None => return Ok(None),
        Some(serde_json::Value::String(text)) if text.trim_start().starts_with('{') => {
            serde_json::from_str(&text).map_err(serde::de::Error::custom)?
        }
        Some(value) => value,
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Accepts the CLI's `local-store://` spelling of a local directory and stores it as `file://`.
pub(crate) fn deserialize_object_store_url<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let url = String::deserialize(deserializer)?;
    Ok(match url.strip_prefix("local-store://") {
        Some(rest) => format!("file://{rest}"),
        None => url,
    })
}

/// One topic, a comma-separated list, or an array of names; an array is stored comma-joined.
pub(crate) fn deserialize_topic_list<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => None,
        Some(OneOrMany::One(topic)) => Some(topic),
        Some(OneOrMany::Many(topics)) if topics.is_empty() => None,
        Some(OneOrMany::Many(topics)) => Some(topics.join(",")),
    })
}

/// librdkafka options as a map (`{"auto.offset.reset": "earliest"}`) or a list of pairs; a
/// scalar value such as `false` or `500` is taken as its text.
pub(crate) fn deserialize_string_pairs<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<(String, String)>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        Text(String),
        Flag(bool),
        Int(i64),
        Float(f64),
    }
    impl Scalar {
        fn into_text(self) -> String {
            match self {
                Scalar::Text(text) => text,
                Scalar::Flag(flag) => flag.to_string(),
                Scalar::Int(int) => int.to_string(),
                Scalar::Float(float) => float.to_string(),
            }
        }
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PairsOrMap {
        Pairs(Vec<(String, Scalar)>),
        Map(std::collections::BTreeMap<String, Scalar>),
    }
    Ok(Option::<PairsOrMap>::deserialize(deserializer)?.map(|options| match options {
        PairsOrMap::Pairs(pairs) => pairs.into_iter().map(|(k, v)| (k, v.into_text())).collect(),
        PairsOrMap::Map(map) => map.into_iter().map(|(k, v)| (k, v.into_text())).collect(),
    }))
}

#[cfg(feature = "schema")]
pub(crate) fn string_pairs_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "anyOf": [
            { "type": "object", "additionalProperties": { "type": ["string", "boolean", "number"] } },
            {
                "type": "array",
                "items": {
                    "type": "array",
                    "prefixItems": [{ "type": "string" }, { "type": ["string", "boolean", "number"] }],
                    "minItems": 2,
                    "maxItems": 2
                }
            },
            { "type": "null" }
        ]
    })
}

/// MongoDB accepts only `replace`; `atomic_append` is rejected when the publisher starts.
#[cfg(feature = "schema")]
pub(crate) fn replace_only_load_mode_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "anyOf": [{ "type": "string", "const": "replace" }, { "type": "null" }]
    })
}

/// A `type` list rather than `anyOf`, so form renderers keep a plain text field.
#[cfg(feature = "schema")]
pub(crate) fn topic_list_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["string", "array", "null"],
        "items": { "type": "string" }
    })
}

impl<'de> Deserialize<'de> for MemoryConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        #[serde(deny_unknown_fields)]
        struct MemoryConfigSerde {
            #[serde(default)]
            topic: String,
            #[serde(default)]
            url: Option<String>,
            capacity: Option<usize>,
            #[serde(default)]
            request_reply: bool,
            request_timeout_ms: Option<u64>,
            #[serde(default)]
            subscribe_mode: bool,
            #[serde(default)]
            enable_nack: Option<bool>,
        }

        let raw = MemoryConfigSerde::deserialize(deserializer)?;
        if raw.topic.is_empty() && raw.url.as_deref().is_none_or(str::is_empty) {
            return Err(serde::de::Error::custom(
                "MemoryConfig: 'topic' (or 'url' alias) is required.",
            ));
        }
        let topic = if raw.topic.is_empty() {
            raw.url.clone().unwrap_or_default()
        } else {
            raw.topic
        };
        Ok(Self {
            topic,
            url: raw.url,
            capacity: raw.capacity,
            request_reply: raw.request_reply,
            request_timeout_ms: raw.request_timeout_ms,
            subscribe_mode: raw.subscribe_mode,
            enable_nack: raw.enable_nack.unwrap_or(true),
            enable_nack_overridden: raw.enable_nack.is_some(),
        })
    }
}

#[cfg(feature = "schema")]
pub(crate) fn memory_config_schema_transform(schema: &mut schemars::Schema) {
    let Some(schema_obj) = schema.as_object_mut() else {
        return;
    };

    let Some(properties) = schema_obj
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    properties.insert(
        "url".to_string(),
        serde_json::json!({
            "description": "Alias for `topic`. Use either `topic` or `url`.",
            "type": "string",
            "minLength": 1
        }),
    );

    // Mirror the runtime check (see `MemoryConfig::deserialize`): an empty
    // `topic`/`url` is rejected, so the schema must require a non-empty value.
    if let Some(topic) = properties
        .get_mut("topic")
        .and_then(serde_json::Value::as_object_mut)
    {
        topic.insert("minLength".to_string(), serde_json::json!(1));
    }

    schema_obj.insert(
        "anyOf".to_string(),
        serde_json::json!([
            { "required": ["topic"] },
            { "required": ["url"] }
        ]),
    );
}

/// Schemars drops serde aliases, so editors would reject `format: envelope`. Each alias becomes
/// its own `const` branch marked `x-alias-of`, which the UI drops to keep one dropdown entry.
#[cfg(feature = "schema")]
pub(crate) fn format_alias_schema_transform(schema: &mut schemars::Schema) {
    const ALIASES: [(&str, &str); 4] = [
        ("normal", "envelope"),
        ("json", "envelope_json"),
        ("text", "envelope_text"),
        ("raw", "payload"),
    ];
    let Some(schema_obj) = schema.as_object_mut() else {
        return;
    };
    if let Some(serde_json::Value::Array(values)) = schema_obj.remove("enum") {
        schema_obj.remove("type");
        let branches = values
            .into_iter()
            .map(|value| serde_json::json!({ "type": "string", "const": value }))
            .collect();
        schema_obj.insert("oneOf".to_string(), serde_json::Value::Array(branches));
    }
    let Some(one_of) = schema_obj
        .get_mut("oneOf")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for (name, alias) in ALIASES {
        if one_of.iter().any(|branch| branch["const"] == name) {
            one_of.push(serde_json::json!({
                "description": format!("Same as `{name}`."),
                "type": "string",
                "const": alias,
                "x-alias-of": name
            }));
        }
    }
}

/// `null` is a unit variant, so schemars emits it as the bare string `"null"` — which can
/// never validate inside `Endpoint`'s object schema. Flattened, it serialises as
/// `{ "null": null }`; rewrite the branch to that object form.
#[cfg(feature = "schema")]
pub(crate) fn endpoint_schema_transform(schema: &mut schemars::Schema) {
    let Some(one_of) = schema
        .as_object_mut()
        .and_then(|schema_obj| schema_obj.get_mut("oneOf"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };

    for branch in one_of.iter_mut() {
        if branch.get("const") == Some(&serde_json::Value::String("null".to_string())) {
            *branch = serde_json::json!({
                "type": "object",
                "format": "structural_endpoint",
                "properties": { "null": { "type": "null" } },
                "required": ["null"]
            });
        }
    }
}

#[cfg(feature = "schema")]
pub(crate) fn route_schema_transform(schema: &mut schemars::Schema) {
    let Some(properties) = schema
        .as_object_mut()
        .and_then(|schema_obj| schema_obj.get_mut("properties"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    // `output: null` (the documented "no output" form) is valid; accept an Endpoint or null.
    // Input stays endpoint-only.
    if let Some(output) = properties
        .get_mut("output")
        .and_then(serde_json::Value::as_object_mut)
    {
        let reference = output.remove("$ref");
        let default = output.remove("default");
        let description = output.remove("description");
        output.clear();
        let mut any_of = Vec::new();
        if let Some(reference) = reference {
            any_of.push(serde_json::json!({ "$ref": reference }));
        }
        any_of.push(serde_json::json!({ "type": "null" }));
        output.insert("anyOf".to_string(), serde_json::Value::Array(any_of));
        if let Some(description) = description {
            output.insert("description".to_string(), description);
        }
        if let Some(default) = default {
            output.insert("default".to_string(), default);
        }
    }

    let Some(allow_fault_injection) = properties
        .get_mut("allow_fault_injection")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    allow_fault_injection.insert("default".to_string(), serde_json::Value::Bool(false));
}

/// `schema` and `schema_file` are mutually exclusive; reject a config setting both.
#[cfg(feature = "schema")]
pub(crate) fn transform_middleware_schema_transform(schema: &mut schemars::Schema) {
    if let Some(schema_obj) = schema.as_object_mut() {
        // Only reject a non-null `schema_file` alongside `schema`; `schema_file: null`
        // is allowed with `schema`, matching the runtime compiler (Option is None).
        schema_obj.insert(
            "not".to_string(),
            serde_json::json!({
                "required": ["schema", "schema_file"],
                "properties": { "schema_file": { "type": "string" } }
            }),
        );
    }
}

pub(crate) fn deserialize_basic_auth<'de, D>(
    deserializer: D,
) -> Result<Option<(String, String)>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(arr) => {
            if arr.len() != 2 {
                return Err(serde::de::Error::custom("basic_auth must have 2 elements"));
            }
            let u = arr[0]
                .as_str()
                .ok_or_else(|| serde::de::Error::custom("basic_auth[0] must be string"))?
                .to_string();
            let p = arr[1]
                .as_str()
                .ok_or_else(|| serde::de::Error::custom("basic_auth[1] must be string"))?
                .to_string();
            Ok(Some((u, p)))
        }
        serde_json::Value::Object(map) => {
            let u = map
                .get("0")
                .and_then(|v| v.as_str())
                .ok_or_else(|| serde::de::Error::custom("basic_auth map missing '0'"))?
                .to_string();
            let p = map
                .get("1")
                .and_then(|v| v.as_str())
                .ok_or_else(|| serde::de::Error::custom("basic_auth map missing '1'"))?
                .to_string();
            Ok(Some((u, p)))
        }
        _ => Err(serde::de::Error::custom("invalid type for basic_auth")),
    }
}

// schemars ignores serde `alias`, so the MQ-native names accepted at runtime
// (`key_repository`, `key_repository_password`) must be added to the schema by
// hand, otherwise `additionalProperties: false` rejects otherwise-valid configs.
#[cfg(feature = "schema")]
pub(crate) fn ibm_tls_config_schema_transform(schema: &mut schemars::Schema) {
    let Some(properties) = schema
        .as_object_mut()
        .and_then(|schema_obj| schema_obj.get_mut("properties"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    properties.insert(
        "key_repository".to_string(),
        serde_json::json!({
            "description": "MQ-native alias for `cert_file`: the CMS key repository stem \
                (e.g. `/path/to/tls` for `tls.kdb`/`tls.sth`).",
            "type": ["string", "null"]
        }),
    );

    properties.insert(
        "key_repository_password".to_string(),
        serde_json::json!({
            "description": "MQ-native alias for `cert_password`: password unlocking the key \
                repository. Requires an IBM MQ client/server at 9.3.0.0+.",
            "type": ["string", "null"],
            "format": "password"
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::endpoint_serde::deserialize_middlewares_from_value;

    #[test]
    fn middleware_map_rejects_non_numeric_keys() {
        let value = serde_json::json!({
            "0": { "metrics": {} },
            "typo": { "limiter": { "rate_per_second": 1 } }
        });

        let error = deserialize_middlewares_from_value(value).unwrap_err();
        assert!(error.to_string().contains("found 'typo'"));
    }

    #[test]
    fn every_serialized_file_config_key_is_accepted_by_the_endpoint() {
        let modes = [
            FileConsumerMode::Consume { delete: true },
            FileConsumerMode::Subscribe { delete: true },
            FileConsumerMode::GroupSubscribe {
                group_id: "group".to_string(),
                read_from_tail: true,
            },
        ];
        for mode in modes {
            let config = FileConfig {
                path: "messages.jsonl".to_string(),
                idempotency: Some(true),
                delimiter: Some("\n".to_string()),
                mode: Some(mode),
                source_metadata: true,
                fsync: crate::models::FileFsync::Batch,
                fsync_interval_ms: Some(250),
                ..Default::default()
            };
            let file = serde_json::to_value(&config).unwrap();
            let endpoint: Endpoint = serde_json::from_value(serde_json::json!({ "file": file }))
                .unwrap_or_else(|error| panic!("{file}: {error}"));
            let EndpointType::File(parsed) = endpoint.endpoint_type else {
                panic!("{file} did not parse as a file endpoint");
            };
            assert_eq!(serde_json::to_value(&parsed).unwrap(), file);
        }
    }

    #[test]
    fn file_endpoint_rejects_an_unknown_key() {
        let error = serde_json::from_value::<Endpoint>(serde_json::json!({
            "file": { "path": "messages.jsonl", "delet": true }
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown field `delet`"));
    }
}
