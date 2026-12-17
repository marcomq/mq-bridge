# mq-bridge

Async Rust library that moves messages and data between brokers, databases, object storage, files and HTTP. This file covers work on the engine; the app has its own [AGENTS.md](apps/mq-bridge-app/AGENTS.md).

Read on demand:

- Capabilities and where each is documented: [llms.txt](llms.txt)
- Every middleware and structural endpoint, with fields, defaults and YAML: [REFERENCE.md](docs/REFERENCE.md). Use it instead of inferring from the enums in `models.rs`; it also records behaviour and spelling traps. `tests/reference_docs_test.rs` parses its snippets.
- Source layout, concurrency and ordering, error types, patterns: [ARCHITECTURE.md](docs/ARCHITECTURE.md)
- Handlers: [HANDLERS.md](docs/HANDLERS.md). Config grammar and `MQB__` variables: [CONFIGURATION.md](docs/CONFIGURATION.md)

## Performance Is Not Traded Silently

Never make a hot path (anything that runs per message, request or batch) slower without the maintainer's explicit approval for that change. This includes bug fixes, review findings, status and metrics. Before asking:

1. Estimate or measure the cost, also under contention from several threads. Usual suspects per message: locks, shared atomics or reference counts, allocations, clock reads.
2. Compare alternatives, including one that costs the hot path nothing: an approximate or delayed result, work moved to the reader or the slow path, or not doing it at all.
3. Report the numbers with a recommendation if the drop may be 5% or more, and wait for the approval.

Diagnostics may be imprecise or late; throughput and latency come first.

## Core Without `config`

With the `config` feature off, only the core is left, and an endpoint or middleware is only `custom`, `ref` or `null`.

- The typed variants in `EndpointType` and `Middleware` (`models.rs`) are `#[cfg(feature = "config")]`, the only feature gates inside a core type. Every feature that adds endpoints, middlewares or configurations turns `config` on.
- No core file may use `endpoints`, `middleware` or the config structs (`models/configs.rs`). Put such code in a file that is off without `config`, such as `route/config/` or `publisher/config.rs`. Where the core needs a typed step, a module pair supplies it (`route/config/connect.rs` and `route/untyped.rs`).
- CI fails if the core's files or crates change (`scripts/ci/core-manifest.txt`). If that's intended, run `scripts/ci/core_manifest.py --update`.
- An endpoint whose feature is off is served by a registered factory of the same name, if there is one (see `plugins/full`).

## When Making Changes

- **New endpoint**: factory functions in `endpoints.rs`, traits `MessageConsumer`/`MessagePublisher`. `receive_batch()` must be cancel safe: routes drop it in a `select!` on shutdown. **New middleware**: `middleware.rs`. Both need a config struct and a variant in `EndpointType`/`Middleware`.
- **Tests**: `tests/integration/` needs Docker (Compose files in `docker-compose/` there); `tests/memory_test.rs` doesn't. Performance: `tests/performance_pipeline.rs`, `benches/performance_bench.rs`.
- **New broker endpoint**: also add a `test_<broker>_contract` in `tests/integration/contract.rs` that calls `check(compose, Contract::new(..))`, and its row in [DELIVERY.md](docs/DELIVERY.md). `scripts/contract.sh` runs them one broker at a time; the checks are in `mq_bridge::test_utils::contract`.
- **Docs**: update README.md and doc comments. When middleware or endpoint behaviour changes, also check the hand-written pages in `docs/book/cookbook` and `docs/book/operations`.
