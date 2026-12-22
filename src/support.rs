//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Cross-cutting support utilities used across endpoints and middleware:
//! cryptographic primitives, payload (de)compression, `${...}` string
//! interpolation, the shared connection registry, the configuration schema a
//! custom endpoint declares about itself, and the endpoint-plugin C ABI.

pub mod base64_engine;
pub mod change_op;
#[cfg(any(feature = "sqlite", feature = "sqlx", feature = "mongodb"))]
pub(crate) mod claim;
#[cfg(feature = "compression")]
pub(crate) mod compression;
#[cfg(any(feature = "compression", feature = "http", feature = "http-bulk"))]
pub(crate) mod compression_pool;
pub mod config_schema;
pub mod connection_registry;
#[cfg(feature = "encryption")]
pub mod crypto;
#[cfg(any(feature = "encryption", feature = "file"))]
pub(crate) mod crypto_envelope;
#[cfg(any(feature = "clickhouse", feature = "sqlite", feature = "sqlx"))]
pub(crate) mod cursor_batch;
#[cfg(any(feature = "config", feature = "plugin-host"))]
pub(crate) mod deferred_commit;
pub mod http_status;
pub mod interpolation;
#[cfg(any(feature = "grpc", feature = "websocket"))]
pub(crate) mod io_runtimes;
pub(crate) mod json_schema;
#[cfg(feature = "file")]
pub(crate) mod local_staging;
#[cfg(any(feature = "config", feature = "plugin-host"))]
pub(crate) mod lookup_answer;
#[cfg(any(
    feature = "sqlite",
    feature = "sqlx",
    feature = "clickhouse",
    feature = "mongodb"
))]
pub(crate) mod lookup_batch;
#[cfg(any(feature = "kafka", feature = "postgres-cdc"))]
pub(crate) mod nack_latch;
pub mod ndjson;
#[cfg(feature = "rustls-native-certs")]
pub(crate) mod os_roots;
#[cfg(feature = "config")]
pub(crate) mod pack;
#[cfg(feature = "config")]
pub(crate) mod parallel;
#[cfg(feature = "parquet")]
pub(crate) mod parquet;
/// The stable C ABI shared with dynamically loaded endpoint plugins.
#[cfg(feature = "plugin-host")]
pub mod plugin_abi;
pub mod poll_job;
#[doc(hidden)]
pub mod probe;
#[cfg(feature = "url")]
pub(crate) mod redact;
pub(crate) mod send_limit;
pub mod source_ranges;
#[cfg(any(feature = "http", feature = "http-bulk"))]
pub(crate) mod sse;
pub mod stream_batch;
#[cfg(any(
    feature = "http",
    feature = "websocket",
    feature = "nats",
    feature = "mqtt",
    feature = "http-bulk",
    feature = "clickhouse"
))]
// An mqtt-only build uses just the root store.
#[cfg_attr(
    not(any(
        feature = "http",
        feature = "websocket",
        feature = "nats",
        feature = "http-bulk",
        feature = "clickhouse"
    )),
    allow(dead_code)
)]
pub(crate) mod tls;
#[cfg(any(
    feature = "amqp",
    feature = "mqtt",
    feature = "nats",
    feature = "mongodb",
    feature = "redis-streams",
    feature = "sqlite",
    feature = "sqlx",
    feature = "clickhouse",
    feature = "http-bulk",
    feature = "kafka",
    feature = "ibm-mq",
    feature = "ibm-mq-static",
    feature = "postgres-cdc",
    feature = "http",
    feature = "websocket",
    feature = "grpc",
    test
))]
// Not every single-feature build calls every check.
#[allow(dead_code)]
pub(crate) mod tls_check;
