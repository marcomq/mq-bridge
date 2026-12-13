# Minimal host: core + full plugin

This program compiles only the mq-bridge core, loads every connector at runtime from the
prebuilt full plugin, and then works with Kafka and MongoDB directly: it writes three
messages to a Kafka topic and moves them with a route into a MongoDB collection. There is no
YAML and no connector feature in the build, so it compiles in seconds.

## Get the plugin

The full plugin, `libmq_bridge_full`, holds every built-in endpoint and middleware. Install
it with `brew install marcomq/tap/mq-bridge-full`, or download
`mq-bridge-full-<version>-<target>.tar.gz` from the
[releases](https://github.com/marcomq/mq-bridge/releases) and unpack it. More in
[All built-in endpoints as one plugin](../engine/plugins.md#all-built-in-endpoints-as-one-plugin).

## The program

```toml
# Cargo.toml
[dependencies]
mq-bridge = { version = "2", default-features = false, features = ["plugin-host"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
serde_json = "1"
```

`plugin-host` is the core plus the plugin loader, without typed configurations, built-in
endpoints and middlewares.

```rust,ignore
// src/main.rs
use mq_bridge::models::Endpoint;
use mq_bridge::{CanonicalMessage, Route, plugin};
use serde_json::json;

#[tokio::main]
async fn main() -> mq_bridge::anyhow::Result<()> {
    plugin::load_installed_plugin("full")?;
    let kafka = Endpoint::from_json(json!({
        "kafka": { "url": "localhost:9092", "topic": "orders", "group_id": "demo" }
    }))?;
    let mongodb = Endpoint::from_json(json!({
        "mongodb": { "url": "mongodb://localhost:27017", "database": "demo",
                     "collection": "orders", "format": "json" }
    }))?;

    let producer = kafka.create_publisher("demo").await?;
    for id in 1..=3 {
        let message = CanonicalMessage::from_json(json!({ "id": id }))?;
        producer.send(message).await?;
    }

    let route = Route::new(kafka, mongodb).with_exit_on_empty(true);
    route.run_until_err("kafka_to_mongodb", None, None).await?;
    Ok(())
}
```

- `load_installed_plugin("full")` finds `libmq_bridge_full` next to the program, in the
  Homebrew or conda prefix, or in `~/.local/share/mq-bridge/plugins`; `MQB_PLUGIN_DIR` adds
  a directory.
- `Endpoint::from_json` takes an endpoint in the form a YAML configuration uses, with the
  same fields, see the [Kafka](../reference/kafka.md) and [MongoDB](../reference/mongodb.md)
  parameters. Without the feature `config` the build has no type for `kafka`, so the endpoint
  is `custom` and the plugin serves it by name. With `config`, the same code reads it into
  `KafkaConfig`.
- `Route` is the same as with `config`: `run`, `deploy`, `with_handler` and the `with_*`
  options work, and so do `middlewares` in the JSON, applied by the plugin. The exception
  is `with_required_delivery`: deriving a delivery guarantee needs `config`, so such a route
  fails to start. A `metrics` middleware runs too, but the plugin forwards its samples to
  the host, and a host without the `metrics` feature discards them. That feature turns on
  `config` as well.
- `exit_on_empty` ends the route once the topic is drained, so the program exits.
  `run_until_err` waits for that and returns the error if the route fails.
- A service uses `route.run(name)` instead: it runs in the background, reconnects after a
  failure, and stops with `stop()` on the handle it returns. `join()` on that handle only waits;
  `outcome()` and `status()` tell whether the route failed.
- `"format": "json"` stores each payload as a document instead of bytes.

## Query without a route

`Publisher::request` sends one message to an endpoint and returns the answer, so the program
can query a database without a route:

```rust,ignore
use mq_bridge::Publisher;

let orders = Publisher::new(Endpoint::from_json(json!({
    "sqlx": { "url": "postgres://localhost/crm", "table": "orders",
              "lookup_query": "SELECT id, customer_id FROM orders WHERE customer_id IN (%{payload:customer_id}::int)",
              "lookup_result": "all" }
}))?).await?;

let ask = |id: i32| CanonicalMessage::from_json(json!({ "customer_id": id }));
let answer = orders.request(ask(7)?).await?;
let rows: Vec<serde_json::Value> = serde_json::from_slice(&answer.payload)?;

// One answer per message. SQL answers are in order.
let answers = orders.request_batch(vec![ask(7)?, ask(8)?]).await?;
```

- `lookup_result: all` answers with an array of every row. Without it the answer is the first
  row as an object, or an empty payload when there is none.
- Values come from the message through `%{payload:…}` and are bound as parameters. With the
  token inside `IN (…)`, `request_batch` runs one query for all messages.
- `lookup_query` takes any statement, so `CREATE INDEX` works too. It is
  prepared, so it must be a single statement.
- `clickhouse` has the same fields. `mongodb` takes a filter in `find` or a pipeline in
  `aggregate_query`, also with `lookup_result`.
- `http` answers `request` with the response body. `request_batch` over `http` returns the answers
  in the order they arrive; match them by `message_id`.

`Caller`, which collects concurrent single calls into batches, needs the feature `config`.

## Talk to a Python service

A service written in Python with `pip install mq-bridge` uses the same endpoints and the same
config, so both can exchange messages over gRPC, HTTP or a broker:
[Microservices in Rust and Python](rust-and-python.md).

## Run it

Start Kafka and MongoDB, for example with the Compose files in
`tests/integration/docker-compose/` (`kafka.yml`, `mongodb.yml`), then:

```console
$ cargo run --release
$ docker exec mongodb-itest-mq-bridge mongosh demo --quiet --eval 'db.orders.find({}, {_id: 0, payload: 1}).sort({"payload.id": 1})'
[
  { payload: { id: Long('1') } },
  { payload: { id: Long('2') } },
  { payload: { id: Long('3') } }
]
```

Without Homebrew, put the unpacked `libmq_bridge_full.dylib` (`.so` on Linux) next to the
binary, for example in `target/release/`.

## Build time and size

A clean build of this program on an Apple M5 (rustc 1.100, sources already downloaded, no
compiler cache such as sccache, cargo's default profiles, so `release` without LTO):

| | Debug (`cargo build`) | Release (`cargo build --release`) |
| :--- | ---: | ---: |
| Clean build | 8 s | 11 s |
| Rebuild after editing `main.rs` | 0.3 s | 0.8 s |
| Binary | 18.9 MiB | 4.4 MiB (3.0 MiB after `strip`) |

The build compiles 68 crates, the program included. The plugin is a separate file of
87 MiB (`libmq_bridge_full.dylib` 1.7.1, macOS arm64) and isn't compiled at all.
