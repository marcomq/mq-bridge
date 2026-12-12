# mq-bridge Project Context

> **Looking for what middleware or structural endpoints exist, and how to configure them?**
> [REFERENCE.md](docs/REFERENCE.md) is the complete, authoritative list — every middleware
> (`retry`, `dlq`, `transform`, `id`, `filter`, `deduplication`, `weak_join`, `buffer`, `limiter`, `delay`,
> `cookie_jar`, `metadata`, `encryption`, `compression`, `pack`, `unpack`, `timeout`, `metrics`, `otel`, `lookup`, `aggregate`, `random_panic`, `custom`) and every
> structural endpoint (`ref`,
> `fanout`, `switch`, `sequence`, `request`, `response`, `reader`, `static`, `stream_buffer`, `null`,
> `custom`), each with its fields, defaults, and a working YAML example. Do not infer these
> from the enum definitions in `models.rs`; the reference records the behaviour and the
> spelling traps too. Every snippet in it is parsed by `tests/reference_docs_test.rs`.

## Project Overview

`mq-bridge` is an asynchronous Rust library that moves messages and data between brokers, databases, object storage, files and HTTP. What it can do, and where each capability is documented, is in [llms.txt](llms.txt) and the README's "Capabilities at a glance" table; this file covers how to work on the engine. The app in `apps/mq-bridge-app` has its own [AGENTS.md](apps/mq-bridge-app/AGENTS.md).

Source layout (module tree), consumer vs subscriber, error types, common patterns and performance notes: [ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Key Concepts

1. **Route**: A named data pipeline that defines a flow from one `input` endpoint to one `output` endpoint
2. **Endpoint**: A source (consumer) or sink (publisher) for messages - supports Kafka, NATS, AMQP, MQTT, MongoDB, ZeroMQ, HTTP, Files, and in-memory channels
3. **Top-Level API**: A set of functions in the `mq_bridge` root for managing routes and publishers (e.g., `get_route`, `stop_route`, `get_publisher`).
4. **Middleware**: Components that intercept and process messages (retries, DLQ, deduplication, metrics)
5. **Handler**: Programmatic components for business logic (CommandHandler for 1-to-1 transformations, EventHandler for terminal consumption, ThreadedHandler for blocking `&mut` handlers such as local inference: emit many per input, cancel by correlation id)
6. **CanonicalMessage**: The unified message format used throughout the system
7. **Request-Reply**: Native support for synchronous request-reply pattern on NATS, MongoDB, and Memory endpoints

Business logic is written against `CanonicalMessage`; transports are swapped via configuration. Optional dependencies sit behind Cargo features.

## Route Execution

- **Sequential** (`concurrency: 1`): One send at a time in source order; the next batch is read while it runs
- **Concurrent** (`concurrency > 1`): Worker pool with configurable concurrency

Routes handle graceful shutdown via `shutdown_rx` channel. The `select!` macro cancels `receive_batch()` futures when shutdown is received.

## Testing

- **Unit tests**: In each module
- **Integration tests**: `tests/integration/` - require Docker services (Compose files in `tests/integration/docker-compose/`)
- **Delivery contract**: `mq_bridge::test_utils::contract` is the check catalog, shared with plugins. `tests/integration/contract.rs` applies it to each broker's row in [DELIVERY.md](docs/DELIVERY.md) (nack redelivers, a dead consumer's messages come back, `message_id` stability, order, a refusing sink). A new broker endpoint adds a `test_<broker>_contract` calling `check(compose, Contract::new(..))`; `scripts/contract.sh` runs them one broker at a time
- **Performance tests**: `tests/performance_pipeline.rs` and `benches/performance_bench.rs`
- **Memory tests**: `tests/memory_test.rs` - no external dependencies

## Configuration

Routes are defined via YAML files, JSON files, or environment variables (prefix: `MQB__`, separator: `__`). The grammar and examples are in [CONFIGURATION.md](docs/CONFIGURATION.md).

## When Making Changes

1. **New endpoint**: Add to `endpoints.rs` factory functions, implement `MessageConsumer`/`MessagePublisher` traits
2. **New middleware**: Add to `middleware.rs`, implement middleware wrapper types
3. **Configuration changes**: Update `models.rs` with new config structs, add to `EndpointType`/`Middleware` enums
4. **Tests**: Add integration tests in `tests/integration/`, update Docker Compose if needed; a broker source also gets a contract test in `tests/integration/contract.rs`
5. **Documentation**: Update README.md and add doc comments; when middleware or endpoint behaviour changes, also check the book's hand-written pages in `docs/book/cookbook` and `operations`

## Performance Is Not Traded Silently

Never add a change that makes a hot path slower (anything that runs per message, request or batch) without the maintainer's explicit approval for that change. This includes bug fixes, review findings, status and metrics. Before asking:

1. Estimage or measure the cost, under contention from several threads too. Locks, shared atomics or reference counts, allocations and clock reads per message are the usual suspects.
2. Compare alternatives, including one that costs the hot path nothing: an approximate or delayed result, work moved to the reader or the slow path, or not doing it at all.
3. Report the numbers with a recommendation if the drop may be 5% or more, and wait for the approval.

Diagnostics may be imprecise or late; throughput and latency come first.

## Dependencies

Dependencies and the feature that gates each optional one are in `Cargo.toml`, with comments explaining the non-obvious choices. The default features are `config` (configurations, endpoints and middlewares; every feature that adds to them turns it on), `file` and `dir-spool`. Without `config`, only the core is left: `Route`, `Endpoint`, `EndpointType` and `Middleware` (in `models.rs`) are core, but there an endpoint or middleware is only `custom` (a name and its JSON, served by a registered factory or a plugin), `ref` or `null`. The typed variants are `#[cfg(feature = "config")]` in those enums, the only feature gates inside a core type. No core file may use `endpoints`, `middleware` or the config structs (`models/configs.rs`). Put such code in a file that is off without `config`, such as `route/config/` or `publisher/config.rs`; where the core needs a typed step, a module pair supplies it (`route/config/connect.rs` and `route/untyped.rs`, `endpoints.rs` and `models/untyped.rs`). `scripts/ci/core-manifest.txt` lists the files and crates of the core, and CI fails if they change: if that's intended, run `scripts/ci/core_manifest.py --update`. An endpoint whose feature is off is served by a registered factory of the same name if there is one (see `plugins/full`).
