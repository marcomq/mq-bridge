# Migrating to 2.0

This page lists what 2.0 changes and how to prepare for it while still on 1.x. The accessors
below already work in 1.5 and later, so you can migrate before upgrading.

## Message metadata is no longer a `HashMap`

In 1.x, `CanonicalMessage::metadata` and `MessageContext::metadata` are public
`HashMap<String, String>` fields. Each message costs one allocation for the map and two per
entry. In 2.0 the fields have the type `mq_bridge::Metadata`. It keeps all keys and values in
one buffer, so a few small entries usually need only one allocation. Common keys such as
`correlation_id`, `kind` and `http_path` are stored as a number.

From 1.7.1 on, the compiler warns about every place that still uses the fields. Check
**while still on 1.x**; 2.0 no longer warns about them:

```sh
cargo check --all-targets
```

On 1.5 to 1.7.0 the warnings appear only with the opt-in flag:

```sh
RUSTFLAGS="--cfg mqb_deprecate_metadata" cargo check --all-targets
```

Replace each use it reports with the accessor:

| 1.x (`HashMap` field)                    | 1.5+ accessor                                  |
|------------------------------------------|------------------------------------------------|
| `msg.metadata.get("k")`                  | `msg.get_metadata("k")`                        |
| `msg.metadata.insert(k, v)`              | `msg.set_metadata(k, v)`                       |
| `msg.metadata.remove("k")`               | `msg.remove_metadata("k")`                     |
| `msg.metadata.contains_key("k")`         | `msg.has_metadata("k")`                        |
| `msg.metadata.iter()` / `&msg.metadata`  | `msg.metadata_iter()`, or keep it              |
| `msg.metadata.keys()`                    | `msg.metadata_iter().map(\|(k, _)\| k)`        |
| `msg.metadata.len()` / `.is_empty()`     | `msg.metadata_len()` / `msg.metadata_is_empty()` |
| `msg.metadata.extend(pairs)`             | `msg.extend_metadata(pairs)`                   |
| `msg.metadata.retain(f)`                 | `msg.retain_metadata(\|k, v\| ...)`            |
| `msg.metadata.clear()`                   | `msg.clear_metadata()`                         |
| `msg.metadata.reserve(n)`                | `msg.reserve_metadata(n)`                      |
| `msg.metadata = map`                     | `msg = msg.with_metadata(map)`                 |
| `msg.metadata["k"]`                      | `msg.get_metadata("k").unwrap()`               |

`MessageContext` has `get_metadata`, `set_metadata`, `remove_metadata` and `metadata_iter`.

Things to watch for:

- `get_metadata` returns `Option<&str>`, not `Option<&String>`. Replace `.cloned()` with
  `.map(str::to_owned)` and drop `.map(|s| s.as_str())`.
- `metadata_iter` yields `(&str, &str)`. Use `.to_owned()` where you used `.clone()`.
- Pass literals and `&str` straight to `set_metadata` and `with_metadata_kv`:
  `set_metadata("kind", "order")`, not `set_metadata("kind".to_string(), ...)`.
- `set_metadata`, `with_metadata_kv`, `with_type_key` and `extend_metadata` take `impl AsRef<str>`
  in 2.0 instead of `impl Into<String>`, and copy the text straight into the buffer:
  - `&str` and `String` keep working. Passing `&str` avoids creating a `String` first.
  - Remove `.into()` from arguments, because its target type can no longer be inferred.
  - Pass a `char` as `c.to_string()`.
  - If your own function passes on an `impl Into<String>`, change it to `impl AsRef<str>`, or call
    `.into()` there and store the result in a `String` first.
- Don't rely on the order of the entries. It isn't defined, as in 1.x.
- To set many entries, especially from outside, use `extend_metadata` once instead of calling
  `set_metadata` in a loop. Each call searches all entries, so a loop gets slow with thousands.
- `with_metadata(HashMap<String, String>)` stays in 2.0, so code that builds a whole map
  keeps working.
- To get a `HashMap` or assign one, use `.into()`. This works on both 1.x and 2.0, so a crate can
  support both. On 1.x, Clippy may report `useless_conversion`:
  - `let map: HashMap<String, String> = msg.metadata.clone().into();`
  - `msg.metadata = map.into();`
- Loops such as `for (key, value) in &msg.metadata` still work, but yield `&str`.

The Python and Node `Message` classes keep exposing metadata as a dict or object.

## `default-features = false` leaves only the core

Configurations, endpoints (including `memory`) and middlewares are now behind the feature
`config`. It's on by default, and every endpoint and middleware feature, `plugin`, `yaml`, `schema`
and `test-utils` turn it on too. So an application that uses `plugin` doesn't have to change
anything. `plugin-sdk` and the TLS features (`rustls-*`) don't turn it on.

**If you use `default-features = false` with none of the features that turn `config` on, and need
a typed endpoint configuration (`KafkaConfig`, ...), a built-in endpoint or middleware, `memory`,
`Bridge`, `Caller` or `StreamCaller`, add `config`.** This also applies to a plugin crate that only uses `plugin-sdk`.

The new feature `plugin-host` is `plugin` without `config`, for a light host. Like `config`, it
doesn't exist in 1.x.

Without `config`, these stay available: messages, traits, handlers, `Route`, `Endpoint`,
`Publisher::new` and `Publisher::from` with endpoints from factories or plugins (`custom`, `ref`,
`null`), `CheckpointStore` and `FileCheckpointStore`, the public helpers in `support` (except
`support::crypto`, which needs `encryption` and so `config`), and with `plugin-host`
or `plugin-sdk` the plugin host (the SDK only with `plugin-sdk`). So a plugin crate that only needs these can keep its
features.

**A build with `default-features = false` needs the feature `compat-2-0`.** `url`, `config` and
`plugin-host` turn it on, and with them every endpoint, middleware and plugin feature, so you only
add it if you use none of these. Without it the build stops with an error that names the feature.
A later 2.x that moves code compiled today behind a new feature adds that feature to `compat-2-0`,
so your build keeps it.

`UriSchema::config_from_uri` needs the feature `url`, which `config` turns on. 1.x has this feature
too, where it does nothing, so a plugin crate can use `features = ["url"]` with both versions.

## Library: rdkafka 0.40

mq-bridge 2.0 uses rdkafka 0.40, and the re-export `mq_bridge::rdkafka` moves with it. If your
code uses its own `rdkafka = "0.39"` together with types from mq-bridge, for example a
`ClientConfig` or a message it hands you, it no longer compiles: two versions of the same type
don't match. Move your `rdkafka` to 0.40, or use `mq_bridge::rdkafka` instead of your own.

The bundled librdkafka stays at 2.16.0, so a build with `link-dynamic` still needs librdkafka
2.16.0 or newer on the system.

## Library: metrics 0.25

mq-bridge 2.0 records its metrics with `metrics` 0.25. The recorder that receives them is a global
of the `metrics` crate, and 0.24 and 0.25 are separate crates with one global each. If your
application installs its recorder with 0.24, for example through `metrics-exporter-prometheus`
0.18, mq-bridge's metrics go to the empty 0.25 global and are dropped. Nothing fails and nothing
warns; the metrics are just missing from your dashboard.

Move everything that installs or reads the recorder to the `metrics` 0.25 line, for example
`metrics-exporter-prometheus` 0.19 and `metrics-util` 0.21. A plugin's own `metrics` dependency
must move too: the plugin SDK forwards to the host only what is recorded with 0.25. To check, run
`cargo tree -i metrics`: if it reports several `metrics` packages, one of them is still 0.24.

## Library: the `rustls-ring` feature is removed

rustls deprecates its ring provider because ring cannot do post-quantum key exchange, and the
next rustls release drops it. mq-bridge 2.0 therefore offers only `rustls-aws-lc`:

```toml
# 1.x
mq-bridge = { version = "1", features = ["http", "rustls-ring"] }
# 2.0
mq-bridge = { version = "2", features = ["http", "rustls-aws-lc"] }
```

If your application installs the provider itself, call
`rustls::crypto::aws_lc_rs::default_provider().install_default()` instead of the `ring` one. The
`basic` builds of the Node.js and C bindings use aws-lc now as well. aws-lc compiles C code, so
the build machine needs a C compiler.

## A memory input redelivers nacked messages by default

In 1.x, `enable_nack` was `false` for `memory://` and `true` for IPC (`ipc://`, `unix://` and
`pipe://`). In 2.0, it is `true` for all of them, also for a `MemoryConfig` created in Rust:

- A nacked message, for example after a retryable handler error, is redelivered instead of dropped.
  The same applies to messages from a batch that is dropped without a commit. Make sure that your
  handler can process a message more than once.
- If a requester is still waiting for the answer, it gets the error at once, and the message isn't
  redelivered. With `enable_nack: true`, 1.x redelivered the message instead.
- The queue keeps a copy of each message until its batch is committed. The payload isn't copied, but
  routes with large batches and almost no other work can become noticeably slower.

Set `enable_nack: false` to get the 1.x behaviour of `memory://` back. In Rust, use
`MemoryConfig::new(topic, capacity).with_enable_nack(false)`. This now turns it off for IPC too.
`with_smart_defaults` still exists, but returns the config unchanged.

## `dlq` takes what the handler rejects

In 1.x a route whose output had a `dlq` nacked a message its handler rejected with a
`NonRetryable` error, so a source that redelivers delivered it again and again. In 2.0 the `dlq`
takes it, with the error in `mq_bridge.dlq.error`. Set `handler_errors: false` on the `dlq` to
keep such messages out of it; the route then drops and counts them, as it does without a `dlq`.

In Rust, `DeadLetterQueueMiddleware` has the field `handler_errors`, so a struct literal with only
`endpoint` no longer compiles. Use `DeadLetterQueueMiddleware::new(endpoint)`, which sets it to
`true`, or add `..Default::default()` to the literal.

## The MongoDB sink keeps your metadata key `type`

With `format: json` or `format: text`, 1.x stored `type: json` or `type: text` in a wrapped
document's `metadata` and replaced a `type` set by the message. 2.0 stores this tag in the
document field `payload_format`, next to `payload`, and keeps your `type`. Queries that filtered
on `metadata.type` must use `payload_format` instead. A document whose payload is stored as
binary has no `payload_format`.
Documents written by 1.x keep their `type` and are read as before.

## App: environment references

The app expands `${NAME}`, `${NAME:-default}`, `${env:NAME}` and `${env:NAME:-default}` in config
files, `mqb copy` URIs and plugin paths, as before. Two things changed:

- A bare `$NAME` is no longer expanded. Write `${NAME}` instead. A `$` followed by a name,
  such as `$user` in a SQL query, now stays as written.
- A variable that is unset and has no default stops the start with an error that names it. In
  1.x, a config kept the text `${NAME}`, and the error only showed when connecting. Set the
  variable, or give a default: `${NAME:-}` for an empty one. This also applies to comments.

The app now also expands an env reference with a filter (`${env:KEY | base64}`, `| raw`,
`| json_array`), which 1.x left to the engine. Message templates such as `${payload:id}`, `$$` and
`$${…}` are left to the engine, as before.

## Library: templates read no environment variables

In 1.x the library replaced `${env:VAR}` in `static` bodies and other templates. In 2.0 a template
keeps `${env:VAR}` as written. The app is unchanged for you: it expands `${env:VAR}` when it loads
a config. If you call the library or the Python/Node bindings directly, read the variable in your
own code and pass the value in the config. An `encryption` key still takes `${env:VAR}`.

## Message templates: `%{payload:id}`

The docs now write message templates as `%{payload:id}`. `${payload:id}` keeps working, so
nothing has to change. Switch when a tool in front of mq-bridge, such as Docker Compose, would
otherwise expand `${…}` itself. Two kinds of text that were plain before are now read as
templates: `%{payload:…}`, `%{metadata:…}`, `%{message:…}` or `%{gen:…}`, and `%%{`, which
becomes `%{`.

## App: `-` in `mqb copy` is the bare payload

`mqb copy` reads `-` (stdin) and writes `-` (stdout) as one payload per line, like `cat`. 1.x
wrote the message envelope, `{"message_id":"…","payload":"…"}`, to stdout. A script that parses
that envelope uses `-?format=normal`.

## App: config routes run under their configured name

1.x ran every route of the app's config mode as `ui_collector_route_<hex id>`. 2.0 runs it under
its configured name, which must be unique in the config. Only if a route started outside the
config (over MCP, say) already holds the name does it run as `<name>#2`, `#3`, …, and the defaults
follow that name. Defaults named after the route change with it, and nothing is migrated:

| Default | 1.x name | 2.0 name |
|---|---|---|
| Deduplication store | `mqb_dedup_ui_collector_route_<hex>` | `mqb_dedup_<route>` |
| Aggregate store | `mqb_aggregate_ui_collector_route_<hex>` | `mqb_aggregate_<route>` |
| Kafka topic, NATS subject, AMQP queue, MQTT topic, Redis stream, gRPC topic, MongoDB collection, IBM MQ queue, Meilisearch index without a name | the internal name | the route name |
| Pulsar subscription | `mq-bridge-ui_collector_route_<hex>` | `mq-bridge-<route>` |
| MQTT client id | derived from the internal name | derived from the route name |
| `route` label of the Prometheus metrics | `ui_collector_route_<hex>` | the route name |

To keep existing state, set these explicitly to the old name before upgrading; the 1.x startup log
prints it (`Route 'x' runs as 'ui_collector_route_…'`). Otherwise a deduplication store starts
empty, an aggregate starts over, a broker subscription starts at its initial position, and an
output without a topic or queue name writes to a new one while the old one keeps its messages.

A `sqlite://` store URL can't name a table, so for a deduplication or aggregate store in SQLite,
rename the table instead while the app is stopped. `<route>` is the route name with every
character other than an ASCII letter, ASCII digit or `_` replaced by `_`:

```sql
ALTER TABLE mqb_dedup_ui_collector_route_<hex> RENAME TO mqb_dedup_<route>;
ALTER TABLE mqb_aggregate_ui_collector_route_<hex> RENAME TO mqb_aggregate_<route>;
```

If 2.0 already ran the route, it created the new table and the rename fails. Back up the
database file first, then handle each store on its own. If its new table is empty
(`SELECT COUNT(*) FROM mqb_dedup_<route>;`, or `mqb_aggregate_<route>` for an aggregate,
returns 0), drop it and rename. If it has entries, keep it and merge the old entries into it.

For deduplication, a key in both tables keeps the later expiry. A negative `expire_at` marks an
in-flight claim and its expiry is the absolute value. If the old table has a `response` column
(`replay_response`), add it to the new one if it's missing
(`ALTER TABLE mqb_dedup_<route> ADD COLUMN response BLOB;`) and merge with:

```sql
INSERT INTO mqb_dedup_<route> (dedup_key, expire_at, response)
  SELECT dedup_key, expire_at, response FROM mqb_dedup_ui_collector_route_<hex> WHERE true
  ON CONFLICT (dedup_key) DO UPDATE
  SET expire_at = excluded.expire_at, response = excluded.response
  WHERE abs(excluded.expire_at) > abs(mqb_dedup_<route>.expire_at);
```

Without a `response` column in the old table, leave `response` out of both column lists and
the `SET`. Then drop the old table.

For an aggregate, first list the keys 2.0 has already written, then copy the others:

```sql
SELECT agg_key FROM mqb_aggregate_ui_collector_route_<hex>
  WHERE agg_key IN (SELECT agg_key FROM mqb_aggregate_<route>);
INSERT OR IGNORE INTO mqb_aggregate_<route> (agg_key, state, version)
  SELECT agg_key, state, version FROM mqb_aggregate_ui_collector_route_<hex>;
```

For each listed key, 2.0 started over and the 1.x state is only in the old table. Keep the old
table until you have reconciled these keys or accepted losing their 1.x state, and only then
drop it.

A `sled` deduplication store doesn't depend on the route name and needs nothing.
