//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! A route and its endpoints: [`Route`], [`Endpoint`], [`EndpointType`] and [`Middleware`].
//!
//! These are core types. Without the feature `config`, an endpoint or a middleware is
//! `custom`: a name and its JSON, served by a registered factory or a plugin, and
//! `{"kafka": {..}}` from YAML or JSON becomes `custom` too. `config` adds the typed
//! variants (`EndpointType::Kafka(KafkaConfig)`, ...) and the configuration structs, which live
//! in `configs` and are re-exported here. Defaults, hand-written serde impls, builder methods
//! and secret extraction live in submodules and are glob-imported back, so the function names
//! in `serde(default = "...")` and `schemars(transform = ...)` attributes keep resolving.

mod endpoint_serde;

/// Marks every item in it as needing the feature `config`.
macro_rules! with_config {
    ($($item:item)*) => { $( #[cfg(feature = "config")] $item )* };
}

with_config! {
    mod builders;
    mod configs;
    pub(crate) mod defaults;
    mod secrets;
    mod serde_support;

    use defaults::*;
    use serde::Deserializer;
    use serde_support::*;
    use std::sync::atomic::AtomicUsize;

    pub use configs::*;
    pub use defaults::DEFAULT_KAFKA_PARTITIONS;
    pub use secrets::{
        SecretExtractor, check_config_secret_keys, check_secret_key_names, extract_config_secrets,
    };
}
#[cfg(all(test, feature = "config"))]
mod tests;

#[cfg(feature = "config")]
pub(crate) use crate::endpoints::{
    create_consumer_from_route as create_consumer, create_publisher_from_route as create_publisher,
};
#[cfg(feature = "config")]
pub(crate) use crate::route::endpoint_label;
#[cfg(not(feature = "config"))]
mod untyped;
#[cfg(any(feature = "http", feature = "http-bulk", feature = "grpc"))]
pub(crate) use secrets::decode_header_map_keys;
#[cfg(feature = "grpc")]
pub(crate) use secrets::decode_secret_map_key;
#[cfg(feature = "config")]
pub(crate) use secrets::decode_sensitive_map_key;
#[cfg(feature = "llm-agent")]
pub(crate) use secrets::decode_string_map_keys;
#[cfg(not(feature = "config"))]
pub(crate) use untyped::{
    create_consumer, create_publisher, endpoint_label, retries_and_dead_letters,
};

pub use crate::canonical_message::IdHash;
pub use crate::route::{DeliveryGuarantee, RouteOptions};

use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};

use crate::traits::Handler;

/// How deep endpoints may nest or refer to each other; anything deeper is taken for a cycle.
pub(crate) const MAX_ENDPOINT_DEPTH: usize = 16;

/// The top-level configuration is a map of named routes.
/// The key is the route name (e.g., "kafka_to_nats").
///
/// # Examples
///
/// Deserializing a complex configuration from YAML:
///
/// ```
/// use mq_bridge::models::{Config, EndpointType, Middleware};
///
/// let yaml = r#"
/// kafka_to_nats:
///   concurrency: 10
///   input:
///     middlewares:
///       - deduplication:
///           sled_path: "/tmp/mq-bridge/dedup_db"
///           ttl_seconds: 3600
///       - metrics: {}
///       - retry:
///           max_attempts: 5
///           initial_interval_ms: 200
///       - random_panic:
///           mode: nack
///       - dlq:
///           endpoint:
///             nats:
///               subject: "dlq-subject"
///               url: "nats://localhost:4222"
///     kafka:
///       topic: "input-topic"
///       url: "localhost:9092"
///       group_id: "my-consumer-group"
///       tls:
///         required: true
///         ca_file: "/path_to_ca"
///         cert_file: "/path_to_cert"
///         key_file: "/path_to_key"
///         cert_password: "password"
///         accept_invalid_certs: true
///   output:
///     middlewares:
///       - metrics: {}
///       - dlq:
///           endpoint:
///             file:
///               path: "error.out"
///     nats:
///       subject: "output-subject"
///       url: "nats://localhost:4222"
/// "#;
///
/// let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
/// let route = config.get("kafka_to_nats").unwrap();
///
/// assert_eq!(route.options.concurrency, 10);
/// // Check input middleware
/// assert!(route.input.middlewares.iter().any(|m| matches!(m, Middleware::Deduplication(_))));
/// // Check output endpoint
/// assert!(matches!(route.output.endpoint_type, EndpointType::Nats(_)));
/// ```
pub type Config = HashMap<String, Route>;

/// A configuration map for named publishers (endpoints).
/// The key is the publisher name.
pub type PublisherConfig = HashMap<String, Endpoint>;

/// Defines a single message processing route from an input to an output.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transform = route_schema_transform))]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// The input/source endpoint for the route.
    pub input: Endpoint,
    /// The output/sink endpoint for the route.
    #[serde(default = "default_output_endpoint")]
    pub output: Endpoint,
    /// (Optional) Fine-tuning options for the route's execution.
    #[serde(flatten, default)]
    pub options: RouteOptions,
}

/// Represents a connection point for messages, which can be a source (input) or a sink (output).
#[derive(Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transform = endpoint_schema_transform))]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    /// (Optional) A list of middlewares to apply to the endpoint.
    #[serde(default)]
    pub middlewares: Vec<Middleware>,

    /// The specific endpoint implementation, determined by the configuration key (e.g., "kafka", "nats").
    #[serde(flatten)]
    pub endpoint_type: EndpointType,

    #[serde(skip_serializing)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    /// Internal handler for processing messages (not serialized).
    pub handler: Option<Arc<dyn Handler>>,
}

impl From<EndpointType> for Endpoint {
    fn from(endpoint_type: EndpointType) -> Self {
        Endpoint::new(endpoint_type)
    }
}

// Not derived: a derived clone is `#[inline]` and was copied into every codegen unit.
impl Clone for Endpoint {
    #[inline(never)]
    fn clone(&self) -> Self {
        Self {
            middlewares: self.middlewares.clone(),
            endpoint_type: self.endpoint_type.clone(),
            handler: self.handler.clone(),
        }
    }
}

/// An enumeration of all supported endpoint types.
/// `#[serde(rename_all = "lowercase")]` ensures that the keys in the config (e.g., "kafka")
/// match the enum variants.
///
/// # Examples
///
/// Configuring a Fanout endpoint in YAML:
/// ```
/// use mq_bridge::models::{Endpoint, EndpointType};
///
/// let yaml = r#"
/// fanout:
///   - memory: { topic: "out1" }
///   - memory: { topic: "out2" }
/// "#;
///
/// let endpoint: Endpoint = serde_yaml_ng::from_str(yaml).unwrap();
/// if let EndpointType::Fanout(targets) = endpoint.endpoint_type {
///     assert_eq!(targets.len(), 2);
/// }
/// ```
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
// Endpoint configs are intentionally stored inline to preserve the public construction API.
#[allow(clippy::large_enum_variant)]
pub enum EndpointType {
    #[cfg(feature = "config")]
    Aws(AwsConfig),
    #[cfg(feature = "config")]
    Kafka(KafkaConfig),
    #[cfg(feature = "config")]
    Nats(NatsConfig),
    #[cfg(feature = "config")]
    File(FileConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "dir_spool", alias = "spool", alias = "dirspool")]
    DirSpool(DirSpoolConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "object_store", alias = "objectstore", alias = "s3")]
    ObjectStore(ObjectStoreConfig),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Static(StaticConfig),
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Ref(String),
    #[cfg(feature = "config")]
    Memory(MemoryConfig),
    #[cfg(feature = "config")]
    Sled(SledConfig),
    #[cfg(feature = "config")]
    Amqp(AmqpConfig),
    #[cfg(feature = "config")]
    MongoDb(MongoDbConfig),
    #[cfg(feature = "config")]
    Mqtt(MqttConfig),
    #[cfg(feature = "config")]
    Http(HttpConfig),
    #[cfg(feature = "config")]
    WebSocket(WebSocketConfig),
    #[cfg(feature = "config")]
    IbmMq(IbmMqConfig),
    #[cfg(feature = "config")]
    ZeroMq(ZeroMqConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "redis_streams", alias = "redis")]
    RedisStreams(RedisStreamsConfig),
    #[cfg(feature = "config")]
    Grpc(GrpcConfig),
    #[cfg(feature = "config")]
    #[serde(
        alias = "sqlite",
        alias = "postgres",
        alias = "postgresql",
        alias = "mysql",
        alias = "mariadb"
    )]
    Sqlx(SqlxConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "clickhouse", alias = "click_house")]
    ClickHouse(ClickHouseConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "http_bulk", alias = "http-bulk")]
    HttpBulk(HttpBulkConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "postgres_cdc", alias = "postgres-cdc")]
    PostgresCdc(PostgresCdcConfig),
    #[cfg(feature = "config")]
    Elasticsearch(ElasticsearchConfig),
    #[cfg(feature = "config")]
    Meilisearch(MeilisearchConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "openai_chat")]
    OpenAiChat(OpenAiChatConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "llm_hosted_agent")]
    LlmHostedAgent(LlmHostedAgentConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "llm_agent")]
    LlmAgent(LlmAgentConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "openai_embeddings")]
    OpenAiEmbeddings(OpenAiEmbeddingsConfig),
    #[cfg(feature = "config")]
    Qdrant(QdrantConfig),
    #[cfg(feature = "config")]
    Typesense(TypesenseConfig),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Fanout(Vec<Endpoint>),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Sequence(SequenceConfig),
    #[cfg(feature = "config")]
    #[serde(rename = "stream_buffer")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    StreamBuffer(StreamBufferConfig),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Switch(SwitchConfig),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Response(ResponseConfig),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Reader(Box<Endpoint>),
    #[cfg(feature = "config")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Request(RequestForwardConfig),
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Custom {
        name: String,
        config: serde_json::Value,
    },
    #[default]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "structural_endpoint")))]
    Null,
}

/// An enumeration of all supported middleware types.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Middleware {
    #[cfg(feature = "config")]
    /// Renders a template into the `mqb.id` metadata key, e.g. `id: "%{payload:order_id}"`.
    /// Consumer-only; list it *after* anything that reads `mqb.id`, since the last consumer
    /// middleware in the list runs first.
    Id(String),
    #[cfg(feature = "config")]
    Deduplication(DeduplicationMiddleware),
    #[cfg(feature = "config")]
    Metrics(MetricsMiddleware),
    #[cfg(feature = "config")]
    /// Per-message OpenTelemetry spans, continuing the `traceparent` metadata. Input and output.
    Otel(OtelMiddleware),
    #[cfg(feature = "config")]
    /// Asks other endpoints per message and writes their responses into the payload. Input and output.
    Lookup(Box<LookupMiddleware>),
    #[cfg(feature = "config")]
    /// Keeps a running state per key (sums, counters, moving averages) and writes it into the payload. Input and output.
    Aggregate(Box<AggregateMiddleware>),
    #[cfg(feature = "config")]
    Dlq(Box<DeadLetterQueueMiddleware>),
    #[cfg(feature = "config")]
    Retry(RetryMiddleware),
    #[cfg(feature = "config")]
    RandomPanic(RandomPanicMiddleware),
    #[cfg(feature = "config")]
    Delay(DelayMiddleware),
    #[cfg(feature = "config")]
    /// Bounds each send; one that does not finish in time fails as retryable. Output-only.
    Timeout(TimeoutMiddleware),
    #[cfg(feature = "config")]
    WeakJoin(WeakJoinMiddleware),
    #[cfg(feature = "config")]
    Limiter(LimiterMiddleware),
    #[cfg(feature = "config")]
    Buffer(BufferMiddleware),
    #[cfg(feature = "config")]
    CookieJar(CookieJarMiddleware),
    #[cfg(feature = "config")]
    /// Sets and removes message metadata. Input and output.
    Metadata(MetadataMiddleware),
    #[cfg(feature = "config")]
    Transform(TransformMiddleware),
    #[cfg(feature = "config")]
    Encryption(EncryptionConfig),
    #[cfg(feature = "config")]
    Compression(CompressionMiddleware),
    #[cfg(feature = "config")]
    /// Combines a publish batch into one physical transport message. Output-only;
    /// pair it with `unpack` on the reading route's input.
    Pack(PackMiddleware),
    #[cfg(feature = "config")]
    /// Splits a packed physical message back into its logical messages. Input-only.
    Unpack(UnpackMiddleware),
    #[cfg(feature = "config")]
    /// Keeps only messages matching an expression, e.g. `filter: "amount > 100"`.
    /// Reads payload fields by name and metadata as `meta.<key>`. Input and output.
    /// As a map, `on_error: drop` drops a message the expression cannot evaluate.
    Filter(FilterMiddleware),
    #[cfg(feature = "config")]
    /// The entries listed above it run on several batches at once; batches still leave in
    /// read order. Input and output.
    Parallel(ParallelMiddleware),
    Custom {
        name: String,
        config: serde_json::Value,
    },
}

impl Default for Route {
    fn default() -> Self {
        Self {
            input: Endpoint::null(),
            output: Endpoint::null(),
            options: RouteOptions::default(),
        }
    }
}

pub(crate) fn default_output_endpoint() -> Endpoint {
    Endpoint::new(EndpointType::Null)
}

impl Endpoint {
    pub fn new(endpoint_type: EndpointType) -> Self {
        Self {
            middlewares: Vec::new(),
            endpoint_type,
            handler: None,
        }
    }

    /// Reads an endpoint in the form a configuration file uses: `{"kafka": {..}}`, with an
    /// optional `middlewares` list. A name this build has no type for becomes
    /// [`EndpointType::Custom`], served by a registered factory or a plugin.
    ///
    /// ```
    /// use mq_bridge::models::{Endpoint, EndpointType};
    ///
    /// let endpoint = Endpoint::from_json(serde_json::json!({
    ///     "my_queue": { "url": "localhost:1234" }
    /// }))
    /// .unwrap();
    /// assert!(matches!(endpoint.endpoint_type, EndpointType::Custom { .. }));
    /// ```
    pub fn from_json(value: serde_json::Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    /// The `null` output: acknowledges every message and drops it.
    pub fn null() -> Self {
        Self::new(EndpointType::Null)
    }

    pub fn add_middleware(mut self, middleware: Middleware) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn add_middlewares(mut self, mut middlewares: Vec<Middleware>) -> Self {
        self.middlewares.append(&mut middlewares);
        self
    }

    pub async fn create_consumer(
        &self,
        route_name: &str,
    ) -> anyhow::Result<Box<dyn crate::traits::MessageConsumer>> {
        create_consumer(route_name, self).await
    }

    pub async fn create_publisher(&self, _route_name: &str) -> anyhow::Result<crate::Publisher> {
        crate::Publisher::new(self.clone()).await
    }
}
