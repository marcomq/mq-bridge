<p align="center">
  <img src="apps/mq-bridge-app/crates/desktop/icons/icon.png" alt="mq-bridge" width="128" height="128">
</p>
<h1 align="center">mqb · mq-bridge</h1>
<p align="center"><em>crossing streams · library</em></p>

<p align="center">
<strong>One fast, lean Rust engine to move and reshape data between brokers, databases, files and HTTP. Try it in the CLI, ship it in your Rust, Python or Node.js service.</strong>
</p>

[![Crates.io](https://img.shields.io/crates/v/mq-bridge.svg)](https://crates.io/crates/mq-bridge)
[![Docs.rs](https://docs.rs/mq-bridge/badge.svg)](https://docs.rs/mq-bridge)
[![Book](https://img.shields.io/badge/docs-book-orange)](https://marcomq.github.io/mq-bridge/)
[![CI](https://github.com/marcomq/mq-bridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/marcomq/mq-bridge/actions/workflows/ci.yml)
[![Benchmark](https://github.com/marcomq/mq-bridge/actions/workflows/benchmark.yml/badge.svg)](https://marcomq.github.io/mq-bridge/dev/bench/)
![Linux](https://img.shields.io/badge/Linux-supported-green?logo=linux)
![Windows](https://img.shields.io/badge/Windows-supported-green?logo=windows)
![macOS](https://img.shields.io/badge/macOS-supported-green?logo=apple)
[![Supply chain](https://img.shields.io/badge/supply%20chain-cargo--deny-blue)](deny.toml)
[![Security](https://img.shields.io/badge/security-advisory%20analysis-brightgreen)](SECURITY.md)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

<p align="center">
🖥️ <a href="apps/mq-bridge-app">mq-bridge-app</a> ·
📊 <a href="apps/mq-bridge-app/benches/etl/README.md">ETL benchmarks</a> ·
🏗️ <a href="docs/ARCHITECTURE.md">Architecture</a> ·
⚙️ <a href="docs/CONFIGURATION.md">Config</a> ·
📚 <a href="docs/REFERENCE.md">Middleware &amp; endpoint reference</a>
</p>

<p align="center">
  <img src="https://raw.githubusercontent.com/marcomq/mq-bridge/main/docs/assets/copy-demo.png"
       alt="mqb copy: a CSV file to S3 as zstd-compressed Parquet, a filtered Postgres table to NATS, and a ClickHouse table to Kafka — 1,000,000 rows each, one command per line" width="900">
</p>

## What is mq-bridge?

`mq-bridge` is an asynchronous Rust library that moves messages and data between systems: Kafka, NATS, RabbitMQ, MQTT, MongoDB, PostgreSQL/MySQL/SQLite, Postgres CDC, ClickHouse, Redis Streams, HTTP, WebSocket, gRPC, ZeroMQ, AWS SQS/SNS, IBM MQ, cloud object storage, files, and in-memory channels. Every endpoint sits behind the same batch-shaped `receive_batch` / `send_batch` traits, so any source can feed any sink.

Version 2.0 is built around three goals:

*   **A minimal core.** Without features, the core is routes, batching, acks and commits on Tokio and serde: 64 lightweight crates in the whole dependency tree, a list CI checks on every pull request ([core manifest](scripts/ci/core-manifest.txt)). Every connector, format and middleware sits behind its own Cargo feature.
*   **Maximum throughput, learned from DuckDB and Apache Arrow.** Records stay bytes and are parsed late, or not at all. Typed CSV, Parquet and Postgres data travel as column blocks in Arrow IPC instead of one message per row, buffers are reused, and large batches decode on all cores. On CSV → JSONL, mq-bridge reaches 6.9M rows/s, about 1.7x DuckDB on the same file with ~19x less memory, and a typing `transform` runs ~36x faster than Redpanda Connect ([benchmarks](#benchmarks)). Python sinks can take the same Arrow blocks straight into Polars or pandas.
*   **Connectors as plugins, loaded at runtime.** An application built with only the `plugin` feature compiles none of the connectors. A prebuilt plugin such as `libmq_bridge_full` adds them when the process starts, under the same names, so the same YAML runs either way, while build time and binary size stay those of the lean core ([all built-in endpoints as one plugin](https://marcomq.github.io/mq-bridge/engine/plugins.html#all-built-in-endpoints-as-one-plugin); [minimal example with Kafka and MongoDB](https://marcomq.github.io/mq-bridge/tutorials/plugin-host.html), with `plugin-host`: 68 crates, a clean release build in 11 s).

A **route** connects one input to one output and shapes the data on the way: transform, filter, switch, fan out, enrich, retry, rate-limit, deduplicate, or answer a request, all by configuration. Structural endpoints such as `switch`, `fanout` and `sequence` nest freely inside a route, and wrong delivery combinations fail when the route starts, not in production. Where configuration isn't enough, you add a handler in Rust, Python or Node.js. Batching, ack/nack, commit ordering and broker I/O stay in the Tokio-based core, so your code works with plain `CanonicalMessage`s and doesn't handle Kafka offsets or AMQP nacks.

**Try it in the CLI, ship it in your service:** [`mq-bridge-app`](apps/mq-bridge-app) runs a route from the command line (`mqb`), as a server, desktop app or MCP server; the same config runs as a library inside your Rust, Python or Node.js service when you need lower latency or want the pipeline in your production code. No daemon or platform to operate.

**Bridge between ecosystems:** two plugins add over 100 more inputs and outputs: Redpanda Connect's components and faucet's connectors. They run in the same process, so one route can read with one framework, process with a second and write with a third, under one ack chain and with mq-bridge's retry, DLQ and deduplication around all of it. See [Combine ecosystems in one route](#combine-ecosystems-in-one-route).

## Use cases

| Problem | Guide with a runnable example |
| :--- | :--- |
| A RAG or semantic-search index drifts from its Postgres source | [Keep a vector index in sync with Postgres: CDC → embeddings → Qdrant](https://marcomq.github.io/mq-bridge/use-cases/sync-postgres-to-qdrant.html) |
| Search results show what MongoDB no longer has | [Keep a search index in sync with MongoDB: change stream → Meilisearch](https://marcomq.github.io/mq-bridge/use-cases/sync-mongodb-to-meilisearch.html) |
| The warehouse is a day behind and misses every change in between | [Stream Postgres changes into a warehouse: CDC → Bloblang → Snowflake](https://marcomq.github.io/mq-bridge/use-cases/cdc-to-warehouse.html) |
| Free-text messages need routing by what they say | [Classify and route messages with an LLM](https://marcomq.github.io/mq-bridge/use-cases/llm-ticket-triage.html) |
| Events need a database record and per-key totals to act on | [Enrich events and add per-key totals in Postgres](https://marcomq.github.io/mq-bridge/use-cases/enrich-and-aggregate-orders.html) |
| A service must update its database and publish an event atomically | [Transactional outbox with Postgres and Kafka](https://marcomq.github.io/mq-bridge/use-cases/transactional-outbox-postgres-kafka.html) |
| Tests for Kafka, NATS or RabbitMQ consumers need a running broker | [Test message handlers without a broker](https://marcomq.github.io/mq-bridge/use-cases/test-without-a-broker.html) |

## Quick Start

Install the library for your language:

| Language | Package | Install |
| :--- | :--- | :--- |
| Rust | [`mq-bridge`](https://crates.io/crates/mq-bridge) | `cargo add mq-bridge --features kafka,nats,yaml` |
| Python | [`mq-bridge`](bindings/python/README.md) ([PyPI](https://pypi.org/project/mq-bridge/)) | `pip install mq-bridge` |
| Node.js | [`mq-bridge`](bindings/node/README.md) ([npm](https://www.npmjs.com/package/mq-bridge)) | `npm install mq-bridge` |
| C / C++ | [`mq_bridge.h`](bindings/c/README.md) | `cargo build --release -p mq-bridge-c` (build from source) |
| Nim | [`mq_bridge`](bindings/nim/README.md) | `nimble install` in `bindings/nim`, plus the C library |

Describe a route — here Kafka → NATS with retries — in `routes.yaml`:

```yaml
kafka_to_nats:
  input:
    kafka: { url: "localhost:9092", topic: "orders", group_id: "bridge" }
  output:
    middlewares:
      - retry: { max_attempts: 5 }
    nats: { url: "nats://localhost:4222", subject: "orders.processed" }
```

Run it:

```python
from mq_bridge import Route
Route.from_file("routes.yaml", "kafka_to_nats").run()  # blocks; use start() to keep going
```

```js
import { Route } from "mq-bridge";
Route.fromFile("routes.yaml", "kafka_to_nats").start();
```

```rust
mq_bridge::deploy_file("routes.yaml").await?; // every route in the file, in the background
```

Attach a handler (`with_handler` / `withHandler`) when you need business logic in between. **No code at all?** [`mq-bridge-app`](apps/mq-bridge-app) runs the same engine from the command line or a desktop UI:

```bash
mqb copy 'kafka://localhost:9092?topic=orders' 'nats://localhost:4222?subject=orders.processed'
```


## Capabilities at a glance

Every row works from the Rust crate, the Python and Node.js packages, and the zero-code app; the Cargo feature is only needed when you build the Rust crate yourself. The linked [book](https://marcomq.github.io/mq-bridge/) documents the library as well as the app.

| Capability | How (endpoint / middleware · Cargo feature) | Docs |
| :--- | :--- | :--- |
| **Message brokers**: Kafka, NATS (JetStream), RabbitMQ (AMQP), MQTT, Redis Streams, AWS SQS/SNS, IBM MQ, ZeroMQ | `kafka`, `nats`, `amqp`, `mqtt`, `redis_streams`, `aws`, `ibmmq`, `zeromq` endpoints · features `kafka`, `nats`, `amqp`, `mqtt`, `redis-streams`, `aws`, `ibm-mq`, `zeromq` | [Connectors](https://marcomq.github.io/mq-bridge/connectors/index.html) |
| **Change Data Capture (CDC)**: stream Postgres or MongoDB changes to Kafka, files, a warehouse, … | `postgres_cdc` (logical replication, `pgoutput`) · `postgres-cdc`; `mongodb` with `consume: capture_all` / `capture_new` (change streams) · `mongodb` | [Postgres CDC tutorial](https://marcomq.github.io/mq-bridge/tutorials/postgres-cdc.html) · [MongoDB](https://marcomq.github.io/mq-bridge/connectors/mongodb.html) |
| **SQL databases**: PostgreSQL, MySQL, MariaDB, SQLite as source (cursor polling) or sink (insert / upsert) | `sqlx` endpoint · `sqlx` (`sqlite` for SQLite only) | [PostgreSQL / MySQL / SQLite](https://marcomq.github.io/mq-bridge/connectors/postgres.html) · [Upserts](https://marcomq.github.io/mq-bridge/cookbook/upserts.html) |
| **MongoDB** as source or sink | `mongodb` endpoint · `mongodb` | [MongoDB](https://marcomq.github.io/mq-bridge/connectors/mongodb.html) |
| **ClickHouse** bulk insert and resumable reads | `clickhouse` endpoint · `clickhouse` | [ClickHouse](https://marcomq.github.io/mq-bridge/connectors/clickhouse.html) |
| **Search engines** and other bulk document APIs (Meilisearch, Typesense, Elasticsearch, Qdrant, PostgREST / Supabase) | `http_bulk` endpoint · `http-bulk` | [HTTP bulk](https://marcomq.github.io/mq-bridge/connectors/http-bulk.html) |
| **LLMs and embeddings** over an OpenAI-compatible API (OpenAI, Ollama, vLLM, …): classify, summarise or embed each message; agents whose provider calls MCP servers (OpenAI, Anthropic), or that mq-bridge runs with endpoints and local or remote MCP servers as tools | `openai_chat`, `openai_embeddings`, `llm_hosted_agent` endpoints · `http-bulk`; `llm_agent` · `llm-agent` | [OpenAI-compatible APIs](https://marcomq.github.io/mq-bridge/connectors/openai.html) · [LLM cookbook](https://marcomq.github.io/mq-bridge/cookbook/llm.html) |
| **Object storage**: S3 (and S3-compatible, e.g. R2), GCS, Azure Blob, or a local directory, as **Parquet**, **JSONL** or **CSV** | `object_store` endpoint with `format: parquet \| raw \| json \| csv` · `object-store`, `parquet` | [Object storage](https://marcomq.github.io/mq-bridge/connectors/object-store.html) |
| **Files**: CSV and JSONL, read and write | `file` endpoint · built in | [File](https://marcomq.github.io/mq-bridge/connectors/file.html) |
| **Analytics / warehouses**: Snowflake, BigQuery, Databricks / Spark, Athena / Trino, DuckDB **via Parquet on S3/GCS/Azure**. These are not native connectors: mq-bridge writes the Parquet files, the warehouse loads or queries them | `object_store` with `format: parquet` · `parquet` | [Snowflake](https://marcomq.github.io/mq-bridge/cookbook/snowflake.html) · [BigQuery](https://marcomq.github.io/mq-bridge/cookbook/bigquery.html) · [Databricks / Spark](https://marcomq.github.io/mq-bridge/cookbook/databricks.html) · [Athena / Trino](https://marcomq.github.io/mq-bridge/cookbook/athena.html) · [DuckDB](https://marcomq.github.io/mq-bridge/cookbook/duckdb.html) |
| **HTTP, gRPC, WebSocket** as server or client, including request/reply | `http`, `grpc`, `websocket` endpoints · `http`, `grpc`, `websocket` | [HTTP](https://marcomq.github.io/mq-bridge/connectors/http.html) · [gRPC](https://marcomq.github.io/mq-bridge/connectors/grpc.html) · [Request / reply](https://marcomq.github.io/mq-bridge/tutorials/request-reply.html) |
| **Schema validation and type coercion** (JSON Schema subset, field mapping) | `transform` middleware · built in | [Transform & schema mapping](https://marcomq.github.io/mq-bridge/cookbook/transform.html) |
| **Reliability**: retries, dead-letter queue, deduplication, rate limiting | `retry`, `dlq`, `deduplication`, `limiter` middleware · `dedup` for deduplication | [Middleware reference](docs/REFERENCE.md) · [Delivery guarantees](docs/DELIVERY.md) |
| **Broker-free tests**: run a route or handler against in-memory channels, no Docker | `memory` endpoint · built in | [Embed the library](https://marcomq.github.io/mq-bridge/tutorials/embedding.html) |
| **ETL without code** | [`mq-bridge-app`](apps/mq-bridge-app): `mqb copy <from> <to>`, YAML routes, desktop UI, MCP server | [Quick start: `mqb copy`](https://marcomq.github.io/mq-bridge/quick-start.html) |
| **More systems through plugins**: Apache Pulsar, Meilisearch, Redpanda Connect's inputs, outputs and processors, and faucet's sources and sinks (MySQL / SQL Server / Oracle CDC, Snowflake, BigQuery, Iceberg, Delta, GraphQL APIs, …) | native plugins · `plugin` | [Plugin endpoints](https://marcomq.github.io/mq-bridge/reference/endpoints.html#plugin-endpoints) · [Connect plugin](https://marcomq.github.io/mq-bridge/connectors/connect.html): [inputs](https://marcomq.github.io/mq-bridge/connectors/connect-inputs.html), [outputs](https://marcomq.github.io/mq-bridge/connectors/connect-outputs.html), [processors](https://marcomq.github.io/mq-bridge/connectors/connect-processors.html) · [faucet plugin](https://github.com/marcomq/mq-bridge-faucet) |

The Connect plugin links only Redpanda Connect components free of Redpanda Community License code (bundled code is Apache-2.0 and MIT), so some upstream components, such as its Kafka, AWS and Snowflake ones, are not included; see [what is not included](https://marcomq.github.io/mq-bridge/connectors/connect.html#what-is-not-included). Native endpoints and the faucet plugin cover most of that gap.

## Combine ecosystems in one route

No single framework has every connector and processor. mq-bridge combines three in one route:

| Parts from | What they bring | Count |
| :--- | :--- | :--- |
| **mq-bridge, native** | Kafka, NATS, RabbitMQ, MQTT, IBM MQ, Postgres and MongoDB CDC, SQL, object storage, paged HTTP APIs (`http_bulk`), HTTP / gRPC / WebSocket servers, …; `transform`, `switch`, `fanout`, `aggregate`, `lookup`, retry, DLQ, dedup | 20+ transports |
| **[Connect plugin](https://marcomq.github.io/mq-bridge/connectors/connect.html)** | Redpanda Connect's components; Bloblang processors as middleware on any endpoint | 56 inputs, 68 outputs, 86 processors |
| **[faucet plugin](https://github.com/marcomq/mq-bridge-faucet)** | [faucet](https://github.com/PawanSikawat/faucet-stream)'s connectors: MySQL / SQL Server / Oracle CDC, Snowflake, BigQuery, Iceberg, Delta, GraphQL, Singer taps; exactly-once into supporting sinks | 41 sources, 34 sinks |

Plugins load only when a route names them and run in-process. Acks, commits, `retry`, `dlq` and `deduplication` work across all parts, and plugin endpoints nest inside `switch`, `fanout` and `sequence`. Where a system has both, prefer the native endpoint.

| Scenario | Native | Connect | faucet |
| :--- | :--- | :--- | :--- |
| Postgres into Snowflake, backfill then changes, exactly once | `postgres_cdc`, `retry`, `dlq` | `connect_mapping` | `snowflake` sink |
| MySQL, SQL Server or Oracle changes into Kafka | `kafka` output, `transform` | `connect_mapping` | `mysql-cdc`, `mssql-cdc`, `oracle-cdc` |
| Sensor data: live statistics, alerts to a time-series DB, all to the lake | `mqtt`, `aggregate`, `switch`, `fanout` | `questdb` output | `iceberg` or `delta` sink |

Install the Connect plugin with `brew`, `conda`, `pip` or `npm` ([install](https://marcomq.github.io/mq-bridge/connectors/connect.html#install)), the faucet plugin with `pip install mq-bridge-faucet` or `npm install mq-bridge-faucet` ([README](https://github.com/marcomq/mq-bridge-faucet#using-it)).

For AI agents: [`llms.txt`](llms.txt) is a curated index of the documentation, and
`npx skills add marcomq/mq-bridge` installs a [skill](apps/mq-bridge-app/agent-skills) that
teaches Claude Code, Codex and other agents to drive `mqb`.

## Benchmarks

Like-for-like ETL comparisons, measured through the zero-code [`mq-bridge-app`](apps/mq-bridge-app); every number, baseline and command is in the [ETL benchmark harness](apps/mq-bridge-app/benches/etl/README.md):

| Scenario | mq-bridge | Compared with |
| :--- | :--- | :--- |
| CSV → JSONL, 1M mixed-type rows (122 MB) | **6,896,551 rows/s** (~841 MB/s), ~34 MiB RAM | Meltano (`tap-csv` → `target-jsonl`): 16,933 rows/s, ~1.1 GiB RAM — mq-bridge **~407x faster**<br>DuckDB 2.0.1, all cores: 4,000,000 rows/s — mq-bridge **~1.7x faster**, ~19x less memory |
| CSV → JSONL, 1M rows, typing `transform` | **4,149,377 rows/s** (~506 MB/s) | Redpanda Connect 4.112.0, Bloblang `mapping`: 113,700 rows/s — mq-bridge **~36x faster**, outputs asserted identical |
| Kafka → file, 1M rows, no transform | **1,402,688 rows/s** (~262 MB/s), ~116 MiB RAM | Sea Streamer, mimalloc build, same Kafka consumer options: 724,480 rows/s, ~1.0 GiB RAM — mq-bridge **~1.9x faster** (~2.2x vs. its default-allocator build) |
| Kafka → JSONL, 1M rows, projection | **1,407,702 rows/s** (~263 MB/s) | Redpanda Connect 4.112.0: 60,392 rows/s — mq-bridge **~23x faster**, about a quarter of the memory, identical sink bytes |

The first CSV row reuses an existing, independently published 1M-row CSV → JSONL workload, on a byte-identical fixture: 7 mixed-type columns, seed 42, 121,981,421 bytes, SHA-256 `a84894e0…0c45b221` ([full definition](apps/mq-bridge-app/benches/etl/README.md#workload-definition)). Whole-process wall-clock, no transformation, Meltano run on the same machine and file. MB/s are derived from rows/s and the input bytes (~187 B per Kafka row), not measured separately.

All figures: mq-bridge 2.0.0 and every compared tool, on an Apple M5 (10 cores, 16 GB), every Kafka consumer with the same options ([results](apps/mq-bridge-app/benches/etl/README.md#200-on-apple-m5)). DuckDB is a throughput ceiling for the conversion itself, not an ETL tool.


**External benchmark:** both the Rust library ([`mq-bridge`](https://www.http-arena.com/#sort=rps:-1&q=rust)) and the Python package ([`mq-bridge`](https://www.http-arena.com/#sort=rps:-1&q=python), listed there as `mq-bridge-py`) are entries on the third-party [http-arena.com](https://www.http-arena.com/) leaderboard, which compares HTTP frameworks by requests per second (live, so rankings shift over time). It measures mq-bridge's HTTP (and WebSocket) serving path, which is one endpoint among many, not broker or ETL throughput; those are covered under [Benchmarks](#benchmarks). See [the Python analysis notes](bindings/python/README.md#benchmarks) for the local comparison harness.


## Why mq-bridge

What you get from one engine, whichever language you call it from:

*   **20+ native transports, 100+ more via plugin, one API**: every connector listed above, plus `dir_spool` (a crash-safe directory FIFO queue), behind the same `receive_batch` / `send_batch` shape.
*   **Redpanda Connect reach**: the [Connect plugin](https://github.com/marcomq/mq-bridge-connect) adds Redpanda Connect's production-proven components — **56 inputs and 68 outputs as endpoints, plus 86 processors**, most of which also run as middleware on any endpoint — while mq-bridge keeps routing, batching, retries, DLQ and deduplication.
*   **faucet reach**: the [faucet plugin](https://github.com/marcomq/mq-bridge-faucet) adds faucet's **41 sources and 34 sinks** as one `faucet` endpoint: MySQL / SQL Server / Oracle CDC, Snowflake, BigQuery, Iceberg, Delta, GraphQL APIs and Singer taps, with commit-token exactly-once into sinks that support it.
*   **The best of three frameworks in one route**: native endpoints, Connect and faucet parts mix freely in one route and one process; see [Combine ecosystems in one route](#combine-ecosystems-in-one-route).
*   **Change Data Capture**: stream row-level changes from **Postgres** (logical replication / `pgoutput`) and **MongoDB** (change streams) as flat rows with an operation marker.
*   **Restart-safe delivery**: batch-aware ack/nack with commit sequencing for cumulative-ack brokers; the integration suite shows **no data loss during in-flight broker restarts**, including a Postgres CDC restart-safety test.
*   **Reliability middleware, not a framework**: retries, dead-letter queues, deduplication, rate limiting, and cookie/session persistence wrap any endpoint.
*   **Polyglot on one engine**: the same Rust core ships as native **Python** and **Node.js** bindings; routing, batching, and broker I/O stay in Rust.
*   **TLS everywhere, one config shape**: a single `TlsConfig` block (CA bundle, client cert/key for mTLS, insecure-skip) is reused across transports. `ca_file: "$.os"` trusts the OS CA store and `"$.bundled"` the built-in Mozilla roots; [what each endpoint supports](docs/CONFIGURATION.md#tls--security-hardening).
*   **Self-hosted, no daemon**: generate config in the optional UI, paste it into your code, run it in-process. No hosted control plane, no separate scheduler.

**Prefer not to write code?** [`mq-bridge-app`](apps/mq-bridge-app) runs the exact same engine as a **standalone, zero-code ETL service** configured entirely by **YAML or environment variables**. It ships a **Postman-style UI** to build, send, and inspect messages against a route, and can **import Postman collections and AsyncAPI documents** to scaffold routes and endpoints. Everything about the app — install, CLI, UI, cookbook, tuning — is in the [📖 book](https://marcomq.github.io/mq-bridge/).

### When to use mq-bridge
*   **Fast, lightweight data movement**: millions of rows per second between files, databases, CDC and brokers, in one binary or inside your service. No JVM, cluster or daemon.
*   **Enrichment and calls on the hot path**: `lookup` enriches messages from SQL, MongoDB, HTTP or gRPC, and where the query allows it, one query looks up many messages at once; `request` / `response` and `Caller` do request/reply.
*   **Pipelines by configuration**: transform, filter, switch, fanout, aggregate, retry, DLQ, dedup and [more](docs/REFERENCE.md) in YAML; code only for business logic.
*   **Hybrid messaging**: connect systems that speak different protocols (e.g. MQTT to Kafka), different frameworks or even different programming languages.
*   **Transport-independent code and tests**: write logic against `CanonicalMessage`s, swap the transport later, test without a broker.

### When NOT to use mq-bridge
*   **Stateful stream processing**: for event-time windows, complex aggregations over time, watermarks or joins over large state, use a stream processing engine. 
*   **Analytical queries**: mq-bridge moves and reshapes data; to query it, use DuckDB or your warehouse.
*   **Domain aggregates / event sourcing**: `mq-bridge` handles the *bus*, not the *entity*.
*   **Protocol-specific power features**: mq-bridge exposes a common subset of each broker. If you depend on one broker's special features, use its native client.

## Documentation

The **[📖 mq-bridge book](https://marcomq.github.io/mq-bridge/)** covers the library and the app. Connectors, middleware and
tuning use the same settings in both.

| I want to… | Read |
| :--- | :--- |
| Embed the library, write handlers, publish from code | [Quick start: library](https://marcomq.github.io/mq-bridge/getting-started/library-quick-start.html) · [Embed the library](https://marcomq.github.io/mq-bridge/tutorials/embedding.html) · [Bindings API](https://marcomq.github.io/mq-bridge/reference/bindings.html) · [docs.rs](https://docs.rs/mq-bridge) |
| Move data without code | [Quick start: `mqb copy`](https://marcomq.github.io/mq-bridge/quick-start.html) · [Desktop UI](https://marcomq.github.io/mq-bridge/getting-started/desktop-ui.html) · [CLI](https://marcomq.github.io/mq-bridge/reference/cli.html) · [MCP server](https://marcomq.github.io/mq-bridge/MCP.html) |
| Configure a connector | [Connectors](https://marcomq.github.io/mq-bridge/connectors/index.html), with YAML and URL examples for each |
| Know what each backend supports (subscriber mode, request-reply, nack, CDC vs. polling) | [Overview & capabilities](https://marcomq.github.io/mq-bridge/reference/endpoints.html) · [Capability tables](docs/CAPABILITIES.md) (acknowledgement, commit order, replies, TLS) |
| Add retries, DLQ, dedup, transform, routing | [Cookbook](https://marcomq.github.io/mq-bridge/cookbook/upserts.html) · [Middleware & structural endpoints](docs/REFERENCE.md) |
| Understand delivery guarantees and idempotent sinks | [Delivery guarantees](docs/DELIVERY.md) |
| Build request/reply or CQRS-style flows | [Request / reply](https://marcomq.github.io/mq-bridge/tutorials/request-reply.html) · [Embed the library: CQRS](https://marcomq.github.io/mq-bridge/tutorials/embedding.html#cqrs-style-flows) |
| Tune throughput | [Performance tuning](https://marcomq.github.io/mq-bridge/operations/tuning.html) |
| Write my own endpoint, middleware or plugin | [EXTENDING.md](docs/EXTENDING.md) · [PLUGINS.md](docs/PLUGINS.md) |
| Understand the internals | [ARCHITECTURE.md](docs/ARCHITECTURE.md) · [CONFIGURATION.md](docs/CONFIGURATION.md) |

## Status

`mq-bridge` was created in 2025. Its reliability behavior is exercised by an automated integration and performance suite across supported endpoints, in each of the queue and subscriber modes that endpoint supports:

*   All endpoints showed **no data loss during in-flight broker restarts**; MQTT publish confirmation was hardened until a chaos test drove in-flight loss to **zero**.
*   Postgres CDC has a **restart-safety test**: an un-acked, in-flight batch is redelivered after a database restart with no loss and no gap.
*   A **delivery contract** of 17 checks (ack, nack, cancelled reads, restart, drain and more) runs against the sources on real servers, and through most input middlewares.
*   **Thousands of random middleware combinations** run on every pull request, with injected errors, cancellations and reconnects; none may lose a message or hang.
*   A proxy **cuts, stalls and silences connections** of running routes to real brokers and databases.

What each of these covers, and what none does: [How this is tested](docs/DELIVERY.md#how-this-is-tested).

It is used as rust library in [armature](https://github.com/quinnjr/armature) and as python lib in [omniload](https://github.com/panodata/omniload). 

## Stability and Rust version

Since 1.0 the Rust API follows semantic versioning: the crate root and the modules `models`, `traits`, `errors`, `outcomes`, `extensions`, `plugin` (the SDK), `type_handler`, `publisher`, `route` and `checkpoint`. The implementation modules `endpoints`, `middleware`, `support` and `test_utils` may change in a minor release, and so may the major version of a re-exported driver crate (`mq_bridge::sqlx`, `mq_bridge::rdkafka`, ...).

A minor release may add a configuration field, a variant of a configuration or error enum, and raise the minimum Rust version. Code that writes config structs with `..Default::default()` and gives a `match` on these enums a `_` arm compiles unchanged across such releases.

The minimum Rust version is 1.91. The features `mongodb`, `aws`, `sqlx` and `postgres-cdc` need 1.94.1, `ibm-mq` and so `full` need 1.95; `zeromq-omq` needs 1.92.

`default-features = false` leaves only the core: messages, traits, handlers, and `Route` and `Endpoint` with endpoints and middlewares from factories or plugins. Add the feature `config` for typed configurations with the built-in endpoints and middlewares; the features for endpoints and middlewares and `plugin` turn it on themselves. `plugin-host` is `plugin` without it. Without default features the crate pulls 65 crates (67 with `plugin-host`), and with `config` 99 (101 with `plugin`). With `config`, pinning `idna_adapter = "=1.0.0"` in your own `Cargo.toml` drops that to 81 (ASCII-only host names in URLs, and `xn--` Punycode labels are no longer checked against UTS 46, so an invalid internationalized host name is accepted). Endpoints you don't compile in can come from the prebuilt full plugin at runtime, see [PLUGINS.md](docs/PLUGINS.md#all-built-in-endpoints-as-one-plugin).

## Running Tests
The project includes integration and performance tests. Most backend tests require Docker.

To run the performance benchmarks for all supported backends:
```sh
cargo test --test integration_test --release -- --ignored --nocapture --test-threads=1
```

To run the criterion benchmarks:
```sh
cargo bench --features "full"
```
Criterion numbers vary with the machine they run on; for comparable throughput figures use the integration performance test above, or see the [ETL benchmarks](apps/mq-bridge-app/benches/etl/README.md).

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup notes, code style, and pull request guidelines.

## AI Disclaimer

This library was written with a lot of AI assistance. The core started as my own code; many endpoints and docs were expanded with Gemini, CodeRabbit, Claude, and Codex, which made adding transports much faster once the endpoint traits were stable.

Generated code can look plausible while missing important details, so I review every commit manually, clean up and refactor the output, and rely on the integration suite to catch regressions. **I trust the current code as much as if I had written it myself.** Given the large feature set there may still be open issues; the current focus is testing and documentation.

## License
`mq-bridge` is dual-licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.

Binary distributions carry their applicable third-party terms in
`THIRD_PARTY_LICENSES.txt`. Their current maintenance process is documented in
[docs/THIRD_PARTY_LICENSES.md](docs/THIRD_PARTY_LICENSES.md).

### Contribution
Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in `mq-bridge` by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
