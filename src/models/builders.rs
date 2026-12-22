//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Builder and convenience methods on the configuration structs — `new`, `with_*`,
//! and the small accessors that resolve a field to its effective value.

use super::*;

/// `From<Config>` for `EndpointType` and `Endpoint`, so `LookupMiddleware::new(db)` takes a config.
macro_rules! endpoint_from_config {
    ($($variant:ident($config:ty)),* $(,)?) => {$(
        impl From<$config> for EndpointType {
            fn from(config: $config) -> Self {
                EndpointType::$variant(config)
            }
        }

        impl From<$config> for Endpoint {
            fn from(config: $config) -> Self {
                Endpoint::new(config.into())
            }
        }
    )*};
}

endpoint_from_config!(
    Aws(AwsConfig),
    Kafka(KafkaConfig),
    Nats(NatsConfig),
    File(FileConfig),
    DirSpool(DirSpoolConfig),
    ObjectStore(ObjectStoreConfig),
    Static(StaticConfig),
    Memory(MemoryConfig),
    Sled(SledConfig),
    Amqp(AmqpConfig),
    MongoDb(MongoDbConfig),
    Mqtt(MqttConfig),
    Http(HttpConfig),
    WebSocket(WebSocketConfig),
    IbmMq(IbmMqConfig),
    ZeroMq(ZeroMqConfig),
    RedisStreams(RedisStreamsConfig),
    Grpc(GrpcConfig),
    Sqlx(SqlxConfig),
    ClickHouse(ClickHouseConfig),
    HttpBulk(HttpBulkConfig),
    PostgresCdc(PostgresCdcConfig),
    Sequence(SequenceConfig),
    StreamBuffer(StreamBufferConfig),
    Switch(SwitchConfig),
    Response(ResponseConfig),
    Request(RequestForwardConfig),
);

macro_rules! with_value_setters {
    ($config:ty { $($method:ident => $field:ident: $value:ty),* $(,)? }) => {
        impl $config {
            $(pub fn $method(mut self, value: $value) -> Self {
                self.$field = value;
                self
            })*
        }
    };
}

macro_rules! with_optional_setters {
    ($config:ty { $($method:ident => $field:ident: $value:ty),* $(,)? }) => {
        impl $config {
            $(pub fn $method(mut self, value: $value) -> Self {
                self.$field = Some(value);
                self
            })*
        }
    };
}

macro_rules! with_string_setters {
    ($config:ty { $($method:ident => $field:ident),* $(,)? }) => {
        impl $config {
            $(pub fn $method(mut self, value: impl Into<String>) -> Self {
                self.$field = value.into();
                self
            })*
        }
    };
}

macro_rules! with_optional_string_setters {
    ($config:ty { $($method:ident => $field:ident),* $(,)? }) => {
        impl $config {
            $(pub fn $method(mut self, value: impl Into<String>) -> Self {
                self.$field = Some(value.into());
                self
            })*
        }
    };
}

impl Middleware {
    /// The endpoints that a `dlq` or `lookup` sends to.
    pub(crate) fn endpoints(&self) -> Vec<&Endpoint> {
        match self {
            Self::Dlq(config) => vec![&config.endpoint],
            Self::Lookup(config) => {
                let entries = config.entries.iter().map(|entry| &entry.from);
                config.from.iter().chain(entries).collect()
            }
            _ => Vec::new(),
        }
    }
}

impl Endpoint {
    /// Every endpoint directly inside this one, in its config or middlewares. Doesn't follow `ref`.
    pub(crate) fn nested(&self) -> Vec<&Endpoint> {
        let in_middlewares = self.middlewares.iter().flat_map(Middleware::endpoints);
        let streams = crate::endpoints::streaming_endpoints(&self.endpoint_type);
        let mut nested: Vec<_> = in_middlewares
            .chain(streams.into_iter().flatten())
            .collect();
        match &self.endpoint_type {
            EndpointType::Sequence(config) => nested.extend(&config.endpoints),
            EndpointType::Reader(inner) => nested.push(inner),
            EndpointType::Http(config) => nested.extend(config.stream_response_to.as_deref()),
            EndpointType::LlmAgent(config) => {
                nested.extend(config.tools.iter().map(|tool| &*tool.endpoint));
            }
            other => nested.extend(other.output_legs()),
        }
        nested
    }

    /// As [`Self::nested`], in the same order. A new nesting field goes into both, and into the
    /// test `nested_and_nested_mut_visit_the_same_endpoints`.
    pub(crate) fn nested_mut(&mut self) -> Vec<&mut Endpoint> {
        let mut nested: Vec<&mut Endpoint> = Vec::new();
        for middleware in &mut self.middlewares {
            match middleware {
                Middleware::Dlq(config) => nested.push(&mut config.endpoint),
                Middleware::Lookup(config) => {
                    nested.extend(config.from.as_mut());
                    nested.extend(config.entries.iter_mut().map(|entry| &mut entry.from));
                }
                _ => {}
            }
        }
        match &mut self.endpoint_type {
            EndpointType::HttpBulk(config) => {
                if let Some(query) = &mut config.query {
                    nested.extend(query.stream_to.as_deref_mut());
                    nested.extend(query.cancel_from.as_deref_mut());
                }
            }
            EndpointType::OpenAiChat(config) => {
                nested.extend(config.stream_to.as_deref_mut());
                nested.extend(config.cancel_from.as_deref_mut());
            }
            EndpointType::Sequence(config) => nested.extend(&mut config.endpoints),
            EndpointType::Reader(inner) => nested.push(inner),
            EndpointType::Http(config) => nested.extend(config.stream_response_to.as_deref_mut()),
            EndpointType::LlmAgent(config) => {
                nested.extend(config.tools.iter_mut().map(|tool| &mut *tool.endpoint));
            }
            other => nested.extend(other.output_legs_mut()),
        }
        nested
    }
}

impl EndpointType {
    /// The endpoints that a `fanout`, `switch` or `request` sends to.
    pub(crate) fn output_legs(&self) -> Vec<&Endpoint> {
        match self {
            Self::Fanout(legs) => legs.iter().collect(),
            Self::Switch(config) => {
                let when = config.when.iter().map(|case| &case.to);
                let cases = config.cases.values().chain(when);
                cases.chain(config.default.as_deref()).collect()
            }
            Self::Request(config) => vec![&config.to, &config.forward_to],
            _ => Vec::new(),
        }
    }

    /// The `load_mode` of a SQL or MongoDB endpoint.
    pub fn load_mode(&self) -> Option<SqlLoadMode> {
        match self {
            Self::Sqlx(config) => config.load_mode,
            Self::MongoDb(config) => config.load_mode,
            _ => None,
        }
    }

    /// The `load_mode` field, or `None` for an endpoint type without one.
    pub fn load_mode_mut(&mut self) -> Option<&mut Option<SqlLoadMode>> {
        match self {
            Self::Sqlx(config) => Some(&mut config.load_mode),
            Self::MongoDb(config) => Some(&mut config.load_mode),
            _ => None,
        }
    }

    pub(crate) fn output_legs_mut(&mut self) -> Vec<&mut Endpoint> {
        match self {
            Self::Fanout(legs) => legs.iter_mut().collect(),
            Self::Switch(config) => {
                let when = config.when.iter_mut().map(|case| &mut case.to);
                let cases = config.cases.values_mut().chain(when);
                cases.chain(config.default.as_deref_mut()).collect()
            }
            Self::Request(config) => vec![&mut config.to, &mut config.forward_to],
            _ => Vec::new(),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            EndpointType::Aws(_) => "aws",
            EndpointType::Kafka(_) => "kafka",
            EndpointType::Nats(_) => "nats",
            EndpointType::File(_) => "file",
            EndpointType::DirSpool(_) => "dir_spool",
            EndpointType::ObjectStore(_) => "object_store",
            EndpointType::Static(_) => "static",
            EndpointType::Ref(_) => "ref",
            EndpointType::Memory(_) => "memory",
            EndpointType::Sled(_) => "sled",
            EndpointType::Amqp(_) => "amqp",
            EndpointType::MongoDb(_) => "mongodb",
            EndpointType::Mqtt(_) => "mqtt",
            EndpointType::Http(_) => "http",
            EndpointType::WebSocket(_) => "websocket",
            EndpointType::IbmMq(_) => "ibmmq",
            EndpointType::ZeroMq(_) => "zeromq",
            EndpointType::RedisStreams(_) => "redis_streams",
            EndpointType::Grpc(_) => "grpc",
            EndpointType::Sqlx(_) => "sqlx",
            EndpointType::ClickHouse(_) => "clickhouse",
            EndpointType::HttpBulk(_) => "http_bulk",
            EndpointType::PostgresCdc(_) => "postgres_cdc",
            EndpointType::Elasticsearch(_) => "elasticsearch",
            EndpointType::Meilisearch(_) => "meilisearch",
            EndpointType::OpenAiChat(_) => "openai_chat",
            EndpointType::LlmHostedAgent(_) => "llm_hosted_agent",
            EndpointType::LlmAgent(_) => "llm_agent",
            EndpointType::OpenAiEmbeddings(_) => "openai_embeddings",
            EndpointType::Qdrant(_) => "qdrant",
            EndpointType::Typesense(_) => "typesense",
            EndpointType::Fanout(_) => "fanout",
            EndpointType::Sequence(_) => "sequence",
            EndpointType::StreamBuffer(_) => "stream_buffer",
            EndpointType::Switch(_) => "switch",
            EndpointType::Response(_) => "response",
            EndpointType::Reader(_) => "reader",
            EndpointType::Request(_) => "request",
            EndpointType::Custom { .. } => "custom",
            EndpointType::Null => "null",
        }
    }

    pub fn is_core(&self) -> bool {
        matches!(
            self,
            EndpointType::File(_)
                | EndpointType::DirSpool(_)
                | EndpointType::Static(_)
                | EndpointType::Ref(_)
                | EndpointType::Memory(_)
                | EndpointType::Fanout(_)
                | EndpointType::Sequence(_)
                | EndpointType::StreamBuffer(_)
                | EndpointType::Switch(_)
                | EndpointType::Response(_)
                | EndpointType::Reader(_)
                | EndpointType::Request(_)
                | EndpointType::Custom { .. }
                | EndpointType::Null
        )
    }
}

impl MappingRule {
    /// The source path this rule reads from.
    pub fn path(&self) -> &str {
        match self {
            MappingRule::Path(p) => p,
            MappingRule::Detailed(d) => &d.path,
        }
    }
}

impl std::fmt::Display for FaultMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaultMode::Panic => write!(f, "panic"),
            FaultMode::Disconnect => write!(f, "disconnect"),
            FaultMode::Timeout => write!(f, "timeout"),
            FaultMode::JsonFormatError => write!(f, "json_format_error"),
            FaultMode::Nack => write!(f, "nack"),
        }
    }
}

impl AwsConfig {
    /// Creates a new AWS configuration with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_queue_url(mut self, queue_url: impl Into<String>) -> Self {
        self.queue_url = Some(queue_url.into());
        self
    }

    pub fn with_topic_arn(mut self, topic_arn: impl Into<String>) -> Self {
        self.topic_arn = Some(topic_arn.into());
        self
    }

    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    pub fn with_endpoint_url(mut self, endpoint_url: impl Into<String>) -> Self {
        self.endpoint_url = Some(endpoint_url.into());
        self
    }

    pub fn with_credentials(
        mut self,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        self.access_key = Some(access_key.into());
        self.secret_key = Some(secret_key.into());
        self
    }
}

impl KafkaConfig {
    /// Creates a new Kafka configuration with the specified broker URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_topic(mut self, topic: impl Into<String>) -> Self {
        self.topic = Some(topic.into());
        self
    }

    pub fn with_group_id(mut self, group_id: impl Into<String>) -> Self {
        self.group_id = Some(group_id.into());
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }

    pub fn with_producer_option(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let options = self.producer_options.get_or_insert_with(Vec::new);
        options.push((key.into(), value.into()));
        self
    }

    pub fn with_consumer_option(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let options = self.consumer_options.get_or_insert_with(Vec::new);
        options.push((key.into(), value.into()));
        self
    }
}

impl SledConfig {
    /// Creates a new Sled configuration with the specified database path.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn with_tree(mut self, tree: impl Into<String>) -> Self {
        self.tree = Some(tree.into());
        self
    }

    pub fn with_read_from_start(mut self, read_from_start: bool) -> Self {
        self.read_from_start = read_from_start;
        self
    }
}

impl FileConfig {
    /// Creates a new File configuration with the specified path.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            name_by: NameBy::default(),
            idempotency: None,
            mode: Some(FileConsumerMode::default()),
            delimiter: None,
            format: FileFormat::default(),
            csv: CsvConfig::default(),
            compression: Compression::default(),
            encryption: None,
            source_metadata: false,
            fsync: Default::default(),
            fsync_interval_ms: None,
        }
    }

    /// Naming scheme for this sink, with the deprecated `idempotency` alias folded in.
    ///
    /// `auto` never resolves to `source_position` here. The two schemes are different sink
    /// *structures* — one appended file versus a directory of part files — so deriving part
    /// files from the input would change what `path` means behind the operator's back. The
    /// object-store sink writes one object per batch either way, so only its name changes and
    /// it can safely auto-resolve. The unused argument keeps both sinks callable alike.
    pub fn resolved_name_by(&self, _source_has_position: bool) -> NameBy {
        match self.name_by.or_idempotency(self.idempotency) {
            NameBy::Auto => NameBy::WriteTime,
            explicit => explicit,
        }
    }

    pub fn with_mode(mut self, mode: FileConsumerMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Returns the effective consumer mode, defaulting to `Consume` if not set.
    pub fn effective_mode(&self) -> FileConsumerMode {
        self.mode.clone().unwrap_or_default()
    }
}

impl DirSpoolConfig {
    /// Creates a directory-spool configuration over `path`, with every other field at the
    /// default the deserializer would have applied.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            naming_pattern: default_spool_naming_pattern(),
            shard_depth: 0,
            shard_width: default_spool_shard_width(),
            payload_extension: default_spool_payload_extension(),
            metadata_extension: default_spool_metadata_extension(),
            atomic: true,
            fsync: SpoolFsync::default(),
            done_file: default_spool_done_file(),
            emit_done: SpoolDone::default(),
            producer_file: default_spool_producer_file(),
            consumer_file: default_spool_consumer_file(),
            drain_on_read: true,
            stop_on_done: false,
            poll_interval_ms: default_spool_poll_interval_ms(),
            source_metadata: false,
            claim: crate::models::SpoolClaim::default(),
        }
    }

    /// The payload extension without its leading dot, e.g. `bin`.
    pub fn payload_suffix(&self) -> &str {
        self.payload_extension.trim_start_matches('.')
    }

    /// The metadata sidecar extension without its leading dot, or `None` when sidecars are
    /// disabled (an empty `metadata_extension`).
    pub fn metadata_suffix(&self) -> Option<&str> {
        let suffix = self.metadata_extension.trim_start_matches('.');
        (!suffix.is_empty()).then_some(suffix)
    }
}

impl ObjectStoreConfig {
    /// Creates a new object-store configuration for the specified URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    /// Naming scheme for this sink, with the deprecated `idempotency` alias folded in and
    /// `auto` resolved against the input.
    pub fn resolved_name_by(&self, source_has_position: bool) -> NameBy {
        self.name_by
            .or_idempotency(self.idempotency)
            .resolve(source_has_position)
    }

    /// Whether to prefix object keys with `YYYY/MM/DD/`. Unset means on, and the date layout
    /// only applies to `write_time` naming — a source-range name is written flat.
    pub fn date_partition_enabled(&self, name_by: NameBy) -> bool {
        name_by != NameBy::SourcePosition && self.date_partition.unwrap_or(true)
    }

    pub fn with_checkpoint(
        mut self,
        checkpoint_store: impl Into<String>,
        cursor_id: impl Into<String>,
    ) -> Self {
        self.checkpoint_store = Some(checkpoint_store.into());
        self.cursor_id = Some(cursor_id.into());
        self
    }
}

impl NatsConfig {
    /// Creates a new NATS configuration with the specified server URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    pub fn with_stream(mut self, stream: impl Into<String>) -> Self {
        self.stream = Some(stream.into());
        self
    }

    pub fn with_deliver_policy(mut self, policy: NatsDeliverPolicy) -> Self {
        self.deliver_policy = Some(policy);
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl MemoryConfig {
    pub fn with_enable_nack(mut self, enable_nack: bool) -> Self {
        self.enable_nack = enable_nack;
        self.enable_nack_overridden = true;
        self
    }

    pub fn new(topic: impl Into<String>, capacity: Option<usize>) -> Self {
        Self {
            topic: topic.into(),
            url: None,
            capacity,
            ..Default::default()
        }
    }

    pub fn new_with_url(url: impl Into<String>, capacity: Option<usize>) -> Self {
        let url = url.into();
        Self {
            topic: url.clone(),
            url: Some(url),
            capacity,
            ..Default::default()
        }
    }

    pub fn with_subscribe(self, subscribe_mode: bool) -> Self {
        Self {
            subscribe_mode,
            ..self
        }
    }

    pub fn with_request_reply(mut self, request_reply: bool) -> Self {
        self.request_reply = request_reply;
        self
    }

    /// Gets the effective transport identifier.
    /// If topic contains ://, it's treated as a URL, otherwise as memory://topic.
    pub fn get_transport_identifier(&self) -> anyhow::Result<String> {
        let identifier = if !self.topic.is_empty() {
            &self.topic
        } else if let Some(url) = self.url.as_ref().filter(|url| !url.is_empty()) {
            url
        } else {
            return Err(anyhow::anyhow!(
                "MemoryConfig: 'topic' (or 'url' alias) is required."
            ));
        };

        // If topic doesn't contain ://, treat it as memory://topic for backward compatibility
        if identifier.contains("://") {
            Ok(identifier.clone())
        } else {
            Ok(format!("memory://{}", identifier))
        }
    }

    /// Check if the transport URL scheme suggests IPC (inter-process communication).
    pub fn is_ipc_transport(&self) -> bool {
        if let Ok(identifier) = self.get_transport_identifier() {
            identifier.starts_with("ipc://")
                || identifier.starts_with("unix://")
                || identifier.starts_with("pipe://")
        } else {
            false
        }
    }

    /// Returns the config unchanged: since 2.0, the defaults are the same for every transport.
    pub fn with_smart_defaults(self) -> Self {
        self
    }
}

impl StreamBufferConfig {
    /// Creates a `stream_buffer` config for the given topic.
    ///
    /// Add `with_correlation_id` when constructing a consumer for one stream.
    /// Leave the correlation id unset when constructing the publisher buffer
    /// used by `HttpConfig::stream_response_to`.
    pub fn new(topic: impl Into<String>) -> Self {
        Self {
            topic: topic.into(),
            ..Default::default()
        }
    }

    /// Selects the response stream partition that a consumer should read.
    pub fn with_correlation_id(mut self, correlation_id: impl Into<String>) -> Self {
        self.correlation_id = Some(correlation_id.into());
        self
    }

    /// Sets the per-correlation partition capacity.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = Some(capacity);
        self
    }
}

impl AmqpConfig {
    /// Creates a new AMQP configuration with the specified connection URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    pub fn with_exchange(mut self, exchange: impl Into<String>) -> Self {
        self.exchange = Some(exchange.into());
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl crate::models::PostgresCdcConfig {
    /// The consume mode, defaulting to `capture_new` — what `postgres_cdc` did before the
    /// field existed, so an upgrade never starts backfilling a table on its own.
    pub fn resolved_consume(&self) -> crate::models::PostgresConsume {
        self.consume.unwrap_or_default()
    }
}

impl MongoDbConfig {
    /// Creates a new MongoDB configuration with the specified URL and database name.
    pub fn new(url: impl Into<String>, database: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            database: database.into(),
            ..Default::default()
        }
    }

    pub fn with_collection(mut self, collection: impl Into<String>) -> Self {
        self.collection = Some(collection.into());
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }

    pub fn with_change_stream(mut self, change_stream: bool) -> Self {
        self.change_stream = change_stream;
        self
    }

    /// The effective consume mode: the explicit `consume` field if set, otherwise derived from the
    /// deprecated `change_stream` boolean.
    pub fn resolved_consume(&self) -> MongoConsume {
        if let Some(mode) = self.consume {
            return mode;
        }
        if self.change_stream {
            MongoConsume::CaptureNew
        } else {
            MongoConsume::default()
        }
    }
}

impl MqttConfig {
    /// Creates a new MQTT configuration with the specified broker URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_topic(mut self, topic: impl Into<String>) -> Self {
        self.topic = Some(topic.into());
        self
    }

    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl ZeroMqConfig {
    /// Creates a new ZeroMQ configuration with the specified URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_socket_type(mut self, socket_type: ZeroMqSocketType) -> Self {
        self.socket_type = Some(socket_type);
        self
    }

    pub fn with_bind(mut self, bind: bool) -> Self {
        self.bind = bind;
        self
    }
}

impl RedisStreamsConfig {
    /// Creates a new Redis Streams configuration with the specified URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_stream(mut self, stream: impl Into<String>) -> Self {
        self.stream = Some(stream.into());
        self
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn with_subscriber(mut self, subscriber: bool) -> Self {
        self.subscriber_mode = subscriber;
        self
    }

    pub fn with_reader_connections(mut self, connections: usize) -> Self {
        self.reader_connections = Some(connections);
        self
    }
}

impl GrpcConfig {
    /// Creates a new gRPC configuration with the specified server URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_topic(mut self, topic: impl Into<String>) -> Self {
        self.topic = Some(topic.into());
        self
    }

    /// Enable or disable server mode for this gRPC endpoint.
    pub fn with_server_mode(mut self, server_mode: bool) -> Self {
        self.server_mode = server_mode;
        self
    }
}

impl HttpConfig {
    /// Creates a new HTTP configuration with the specified URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = Some(workers);
        self
    }

    pub fn with_method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_receive_streamable(mut self, receive_streamable: bool) -> Self {
        self.receive_streamable = receive_streamable;
        self
    }

    pub fn with_inline_response_fast_path(mut self, inline_response_fast_path: bool) -> Self {
        self.inline_response_fast_path = Some(inline_response_fast_path);
        self
    }

    pub fn with_server_protocol(mut self, server_protocol: HttpServerProtocol) -> Self {
        self.server_protocol = server_protocol;
        self
    }

    pub fn inline_response_fast_path_enabled(&self) -> bool {
        self.inline_response_fast_path.unwrap_or(true)
    }

    /// Request-body codec for a publisher: explicit `compression`, else gzip when
    /// `compression_enabled`, else none.
    pub fn publisher_compression(&self) -> Compression {
        match self.compression {
            Compression::None if self.compression_enabled == Some(true) => Compression::Gzip,
            other => other,
        }
    }

    /// Whether a consumer compresses responses (then it negotiates the best codec the client
    /// accepts). Driven by `compression_enabled`; the publisher-only `compression` codec is ignored.
    pub fn consumer_compression_enabled(&self) -> bool {
        self.compression_enabled == Some(true)
    }

    pub fn with_stream_response_to(mut self, endpoint: Endpoint) -> Self {
        self.stream_response_to = Some(Box::new(endpoint));
        self
    }
}

impl WebSocketConfig {
    /// Creates a new WebSocket configuration with the specified URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_backlog(mut self, backlog: u32) -> Self {
        self.backlog = Some(backlog);
        self
    }

    pub fn with_execution_mode(mut self, execution_mode: WebSocketExecutionMode) -> Self {
        self.execution_mode = execution_mode;
        self
    }

    /// Answers a frame the route failed with `{"error": …, "message_id": …}`.
    pub fn with_error_replies(mut self, error_replies: bool) -> Self {
        self.error_replies = error_replies;
        self
    }
}

impl IbmMqConfig {
    /// Creates a new IBM MQ configuration with the specified connection URL, queue manager, and channel.
    pub fn new(
        url: impl Into<String>,
        queue_manager: impl Into<String>,
        channel: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            queue_manager: queue_manager.into(),
            channel: channel.into(),
            disable_status_inq: false,
            ..Default::default()
        }
    }

    pub fn with_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    pub fn with_topic(mut self, topic: impl Into<String>) -> Self {
        self.topic = Some(topic.into());
        self
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl PostgresCdcConfig {
    /// Creates a new Postgres CDC configuration for the specified publication.
    pub fn new(url: impl Into<String>, publication: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            publication: publication.into(),
            slot_name: default_pg_cdc_slot(),
            create_slot: true,
            status_interval_ms: default_pg_cdc_status_interval_ms(),
            ..Default::default()
        }
    }

    pub fn with_slot(mut self, slot_name: impl Into<String>) -> Self {
        self.slot_name = slot_name.into();
        self
    }

    pub fn with_checkpoint_store(mut self, checkpoint_store: impl Into<String>) -> Self {
        self.checkpoint_store = Some(checkpoint_store.into());
        self
    }
}

impl SqlxConfig {
    /// Creates a new SQLx configuration for the specified table.
    pub fn new(url: impl Into<String>, table: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            table: table.into(),
            ..Default::default()
        }
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl ClickHouseConfig {
    /// Creates a new ClickHouse configuration for the specified table.
    pub fn new(url: impl Into<String>, table: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            table: table.into(),
            compression: default_gzip_compression(),
            ..Default::default()
        }
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }
}

impl TlsConfig {
    /// Creates a new TLS configuration with default settings (TLS not required).
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ca_file(mut self, ca_file: impl Into<String>) -> Self {
        self.ca_file = Some(ca_file.into());
        self.required = true;
        self
    }

    pub fn with_client_cert(
        mut self,
        cert_file: impl Into<String>,
        key_file: impl Into<String>,
    ) -> Self {
        self.cert_file = Some(cert_file.into());
        self.key_file = Some(key_file.into());
        self.required = true;
        self
    }

    pub fn with_insecure(mut self, accept_invalid_certs: bool) -> Self {
        self.accept_invalid_certs = accept_invalid_certs;
        self
    }

    /// Checks if mutual TLS (mTLS) client authentication is configured.
    pub fn is_mtls_client_configured(&self) -> bool {
        self.required && self.cert_file.is_some() && self.key_file.is_some()
    }

    /// Checks if TLS server certificate authentication is configured.
    pub fn is_tls_server_configured(&self) -> bool {
        self.is_mtls_client_configured()
    }

    /// Where the trusted CA certificates come from: `ca_file` is a path, `$.os` or `$.bundled`.
    #[allow(dead_code)]
    pub(crate) fn ca_roots(&self) -> CaRoots<'_> {
        match self.ca_file.as_deref() {
            None => CaRoots::Default,
            Some("$.os") => CaRoots::Os,
            Some("$.bundled") => CaRoots::Bundled,
            Some(path) => CaRoots::File(path),
        }
    }

    /// Checks if the TLS configuration is sufficient to make a TLS client connection.
    pub fn is_tls_client_configured(&self) -> bool {
        self.required
            || self.ca_file.is_some()
            || (self.cert_file.is_some() && self.key_file.is_some())
    }

    /// Helper to normalize a URL by adding the appropriate scheme prefix (http:// or https://) if missing.
    pub fn normalize_url(&self, url: &str) -> String {
        if url
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
            || url
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            url.to_string()
        } else {
            let is_tls = self.required;
            let scheme = if is_tls { "https" } else { "http" };
            format!("{}://{}", scheme, url)
        }
    }
}

// Straightforward fluent setters which do not need custom validation or side effects.
with_string_setters!(RouteOptions { with_description => description });
with_value_setters!(RouteOptions { with_concurrency => concurrency: usize, with_batch_size => batch_size: usize, with_commit_concurrency_limit => commit_concurrency_limit: usize, with_startup_timeout_ms => startup_timeout_ms: u64, with_reconnect_interval_ms => reconnect_interval_ms: u64, with_empty_batch_delay_ms => empty_batch_delay_ms: u64, with_allow_fault_injection => allow_fault_injection: bool, with_exit_on_empty => exit_on_empty: bool });
with_optional_string_setters!(DeduplicationMiddleware { with_store => store, with_sled_path => sled_path, with_key => key });
with_value_setters!(DeduplicationMiddleware { with_ttl_seconds => ttl_seconds: u64, with_replay_response => replay_response: bool });
with_value_setters!(RetryMiddleware { with_max_attempts => max_attempts: usize, with_initial_interval_ms => initial_interval_ms: u64, with_max_interval_ms => max_interval_ms: u64, with_multiplier => multiplier: f64 });
with_value_setters!(DelayMiddleware { with_delay_ms => delay_ms: u64 });
with_value_setters!(TimeoutMiddleware { with_timeout_ms => timeout_ms: u64 });
with_value_setters!(LimiterMiddleware { with_messages_per_second => messages_per_second: f64 });
with_value_setters!(BufferMiddleware { with_max_messages => max_messages: usize, with_max_delay_ms => max_delay_ms: u64 });
with_string_setters!(CookieJarMiddleware { with_cookie_metadata_key => cookie_metadata_key, with_set_cookie_metadata_key => set_cookie_metadata_key });
with_optional_string_setters!(CookieJarMiddleware { with_shared_scope => shared_scope, with_export_metadata_prefix => export_metadata_prefix });
with_value_setters!(CookieJarMiddleware { with_capture_metadata_keys => capture_metadata_keys: Vec<String>, with_inject_metadata => inject_metadata: HashMap<String, String> });
with_value_setters!(MetadataMiddleware { with_set => set: HashMap<String, String>, with_remove => remove: Vec<String> });
with_string_setters!(WeakJoinMiddleware { with_group_by => group_by });
with_optional_string_setters!(WeakJoinMiddleware { with_branch_by => branch_by });
with_value_setters!(WeakJoinMiddleware { with_expected_count => expected_count: usize, with_timeout_ms => timeout_ms: u64, with_required => required: Vec<String>, with_on_timeout => on_timeout: WeakJoinTimeout, with_ack => ack: WeakJoinAck });
with_value_setters!(TransformMiddleware { with_mapping => mapping: HashMap<String, MappingRule>, with_coerce => coerce: bool, with_apply_defaults => apply_defaults: bool, with_coerce_empty_as_null => coerce_empty_as_null: bool, with_on_error => on_error: TransformErrorPolicy });
with_optional_setters!(TransformMiddleware { with_schema => schema: serde_json::Value });
with_optional_string_setters!(TransformMiddleware { with_schema_file => schema_file });
with_value_setters!(RandomPanicMiddleware { with_mode => mode: FaultMode, with_enabled => enabled: bool });
with_optional_setters!(RandomPanicMiddleware { with_trigger_on_message => trigger_on_message: usize });
with_value_setters!(CompressionMiddleware { with_algorithm => algorithm: Compression, with_on_error => on_error: InputErrorPolicy });
with_optional_setters!(CompressionMiddleware { with_max_decompressed_bytes => max_decompressed_bytes: u64 });

with_value_setters!(StaticConfig { with_raw => raw: bool, with_metadata => metadata: std::collections::HashMap<String, String> });
with_string_setters!(StaticConfig { with_body => body });
with_value_setters!(EncryptionConfig { with_cipher => cipher: CipherKind, with_decrypt_keys => decrypt_keys: HashMap<String, String>, with_on_error => on_error: InputErrorPolicy });
with_string_setters!(EncryptionConfig { with_key_id => key_id, with_key => key });

with_optional_setters!(AwsConfig { with_max_messages => max_messages: i32, with_wait_time_seconds => wait_time_seconds: i32, with_receive_concurrency => receive_concurrency: usize });
with_value_setters!(AwsConfig { with_binary_payload_mode => binary_payload_mode: bool });
with_value_setters!(KafkaConfig { with_tls => tls: TlsConfig, with_source_metadata => source_metadata: bool, with_delayed_ack => delayed_ack: bool });
with_optional_setters!(KafkaConfig { with_shared => shared: bool, with_partitions => partitions: i32, with_create_topic => create_topic: bool });
with_optional_setters!(KafkaConfig { with_producer_options => producer_options: Vec<(String, String)>, with_consumer_options => consumer_options: Vec<(String, String)> });
with_optional_string_setters!(KafkaConfig { with_partition_key => partition_key });
with_value_setters!(SledConfig { with_delete_after_read => delete_after_read: bool });
with_value_setters!(FileConfig { with_name_by => name_by: NameBy, with_format => format: FileFormat, with_compression => compression: Compression });
with_optional_setters!(FileConfig { with_idempotency => idempotency: bool, with_encryption => encryption: EncryptionConfig });
with_optional_string_setters!(FileConfig { with_delimiter => delimiter });

with_value_setters!(ObjectStoreConfig { with_name_by => name_by: NameBy, with_format => format: FileFormat, with_compression => compression: Compression, with_date_partition_style => date_partition_style: DatePartitionStyle });
with_optional_setters!(ObjectStoreConfig { with_idempotency => idempotency: bool, with_date_partition => date_partition: bool, with_fsync => fsync: ObjectStoreFsync });
with_optional_setters!(ObjectStoreConfig { with_polling_interval_ms => polling_interval_ms: u64, with_max_object_bytes => max_object_bytes: u64, with_encryption => encryption: EncryptionConfig, with_fsync_interval_ms => fsync_interval_ms: u64 });
with_optional_string_setters!(ObjectStoreConfig { with_delimiter => delimiter, with_checkpoint_store => checkpoint_store, with_cursor_id => cursor_id, with_extension => extension });

with_value_setters!(NatsConfig { with_tls => tls: TlsConfig, with_request_reply => request_reply: bool, with_delayed_ack => delayed_ack: bool, with_deduplicate => deduplicate: bool, with_no_jetstream => no_jetstream: bool, with_subscriber_mode => subscriber_mode: bool, with_source_metadata => source_metadata: bool });
with_optional_setters!(NatsConfig { with_request_timeout_ms => request_timeout_ms: u64, with_stream_max_messages => stream_max_messages: i64, with_stream_max_bytes => stream_max_bytes: i64, with_prefetch_count => prefetch_count: usize, with_shared => shared: bool });
with_optional_string_setters!(NatsConfig { with_token => token });
with_optional_setters!(MemoryConfig { with_request_timeout_ms => request_timeout_ms: u64 });

with_value_setters!(AmqpConfig { with_subscribe_mode => subscribe_mode: bool, with_source_metadata => source_metadata: bool, with_tls => tls: TlsConfig, with_no_persistence => no_persistence: bool, with_no_declare_queue => no_declare_queue: bool, with_delayed_ack => delayed_ack: bool });
with_optional_setters!(AmqpConfig { with_prefetch_count => prefetch_count: u16 });
with_value_setters!(MongoDbConfig { with_tls => tls: TlsConfig, with_request_reply => request_reply: bool, with_source_metadata => source_metadata: bool, with_format => format: MongoDbFormat, with_report_outcome => report_outcome: bool, with_lookup_result => lookup_result: LookupResult });
with_optional_setters!(MongoDbConfig { with_load_mode => load_mode: SqlLoadMode, with_polling_interval_ms => polling_interval_ms: u64, with_reply_polling_ms => reply_polling_ms: u64, with_consume => consume: MongoConsume, with_request_timeout_ms => request_timeout_ms: u64, with_ttl_seconds => ttl_seconds: u64, with_capped_size_bytes => capped_size_bytes: i64, with_shared => shared: bool });
with_optional_string_setters!(MongoDbConfig { with_receive_query => receive_query, with_checkpoint_store => checkpoint_store, with_id_field => id_field, with_cursor_id => cursor_id, with_meta_collection => meta_collection, with_find => find, with_aggregate_query => aggregate_query });

with_value_setters!(MqttConfig { with_tls => tls: TlsConfig, with_clean_session => clean_session: bool, with_protocol => protocol: MqttProtocol, with_delayed_ack => delayed_ack: bool });
with_optional_setters!(MqttConfig { with_queue_capacity => queue_capacity: usize, with_max_inflight => max_inflight: u16, with_qos => qos: u8, with_keep_alive_seconds => keep_alive_seconds: u64, with_session_expiry_interval => session_expiry_interval: u32 });
with_optional_string_setters!(ZeroMqConfig { with_topic => topic });
with_optional_setters!(ZeroMqConfig { with_internal_buffer_size => internal_buffer_size: usize, with_request_timeout_ms => request_timeout_ms: u64, with_linger_ms => linger_ms: u64, with_curve => curve: ZeroMqCurveConfig });
with_value_setters!(ZeroMqConfig { with_format => format: ZeroMqFormat, with_backend => backend: ZeroMqBackend });
with_optional_string_setters!(RedisStreamsConfig { with_consumer_name => consumer_name, with_username => username, with_password => password });
with_value_setters!(RedisStreamsConfig { with_subscriber_mode => subscriber_mode: bool, with_read_from_start => read_from_start: bool, with_tls => tls: TlsConfig });
with_optional_setters!(RedisStreamsConfig { with_block_ms => block_ms: u64, with_redelivery_timeout_ms => redelivery_timeout_ms: u64, with_maxlen => maxlen: usize, with_approx_trim => approx_trim: bool, with_internal_buffer_size => internal_buffer_size: usize });

with_value_setters!(GrpcConfig { with_tls => tls: TlsConfig, with_server_streaming => server_streaming: bool, with_reflection => reflection: bool, with_metadata => metadata: HashMap<String, String>, with_binary_metadata => binary_metadata: HashMap<String, Vec<u8>> });
with_optional_setters!(GrpcConfig { with_timeout_ms => timeout_ms: u64, with_connect_timeout_ms => connect_timeout_ms: u64, with_request_timeout_ms => request_timeout_ms: u64, with_idle_stream_timeout_ms => idle_stream_timeout_ms: u64, with_overall_timeout_ms => overall_timeout_ms: u64, with_initial_stream_window_size => initial_stream_window_size: u32, with_initial_connection_window_size => initial_connection_window_size: u32, with_concurrency_limit_per_connection => concurrency_limit_per_connection: usize, with_http2_keepalive_interval_ms => http2_keepalive_interval_ms: u64, with_http2_keepalive_timeout_ms => http2_keepalive_timeout_ms: u64, with_max_decoding_message_size => max_decoding_message_size: usize, with_max_encoding_message_size => max_encoding_message_size: usize, with_descriptor_set_bytes => descriptor_set_bytes: Vec<u8>, with_request => request: serde_json::Value, with_shared => shared: bool });
with_optional_string_setters!(GrpcConfig { with_consumer_id => consumer_id, with_descriptor_set_path => descriptor_set_path, with_service_name => service_name, with_method_name => method_name, with_bearer_token => bearer_token, with_api_key => api_key, with_api_key_name => api_key_name });
with_value_setters!(HttpConfig { with_tls => tls: TlsConfig, with_fire_and_forget => fire_and_forget: bool, with_pass_through_status => pass_through_status: bool, with_compression => compression: Compression, with_custom_headers => custom_headers: HashMap<String, String> });
with_optional_setters!(HttpConfig { with_request_timeout_ms => request_timeout_ms: u64, with_internal_buffer_size => internal_buffer_size: usize, with_batch_concurrency => batch_concurrency: usize, with_tcp_keepalive_ms => tcp_keepalive_ms: u64, with_pool_idle_timeout_ms => pool_idle_timeout_ms: u64, with_compression_enabled => compression_enabled: bool, with_compression_threshold_bytes => compression_threshold_bytes: usize, with_concurrency_limit => concurrency_limit: usize, with_forward_headers => forward_headers: Vec<String>, with_basic_auth => basic_auth: (String, String), with_shared => shared: bool });
with_optional_string_setters!(HttpConfig { with_message_id_header => message_id_header });
with_optional_string_setters!(WebSocketConfig { with_message_id_header => message_id_header });
with_optional_setters!(WebSocketConfig { with_routed_queue_capacity => routed_queue_capacity: usize, with_basic_auth => basic_auth: (String, String), with_max_connections => max_connections: usize });
with_value_setters!(WebSocketConfig { with_tls => tls: TlsConfig });

with_value_setters!(IbmTlsConfig { with_required => required: bool, with_accept_invalid_certs => accept_invalid_certs: bool });
with_optional_string_setters!(IbmTlsConfig { with_cipher_spec => cipher_spec, with_key_repository => key_repository, with_key_repository_password => key_repository_password });
with_value_setters!(IbmMqConfig { with_tls => tls: IbmTlsConfig, with_max_message_size => max_message_size: usize, with_wait_timeout_ms => wait_timeout_ms: i32, with_disable_status_inq => disable_status_inq: bool });
with_optional_setters!(IbmMqConfig { with_internal_buffer_size => internal_buffer_size: usize });
with_string_setters!(SwitchConfig { with_metadata_key => metadata_key });
with_value_setters!(SwitchConfig { with_cases => cases: HashMap<String, Endpoint>, with_when => when: Vec<SwitchCase> });
with_optional_setters!(SwitchConfig { with_default => default: Box<Endpoint> });
with_value_setters!(RequestForwardConfig { with_to => to: Box<Endpoint>, with_forward_to => forward_to: Box<Endpoint> });

with_value_setters!(PostgresCdcConfig { with_source_metadata => source_metadata: bool, with_create_slot => create_slot: bool, with_create_publication => create_publication: bool, with_publication_tables => publication_tables: Vec<String>, with_temporary_slot => temporary_slot: bool, with_status_interval_ms => status_interval_ms: u64, with_tls => tls: TlsConfig });
with_optional_string_setters!(PostgresCdcConfig { with_cursor_id => cursor_id });
with_value_setters!(SqlxConfig { with_delete_after_read => delete_after_read: bool, with_auto_create_table => auto_create_table: bool, with_bulk_copy => bulk_copy: bool, with_create_publication => create_publication: bool, with_lookup_result => lookup_result: LookupResult, with_tls => tls: TlsConfig });
with_optional_setters!(SqlxConfig { with_load_mode => load_mode: SqlLoadMode, with_polling_interval_ms => polling_interval_ms: u64, with_max_polling_interval_ms => max_polling_interval_ms: u64, with_max_connections => max_connections: u32, with_min_connections => min_connections: u32, with_acquire_timeout_ms => acquire_timeout_ms: u64, with_idle_timeout_ms => idle_timeout_ms: u64, with_max_lifetime_ms => max_lifetime_ms: u64, with_test_before_acquire => test_before_acquire: bool, with_shared => shared: bool });
with_optional_string_setters!(SqlxConfig { with_insert_query => insert_query, with_lookup_query => lookup_query, with_select_query => select_query, with_before_load => before_load, with_after_load => after_load, with_cursor_column => cursor_column, with_cursor_id => cursor_id, with_checkpoint_store => checkpoint_store, with_publication => publication, with_slot_name => slot_name });
with_optional_string_setters!(ClickHouseConfig { with_database => database, with_lookup_query => lookup_query, with_cursor_column => cursor_column, with_cursor_id => cursor_id, with_checkpoint_store => checkpoint_store, with_select_columns => select_columns });
with_value_setters!(ClickHouseConfig { with_lookup_result => lookup_result: LookupResult, with_async_insert => async_insert: bool, with_tls => tls: TlsConfig, with_compression => compression: Compression });
with_optional_setters!(ClickHouseConfig { with_columns => columns: std::collections::BTreeMap<String, String>, with_wait_for_async_insert => wait_for_async_insert: bool, with_polling_interval_ms => polling_interval_ms: u64, with_max_polling_interval_ms => max_polling_interval_ms: u64, with_request_timeout_ms => request_timeout_ms: u64, with_connect_timeout_ms => connect_timeout_ms: u64 });
with_optional_string_setters!(LookupMiddleware { with_into => into, with_payload => payload });
with_value_setters!(LookupMiddleware { with_metadata => metadata: HashMap<String, String>, with_concurrency => concurrency: usize });
with_optional_string_setters!(LookupEntry { with_payload => payload });
with_value_setters!(LookupEntry { with_metadata => metadata: HashMap<String, String> });
with_value_setters!(TlsConfig { with_required => required: bool, with_accept_invalid_certs => accept_invalid_certs: bool });
with_optional_string_setters!(TlsConfig { with_cert_password => cert_password });

impl DeduplicationMiddleware {
    /// Remembers each message id for `ttl_seconds`, in the default store.
    pub fn new(ttl_seconds: u64) -> Self {
        Self {
            store: None,
            sled_path: None,
            ttl_seconds,
            key: None,
            replay_response: false,
        }
    }
}

impl DeadLetterQueueMiddleware {
    /// Sends messages that failed on the way to the sink, or that the output's handler
    /// rejected permanently, to `endpoint`.
    pub fn new(endpoint: impl Into<Endpoint>) -> Self {
        Self {
            endpoint: endpoint.into(),
            handler_errors: true,
        }
    }

    /// Whether to dead-letter messages the output's handler rejects permanently; `false`
    /// leaves them to the route, which drops and counts them.
    pub fn with_handler_errors(mut self, handler_errors: bool) -> Self {
        self.handler_errors = handler_errors;
        self
    }
}

impl LookupMiddleware {
    /// Asks `from` about each message, e.g. `LookupMiddleware::new(db)` with a `SqlxConfig`.
    pub fn new(from: impl Into<Endpoint>) -> Self {
        Self {
            from: Some(from.into()),
            concurrency: default_lookup_concurrency(),
            ..Default::default()
        }
    }

    /// Adds a further lookup that runs in parallel with `from` and writes to its own `into`.
    pub fn with_entry(mut self, entry: LookupEntry) -> Self {
        self.entries.push(entry);
        self
    }
}

impl LookupEntry {
    /// Asks `from` about each message and writes the response to the payload path `into`.
    pub fn new(from: impl Into<Endpoint>, into: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            metadata: HashMap::new(),
            payload: None,
            into: into.into(),
        }
    }
}

impl ParallelMiddleware {
    /// Runs the middlewares above it on up to `max_in_flight` batches at once.
    pub fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight: Some(max_in_flight),
        }
    }
}

impl DelayMiddleware {
    pub fn new(delay_ms: u64) -> Self {
        Self { delay_ms }
    }
}

impl TimeoutMiddleware {
    pub fn new(timeout_ms: u64) -> Self {
        Self { timeout_ms }
    }
}

impl LimiterMiddleware {
    pub fn new(messages_per_second: f64) -> Self {
        Self {
            messages_per_second,
        }
    }
}

impl BufferMiddleware {
    pub fn new(max_messages: usize, max_delay_ms: u64) -> Self {
        Self {
            max_messages,
            max_delay_ms,
        }
    }
}

impl WeakJoinMiddleware {
    /// Joins `expected_count` messages that share the `group_by` metadata value.
    pub fn new(group_by: impl Into<String>, expected_count: usize, timeout_ms: u64) -> Self {
        Self {
            group_by: group_by.into(),
            expected_count,
            timeout_ms,
            branch_by: None,
            required: Vec::new(),
            on_timeout: WeakJoinTimeout::default(),
            ack: WeakJoinAck::default(),
        }
    }
}

impl DetailedMappingRule {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            default: None,
            required: false,
        }
    }
}

impl Default for PackMiddleware {
    fn default() -> Self {
        Self {
            format: PackFormat::default(),
            max_messages: default_pack_max_messages(),
            max_bytes: default_pack_max_bytes(),
            drop_message_id: false,
        }
    }
}

impl SequenceConfig {
    /// Drains `endpoints` one after another, in order.
    pub fn new(endpoints: Vec<Endpoint>) -> Self {
        Self {
            endpoints,
            cursor_id: None,
            checkpoint_store: None,
        }
    }
}

impl SwitchCase {
    /// Sends a message to `to` when `condition` holds.
    pub fn new(condition: impl Into<String>, to: Endpoint) -> Self {
        Self {
            condition: condition.into(),
            to,
        }
    }
}

impl RequestForwardConfig {
    /// Calls `to` and forwards its response to `forward_to`.
    pub fn new(to: Endpoint, forward_to: Endpoint) -> Self {
        Self {
            to: Box::new(to),
            forward_to: Box::new(forward_to),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_and_nested_mut_visit_the_same_endpoints() {
        let memory = |topic: &str| serde_json::json!({ "memory": { "topic": topic } });
        let configs = [
            serde_json::json!({
                "fanout": [memory("a"), memory("b")],
                "middlewares": [
                    { "dlq": { "endpoint": memory("dlq") } },
                    { "lookup": { "from": memory("f"), "into": "x",
                        "entries": [{ "from": memory("e"), "into": "y" }] } }
                ]
            }),
            serde_json::json!({ "switch": { "metadata_key": "k",
                "cases": { "x": memory("c") }, "default": memory("d") } }),
            serde_json::json!({ "request": { "to": memory("t"), "forward_to": memory("f") } }),
            serde_json::json!({ "sequence": { "endpoints": [memory("a"), memory("b")] } }),
            serde_json::json!({ "reader": memory("r") }),
            serde_json::json!({ "http": { "url": "http://h", "stream_response_to": memory("s") } }),
            serde_json::json!({ "http_bulk": { "url": "http://h", "query": { "path": "/q", "request": "r",
                "stream_to": memory("s"), "cancel_from": memory("c") } } }),
            serde_json::json!({ "openai_chat": { "model": "m",
                "stream_to": memory("s"), "cancel_from": memory("c") } }),
            serde_json::json!({ "llm_agent": { "model": "m",
                "tools": [{ "name": "t", "endpoint": memory("t") }] } }),
        ];
        for config in configs {
            let mut endpoint: Endpoint = serde_json::from_value(config.clone()).unwrap();
            let shared: Vec<*const Endpoint> = endpoint
                .nested()
                .into_iter()
                .map(std::ptr::from_ref)
                .collect();
            let mutable: Vec<*const Endpoint> = endpoint
                .nested_mut()
                .into_iter()
                .map(|nested| std::ptr::from_ref(nested))
                .collect();
            assert!(!shared.is_empty(), "{config}");
            assert_eq!(shared, mutable, "{config}");
        }
    }

    #[test]
    fn endpoint_names_match_their_config_keys() {
        let named = [
            (EndpointType::Aws(AwsConfig::new()), "aws"),
            (EndpointType::Kafka(KafkaConfig::new("k:9092")), "kafka"),
            (EndpointType::Nats(NatsConfig::new("nats://n")), "nats"),
            (EndpointType::File(FileConfig::new("f.jsonl")), "file"),
            (
                EndpointType::DirSpool(DirSpoolConfig::new("spool")),
                "dir_spool",
            ),
            (
                EndpointType::ObjectStore(ObjectStoreConfig::new("s3://b")),
                "object_store",
            ),
            (EndpointType::Ref("other".into()), "ref"),
            (EndpointType::Memory(MemoryConfig::new("t", None)), "memory"),
            (EndpointType::Sled(SledConfig::new("db")), "sled"),
            (EndpointType::Amqp(AmqpConfig::new("amqp://a")), "amqp"),
            (
                EndpointType::MongoDb(MongoDbConfig::new("mongodb://m", "db")),
                "mongodb",
            ),
            (EndpointType::Mqtt(MqttConfig::new("mqtt://m")), "mqtt"),
            (EndpointType::Http(HttpConfig::new("http://h")), "http"),
            (
                EndpointType::WebSocket(WebSocketConfig::new("ws://w")),
                "websocket",
            ),
            (
                EndpointType::IbmMq(IbmMqConfig::new("h(1414)", "QM1", "CH")),
                "ibmmq",
            ),
            (EndpointType::ZeroMq(ZeroMqConfig::new("tcp://z")), "zeromq"),
            (
                EndpointType::RedisStreams(RedisStreamsConfig::new("redis://r")),
                "redis_streams",
            ),
            (EndpointType::Grpc(GrpcConfig::new("http://g")), "grpc"),
            (
                EndpointType::Sqlx(SqlxConfig::new("sqlite::memory:", "t")),
                "sqlx",
            ),
            (
                EndpointType::ClickHouse(ClickHouseConfig::new("http://c", "t")),
                "clickhouse",
            ),
            (
                EndpointType::PostgresCdc(PostgresCdcConfig::new("postgres://p", "pub")),
                "postgres_cdc",
            ),
            (EndpointType::Fanout(Vec::new()), "fanout"),
            (
                EndpointType::StreamBuffer(StreamBufferConfig::new("s")),
                "stream_buffer",
            ),
            (
                EndpointType::Reader(Box::new(Endpoint::new(EndpointType::Null))),
                "reader",
            ),
            (
                EndpointType::Custom {
                    name: "x".into(),
                    config: serde_json::Value::Null,
                },
                "custom",
            ),
            (EndpointType::Null, "null"),
        ];
        let core = [
            "file",
            "dir_spool",
            "ref",
            "memory",
            "fanout",
            "stream_buffer",
            "reader",
            "custom",
            "null",
        ];
        for (endpoint, name) in named {
            assert_eq!(endpoint.name(), name);
            assert_eq!(endpoint.is_core(), core.contains(&name), "{name}");
        }
    }

    #[test]
    fn route_options_refuse_a_zero_in_any_sizing_field() {
        let valid = RouteOptions::default();
        assert!(valid.validate().is_ok());
        for (options, field) in [
            (valid.clone().with_concurrency(0), "concurrency"),
            (valid.clone().with_batch_size(0), "batch_size"),
            (
                valid.clone().with_commit_concurrency_limit(0),
                "commit_concurrency_limit",
            ),
        ] {
            let error = options.validate().unwrap_err().to_string();
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn route_options_refuse_values_that_cannot_run_and_warn_on_a_large_product() {
        let valid = RouteOptions::default();
        let mut no_reconnect_pause = valid.clone();
        no_reconnect_pause.reconnect_interval_ms = 0;
        let mut no_startup_time = valid.clone();
        no_startup_time.startup_timeout_ms = 0;
        for (options, field) in [
            (valid.clone().with_batch_size(1_000_000_000), "batch_size"),
            (valid.clone().with_concurrency(10_000_000), "concurrency"),
            (no_reconnect_pause, "reconnect_interval_ms"),
            (no_startup_time, "startup_timeout_ms"),
        ] {
            let error = options.validate().unwrap_err().to_string();
            assert!(error.contains(field), "{error}");
        }

        let large_batch = valid.clone().with_batch_size(10_000_000);
        assert!(large_batch.validate().is_ok());
        assert!(large_batch.in_flight_warning().is_none());
        let many_workers = valid.clone().with_concurrency(16_384);
        assert!(many_workers.validate().is_ok());
        assert!(many_workers.in_flight_warning().is_none());
        let both = large_batch.with_concurrency(16);
        assert!(both.validate().is_ok());
        assert!(both.in_flight_warning().unwrap().contains("330000000"));
    }

    #[test]
    fn a_memory_topic_becomes_a_url_and_nacks_are_on_for_every_transport() {
        let plain = MemoryConfig::new("orders", Some(4));
        assert_eq!(plain.get_transport_identifier().unwrap(), "memory://orders");
        assert!(!plain.is_ipc_transport());
        assert!(plain.enable_nack);

        for url in ["ipc:///tmp/a.sock", "unix:///tmp/a.sock", "pipe://a"] {
            let config = MemoryConfig::new_with_url(url, None);
            assert_eq!(config.get_transport_identifier().unwrap(), url);
            assert!(config.is_ipc_transport(), "{url}");
            assert!(config.enable_nack, "{url}");
            let off = config.with_enable_nack(false);
            assert!(off.enable_nack_overridden);
            assert!(!off.with_smart_defaults().enable_nack, "{url}");
        }

        let parse = |json| serde_json::from_value::<MemoryConfig>(json).unwrap();
        assert!(parse(serde_json::json!({"topic": "a"})).enable_nack);
        assert!(!parse(serde_json::json!({"topic": "a", "enable_nack": false})).enable_nack);

        let mut url_only = MemoryConfig::new_with_url("ipc://b", None);
        url_only.topic.clear();
        assert_eq!(url_only.get_transport_identifier().unwrap(), "ipc://b");

        let empty = MemoryConfig::new("", None);
        assert!(empty.get_transport_identifier().is_err());
        assert!(!empty.is_ipc_transport());
    }

    #[test]
    fn tls_settings_decide_the_url_scheme_and_what_counts_as_configured() {
        let off = TlsConfig::new();
        assert_eq!(off.normalize_url("host:80"), "http://host:80");
        assert_eq!(off.normalize_url("HTTPS://host"), "HTTPS://host");
        assert_eq!(off.normalize_url("Http://host"), "Http://host");
        assert!(!off.is_tls_client_configured());

        let ca = TlsConfig::new().with_ca_file("ca.pem");
        assert_eq!(ca.normalize_url("host"), "https://host");
        assert!(ca.is_tls_client_configured());
        assert!(!ca.is_mtls_client_configured());

        let mtls = TlsConfig::new()
            .with_client_cert("c.pem", "k.pem")
            .with_insecure(true);
        assert!(mtls.is_mtls_client_configured());
        assert!(mtls.is_tls_server_configured());
        assert!(mtls.accept_invalid_certs);

        // A certificate pair alone is enough for a client, even with `required` off.
        let pair_only = mtls.with_required(false);
        assert!(pair_only.is_tls_client_configured());
        assert!(!pair_only.is_mtls_client_configured());
    }

    #[test]
    fn the_deprecated_mongo_change_stream_flag_yields_to_consume() {
        let config = MongoDbConfig::new("mongodb://m", "db").with_collection("c");
        assert_eq!(config.resolved_consume(), MongoConsume::default());
        let stream = config.with_change_stream(true);
        assert_eq!(stream.resolved_consume(), MongoConsume::CaptureNew);
        let explicit = stream.with_consume(MongoConsume::default());
        assert_eq!(explicit.resolved_consume(), MongoConsume::default());
    }

    #[test]
    fn http_compression_enabled_means_gzip_unless_a_codec_is_named() {
        let plain = HttpConfig::new("http://h");
        assert_eq!(plain.publisher_compression(), Compression::None);
        assert!(!plain.consumer_compression_enabled());
        assert!(plain.inline_response_fast_path_enabled());

        let enabled = plain.with_compression_enabled(true);
        assert_eq!(enabled.publisher_compression(), Compression::Gzip);
        assert!(enabled.consumer_compression_enabled());

        let named = enabled
            .with_compression(Compression::Zstd)
            .with_inline_response_fast_path(false);
        assert_eq!(named.publisher_compression(), Compression::Zstd);
        assert!(!named.inline_response_fast_path_enabled());
    }

    #[test]
    fn sink_naming_resolves_auto_per_sink_and_folds_in_idempotency() {
        let file = FileConfig::new("out.jsonl");
        assert_eq!(file.resolved_name_by(true), NameBy::WriteTime);
        let file = file.with_name_by(NameBy::SourcePosition);
        assert_eq!(file.resolved_name_by(false), NameBy::SourcePosition);

        let store = ObjectStoreConfig::new("s3://bucket");
        assert_eq!(store.resolved_name_by(true), NameBy::SourcePosition);
        assert_eq!(store.resolved_name_by(false), NameBy::WriteTime);
        assert!(store.date_partition_enabled(NameBy::WriteTime));
        assert!(!store.date_partition_enabled(NameBy::SourcePosition));
        let flat = store
            .with_date_partition(false)
            .with_checkpoint("file://c", "id");
        assert!(!flat.date_partition_enabled(NameBy::WriteTime));
        assert_eq!(flat.cursor_id.as_deref(), Some("id"));
    }

    #[test]
    fn spool_suffixes_drop_the_dot_and_an_empty_sidecar_extension_disables_it() {
        let mut spool = DirSpoolConfig::new("spool");
        spool.payload_extension = ".bin".into();
        spool.metadata_extension = ".json".into();
        assert_eq!(spool.payload_suffix(), "bin");
        assert_eq!(spool.metadata_suffix(), Some("json"));
        spool.metadata_extension.clear();
        assert_eq!(spool.metadata_suffix(), None);
    }

    #[test]
    fn kafka_options_accumulate_and_credentials_set_both_halves() {
        let kafka = KafkaConfig::new("k:9092")
            .with_topic("t")
            .with_group_id("g")
            .with_credentials("u", "p")
            .with_producer_option("acks", "all")
            .with_producer_option("linger.ms", "1")
            .with_consumer_option("fetch.min.bytes", "1");
        assert_eq!(kafka.producer_options.as_ref().map(Vec::len), Some(2));
        assert_eq!(kafka.consumer_options.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            (kafka.username.as_deref(), kafka.password.as_deref()),
            (Some("u"), Some("p"))
        );

        let aws = AwsConfig::new()
            .with_queue_url("q")
            .with_topic_arn("arn")
            .with_region("eu-central-1")
            .with_endpoint_url("http://localhost:4566")
            .with_credentials("ak", "sk");
        assert_eq!(aws.queue_url.as_deref(), Some("q"));
        assert_eq!(aws.topic_arn.as_deref(), Some("arn"));
        assert_eq!(aws.region.as_deref(), Some("eu-central-1"));
        assert_eq!(
            (aws.access_key.as_deref(), aws.secret_key.as_deref()),
            (Some("ak"), Some("sk"))
        );
    }

    #[test]
    fn a_new_postgres_cdc_config_creates_its_slot_and_does_not_backfill() {
        let cdc = PostgresCdcConfig::new("postgres://p", "pub");
        assert!(cdc.create_slot);
        assert_eq!(cdc.slot_name, default_pg_cdc_slot());
        assert_eq!(cdc.resolved_consume(), PostgresConsume::default());
        let cdc = cdc.with_slot("s1").with_checkpoint_store("file://c");
        assert_eq!(cdc.slot_name, "s1");
        assert_eq!(cdc.checkpoint_store.as_deref(), Some("file://c"));
    }
}
