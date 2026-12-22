# Middleware & Structural Endpoint Reference

Complete listing of every **middleware** and every **structural endpoint** mq-bridge ships.

Structural endpoints are the ones that do not talk to a broker or store: they compose other
endpoints, shape routing, or terminate a request. Data endpoints (`kafka`, `nats`, `mqtt`,
`sqlx`, …) are covered in the [connector pages](https://marcomq.github.io/mq-bridge/connectors/index.html) and
[CONFIGURATION.md](CONFIGURATION.md).

- [Middleware](#middleware)
- [Structural endpoints](#structural-endpoints)

---

## Middleware

Middleware attaches to an endpoint via a `middlewares:` list, on the **input**, the
**output**, or both:

```yaml route
my_route:
  input:
    middlewares:
      - deduplication: { sled_path: "/var/lib/mqb/dedup", ttl_seconds: 3600 }
    kafka: { topic: "orders", url: "localhost:9092" }
  output:
    middlewares:
      - retry: { max_attempts: 5 }
      - dlq: { endpoint: { file: { path: "failed.jsonl" } } }
    nats: { subject: "orders.processed", url: "nats://localhost:4222" }
```

### Ordering — read this before combining middleware

**One rule covers both sides: a message passes a `middlewares:` list from the bottom up.**
The *last* entry handles the message first, the *first* entry handles it last. That holds
on an input and on an output alike.

What differs between the two sides is where the list is attached. The message travels in
opposite directions, so the transport sits at the bottom of an input list and at the top of
an output list:

```text
        INPUT endpoint                         OUTPUT endpoint

   route / handler        ▲             transport (kafka, file, …)  ▲
   - first entry          │             - first entry               │
   - second entry         │  message    - second entry              │  message
   - last entry           │  moves up   - last entry                │  moves up
   transport (kafka, …)   │             route / handler             │
```

The same picture as a table, plus the term used in code and error messages (the *outermost*
layer is the one the route calls directly):

| | Input list | Output list |
|---|---|---|
| Handles the message **first** | last entry, right after the transport | last entry, right after the route / handler |
| Handles the message **last** | first entry, then the route / handler | first entry, then the transport |
| Outermost layer | first entry | last entry |
| Sees the result of | the entries **below** it and the transport | the route / handler result, or the result from the entries **below** it |
| Sees the failures of | — | the entries **above** it and the transport |

**Reading a list.** Start at the bottom and say what each entry does to the message, in
that order. On an output, a failure then travels back *down* the same list: every entry
below the one that failed sees it, the ones above do not.

```yaml
# Output. Read bottom-up: dlq hands on, retry hands on, transform validates, transport sends.
# A rejection by transform (or a failed send) travels back down: retry gives up, dlq captures.
middlewares:
  - transform: { schema_file: "user.json" }
  - retry: { max_attempts: 3 }
  - dlq: { endpoint: { file: { path: "rejected.jsonl" } } }
```

What follows from the rule:

- **Output: list a middleware *after* the ones whose failures it should handle.** `retry`
  goes after what it retries, `dlq` goes last. Swapped (`[dlq, retry]`), `retry` sits
  outside `dlq`: a retryable failure passes `dlq` untouched, `retry` exhausts its attempts,
  and the exhausted failure never comes back through `dlq`. It goes to the route instead,
  which nacks it.
- **Output: a batching middleware goes last.** `buffer` must handle the message before
  `pack` so that `pack` gets a full batch: `[compression, pack, buffer]` (see [`pack`](#pack)).
- **Input: list a middleware *before* the ones whose result it should see.**
  `[aggregate, deduplication]` drops duplicates first and counts only what is left. The
  reverse would count every duplicate.
- **A route that reads back what another route wrote needs the *reversed* list.** Writing
  with `[compression, encryption]` encrypts first and compresses last, producing
  `compress(encrypt(payload))`. To undo that, the reader must decompress first and decrypt
  last, so `compression` has to be at the bottom of the input list: `[encryption,
  compression]`. Copying the writer's list would try to decrypt first and fail on the first
  message. The lists mirror — they are not copied. See
  [compress-then-encrypt over the wire](#compress-then-encrypt-over-the-wire) for the full
  stack.
- **Endpoints nested inside a middleware or structural endpoint have their own list**
  (`dlq.endpoint`, `lookup.from`, `request.to`, a `fanout` leg, …). The same rule applies to
  it, independent of the outer list.

**A route handler sits outside every output middleware**, so it runs **once** per message
and the middlewares act on what it returned. In particular `retry` re-attempts only the
publish, never the handler — a handler with a side effect fires once however many times the
sink is retried. A `dlq` still captures what the handler rejects permanently, unless it sets
`handler_errors: false`; then a handler error goes to the route and is reported there.

> This is asserted by `route::tests::test_retryable_handler_error_is_not_retried_by_output_middleware`
> (the handler runs once and `retry` does not re-run it),
> `route::tests::test_dlq_and_retry_batch_integration`,
> `middleware::transform::tests::test_rejected_message_reaches_the_dlq_through_the_config_wiring`,
> and `reference_docs_test::publisher_middleware_wraps_last_entry_outermost`, and is
> documented on `apply_middlewares_to_publisher` in `src/middleware.rs`.

### What exists

| Name | Input | Output | Feature | Purpose |
|---|:---:|:---:|---|---|
| [`retry`](#retry) | – | ✅ | – | Exponential-backoff retry of failed sends |
| [`dlq`](#dlq) | – | ✅ | – | Route permanently-failed messages to another endpoint |
| [`transform`](#transform) | ✅ | ✅ | – | Declarative JSON mapping, coercion, validation |
| [`id`](#id) | ✅ | – | – | Derive a replay-stable business identity into `mqb.id` |
| [`filter`](#filter) | ✅ | ✅ | `filter` | Keep only the messages matching an expression |
| [`deduplication`](#deduplication) | ✅ | – | `dedup` | Drop repeated keys within a TTL |
| [`weak_join`](#weak_join) | ✅ | – | – | Correlate and join related messages |
| [`buffer`](#buffer) | ✅ | ✅ | – | Coalesce single sends into batches |
| [`limiter`](#limiter) | ✅ | ✅ | – | Cap throughput to a message rate |
| [`delay`](#delay) | ✅ | ✅ | – | Fixed delay per receive/send |
| [`timeout`](#timeout) | – | ✅ | – | Fail a send that does not finish in time as retryable |
| [`metadata`](#metadata) | ✅ | ✅ | – | Set, rename and remove message metadata |
| [`cookie_jar`](#cookie_jar) | ✅ | ✅ | – | Persist HTTP cookies / session values across messages |
| [`encryption`](#encryption) | ✅ | ✅ | `encryption` | AEAD-encrypt payloads on send, decrypt on receive |
| [`compression`](#compression) | ✅ | ✅ | `compression` | Compress payloads on send, decompress on receive |
| [`pack`](#pack) | – | ✅ | – | Combine a batch into one physical transport message |
| [`unpack`](#unpack) | ✅ | – | – | Split a packed physical message back into messages |
| [`metrics`](#metrics) | ✅ | ✅ | `metrics` | Emit throughput/latency/error metrics |
| [`otel`](#otel) | ✅ | ✅ | `otel` | OpenTelemetry span per message, continuing `traceparent` |
| [`lookup`](#lookup) | ✅ | ✅ | – | Enrich each message with other endpoints' responses |
| [`aggregate`](#aggregate) | ✅ | ✅ | `aggregate` | Keep a running state per key and write it into each message |
| [`parallel`](#parallel) | ✅ | ✅ | – | Run the entries above it on several batches at once |
| [`random_panic`](#random_panic) | ✅ | ✅ | – | Fault injection for testing |
| [`custom`](#custom-middleware) | ✅ | ✅ | – | Your own middleware via a registered factory |

> **Two kinds of compression.** The [`compression`](#compression) *middleware* compresses
> each message **payload** on any transport and decompresses it on the far side. Separately,
> the batch `compression` *field* on the `file` and `object_store` endpoints (`none` / `gzip`
> / `lz4` / `zstd`, same `compression` feature) compresses whole write batches so the file
> stays decodable with `zcat` / `lz4 -d`. Use the field for CLI-readable data at rest, the
> middleware for over-the-wire payloads. Stacking compression with the
> [`encryption`](#encryption) middleware only works in one order — the codec must run
> **before** the cipher, since ciphertext does not compress. On an output that means
> listing `encryption` *before* `compression`, so compression ends up outermost of the
> two: see [compress-then-encrypt over the wire](#compress-then-encrypt-over-the-wire).
> For compressed-and-encrypted data at rest, prefer the endpoints' own
> `compression`/`encryption` fields, which do this per write batch.

**Putting a middleware on the wrong side is a hard startup error**, so check the table above:

- `dlq` / `retry` on an input. A route that started without the retries or the dead-letter
  queue its config names would be worse than one that refuses to start.
- `deduplication`, `weak_join` and `id` on an output. Deduplication
  cannot work on the publish side, and silently starting an un-deduplicated route is worse
  than refusing to start. `pack` on an input and `unpack` on an output are hard errors too —
  the pair is directional.

A middleware whose feature is not compiled in (`deduplication` without `dedup`, `metrics`
without `metrics`, `otel` without `otel`, `aggregate` without `aggregate`) is likewise a startup error, not a silent no-op.
Without their feature, a host built with `plugin` takes `filter`, `deduplication`, `encryption`,
`compression` and `aggregate` from the [full plugin](PLUGINS.md#all-built-in-endpoints-as-one-plugin),
in the listed order; it fails as above only when no such plugin is loaded. `metrics` and `otel`
always need the host's own feature.

---

### `retry`

Retries failed sends with exponential backoff. Output only. On an input the route fails at start.

| Field | Type | Default |
|---|---|---|
| `max_attempts` | integer | `3` |
| `initial_interval_ms` | integer | `100` |
| `max_interval_ms` | integer | `5000` |
| `multiplier` | float | `2.0` |

```yaml middleware
- retry: { max_attempts: 5, initial_interval_ms: 200, max_interval_ms: 10000, multiplier: 2.0 }
```

Only `Retryable` and connection errors are retried; `NonRetryable` failures pass straight
through. Once attempts are exhausted the error is marked so a following `dlq` treats it as
permanent. Pair the two.

### `dlq`

Sends permanently-failed messages to a separate endpoint instead of failing the batch. Output only.
On an input the route fails at start.

| Field | Type | Default |
|---|---|---|
| `endpoint` | Endpoint | required |
| `handler_errors` | bool | `true` |

```yaml middleware
- dlq:
    endpoint:
      file: { path: "dead-letters.jsonl" }
```

Captures `NonRetryable` failures and `Retryable` ones whose retries are exhausted. Connection
errors are **not** dead-lettered — they propagate so the route can reconnect. A message the
output's handler rejects with a `NonRetryable` error goes to the same endpoint, with the error
in `mq_bridge.dlq.error`, although the handler runs outside the middlewares (see [Ordering](#ordering--read-this-before-combining-middleware)).
With `handler_errors: false` the `dlq` only takes what failed on the way to the sink; the route
drops and counts a handler's rejections, as it does without a `dlq`, and never redelivers them:

```yaml middleware
- dlq:
    endpoint:
      file: { path: "dead-letters.jsonl" }
    handler_errors: false
```

The DLQ endpoint
is a full endpoint, so it can itself have middleware. If the DLQ send fails with a connection
error that error propagates rather than silently dropping the message. After any other DLQ
failure only the messages the sink rejected are redelivered.

When a sink refuses only some messages of a batch, they are dead-lettered as a `transform` listed
ahead of the `dlq` left them. When it refuses the whole batch, the `dlq` takes the batch as it got
it: with the changes of a `transform` listed after the `dlq`, which runs first, but not of one listed
ahead of it, and including messages a `filter` listed ahead of it would have dropped.

**Without a `dlq` middleware**, a message that fails permanently — a data/type
error the sink rejects — is logged at `error` level and
**dropped**, and the route keeps processing the rest of the batch. `dlq` is the only retention
mechanism: `retry` alone does not retain a permanently-failed message nor prevent it from being
dropped — it only re-attempts `Retryable` errors (a connection error is passed straight through
for the route to reconnect on, not retried), then hands a still-failing message on to be dropped
(or to a following `dlq`). This is why a sink that fails with a *connection* error never reaches
its `dlq`, whether it is a route's sole output or one leg of a `fanout`. This tolerate-and-continue
policy keeps one bad message from halting the whole stream, but it means a *systematic* failure
(e.g. every row hitting a column-type mismatch) drains the input while committing nothing and
still ends `completed`. Add a `dlq` to capture the failures for inspection/replay, or watch the
route's logs — a burst of `Dropping message … due to non-retryable error` is the signal. Note
that transient errors are handled separately: several endpoints retry connection/timeout errors
internally, and the `retry` middleware adds backoff on top, so only genuinely permanent errors
reach this drop path.

### `transform`

JSON reshaping with field mapping, Zen Expression, and schema processing, in that order.

| Field | Type | Default |
|---|---|---|
| `mapping` | map of output field → rule | `{}` |
| `expression` | Zen Expression returning the output document | – |
| `schema` | inline JSON Schema subset | – |
| `schema_file` | path to a schema file | – |
| `coerce` | bool | `true` |
| `apply_defaults` | bool | `true` |
| `coerce_empty_as_null` | bool | `false` |
| `on_error` | `reject` \| `pass_through` | `reject` |

`schema` and `schema_file` are mutually exclusive. A mapping rule is a bare path string or
`{ path, default, required }`.

`schema` must be a JSON *object*, not a string containing one. A flat `key=value` middleware
syntax (such as the `|transform?schema=…` form in a connection URI) can only pass strings, so
it cannot express `schema` or any mapping rule beyond a bare path — use `schema_file`, or move
the route into a config file.

```yaml middleware
- transform:
    mapping:
      firstName: "$.first_name"
      id: "$.user_id"
      "address.city": { path: "$.city", default: "unknown" }
    schema_file: "schemas/user.json"
```

For calculated output, use `expression` (available with the `zen` Cargo feature):

```yaml middleware
- transform:
    mapping:
      first: "$.first_name"
      last: "$.last_name"
    expression: >-
      { fullName: first + ' ' + last, source: meta.source }
```

Paths accept `$.field`, `$.a.b`, and `$.items[0]`; the `$.` prefix is optional. Dots in the
*output* key nest the result. An absent optional source field is omitted rather than emitted
as null. Paths have no quoting, so a source key that itself contains `.` or `[` (a CSV header
such as `price.usd`) cannot be addressed: the path reads it as nesting and finds nothing.
Error paths spell such keys unambiguously, as `$['price.usd']`.

Schema keywords honoured: `type`, `properties`, `required`, `default`, `items`, `nullable`
(also `"type": ["string","null"]`), `enum`, `contentMediaType`, `contentSchema`. Everything
else is ignored, so an existing fuller schema can be used as-is. Coercions are limited to the
lossless ones: `string → integer`, `string → number`, `string → boolean` (`true`/`false`/`1`/`0`),
`number → string`. `string → number` keeps integral text an exact integer (`"42"` → `42`,
`"9007199254740993"` unrounded); other text goes through f64, so digits beyond ~17
significant ones are rounded.

#### Empty strings

CSV and many SQL exports spell "no value" as an empty string. `coerce_empty_as_null: true`
reads every `""` the schema visits as `null`, which is then handled like any other null —
a `nullable` field keeps it, a `default` replaces it:

```yaml middleware
- transform:
    coerce_empty_as_null: true
    schema:
      type: object
      properties:
        note: { type: string, nullable: true }
        tier: { type: string, default: standard }
```

`note: ""` arrives as `null` and `tier: ""` as `"standard"`. A field that is neither
nullable nor defaulted is rejected, naming the coercion. Only fields the schema declares are
affected; `" "` is not empty.

#### Embedded JSON

A field carrying a JSON document as a string is decoded by `contentMediaType`, following
JSON Schema 2020-12:

```yaml middleware
- transform:
    schema:
      type: object
      properties:
        payload:
          type: string
          contentMediaType: application/json
          contentSchema:
            type: object
            properties:
              qty: { type: integer }
```

The string is replaced by the parsed document, and `contentSchema` — if given — is applied to
it with the same coercion, defaults and validation as anywhere else, so the inner `qty: "7"`
arrives as `7`. Without `contentSchema` the value is parsed but not validated. A root-level
schema of this shape decodes a double-encoded message body.

This is **not** a coercion, and `coerce: true` never performs it: widening `"42"` to `42` is
lossless, whereas evaluating a string as a document is a parse that can succeed on input never
meant as JSON. It is opt-in per field, as the JSON Schema spec requires. Note that the spec
treats `contentSchema` as annotation-only; applying it is the opt-in behaviour it carves out.

Media types ending in `+json` (and `text/json`) are decoded too; parameters like
`; charset=utf-8` are ignored. A media type we cannot decode, or one paired with a
`contentEncoding`, leaves the string untouched rather than failing. A string that does not
parse fails with kind `content`:
`transform failed at $.payload [content]: contentMediaType is JSON but the string does not parse: ...`.

Failures are always non-retryable and name the field, e.g.
`transform failed at $.items[1].qty [coercion]: cannot coerce string "oops" to integer`.
On an **output** endpoint the message is failed so a following `dlq` captures it; on an
**input** endpoint it is dropped from the batch and acknowledged, keeping invalid data out of
the route. `on_error: pass_through` instead forwards the original payload with the reason in
the `mqb.transform_error` metadata key, which a [`switch`](#switch) can route on.

Schemas and paths compile once at startup; `schema_file` is read a single time. A `transform`
with neither stage configured leaves the payload untouched without parsing it.

On an output, a `retry` listed *after* a `transform` transforms messages again that the sink did not
take, starting from the already transformed payload. List `retry` before the `transform` unless
applying it twice gives the same result; it then repeats only the send.

### `id`

Renders a template into the `mqb.id` metadata key, giving a message a **business identity**
that survives a re-read. Input only.

The value is a bare interpolation template string (see `${namespace:selector}`).

```yaml middleware
- id: "%{payload:order_id}"
```

Most sources mint a fresh `message_id` on every read, so it identifies the *delivery*, not the
record — see [DELIVERY.md](DELIVERY.md#sources-what-identity-you-get) for which ones do carry a
stable id. `mqb.id` fills that gap: derived from the message itself, it is the same on every
re-read. Unlike `message_id` (a `u128`) it keeps the key as a string, so a sink can use it
verbatim, and unlike `mqb.src.*` it is **not** stripped on publish — an identity describes the
record, not the hop, so it propagates downstream.

**Order matters, and not the way it reads.** Consumer middlewares wrap in reverse, so the entry
*closest to the end of the list* touches an incoming message *first*. Anything that consumes
`mqb.id` must therefore be listed **before** the `id` that produces it:

```yaml middleware
- deduplication: { store: "sled:///var/lib/mq-bridge/dedup", ttl_seconds: 3600, key: "%{metadata:mqb.id}" }
- id: "%{payload:order_id}"
```

Reversing those two leaves `mqb.id` unset when `deduplication` reads it, which falls back to
`message_id` with only a warning. Pinned by
`middleware::id::tests::the_last_listed_consumer_middleware_runs_first`.

**A partial identity is no identity.** The key is set only when *every* selector in the template
resolves; if any one is missing the message passes through with `mqb.id` unset (warned once per
route, then at `debug`). This matters for multi-part templates: `"%{payload:tenant}-%{payload:order_id}"`
would otherwise render `"acme-"` for every message missing `order_id` and hand them all the same
identity — which, used as a `deduplication` key, drops all but the first.

Malformed templates fail at startup, and so does a template with no `${...}` token at all, since a
constant would give every message one identity.

### `filter`

Keeps only the messages for which an expression is true; the rest are dropped. Input and
output. Requires the `filter` feature (pulls the `zen-expression` engine), which is part of
`middleware`/`full` but **not** of `portable`.

The value is a bare expression string, or a map when you need `on_error`:

```yaml middleware
- filter: "amount > 100"
```

```yaml middleware
- filter:
    expression: "amount > 100"
    on_error: drop
```

| Field | Type | Default | |
|---|---|---|---|
| `expression` | string | required | The expression. |
| `on_error` | `fail` \| `drop` | `fail` | What to do with a message the expression cannot evaluate. `fail` fails the batch on an input. On an output it fails only that message, for good: a `dlq` takes it, without one it is dropped, and the route goes on. `drop` logs a warning and drops the message like a non-matching one. |

**Put it on the input whenever you can.** A filter on the input drops the message before the
rest of the pipeline touches it, and acknowledges it at the source; on the output the
message has already paid for the whole route.

When filtering splits a full input batch, the consumer reads additional full source batches
until it refills the requested batch size. A naturally short source batch remains a flush
boundary, so live routes do not wait indefinitely merely to fill a batch. Messages already kept
wait at most 5 ms for each further read; on `memory`, `http`, `websocket` and `grpc` inputs only
what is already waiting is added. This lets sinks such as MongoDB continue using bulk writes after
filtering without adding input buffer middleware.

**What an expression can read:**

- **Payload fields by bare name**, including nested paths — `amount`, `order.status`. The
  payload must be a JSON object; anything else is an error (see below).
  Indexed paths such as `items[0].qty` are unsupported: an expression that uses one is
  rejected at startup rather than silently dropping every message.
- **Metadata under the reserved `meta.` prefix** — `meta.http_status_code`,
  `meta.kind`. Metadata is **always text**, and so are all CSV fields and a SQL source's
  `numeric` and timestamp columns. Comparing one against a **numeric literal** reads it as a
  number, so `meta.http_status_code >= 400` needs no cast. The literal is what decides:
  `zip == "01234"` stays a string comparison, and `number()` is still required where no
  literal names the intent (`meta.a > meta.b`, `amount > 100 * 2`) or where the text is not a
  number at all.

If an expression names no payload field at all, the payload is never parsed — a
metadata-only filter costs no JSON decode.

```yaml middleware
- filter: "order.status == \"open\" and meta.retry_count < 3"
```

`&&` and `||` are rewritten to `and` / `or` for you, so both spellings work.

A field that is absent is supplied to the expression as `null`, so an `or` branch or negation
can still match. A `null` or non-scalar field (an array or object where the expression expects
a scalar) logs a warning. A payload that is not a JSON object, or an
expression that does not evaluate to a boolean, is an **error**: on an input it fails the
batch, on an output only that message, as a `NonRetryable` failure that a `dlq` can take. Those
are configuration mistakes, and dropping every message silently would hide them. Set `on_error: drop`
when a source legitimately mixes in messages the expression cannot read.

To send the non-matching messages somewhere instead of discarding them, use
[`switch`](#switch)'s `when` mode rather than a filter.

**With an `object_store` sink on `name_by: auto`, the route switches to `write_time` names.**
A source-range name covers one *contiguous* run of source positions, so a batch with holes
punched in it would be written as one object per surviving run — a filter keeping 80% of rows
turns one upload into roughly a hundred. The route logs one line at startup saying it made the
switch. The same applies to every other middleware that removes messages from a batch
(`deduplication`, `weak_join`, `transform` with `on_error: reject`) and to a `switch` in `when`
mode with no `default`. Set `name_by: source_position` explicitly to keep replay-safe names and
accept the fragmentation.

---

### `deduplication`

Drops messages whose key was already seen within the TTL. Input only. Requires the `dedup`
feature (pulls `sled`).

| Field | Type | Required |
|---|---|---|
| `store` | string | one of `store`/`sled_path` |
| `sled_path` | string | one of `store`/`sled_path` |
| `ttl_seconds` | integer | yes |
| `key` | string | no (defaults to `message_id`) |
| `replay_response` | bool | no (default `false`) |

`key` is an interpolation template (see `${namespace:selector}`), typically
`"%{payload:order_id}"`. Without it the key is the `message_id`, which most sources
regenerate on every read — so re-reading the same source deduplicates nothing and only
in-flight redeliveries are suppressed. Set `key` to a business key whenever you need
dedup to survive a re-read.

`store` selects the backend by URL scheme:

- `sled:///path[?durable=true]` (or a bare path) — a local sled database; per-process, not
  cluster-wide. sled writes to disk in the background, about every 500 ms, so a killed
  process can lose its newest markers and reprocess those messages. `?durable=true` flushes
  before every source ack instead, at the price of one disk sync per batch.
- `memory://[name][?max_keys=N]` — process memory, the fastest store (~3x sled). Keys are
  compared exactly and survive reconnects and redeploys, but not a restart. Routes that name
  the same store share it; the name defaults to the route's. `max_keys` (default 1,000,000)
  caps it: past the cap the oldest keys are evicted before their TTL, so later copies of them
  pass through again (a warning is logged once).
- `mongodb://host/db[/collection]` — a shared collection, so multiple instances of a route
  deduplicate against one another. Requires the `mongodb` feature. Expiry is judged on read,
  so a `ttl_seconds` boundary is honoured exactly; the TTL index only reclaims space
  afterwards (MongoDB's sweep can lag by up to a minute). The collection defaults to
  `mqb_dedup_<route>`. Point it at the same
  deployment your sink already uses to avoid running extra infrastructure.
- `postgres|mysql|mariadb://…[/table]` or `sqlite://…` — a shared SQL table (`dedup_key` PK,
  `expire_at`), so multiple instances deduplicate against one another. Requires the `sqlx`
  feature. SQL has no native TTL, so expired rows are swept periodically; the table defaults
  to `mqb_dedup_<route>`. A SQLite URL is a file path with no table slot, so it always uses
  the default.

`sled_path` is the legacy spelling of a local sled store and is equivalent to `store: "sled://<path>"`.

A shared store's default collection/table is named after the route, so replicas of one route
must run under the same route name. mq-bridge-app runs a route under an internal name
(`ui_collector_route_<hex>`), so there the default is not the YAML name; name the collection or
table in the URL to choose it. SQLite URLs have no table slot, so a SQLite store keeps that
per-run default. A copy whose key is still in flight elsewhere waits for that
delivery instead of being dropped; a failed delivery releases its key at once. A delivery in
flight keeps its key however long the sink takes; only the key of a holder that died is freed,
after five seconds. The ordering and its crash windows are in [DELIVERY.md](DELIVERY.md#the-deduplication-middleware).

`replay_response: true` answers a duplicate request with the reply its first delivery produced,
stored next to the marker for the TTL — for request/reply inputs whose callers retry. Off by
default.

```yaml middleware
- deduplication: { store: "sled:///var/lib/mq-bridge/dedup", ttl_seconds: 3600 }
```

```yaml middleware
- deduplication: { store: "sled:///var/lib/mq-bridge/dedup?durable=true", ttl_seconds: 3600 }
```

```yaml middleware
- deduplication: { store: "memory://orders?max_keys=5000000", ttl_seconds: 600, key: "%{payload:order_id}" }
```

```yaml middleware
- deduplication: { store: "mongodb://localhost:27017/etl", ttl_seconds: 3600 }
```

```yaml middleware
- deduplication: { store: "postgres://user:pass@localhost/etl", ttl_seconds: 3600 }
```

```yaml middleware
- deduplication: { store: "sled:///var/lib/mq-bridge/dedup", ttl_seconds: 3600, key: "%{payload:order_id}" }
```

```yaml middleware
- deduplication: { store: "sled:///var/lib/mq-bridge/dedup", ttl_seconds: 600, key: "%{metadata:idempotency-key}", replay_response: true }
```

When MongoDB is your sink and messages carry a business key, prefer the sink's own unique
index (`id_field`, which also accepts templates, on the mongodb output) over this middleware — the target collection then
*is* the deduplication authority, with no second write. See the idempotency notes in README.

### `weak_join`

Correlates messages by a metadata key and emits them as one joined message. Input only.

| Field | Type | Default |
|---|---|---|
| `group_by` | string (metadata key) | required |
| `expected_count` | integer | required |
| `timeout_ms` | integer | required |
| `branch_by` | string (metadata key) | – |
| `required` | list of branch names | `[]` |
| `on_timeout` | `fire` \| `discard` | `fire` |
| `ack` | `on_join` \| `on_receive` | `on_join` |

```yaml middleware
# Count mode: wait for any 3 messages sharing a correlation_id, emit a JSON array.
- weak_join: { group_by: "correlation_id", expected_count: 3, timeout_ms: 5000 }

# Branch mode: wait for named branches, emit a branch-keyed JSON object.
- weak_join:
    group_by: "correlation_id"
    expected_count: 2
    timeout_ms: 5000
    branch_by: "source"
    required: ["inventory", "pricing"]
    on_timeout: discard
    ack: on_join
```

`group_by` reads message **metadata** only — never the payload. A message that lacks the key
falls into a shared `"default"` group, so a mistyped key or a source that never sets it joins
unrelated messages instead of failing. If the value lives in the payload, lift it into metadata
first (a `transform` mapping, or the source's own metadata options).

Setting `branch_by` switches to branch mode, where `required` overrides `expected_count`.
On timeout an incomplete group is either emitted partially (`fire`) or dropped (`discard`).
A discarded group's members are acknowledged at once.

With `ack: on_join` (the default) a buffered message is acknowledged only once the joined
message it went into is committed downstream; a Nack of the joined message nacks its members,
and a crash before a group completes redelivers them. On a source that needs ordered commits
(Kafka, file, SQL) a source batch is committed only after every older batch is, so an open
group holds back later commits for up to `timeout_ms`. The source must also let enough
messages stay unacknowledged: with a prefetch limit (`prefetch_count` on AMQP and
NATS) below the number of messages held in open groups, groups can only finish by
timeout. `ack: on_receive` acknowledges on receipt instead, which avoids that limit but loses
the buffered members on a crash.

### `buffer`

Accumulates single sends and forwards them as one batch. Input and output.

| Field | Type | Required |
|---|---|---|
| `max_messages` | integer | yes |
| `max_delay_ms` | integer | yes |

```yaml middleware
- buffer: { max_messages: 500, max_delay_ms: 20 }
```

Flushes when either bound is hit. Useful in front of an endpoint whose per-call overhead
dominates. Adds up to `max_delay_ms` of latency.

On an input, `buffer` works on `memory`, `http`, `websocket` and `grpc` in server mode, and on a
`custom` Rust endpoint whose consumer returns `true` from `receive_is_cancel_safe`. It must be the
last entry in the input's `middlewares`. It only collects with `max_delay_ms` above 0: the input
already hands over everything that is waiting, up to the route's `batch_size`.

On an output, each caller of a single send gets its own result back: its response, its
error, or the acknowledgement. A response is matched to its request by message id. Placed
after a [`lookup`](#lookup) or an [`aggregate`](#aggregate), `buffer` therefore lets
concurrent single sends share one batched lookup or one store round trip.

`max_delay_ms: 0` on an output adds no wait. A send goes out at once when nothing is in
flight; sends that arrive while a batch is in flight leave together as the next batch, so
batches grow with the load:

```yaml middleware
- buffer: { max_messages: 500, max_delay_ms: 0 }
```

Only one batch is in flight at a time, with any `max_delay_ms`.

On an output, `buffer` only merges sends from callers that wait at the same time. A route
at `concurrency: 1` reads the next batch while one is sent, but never sends two at once, so
there is never a second caller: every batch smaller than `max_messages`
waits the full `max_delay_ms` and leaves alone. To get larger sink batches from one worker,
raise the route's `batch_size` instead.

With route `concurrency` greater than 1, buffering preserves order inside each batch but
does not guarantee source order across concurrent destination writes. Use `concurrency: 1`
when destination order matters; route validation emits a warning for this combination.

### `limiter`

Paces throughput to a target rate. Input and output.

| Field | Type | Required |
|---|---|---|
| `messages_per_second` | float (> 0) | yes |

```yaml middleware
- limiter: { messages_per_second: 250 }
```

Best-effort pacing that accounts for batch size, not just call count.

### `delay`

Sleeps a fixed duration before each receive or send. Input and output.

| Field | Type | Required |
|---|---|---|
| `delay_ms` | integer | yes |

```yaml middleware
- delay: { delay_ms: 100 }
```

Mainly for testing and for crude pacing of a downstream system; prefer
[`limiter`](#limiter) for real rate control.

### `timeout`

Bounds each send. A send still pending after `timeout_ms` is dropped and fails as
`Retryable`, instead of blocking the route forever. Output only; on an input it fails at
startup.

| Field | Type | Required |
|---|---|---|
| `timeout_ms` | integer | yes |

```yaml middleware
- timeout: { timeout_ms: 30000 }
- retry: { max_attempts: 3 }
```

List it **before** `retry`, so every attempt gets its own bound. The sink may already
have accepted a batch that timed out, so a retry can deliver it twice.

Without this middleware a stuck send is still visible: a route whose send has been
pending for a minute reports `healthy: false` with `details.state: "send pending"`.

### `metadata`

Sets and removes message metadata. Input and output.

| Field | Type | Default |
|---|---|---|
| `set` | map string→string, values may be [placeholders](#placeholders) | `{}` |
| `remove` | list of strings, exact names | `[]` |

```yaml middleware
- metadata:
    set: { tenant: "acme", order_id: "%{payload:id}" }
    remove: ["correlation_id"]
```

The payload stays as it is. Metadata that a broker or HTTP endpoint sends on as headers is changed
there too, so the example keeps `correlation_id` out of an HTTP response.

- **A handler's output always has a `correlation_id`**: its own, else the input message's, else the
  input's `message_id` in hex. To leave it out, list `metadata` on the **output**; a handler
  behind an input `metadata` adds it again. Don't remove it in front of a `stream_buffer`, which
  refuses messages without one. `memory`, `kafka` and `mongodb` inputs put the request's id back
  into a request/reply answer.
- **Rename** by setting the new key from the old one:
  `{ set: { new: "%{metadata:old}" }, remove: ["old"] }`. Every template reads the message as it
  arrived, so the order of the entries in `set` doesn't matter.
- **A template that doesn't resolve removes its key**, so a value the sender put there can't pass
  as a derived one.
- **In `http_path` and `http_query` values are percent-encoded** (`/`, `?`, `&` and `#` too), so
  they can't change the URL an `http` output sends to. Append `| raw` to a token to splice it verbatim.
  Encoding doesn't help against `.` and `..`: a message whose value would make one of these a whole
  segment of `http_path`, as `..` or `../admin` do, fails without a retry. On an input it is logged
  and dropped.
- A message that fails to send goes back to `retry` or `dlq` with its original metadata.
- Startup errors: no entry at all, a key in both fields, an empty key, the reserved
  `mqb.src.*` (replay position) and `mqb.pack.*` keys, and an `http_path` with a `.` or `..`
  segment of its own, also as `%2e`, next to an escaped value.
- **With [`pack`](#pack) on an output, list `metadata` after it** to change the records, because
  the last entry runs first. In `[metadata, pack]`, `pack` runs first: `metadata` then changes only
  the packed message, and the records inside keep the keys it removes.
- A fixed value or a removal keeps block transfer possible, where the source hands over many
  records as one block. A template in `set` turns that off, because the value may differ per
  record; a listed `pack` still packs.

### `cookie_jar`

Persists HTTP cookies and arbitrary session values across messages. Input and output.

| Field | Type | Default |
|---|---|---|
| `shared_scope` | string | – (per-instance store) |
| `cookie_metadata_key` | string | `cookie` |
| `set_cookie_metadata_key` | string | `set-cookie` |
| `capture_metadata_keys` | list of strings | `[]` |
| `export_metadata_prefix` | string | – |
| `inject_metadata` | map string→string | `{}` |
| `max_cookies` | integer — cap per session store | `256` |

```yaml middleware
- cookie_jar:
    shared_scope: "login-session"
    capture_metadata_keys: ["x-csrf-token"]
    export_metadata_prefix: "session."
```

Reads `set-cookie` from responses and injects `cookie` into later requests. With
`shared_scope`, instances using the same name share one store across endpoints and routes in
the process — that is how a login route and a data route reuse one session. A response with
several `Set-Cookie` headers arrives as one `set-cookie` value with one cookie per line, and
each line is stored.

A jar is one session. It also stores the `cookie` value of every message that passes it, so do
not put it on an input that serves several clients (an `http` server): their cookies would be
merged and sent on with each other's requests. `export_metadata_prefix` copies cookie values
into message metadata, which travels on to sinks and a `dlq`.

Cookie names are chosen by the server, so the jar is bounded: `Max-Age=0` (or negative)
deletes a cookie, and once `max_cookies` is exceeded the least recently set entries are
dropped. `Expires` is **not** parsed — use `Max-Age`, which every modern server also sends.

### `encryption`

Encrypts each message **payload** into a self-describing AEAD envelope on the output side
and decrypts it on the input side. Metadata and routing keys stay in the clear. Input and
output. Requires the `encryption` feature.

| Field | Type | Default |
|---|---|---|
| `cipher` | `xchacha20poly1305` \| `aes256gcm` | `xchacha20poly1305` |
| `key_id` | string | `default` |
| `key` | string — base64-encoded 32-byte key; `${env:VAR}` reads it from the environment | required |
| `decrypt_keys` | map key_id → key | `{}` |
| `authenticate_metadata` | list of metadata keys bound into the AEAD tag (middleware only) | `[]` |
| `on_error` | `drop` \| `fail` — what an input does with a payload it cannot decrypt (middleware only) | `drop` |

```yaml middleware
- encryption: { key: "${env:MQB_ENC_KEY}" }
```

The envelope records the cipher and `key_id`, so key rotation works by sealing with a new
`key_id`/`key` while listing the old key under `decrypt_keys` on the consuming side. Each
payload is authenticated independently, so any bit-level tampering, a torn frame, or a
missing/wrong key fails decryption.

What happens then is set by `on_error`. The default, `drop`, logs the message, **acknowledges
it** and carries on — the route keeps running and the message is gone from the source. That
includes a wrong or missing key, where every message fails: a misconfigured reader then drains
its input. Set `on_error: fail` to stop the route on the first decryption failure instead,
leaving the message unacknowledged.

By default the AEAD binds only the payload (empty associated data): metadata and routing
keys are *not* authenticated against the ciphertext, since they are not guaranteed to
survive transport round-trips (many endpoints regenerate the `message_id` or drop `kind`).
A sealed payload can therefore be replayed under different metadata.

`authenticate_metadata` closes that gap for keys you know survive your transport. Listed
keys stay in the clear but are bound into the tag, so altering, removing or adding one in
transit fails decryption exactly like a tampered payload — no extra field or second key is
needed, since the AEAD tag already is the checksum:

```yaml middleware
- encryption:
    key: "${env:MQB_ENC_KEY}"
    authenticate_metadata: [tenant, mqb.id]
```

Both sides must configure the *same* list; a mismatch surfaces as a decrypt failure. Keys
are bound in the order listed, and an absent key is distinguished from an empty one. These
envelopes are tagged version 2, so adding the field is a one-way switch for data already at
rest or in flight — drain the route first. The field applies to this middleware only; the
`file` / `object_store` at-rest `encryption` fields reject it, since there is no per-message
metadata at that layer. Note that this authenticates
each payload, not the file as a whole — like any append-structured file, an at-rest file
that loses whole trailing frames (truncation at a frame boundary) reads back as a shorter
stream with no error, so rely on the consumer's checkpoint/cursor for completeness rather
than on the encryption layer.

Do **not** combine this middleware with a sink's batch `compression` on the same route:
ciphertext does not compress. For compressed *and* encrypted data at rest, use the `file` /
`object_store` endpoints' own fields instead, which apply compress-then-encrypt per batch:

```yaml endpoint
output:
  file:
    path: "data.enc"
    format: payload
    compression: lz4          # none | gzip | lz4 | zstd  (`compression` feature)
    encryption: { key: "${env:MQB_ENC_KEY}" }
```

Both endpoints accept the same `compression` and `encryption` fields (`object_store`
derives its default object extension from them, e.g. `.jsonl.gz` / `.jsonl.lz4`, and adds a
trailing `.enc` when encryption is on since the object is ciphertext, not a directly
decompressible `.gz`). With `format: parquet` (object_store only) `compression` sets the
Parquet column codec instead and the extension stays `.parquet`. An
encrypted **file** is written as length-prefixed sealed frames (one per batch) and is only
readable through a matching consumer; a compressed-only file stays a standard `.gz`/`.lz4`
stream. File compression/encryption supports only the default `consume` mode. `csv` works
too: the header row is written into the first member, so the decoded stream is a normal CSV
file.

A `csv` sink takes its columns from the first row it writes, in that row's field order. An
`object_store` sink writes each batch as a CSV file of its own, with its own header taken from
that batch's first row; set `columns` when every object must have the same ones.

`csv` on its own means comma-separated, `"`-quoted, with a header record. The `csv` block
describes any other dialect, for the `file` and `object_store` endpoints:

```yaml endpoint
input:
  file:
    path: "export.csv"
    format: csv
    csv:
      separator: ";"          # one character, `tab`, `space`, hex (`0x1f`), or `auto`
      quote: "'"              # one character, or `none`; default `"`
      header: false           # first record is data; a source then needs `columns`
      columns: [id, name]     # replaces the header's names; a sink writes exactly these
```

| Field | Default | Meaning |
| --- | --- | --- |
| `separator` | `,` | Field separator. `auto` (sources only) picks whichever of `,` `;` tab `\|` occurs most often outside quotes in the first record, and `,` on a tie. |
| `quote` | `"` | Quote character; a doubled one inside a quoted field is a literal. `none` reads every byte as data and makes a sink fail a value it would have to quote. |
| `header` | `true` | Whether the first record names the columns. A sink with `false` writes rows only. |
| `columns` | — | Source: the keys to use, instead of the header's. Sink: the columns to write, in this order; other keys are dropped. |
| `nested` | `flatten` | Sink only. `flatten` writes a nested object as one `parent.child` column per leaf; `json` writes its JSON text into one cell. Arrays are always JSON text. |
| `on_mismatch` | `warn` | Sink only. What happens to a record whose keys differ from the columns. `warn` writes it, with missing columns empty and extra keys dropped, and logs once. `fail` rejects the record as non-retryable, so a `dlq` takes it; with `columns` set, only a missing column counts. A source refuses `fail` at start. |

`delimiter` stays the *record* separator and is independent of all this; it only must not
contain the separator or the quote character. Common exports: Excel "CSV UTF-8" in a
semicolon locale is `separator: ";"` (the byte-order mark and CRLF are handled already),
`mongoexport --type=tsv` and `psql -A -F $'\t'` are `separator: tab`, and `psql --csv` and
`COPY … WITH (FORMAT csv)` are the default. PostgreSQL's `COPY` *text* format (backslash
escapes, `\N`) and UTF-16 files are not CSV dialects and are not read.

A row with more fields than the header drops the extras, and one with fewer reads the missing
ones as empty. Each is warned about once per process; a short row is the usual sign of a wrong
`separator`.

A file **source** must declare the same `compression`/`encryption` the data was written with.
A mismatch (wrong key, wrong codec, or a missing field) is a permanent decode failure: the
route ends `failed` with the error in its status, rather than completing as if the file were
empty. Reading a compressed file with no `compression` set is likewise rejected up front by
sniffing the leading magic bytes, so raw compressed bytes are never emitted as messages.

> **f64 precision.** Numbers move through payloads as JSON. serde_json's default parser shifts
> ~1 ULP on ~19% of 17-significant-digit doubles, so a `postgres → file → postgres` hop of a
> `double precision` column can change the last bit. Build with the `float-roundtrip` feature
> for bit-exact float parsing across every endpoint (it trades a little parse speed for it).

### `compression`

Compresses each message **payload** on the output side and decompresses it on the input
side. Metadata and routing keys are untouched. Input and output. Requires the `compression`
feature.

| Field | Type | Default |
|---|---|---|
| `algorithm` | `none` \| `gzip` \| `lz4` \| `zstd` | `zstd` |
| `max_decompressed_bytes` | integer — reject a payload that decompresses larger than this (bomb guard); consumer side only | unset (no limit) |
| `on_error` | `fail` \| `drop` — what an input does with a payload it cannot decompress | `fail` |

```yaml middleware
- compression: { algorithm: zstd }
```

Each payload is compressed independently into a single self-contained member, so this works
over any transport, not just files. `algorithm: none` is a passthrough. A truncated or
corrupt frame is a **permanent** consumer error (the poison message is not re-read
indefinitely), as is a payload that exceeds `max_decompressed_bytes`. Put the same
`algorithm` on both the input and output side of a route.

`on_error: drop` logs such a payload, acknowledges it and carries on with the rest of the
batch, so one bad message does not stop the route:

```yaml middleware
- compression: { algorithm: zstd, on_error: drop }
```

Without `max_decompressed_bytes` a small payload can decompress to gigabytes, and a batch
is decompressed in parallel. Set it on any input that producers you do not control can
write to, for example `67108864` (64 MiB).

Unlike the `file` / `object_store` batch `compression` field — which keeps whole write
batches decodable with `zcat` / `lz4 -d` — this middleware frames per message and is only
readable through a matching consumer. Do not combine it with the [`encryption`](#encryption)
middleware (ciphertext does not compress); for compressed-and-encrypted data at rest, use the
endpoints' own `compression`/`encryption` fields instead.

### `pack`

Combines the messages of one publish batch into a **single physical transport message**, so a
thousand rows cost one transport operation instead of a thousand. **Output only** — pair it
with [`unpack`](#unpack) on the reading route's input.

| Field | Type | Default |
|---|---|---|
| `format` | `mqb` \| `benthos_binary` | `mqb` |
| `max_messages` | integer — logical messages per physical message | `1000` |
| `max_bytes` | integer — body-size threshold that closes a physical message | `4194304` (4 MiB) |
| `drop_message_id` | boolean — leave each `message_id` out, saving 16 bytes per record | `false` |

```yaml middleware
- pack: { max_messages: 1000 }
```

A batch larger than either bound is split into several physical messages, and the final
partial batch is sent like any other. `max_bytes` is a threshold, not a hard cap: a single
message larger than it is sent on its own rather than being dropped.

**Compression is separate.** `pack` has no codec of its own — stack the
[`compression`](#compression) middleware around it and the whole physical message is
compressed, which is where the ratio is best anyway. Order matters
(see [Ordering](#ordering--read-this-before-combining-middleware)); on the output,
`pack` must be outermost of the two so it frames before the codec compresses:

```yaml middleware
- compression: { algorithm: zstd }
- pack: { max_messages: 1000, max_bytes: 4194304 }
- buffer: { max_messages: 1000, max_delay_ms: 20 }
```

`buffer` goes last so it ends up outermost and hands `pack` a full batch. A route already
reads its input in `batch_size` chunks, so `buffer` is only needed when `batch_size` is
small or messages arrive one at a time.

The physical message carries no per-message metadata of its own — only `mqb.pack.count` —
so do not combine `pack` with a sink that interpolates `%{metadata:…}` into a topic,
subject or path. It is likewise incompatible with request/reply: one physical message has
one acknowledgement and cannot carry N replies.

To save 16 bytes per record, set `drop_message_id: true` — the unpacked messages then get
fresh ids. To drop metadata too, use `format: benthos_binary`.

### `unpack`

Splits a physical message written by [`pack`](#pack) back into its logical messages.
**Input only.**

| Field | Type | Default |
|---|---|---|
| `format` | `mqb` \| `benthos_binary` — must match the sender | `mqb` |
| `max_messages` | integer — reject a batch declaring more messages than this | unset (no limit) |
| `on_error` | `fail` \| `drop` — what happens to a physical message that is not a valid batch | `fail` |

```yaml middleware
- unpack: {}
```

A malformed batch, or one over `max_messages`, stops the route by default. `on_error: drop`
logs it, acknowledges it and reads on; all logical messages inside it are lost with it:

```yaml middleware
- unpack: { on_error: drop }
```

Set `max_messages` on an input that producers you do not control can write to: each
record of a few bytes becomes a full message in memory.

The reading list is the **mirror** of the writing one, so `compression` comes *after*
`unpack` — the codec then decompresses the physical message before `unpack` sees it:

```yaml middleware
- unpack: {}
- compression: { algorithm: zstd }
```

With `format: mqb`, unpacked messages behave exactly like any other: payload, metadata,
`message_id` and order are all as they were before packing. `format: benthos_binary` carries
payloads only — an input reading it gets the payloads and their order back, but no metadata
and no `message_id`. Either way `receive_batch` still honours the route's `batch_size` —
anything over it is held and handed out on the next read.

Payloads are sliced out of the physical message rather than copied, so unpacking costs
almost nothing per record — *except* for metadata, which has to be rebuilt into an owned
map (one allocation for the map plus two per key/value pair, per message). On the
`benches/pack_bench.rs` corpus that is the difference between ~64M and ~4.5M records/s.
It is the same price any consumer pays for metadata, and still cheaper than decoding a
per-message metadata frame; but if a pipeline does not need per-record metadata,
`format: benthos_binary` skips it entirely.

A malformed, truncated or foreign payload is a **permanent** consumer error, not a
reconnectable one, so a poison message is not re-read forever. So is an envelope written by
a newer format version.

**Acknowledgement.** The physical message is what the transport acks, so the messages inside
one share its fate. `unpack` holds the source's commit until every message it produced has
been dispositioned, then collapses the group: any `Nack` nacks the whole physical message and
all N are redelivered. Nothing is lost; some may be seen twice. That is the same at-least-once
widening a `batch_size` above 1 already has — pair with [`deduplication`](#deduplication) or
an idempotent sink if duplicates matter.

**Interoperability.** `format: benthos_binary` reads and writes the layout Redpanda Connect's
`archive: binary` / `unarchive: binary` processors use (`u32` big-endian count, then a `u32`
big-endian length before each payload). It carries payloads only — metadata and `message_id`
have nowhere to go:

```yaml middleware
- unpack: { format: benthos_binary }
```

#### Compress-then-encrypt over the wire

`pack`, `compression` and `encryption` compose into the full wire stack, and the
ordering rules decide which way round they have to go. On an **output**, the last entry is
outermost and runs first, so listing them in this order gives
`encrypt(compress(pack(messages)))`:

```yaml middleware
- encryption: { key: "${env:MQB_KEY}" }
- compression: { algorithm: zstd }
- pack: { max_messages: 1000 }
- buffer: { max_messages: 1000, max_delay_ms: 20 }
```

Read the list bottom-up to follow a message: `buffer` collects, `pack` frames the batch
into one physical message, `compression` compresses that whole message, `encryption` seals
the result. Packing first is what makes the compression worth having — the codec sees a
thousand similar records instead of one payload at a time.

The **input** list is the plain mirror, with `unpack` in place of `pack`:

```yaml middleware
- unpack: {}
- compression: { algorithm: zstd }
- encryption: { key: "${env:MQB_KEY}" }
```

Getting either order wrong fails loudly rather than silently: compressing ciphertext
merely wastes time, but decrypting something that was never encrypted, or unpacking
something still compressed, is a permanent error on the first message.

> Asserted by `middleware::pack::tests::pack_compression_and_encryption_stack_in_the_documented_order`.

### `metrics`

Emits a message counter (`queue_messages_processed_total`) and a duration histogram
(`queue_message_processing_duration_seconds`) for the endpoint. Input and output. Requires the
`metrics` feature. Takes no options; its presence enables collection.

```yaml middleware
- metrics: {}
```

Input and output are labelled separately, so attaching it to both sides is meaningful.

Only successful messages are counted; there is no failure counter. On an input a message counts
when it is received, not when it is committed, and the duration includes the time spent waiting
for it to arrive.

### `otel`

Opens an OpenTelemetry span per message and carries its W3C trace context in the
`traceparent` / `tracestate` metadata. Input and output. Requires the `otel` feature. Takes no
options.

```yaml middleware
- otel: {}
```

- **Input**: a `Consumer` span named `<route> receive` that continues the incoming
  `traceparent` and lasts until the message is committed. A Nack or a failed commit marks it
  as an error. The metadata then points at this span, so the output continues the trace.
- **Output**: a `Producer` span named `<route> send`, ending with the send result. The
  published message carries the new `traceparent`, so a downstream service can continue the trace.
- Attributes: `mqb.route` and `messaging.message.id`.

The library only uses the OpenTelemetry API; the host exports the spans. The middleware
activates itself when a tracer provider is installed (`opentelemetry::global::set_tracer_provider`,
re-exported as `mq_bridge::opentelemetry`) **before the route starts**. Without one it is left
out of the chain at startup and costs nothing per message. `mq-bridge-app` installs an OTLP
HTTP exporter when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set;
`OTEL_SERVICE_NAME` defaults to `mq-bridge-app`.

The activation check starts one unsampled `mq-bridge.probe` span per middleware. The default
parent-based sampler drops it, but an `always_on` sampler exports it.

### `lookup`

Asks other endpoints per message and writes their responses into the payload. Input and
output. The typical use is enriching an event with records fetched by key, then routing on
whether they were found. On an input, the handler already sees the enriched message.

| Field | Type | Default |
|---|---|---|
| `from` | endpoint | must answer with a response; required unless `entries` is set |
| `into` | dotted payload path, or `$` for the whole payload | required with `from` |
| `metadata` | map string→template | `{}` |
| `payload` | template | the message's own payload and metadata |
| `entries` | list of `{from, into, metadata, payload}` | `[]`; further lookups |
| `concurrency` | integer | `16` requests in flight per entry, when `from` cannot answer a batch at once |

Values from the message are escaped: in `http_path` and `http_query` they are percent-encoded
(`/`, `?`, `&` and `#` too), and in a `payload` that is JSON (its `content-type` metadata says
so, or it starts with `{` or `[`) they are JSON-escaped, as in a [`static`](#static) body.
Append `| raw` to a token to splice it verbatim. A message whose value would make `.` or `..` a
whole segment of `http_path`, as `..` or `../admin` do, fails without a retry, because many servers
resolve it to another path. A template with such a segment of its own, also as `%2e`, next to an
escaped value is a startup error.

JSON escaping only protects a token inside quotes, such as `"%{payload:id}"`. Without quotes, as
in `[%{payload:id}]`, the value `0,1` adds an array element. Quote the token, or check that the
value is a number before the `lookup`.

```yaml middleware
- lookup:
    from:
      http:
        url: "http://users:8080"
        pass_through_status: true
    metadata:
      http_path: "/users/%{payload:user_id}"
      http_method: GET
    into: user
```

- `metadata` and `payload` are [placeholder templates](#placeholders), rendered against the
  outgoing message. `metadata` is added to the request, so it sets `http_path`, `http_method`
  or `http_query` on an `http` endpoint. Those three keys are not inherited from the message.
- The response is parsed as JSON; a non-JSON response is written as a string. An empty
  response, or HTTP status 404, writes `null`. The metadata `lookup.found` is `true` or
  `false`, for a following [`switch`](#switch). An array is written as an array; an empty one
  is written as `[]` and counts as not found.
- An `http` source always hands its status to the lookup: 404 is "not found", 401, 403, 408,
  429 and 500 to 504 are retryable, any other 4xx fails the message. `pass_through_status`
  need not be set; set it on the endpoint when the `http` source sits behind a `ref`.
- `from` must answer: `http`, `static`, `nats` / `memory` with `request_reply: true`,
  `mongodb` with `find` or `aggregate_query`, `sqlx` or `clickhouse` with `lookup_query`, `http_bulk` with `query`, or `grpc` to an
  mq-bridge `grpc` input whose route replies. An endpoint that only acknowledges fails the
  message as non-retryable.
- `mongodb.find` is an Extended-JSON filter template and answers with the first matching
  document; `sqlx.lookup_query` binds `%{payload:…}` / `%{metadata:…}` tokens like
  `insert_query` and answers with the first row as a JSON object. Neither adds a write of its own
  (a `lookup_query` that writes, e.g. `INSERT … RETURNING`, runs as given and is logged at startup);
  they also set `mongodb.found` / `sqlx.found`.
- `lookup_result: all` on `mongodb`, `sqlx` or `clickhouse` answers with an array of every
  record instead of the first one, see [All records](#all-records-lookup_result-all).
- `clickhouse.lookup_query` takes the same tokens and sends each as a typed query
  parameter (`Int64`, `UInt64`, `Float64`, `Bool`, `String`; a missing field is `NULL`), so
  compare against a matching column or wrap it, e.g. `toDate(%{payload:day})`. Add `LIMIT 1`
  (not with `lookup_result: all`) and no `FORMAT` clause. It sets `clickhouse.found`; a query error (HTTP 4xx other than 408
  / 429) is non-retryable.
- On Postgres, cast placeholders to the column type (`WHERE id = %{payload:author_id}::int`):
  tokens are bound untyped, and a field missing from the payload (e.g. on a CDC delete) is
  bound as text. Cast `NUMERIC`, `TIMESTAMPTZ` and similar result columns to `::text`; the
  `Any` driver cannot decode them and fails the message as non-retryable.

**Batched lookups.** Put the token inside `IN (…)` (SQL) or `$in: […]` (MongoDB) and one
query answers the whole batch instead of one query per message:

```yaml middleware
- lookup:
    from:
      sqlx:
        url: "postgres://localhost/crm"
        table: "customers"
        lookup_query: "SELECT id, name, tier FROM customers WHERE id IN (%{payload:customer_id}::bigint)"
    into: customer
```

- The query's shape picks the mode: a token compared directly (`id = ${…}`) runs once per
  message; the same token as the only element of `id IN (…)` runs once per batch, with the
  element repeated for each distinct key (at most 1000 per query). On Postgres an element
  that is just the token, optionally with a cast, runs as `id = ANY($1::bigint[])` instead:
  one cached statement for every batch size.
- Rows are matched back to messages by the column left of `IN` (`c.id` matches the result
  column `id`), so select that column under that name. A message whose key is missing or
  matches no row gets `null`; if several rows match, the first wins, unless `lookup_result`
  is `all`.
- A batched query takes no other token and no plain `LIMIT` (it would cap the whole batch;
  ClickHouse's `LIMIT 1 BY id` is fine). An error fails every message of the batch.
- MongoDB: `find: '{"_id": {"$in": ["%{payload:customer_id}"]}}'` matches documents by the
  field that holds `$in` (dotted paths work).
- `transform`, `filter` and plugin middlewares on `from` keep the batch; any other (e.g.
  `retry`) falls back to one request per message. List `retry` after `lookup` instead.
- A request that a `filter` (or a `transform` or plugin middleware) on `from` drops skips that
  entry: its field and `lookup.<into>.found` stay as they were, as Redpanda Connect's `branch`
  does when `request_map` deletes the request. Use it to look up only some messages.
- On an output, a message that fails to send goes back to `retry` or `dlq` with its original
  payload, so a retry looks it up again. It keeps the `found` flags, which a retry overwrites.

```yaml middleware
- lookup:
    from:
      mongodb:
        url: "mongodb://localhost:27017"
        database: "crm"
        collection: "customers"
        find: '{"_id": "%{payload:customer_id}"}'
    into: customer
```

**MongoDB aggregations.** `mongodb.aggregate_query` is an Extended-JSON aggregation pipeline
template, the MongoDB counterpart of a SQL `lookup_query` with `GROUP BY`, joins and
windows. It answers with the first result document and sets `mongodb.found`. Here, the
share of a customer's orders over the last 90 days that came back:

```yaml middleware
- lookup:
    from:
      mongodb:
        url: "mongodb://localhost:27017"
        database: "shop"
        collection: "orders"
        aggregate_query: >-
          [{"$match": {"customer": {"$in": ["%{payload:customer_id}"]},
                       "$expr": {"$gte": ["$ts", {"$dateSubtract": {"startDate": "$$NOW", "unit": "day", "amount": 90}}]}}},
           {"$group": {"_id": "$customer", "orders": {"$sum": 1},
                       "returned": {"$sum": {"$cond": [{"$eq": ["$status", "returned"]}, 1, 0]}},
                       "returned_value": {"$sum": {"$cond": [{"$eq": ["$status", "returned"]}, "$total", 0]}}}},
           {"$set": {"rate": {"$divide": ["$returned", "$orders"]}}}]
    into: customer_returns
```

- Per message, every stage works, including `$lookup` to join a second collection, `$facet`,
  `$setWindowFields` and `$$NOW`. `$out` and `$merge` write and answer nothing; do not use
  them in a lookup.
- Put the token in `$in` inside `$match`, as above, and one aggregation answers the whole
  batch, with the same rules as a batched `find` (no other token, at most 1000 keys per
  call). Results are matched to messages by the `$in` field, or by `_id` when the result has
  no such field, which is the case after a `$group` on it. A key with no result gets `null`;
  if a key has several results, the first wins, so `$sort` first to pick e.g. the latest, or
  set `lookup_result: all` for all of them.
- **A batched pipeline sees the documents of all keys at once.** Every stage must keep the
  keys apart, or keys get mixed or capped. These are refused at startup in batch form:
  `$limit`, `$skip`, `$sample`, `$count`, `$facet`, `$bucket`, `$bucketAuto` and
  `$sortByCount`, as well as a `$group` or `$setWindowFields` that is not keyed by the `$in`
  field (`"_id": "$customer"`, then `"partitionBy": "$_id"` after the `$group`). Nested
  pipelines (inside `$lookup`) are not checked. When a stage must see one key alone,
  compare the key directly (`"customer": "%{payload:customer_id}"`) and the pipeline runs
  once per message.
- Without `$in` in that form, tokens may sit anywhere (`"%{payload:customer_id}"` quoted for
  a string, unquoted for a number) and the pipeline runs once per message. The `$in`
  expression, `{"$in": ["%{payload:tag}", "$tags"]}`, tests one value and is not a key list.
- `aggregate_query` cannot be combined with `find`. A pipeline the server rejects (a bad stage, or
  data a stage cannot compute) fails as non-retryable, while network, failover and timeout
  errors are retryable.

An `http_bulk` endpoint with `query` batches too: one HTTP request answers every message
of the batch, matched by position. An entry that reports an error fails only its message;
the others keep their answers.

```yaml middleware
- lookup:
    from:
      http_bulk:
        url: "http://localhost:9200"
        query:
          path: /books/_mget
          format: json_array
          request: '{"_id":"%{payload:isbn}"}'
          envelope: '{"docs":{requests}}'
          responses: /docs
          value: /_source
          found: /found
    into: book
```
- HTTP 408, 429 and 5xx fail the message as retryable, other statuses as non-retryable.
  Without `pass_through_status: true` the `http` endpoint already fails on any non-2xx
  response, so a missing record is an error rather than `null`.
- The payload must be a JSON object along `into`. With `into: $` it may be anything (see
  [Replacing the payload](#replacing-the-payload-into-)).
- On an output, a failed lookup fails only its message; the rest of the batch is published.
  List `retry` / `dlq` after `lookup` to catch its failures.
- On an input, a retryable error (e.g. the database is down) nacks the whole received batch,
  so the source redelivers it, and reconnects the route. A non-retryable error (non-JSON
  payload, HTTP 4xx, a query error) is logged and acks and drops only its message; the rest
  of the batch goes on. A misconfigured `from` therefore drops every message.

#### All records (`lookup_result: all`)

By default a database lookup answers with the first record (`lookup_result: first`). With
`all` it answers with an array of every record, here all open orders of a customer:

```yaml middleware
- lookup:
    from:
      sqlx:
        url: "postgres://localhost/crm"
        table: "orders"
        lookup_query: >-
          SELECT id, customer_id, status FROM orders
          WHERE customer_id IN (%{payload:customer_id}::bigint) AND status = 'open' ORDER BY id
        lookup_result: all
    into: open_orders
```

- `sqlx`, `clickhouse` (with `lookup_query`) and `mongodb` (with `find` or `aggregate_query`)
  have the field. It works per message and batched: a batched query groups the records by key
  and keeps the order the query returns them in.
- Without a match the array is empty, and `lookup.found` and `sqlx.found` (`mongodb.found`,
  `clickhouse.found`) are `false`.
- There is no limit on the number of records, and they are all held in memory. Per message,
  add a `LIMIT`. A batched query refuses a plain `LIMIT`; number the rows per key with
  `ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY id)` and filter on that, or use
  `LIMIT 10 BY customer_id` in ClickHouse.
- The array stays in one message. To write its elements as separate messages, use a handler.

#### Replacing the payload (`into: $`)

`into: $` makes the response the new payload instead of writing it under a path. The
message keeps its `message_id` and metadata, so its identity, correlation and commit
position are unchanged; only the payload is swapped. It works on an input and an output,
and the route goes on to its own output as usual.

```yaml middleware
- lookup:
    from:
      http:
        url: "http://scoring:8080"
        pass_through_status: true
    metadata:
      http_path: "/score"
      http_method: POST
    into: $
```

- The response is written as with any other path: JSON is kept as JSON, a non-JSON
  response becomes a JSON **string** (quoted), and an empty response or HTTP 404 becomes
  `null`. `lookup.found` says which it was.
- The incoming payload need not be JSON. It is sent as the request unless `payload` sets one,
  and replaced afterwards.
- Only `lookup.found` is set; there is no `lookup.<into>.found` for the root.
- `into: $` must be the only lookup of the middleware. A second entry would write into a
  payload that is replaced anyway, so combining them is a startup error. To enrich the
  replaced payload further, add a second `lookup` middleware listed **above** it. That is
  the same on an input and an output, since both lists run bottom-up (see
  [Ordering](#ordering--read-this-before-combining-middleware)).
- The response's own metadata is not carried over. When the response should go on
  **verbatim** — its bytes, a non-JSON body, its metadata — and to another endpoint than the
  route's output, use the [`request`](#request) endpoint instead:

| Need | Use |
|---|---|
| Add the answer to the message, keep going to the route's output | `lookup` with `into: <path>` |
| Replace the message with the answer (JSON), keep going; input or output | `lookup` with `into: $` |
| Send the answer as-is (bytes and metadata) to a different endpoint; output only | [`request`](#request) `{ to, forward_to }` |

`into` must still be set; a `lookup` without it is refused at startup, so a forgotten
`into` cannot silently throw the payload away. An empty `into: ""` is refused as well.

**Writing lookups.** A per-message `lookup_query` that writes, such as a running counter or
moving average, batches on PostgreSQL and SQLite: the batch runs in order in one transaction,
each message seeing its predecessors' writes.

```yaml middleware
- lookup:
    from:
      sqlx:
        url: "postgres://localhost/metrics"
        table: "ema"
        lookup_query: >-
          INSERT INTO ema (k, v) VALUES (%{payload:sensor}, %{payload:value})
          ON CONFLICT (k) DO UPDATE SET v = ema.v * 0.9 + %{payload:value} * 0.1
          RETURNING k, v
    into: average
```

- PostgreSQL runs the batch as one call to a temporary function that the publisher creates
  on each connection; values are bound as one `jsonb` parameter, never spliced into SQL. The
  function holds a transaction-scoped advisory lock per `lookup_query`, so concurrent batches
  of the same query, across routes and processes, run one at a time and cannot deadlock each
  other. Behind a transaction-mode pooler (PgBouncer) the function cannot persist; the
  publisher notices and falls back to one query per message.
- SQLite opens the transaction with `BEGIN IMMEDIATE`, taking the write lock up front.
- If a message is rejected (a constraint or data error), the batch rolls back and is redone
  one message at a time; the rejected message answers `null`. A query that cannot run inside
  a function (e.g. its own `WITH … INSERT`) falls back, with a warning, to one query per
  message, as on the other databases.
- The redo runs in one transaction with a savepoint per message: a rejected message rolls
  back only its own write, any other failure rolls the whole redo back, so a retry never
  repeats a half-committed redo. A batch that committed and then fails downstream is written
  again when it is retried: at-least-once, as without batching.
- On PostgreSQL the row is encoded by `to_json`: `NUMERIC` and timestamps need no `::text`
  cast, `bytea` reads `"\\x…"`, `real` keeps its `float4` digits and `NaN` is a string.
  Where the function is not used (behind a pooler, or a query it cannot wrap), rows come from
  the `Any` driver as in a per-message lookup, so those columns still need the `::text` cast.
- Order matters for a query that builds on the stored value. A batch is applied in order, but
  at route `concurrency` above 1 batches run in parallel unless the sink keeps order (`file`
  does), and the per-message fallback (MySQL, a pooler, a query the function cannot wrap,
  a `retry` on `from`) sends `concurrency` messages at once. Set `concurrency: 1` on the
  `lookup` and the route, or write the query so order does not matter, as below.
- SQLite math functions (`exp`, `ln`, `pow`) are built into `mqb` and the Python and Node
  packages. A Rust project depending on `mq-bridge` builds its own SQLite and needs
  `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS` set (e.g. in `.cargo/config.toml` `[env]`).

A time-decayed sum per key (e.g. recent order amount per customer) that gives the same result in any order: a
late event is added with its own decay instead of being dropped, so parallel routes and
instances can share the table.

```yaml middleware
- lookup:
    from:
      sqlx:
        url: "postgres://localhost/metrics"
        table: "velocity"
        lookup_query: >-
          INSERT INTO velocity (k, v, ts)
          VALUES (%{payload:customer}, %{payload:amount}::float8, %{payload:ts}::bigint)
          ON CONFLICT (k) DO UPDATE SET
            v = CASE WHEN excluded.ts > velocity.ts
                THEN velocity.v * exp((velocity.ts - excluded.ts) / 60000.0) + excluded.v
                ELSE velocity.v + excluded.v * exp((excluded.ts - velocity.ts) / 60000.0) END,
            ts = GREATEST(velocity.ts, excluded.ts)
          RETURNING k, v
    into: velocity
```

`60000.0` is the decay time in the unit of `ts` (here one minute in milliseconds). A retried
batch still adds its events again; key a [`deduplication`](#deduplication) on the event id
to prevent that.

`from` and every entry in `entries` run **in parallel**, so a batch waits for the slowest
lookup, not the sum of all. Each batched entry costs one query per batch; for a lookup that
needs another's result (e.g. a merchant id from the fetched user), chain a second `lookup`. Each one sets `lookup.<into>.found`, and
`lookup.found` is `true` only when all of them found something.

```yaml middleware
- lookup:
    concurrency: 64
    entries:
      - into: features.user
        from:
          mongodb:
            url: "mongodb://localhost:27017"
            database: "features"
            collection: "users"
            find: '{"_id": "%{payload:user_id}"}'
      - into: features.card_avg
        from:
          sqlx:
            url: "postgres://localhost/payments"
            table: "payments"
            lookup_query: >-
              SELECT avg(amount)::text AS avg20 FROM (SELECT amount FROM payments
              WHERE card_id = %{payload:card_id} ORDER BY ts DESC LIMIT 20) t
      - into: features.risk
        from:
          clickhouse:
            url: "http://localhost:8123"
            table: "card_risk"
            lookup_query: >-
              SELECT score, updated_at FROM card_risk
              WHERE card_id = %{payload:card_id} ORDER BY updated_at DESC LIMIT 1
```

### `aggregate`

Keeps one state per key and updates it with every message: running sums, counters, moving
averages. Input and output. The message is not consumed; it leaves with the state written
into its payload. By default (`consistency: shared`) the states live in a database (`store`):
each batch loads the states of its keys, computes, and writes them back before its messages
go on. Nothing is kept in the process between batches, so a restart or a second instance
continues from the stored values. `single_writer` keeps the states in memory instead.
Compared with a writing [`lookup`](#lookup), the arithmetic runs here and the store is asked
twice per batch, not per message.

| Field | Type | Default |
|---|---|---|
| `key` | template | selects the state, e.g. `%{payload:sensor_id}`; required unless `entries` is set |
| `expression` | expression | returns the new state; `key` needs this or `fields` |
| `fields` | map of name to built-in aggregate | – ; the fast alternative to `expression`: `count`, `sum`, `ema` by alpha or half-life, `decayed_count`, `decayed_sum` and more, see **Built-in aggregates** below |
| `into` | dotted payload path | where the result is written; required with `key` |
| `output` | expression | the state itself; shapes what is written to the message |
| `emit` | `updated` \| `previous` | `updated` |
| `entries` | list of `{key, expression, fields, into, output, emit}` | `[]`; further aggregates |
| `store` | URL | –; `postgres://…/db[/table]`, `sqlite://…`, `mongodb://host/db[/collection]`. Required unless `consistency: single_writer`; always required with `read_only` |
| `consistency` | `shared` \| `single_writer` | `shared`: states are loaded and written per batch. `single_writer` keeps them in memory, written behind to the `store` if one is set |
| `max_keys` | integer | `1000000`; states kept in memory per entry, `0` is unlimited |
| `time` | dotted payload path | – (the clock); the message's event time, for `fields` entries |
| `on_error` | `drop` \| `fail` \| `skip` | `drop`; what happens to a message that cannot be folded |
| `read_only` | bool | `false`; reads the states of the `store` and never changes them |

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    key: "%{payload:sensor_id}"
    into: sensor
    expression: "{ total: (state.total ?? 0) + reading, count: (state.count ?? 0) + 1 }"
```

`{"sensor_id": 7, "reading": 20}` leaves as
`{"sensor_id": 7, "reading": 20, "sensor": {"total": 20, "count": 1}}`; the next message for sensor 7
continues from that state, in this process or another one.

**Name the table.** Without one in the URL it is `mqb_aggregate_<route>`, after the name
the route runs under. mq-bridge-app runs a route under an internal name
(`ui_collector_route_<hex>`), so there the default is not the YAML name; renaming a route
also starts from empty states. PostgreSQL, SQLite and MongoDB are supported; the table or
collection is created on start. How the store is used is under
[Consistency](#aggregate-consistency).

**States in memory only are opt-in.** `consistency: single_writer` without a `store` keeps
the states in this process: they are lost on restart and not shared between instances. An
`aggregate` with neither a `store` nor `consistency: single_writer` is a startup error.

**Expressions** are the ones [`filter`](#filter) and [`transform`](#transform) use. They read
payload fields by name and metadata as `meta.<key>`, plus `state`: the value `expression`
returned for the previous message with the same key. For a key seen for the first time
`state` is `null`, so `state.total ?? 0` and `state ?? 0` both give the starting value. The
state can be an object or a single value. A payload field named `state` or `meta` is hidden
by these two names.

**`output`** runs after the update, with `state` set to the state the message carries. Use
it when the stored state is not what a reader wants to see. With `emit: previous` the
message carries the state from before its own update, `null` for a new key; `output` is then
skipped for a new key.

**A moving average that a first value does not skew.** The usual
`avg = avg * 0.99 + reading * 0.01` starts at the first reading and takes hundreds of messages
to forget it. Keep the weighted sum and the weight instead and divide when writing:

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    key: "%{payload:sensor_id}"
    into: sensor.avg_reading
    expression: "{ s: (state.s ?? 0) * 0.99 + reading, w: (state.w ?? 0) * 0.99 + 1 }"
    output: "state.s / state.w"
```

After a first reading of 500 followed by readings of 50, this reads 52.6 after 100 messages;
the usual form still reads 216.

**Several keys** update from the same message with `entries`, each with its own states:

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    entries:
      - key: "%{payload:sensor_id}"
        into: features.sensor
        expression: "{ sum: (state.sum ?? 0) + reading, n: (state.n ?? 0) + 1 }"
      - key: "%{payload:site_id}"
        into: features.site
        emit: previous
        expression: "{ max: max([state.max ?? reading, reading]) }"
```

**Built-in aggregates.** `fields` replaces `expression` for the common cases and is several
times faster, because no expression runs and the payload is not parsed into a tree:

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    key: "%{payload:sensor_id}"
    into: sensor
    fields:
      n: count
      total: sum(reading)
      high: max(reading)
      avg: ema(reading, 0.01)
```

| Aggregate | Result |
|---|---|
| `count` | number of messages |
| `sum(path)`, `min(path)`, `max(path)`, `last(path)` | over the values at `path` |
| `mean(path)` | arithmetic mean |
| `stddev(path)`, `variance(path)` | sample standard deviation and variance (divided by n − 1) of all values; `null` for the first message |
| `ema(path, alpha)` | moving average weighting each new value with `alpha` (0 < alpha ≤ 1), without a start bias: the first message reads its own value |
| `ema(path, half_life)` | the same, weighted by time: a value counts half after `half_life`, e.g. `ema(reading, 5m)`. Units: `ms`, `s`, `m`, `h`, `d` |
| `ema_stddev(path, alpha)`, `ema_variance(path, alpha)` | the same over values weighted like `ema`, so old values fade; `null` for the first message. Both take a half-life in place of `alpha` too |
| `decayed_count(half_life)` | messages, each counting half after `half_life`. At a steady rate of r per second it settles at r × half_life / ln 2, about the messages of the last 1.44 half-lives |
| `decayed_sum(path, half_life)` | the same over the values at `path`: a recent total that fades instead of dropping out of a window |

`path` is a dotted payload path such as `reading` or `device.reading`. Its value must be a
number or a numeric string (what a CSV source delivers); a message without one cannot be
folded, see [`on_error`](#aggregate-on-error). The result is an object with the field names in
alphabetical order, e.g. `{"avg": 20.0, "high": 20.0, "n": 1, "total": 20.0}`. An entry takes
either `expression` or `fields`; entries of both kinds can be mixed. `fields` takes no `output`.

**Time.** `ema(path, alpha)` counts messages: ten messages in one second fade a value as
much as ten messages in one day. With a half-life the weight follows the time between two
messages of a key instead. `time` names the payload field holding the message's time: epoch
seconds, epoch milliseconds (any number above 1e11), or an RFC 3339 text such as
`2026-10-03T12:00:00Z`; a text without a zone is read as UTC. Without `time` the clock of
this process is used, which makes a replay compute different values.

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    key: "%{payload:sensor_id}"
    into: sensor
    time: measured_at
    fields:
      n: count
      avg: ema(reading, 5m)
      spread: ema_stddev(reading, 1h)
```

**Trends.** The same value with a short and a long half-life side by side shows whether
activity is rising or falling. Divided by its half-life, each is a rate: `orders_10m` / 10
minutes above `orders_1d` / 1440 minutes means a key is busier than its own baseline.

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    key: "%{payload:account_id}"
    into: activity
    time: created_at
    fields:
      orders_10m: decayed_count(10m)
      orders_1d: decayed_count(1d)
      amount_10m: decayed_sum(amount, 10m)
      amount_1d: decayed_sum(amount, 1d)
      typical_amount: ema(amount, 1d)
      amount_spread: ema_stddev(amount, 1d)
```

With `emit: previous` the decayed values are read faded to the message's time, so they
describe the activity before it.

**Late messages fade by their lateness.** Every `fields` state with `time` or a half-life
remembers the newest time it has seen. A message with an older time counts with the weight
it would have had by then: 0.5 per half-life it is late. So `ema`, `ema_stddev`,
`ema_variance`, `decayed_count` and `decayed_sum` end up the same whatever order the
messages arrive in, across batches and instances too; the clock does not move back. `last`
keeps the value of the newest message. `ema(path, alpha)` has no time and takes a late
message in arrival order. A late message carries the metadata `mqb.aggregate.late` naming
the entries concerned by their `into`, comma-separated. A [`filter`](#filter) or a `switch`
can act on it as `meta["mqb.aggregate.late"]`. The first occurrence is logged as a warning.
`time` adds one slot to each `fields` state; states stored before it was set are read and
extended. Expression entries do not use `time`.

**Correcting a state.** A message with the metadata `mqb.aggregate.overwrite: true` is
folded as the newest one even if it is older: `last` takes its value, and the state's clock
is set to its time. Use it to repair a state whose clock a wrong `time` pushed into the
future, which would make every later message late.

<a id="aggregate-on-error"></a>
**A message that cannot be folded.** Its payload is not a JSON object, a `key` has no value,
a field read by `fields` or `time` is missing or not a number, or an expression fails. One
entry that cannot be computed is enough. `on_error` decides what follows; no state changes
for an entry that was not computed.

| `on_error` | On an input | On an output |
|---|---|---|
| `drop` (default) | logged, acked and dropped. **The source sees a success**: an HTTP caller gets `202` | only that message fails, as non-retryable |
| `fail` | logged and nacked, so the source sees the failure: an HTTP caller gets `500`. A source that redelivers nacked messages (a broker) delivers it again | as `drop` |
| `skip` | the entries that cannot be computed are left out, the others run, and the message goes on. A message no entry can fold goes on unchanged | the same |

A message that left entries out under `skip` carries the metadata `mqb.aggregate.skipped`
with their `into` paths, comma-separated, and the first occurrence is logged as a warning;
the reason for each is logged at debug level.

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    on_error: skip
    entries:
      - { key: "%{payload:sensor_id}", into: sensor, fields: { avg: "ema(reading, 0.01)" } }
      - { key: "%{payload:site_id}", into: site, fields: { high: max(reading) } }
```

**Reading without writing.** `read_only: true` computes and writes into the message as
usual but stores nothing, so a dry run or a second route can use the states another route
maintains. `emit: updated` shows what the state would become with this message,
`emit: previous` the stored state as it is. It needs a `store`; states are loaded per batch
whatever `consistency` says, and each message of a batch sees the stored state, not the
messages before it.

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    read_only: true
    emit: previous
    key: "%{payload:sensor_id}"
    into: sensor
    fields: { n: count, avg: "ema(reading, 0.01)" }
```

<a id="aggregate-consistency"></a>
**Consistency.** `shared`, the default, keeps no state in the process; `single_writer` keeps
the states in memory and makes the store a write-behind copy, for a route that runs as one
instance only.

```yaml middleware
- aggregate:
    store: "postgres://localhost/telemetry/sensor_states"
    consistency: single_writer
    key: "%{payload:sensor_id}"
    into: sensor
    fields: { n: count, avg: "ema(reading, 0.01)" }
```

| `consistency` | How a batch runs | Correct with | Speed |
|---|---|---|---|
| `shared` (default) | loads its states, folds, writes them back guarded by a version | any number of instances | bound by the store: two round trips per batch |
| `single_writer` | folds in memory, writes changed states behind; the ack waits for that write | exactly one instance | several times faster; grows with how often keys repeat |

- Every stored state is one row: the key `<into>:<key>`, the state as JSON text, and a
  version that counts its writes. A write names the version it was computed from and only
  takes effect while the row still has it (optimistic concurrency).
- With `shared`, a batch loads the states of its distinct keys in one query, folds, and
  writes the changed ones back in one statement. Two instances that change the same key at
  the same time cannot overwrite each other: the later write is refused and the batch folds
  again from the reloaded states, up to 32 times before it fails. MongoDB reloads and folds
  again only the refused keys; PostgreSQL and SQLite roll the transaction back and repeat the
  whole batch. The message goes on only after the write. No state stays in memory between
  batches, and one instance runs its batches against the store one at a time.
- With `single_writer`, a key is loaded once, when it is first seen. Batches fold in memory
  and go on at once; a background task writes the changed states, and starts the next write
  as soon as one returns, so under load one write covers many batches and a key changed
  often is written once. A batch is acked (on an output: `send` returns) only after the
  write that covers it. If a write fails, the states in memory are dropped, the batches not
  yet stored are nacked and fold again from the stored states. A second instance writing the
  same states is detected as a refused write, not prevented.
- The state write and the ack are two steps, not one transaction. A crash between them
  redelivers a batch whose states are already stored, and it counts twice.
- A store that cannot be reached nacks the whole batch on an input and is a retryable error
  on an output.
- PostgreSQL and SQLite write the states of a batch in one transaction. MongoDB writes each
  state atomically but not the batch as a whole.
- Larger batches help: `batch_size: 4096` to `8192` roughly halves the cost per message.
- Changing the `fields` of an entry changes the layout of its stored states. Start with a new
  table, or a new `into`, which is part of the stored key.

**What to expect.**

- **A restart continues with the same values.** With a `store` a batch is acked only after
  its states are written, so a route stopped and started again computes what one that ran
  for weeks would have. That holds for decaying values when `time` is set: they fade by the
  messages' times, not by the clock of the process. A replay is the exception, below.
- **Without `store`, state lives in memory only.** It is lost on restart and it is not shared
  between instances, which is why it needs `consistency: single_writer`.
- **Memory is bounded by `max_keys`.** An entry keeps at most that many states in memory,
  one million unless set. When it is full, the half that was used least recently is dropped.
  Without a `store` those states are forgotten: their key starts again from an empty state,
  and a warning is logged the first time. With `single_writer` they are only dropped from
  memory and loaded again from the store when their key returns, so results do not change.
  `shared` keeps nothing in memory. A `fields` state takes roughly 100 to 300 bytes.
- **A replayed message counts twice.** Delivery is at-least-once: a batch that is nacked or
  retried after it was folded is folded again. On an output, list `retry` before `aggregate`,
  so that retrying the send does not fold again. Where that matters, let [`deduplication`](#deduplication) see the message
  first: on an input, list it *after* `aggregate` (see [Ordering](#ordering--read-this-before-combining-middleware)).
- **Order matters for order-dependent states** such as a moving average. Within a batch
  messages are folded in order; with a route `concurrency` above 1 the order across batches
  is not guaranteed. With `time`, a message older than its state is weighted by its
  lateness and marked, not reordered.
- **A message that cannot be folded fails alone** and changes no state. By default an input
  drops it and still acks it, so an HTTP caller gets `202`; see
  [`on_error`](#aggregate-on-error) for `fail` and `skip`.
- **No windows and no expiry by time.** There is no "last hour" and no time to live: a state
  covers every message of its key, and a row in the store is never removed. `ema` and
  `ema_stddev`, `decayed_count` and `decayed_sum` stand in for a sliding window, by message count or with a half-life by time. For fixed windows put the window into the key,
  e.g. `key: "%{payload:sensor_id}:%{payload:hour}"`, and use a `store` with `shared`, which
  keeps no state in memory; the rows of past windows stay until you delete them.
- **No exactly-once and no key ownership.** A stream processor commits state and input
  position together and assigns each key to one worker. Here a redelivered message counts
  twice, and `single_writer` relies on you running one instance.
- **Field order.** The fields of a written state object are not in the order the expression
  lists them.
- **Numbers.** Expression states are held as decimals and stored with every digit.
  Fractions are written to the payload as the shortest `f64`, integers exactly. `fields`
  compute in `f64`. Fields the middleware does not write are copied byte for byte.

Throughput on one Apple M-series core, three moving averages per key (indicative):

| | 1 key | 5 keys |
|---|---|---|
| `expression`, in memory | 330k msg/s | 100k msg/s |
| `fields`, in memory | 1.8M msg/s | 700k msg/s |
| `fields`, `single_writer`, local PostgreSQL, batch 8192 | 370k msg/s | 240k msg/s |
| `fields`, `shared`, local PostgreSQL, batch 8192 | 49k msg/s | 17k msg/s |

### `parallel`

Input middlewares run one batch at a time in the route's reader, so `concurrency` does not
speed them up. `parallel` changes that for the entries listed **above** it: each of up to
`max_in_flight` lanes gets its own copy of them and works on a batch of its own, on its own
task. The entries **below** it handle each batch first, one at a time, as before. Batches
leave in the order they were read, so the route sees and commits them exactly as it would
without the marker. Input and output; on an output it works differently, see
[On an output](#on-an-output).

| Field | Type | Default |
|---|---|---|
| `max_in_flight` | integer ≥ 1 | number of CPU cores |

```yaml middleware
- lookup:
    from: { static: { body: '{"tier":"gold"}', raw: true } }
    into: customer
- transform: { schema_file: "order.json" }
- parallel: { max_in_flight: 8 }
- deduplication: { store: "memory://orders", ttl_seconds: 3600, key: "%{payload:order_id}" }
```

Here `deduplication` drops repeats one batch at a time, then up to eight batches are
validated and enriched at once.

- Only `transform`, `lookup`, `id`, `compression` and `encryption` may sit above it, and a
  [`custom`](#custom-middleware) middleware whose factory returns `true` from
  `can_run_in_parallel`. A factory that doesn't override that method takes the answer from its
  schema's `"x-mqb-parallel": true` (how a plugin declares it). Anything else (`filter`, `deduplication`, `aggregate`, `buffer`, `unpack`, ...) is a
  startup error there; list it below instead.
- Each lane builds its own copy, so a `lookup` above it opens its `from` endpoint once per lane.
- While a lane is busy, a read smaller than a quarter of the route's `batch_size` is not
  started on its own: it waits for more messages or a free lane, then goes as one batch.
- A batch a lane rejects whole is acked only after the batches read before it are committed.
- On shutdown or a reconnect, finished batches not yet handed to the route are nacked. Lanes
  still at work are stopped, so their batches stay uncommitted and the source redelivers them.
- One `parallel` per endpoint.

#### On an output

With `concurrency` above 1, the route's workers already send several batches at once. To a
sink that must receive batches in source order (`file`, `dir_spool`, `http_bulk` with
changes), the route hands one batch at a time, and that wait covers the whole output chain:
a `lookup` on such an output runs one batch at a time, however high `concurrency` is.

`parallel` on the output moves that wait to the marker. The entries **above** it run on
every worker at once; the entries **below** it and the sink still get one batch at a time,
in source order. The route's `concurrency` sets how many batches overlap, so `max_in_flight`
is a startup error here, and at `concurrency: 1` the route warns that the marker does
nothing. The same entries as on an input may sit above it. A route handler counts as above
the marker too, so it must be safe to run on several batches at once. On a sink that takes
batches in any order the marker has no effect (the route warns), and on a lookup's `from` it
is refused.

```yaml route
enrich_to_file:
  concurrency: 8
  input: { kafka: { topic: "orders", url: "localhost:9092" } }
  output:
    file: { path: "orders.jsonl" }
    middlewares:
      - lookup:
          from: { static: { body: '{"tier":"gold"}', raw: true } }
          into: customer
      - parallel: {}
      - retry: { max_attempts: 3 }
```

Here up to eight batches are enriched at once, then `retry` and the file sink take them one
at a time, in source order. Without the marker, entries listed later wrap the earlier ones;
with it, everything above the marker runs before everything below it.

### `random_panic`

Deliberate fault injection for testing recovery paths. Input and output.

| Field | Type | Default |
|---|---|---|
| `mode` | `panic` \| `disconnect` \| `timeout` \| `json_format_error` \| `nack` | `panic` |
| `trigger_on_message` | integer (1-indexed) | – (every message) |
| `enabled` | bool | `true` |

```yaml middleware
- random_panic: { mode: disconnect, trigger_on_message: 500 }
```

`disconnect` and `timeout` produce retryable errors; `json_format_error` produces a
non-retryable one — useful for exercising a `dlq`. Keep `enabled: false` in committed configs
rather than deleting the block.

On the **input** side, `json_format_error`/`nack` never call the real consumer at all — they
substitute a synthetic message (or error) on every triggered `receive`. Leaving
`trigger_on_message` unset means *every* poll is faulted, so the real source is never read and
`exit_on_empty`/`--drain` never sees the empty batch it waits for — the route runs forever,
manufacturing synthetic messages. Always set `trigger_on_message` to a specific count when
testing a drain-mode route with input-side fault injection. And since `dlq`/`retry` on an input
are no-ops (see above), pair an input-side fault with a real assertion on the *consumer's*
recovery, not a `dlq`.

The middleware block alone is **not** enough: fault injection is gated per route by
`allow_fault_injection`, which defaults to `false`. Copying only the snippet above leaves the
middleware inert (the route logs that it is disabled). A complete, working configuration:

```yaml route
flaky_test_route:
  allow_fault_injection: true
  input:
    memory: { topic: "in" }
    middlewares:
      - random_panic: { mode: disconnect, trigger_on_message: 500 }
  output:
    memory: { topic: "out" }
```

`allow_fault_injection: true` is intended for test configurations only. Do not enable it — or
the `random_panic` middleware — in production configs.

### `custom` (middleware)

Delegates to a factory you registered programmatically.

| Field | Type | Required |
|---|---|---|
| `name` | string | yes |
| `config` | any JSON | yes |

```yaml middleware
- custom:
    name: "my_enricher"
    config: { lookup_url: "http://enrich.internal" }
```

The registered name also works as a bare middleware key, as with endpoints:

```yaml middleware
- my_enricher: { lookup_url: "http://enrich.internal" }
```

Implement `CustomMiddlewareFactory` (`apply_consumer` and/or `apply_publisher`, each
defaulting to pass-through) and register it before starting routes. It can also be written
in Python (`register_middleware`, hooks `on_receive` / `on_send`) or JavaScript
(`registerMiddleware`, hooks `onReceive` / `onSend`). See **[EXTENDING.md](EXTENDING.md)**
for the full guide.

---

## Structural endpoints

These appear wherever an endpoint is expected — as a route `input`/`output`, or nested inside
another structural endpoint.

| Name | Input | Output | Purpose |
|---|:---:|:---:|---|
| [`ref`](#ref) | ✅ | ✅ | Reuse an endpoint defined elsewhere by name |
| [`fanout`](#fanout) | – | ✅ | Send every message to all listed endpoints; one may reply |
| [`switch`](#switch) | – | ✅ | Content-based routing on a metadata value or an expression |
| [`request`](#request) | – | ✅ | Call a request/reply endpoint, forward the response onward |
| [`response`](#response) | – | ✅ | Reply to the origin of the current request |
| [`reader`](#reader) | – | ✅ | Use an incoming message as a trigger to pull from a consumer |
| [`sequence`](#sequence) | ✅ | – | Read several inputs in order: drain each, then stream the last |
| [`static`](#static) | ✅ | ✅ | Fixed, pre-rendered message |
| [`stream_buffer`](#stream_buffer) | ✅ | ✅ | Correlation-partitioned in-memory stream |
| [`null`](#null) | – | ✅ | Discard everything |
| [`custom`](#custom-endpoint) | ✅ | ✅ | Your own endpoint via a registered factory |

They live under `src/endpoints/structural/`, and each of the variants above carries
`"format": "structural_endpoint"` in the generated JSON schema (`mq-bridge.schema.json`),
so external tooling can tell them apart from the transport endpoints.

### `ref`

Reuses an endpoint registered under a name, instead of repeating its configuration.

The name is a **registry key, not a topic name**. Register it from Rust before starting the
routes:

```rust
use mq_bridge::models::Endpoint;
use mq_bridge::route::register_endpoint;

register_endpoint("common_queue", Endpoint::new_memory("shared_memory_topic", 100));
```

```yaml route
enrich:
  input: { ref: "common_queue" }
  output: { nats: { subject: "enriched", url: "nats://localhost:4222" } }
```

A route can also publish its own output under a name with
`Route::register_output_endpoint(Some("name"))`, which is how one route's output becomes
another's input.

The value is a bare string. Resolution looks in the endpoint registry first, then in
registered publishers. Middleware on the `ref` itself is applied **outside** the referenced
endpoint's own middleware. Circular references are detected and rejected at startup, and
nesting depth is bounded.

### `fanout`

Publishes each message to every listed endpoint. Output only.

```yaml endpoint
output:
  fanout:
    - kafka: { topic: "audit", url: "localhost:9092" }
    - file: { path: "audit.jsonl" }
    - nats: { subject: "audit", url: "nats://localhost:4222" }
```

The value is a plain list of endpoints, each of which may have its own middleware and may
itself be structural. All branches receive the same message.

A fan-out can also reply. If one of the branches produces a response — a
[`response`](#response) or [`static`](#static) leg, or a [`request`](#request) whose
`forward_to` replies — that response is returned to the caller, so a request/reply input can
fan its message out and still answer. Branches that must not answer need a `forward_to` that
does not reply (`{}` is the `null` endpoint, which discards).

```yaml route
# Mirror every call to staging, but answer the caller from production only.
proxy:
  input: { http: { url: "0.0.0.0:8443", path: "test" } }
  output:
    fanout:
      - request:
          to: { http: { url: "http://127.0.0.1:1444/" } }
          forward_to: {}                 # discard staging's response
      - request:
          to: { http: { url: "http://127.0.0.1:1445/" } }
          forward_to: { response: {} }   # only this one replies to the caller
```

A caller has one reply channel, so only one branch may answer a given message: if several do,
the **first in list order** wins and the others are dropped. That is a configuration mistake
which would otherwise repeat on every message, so the route warns **once** and logs later
drops at debug level.

A branch that **fails** nacks the whole fan-out: every branch is delivered at-least-once, so
the answering branch's response is discarded and the caller gets a `500` rather than an answer
that hides a lost message. That is stricter than nginx's `mirror`, which ignores failed mirror
subrequests entirely.

The mirror pattern above is unaffected, because a `request` branch with a non-replying
`forward_to` absorbs its own failure — that is where nginx's "ignore the mirror" semantics
live, opted into per branch. For a plain branch (`- kafka: { … }` directly in the list) the
equivalent is a [`dlq`](#dlq) on that branch: the failure is parked, the branch acks, and the
answering branch still replies.

```yaml route
proxy_with_parked_mirror:
  input: { http: { url: "0.0.0.0:8443", path: "test" } }
  output:
    fanout:
      - kafka: { topic: "audit", url: "localhost:9092" }
        middlewares:
          - dlq: { endpoint: { file: { path: "audit-failures.jsonl" } } }
      - request:
          to: { http: { url: "http://127.0.0.1:1445/" } }
          forward_to: { response: {} }
```

### `switch`

Content-based routing: picks one destination per message. Two modes, and a `switch` uses
exactly one of them — naming both, or neither, is a startup error.

| Field | Type | Required |
|---|---|---|
| `metadata_key` | string | value-lookup mode |
| `cases` | map value → Endpoint | value-lookup mode |
| `when` | list of `{ if, to }` | predicate mode |
| `default` | Endpoint | no |

**Value lookup** matches a **metadata** value exactly. It is a HashMap get and never reads
the payload, so prefer it when the routing key already is metadata.

```yaml endpoint
output:
  switch:
    metadata_key: "http_status_code"
    cases:
      "200": { nats: { subject: "ok", url: "nats://localhost:4222" } }
      "404": { file: { path: "not-found.jsonl" } }
    default: { file: { path: "other.jsonl" } }
```

**Predicate mode** routes on an expression, so it can branch on payload content directly.
Cases are evaluated **in order and the first match wins**, which is what makes overlapping
thresholds safe to write:

```yaml endpoint
output:
  switch:
    when:
      - if: "amount > 100"
        to: { kafka: { topic: "large-orders", url: "localhost:9092" } }
      - if: "amount <= 100"
        to: { nats: { subject: "small-orders", url: "nats://localhost:4222" } }
    default: { file: { path: "unrouted.jsonl" } }
```

`if` takes the same expression language as the [`filter`](#filter) middleware — payload
fields by bare name (`amount`, `order.status`), metadata under `meta.` as text that a numeric
literal reads as a number (`meta.http_status_code >= 400`), `and`/`or` or `&&`/`||`. Predicate mode therefore
needs the `filter` feature; a `when` list in a build without it is a startup error, not a
silent fallback. A payload the expression cannot read fails the send rather than dropping the
message silently. As with `filter`, indexed payload paths such as `items[0].qty` are unsupported
and are rejected at startup.

In either mode, a message that matches nothing goes to `default`; without a `default` it is
dropped with a warning and counted as `unmatched` in the endpoint status. The count is not an
error: the route stays healthy and a drain job still ends cleanly. Set a `default` to keep
such messages. Value lookup is the cheaper mode and stays the right choice when the
key is already in metadata — for payload-derived keys you can either promote the value into
metadata first (for example with [`transform`](#transform)'s `on_error: pass_through`, which
sets `mqb.transform_error`) or just use `when`.

A batch is split by destination and the parts are sent concurrently. When one destination
fails as a whole, the batch is redelivered to all of them, so the others see those messages
twice: delivery is at-least-once per destination, as for `fanout`. The health status is
unhealthy when any destination is.

### `request`

Sends each message to a request-capable endpoint and forwards the **response** somewhere else,
turning a request/reply exchange into a one-way flow.

| Field | Type | Required |
|---|---|---|
| `to` | Endpoint (request-capable) | yes |
| `forward_to` | Endpoint | yes |

```yaml endpoint
output:
  request:
    to: { http: { url: "https://api.internal/score" } }
    forward_to: { ibmmq: { queue: "RESULTS", url: "mq(1414)", queue_manager: "QM1", channel: "APP.SVRCONN" } }
```

`to` must support request/reply: `http`, or a `nats`/`mongodb`/`memory` endpoint with
`request_reply: true`; the full list is the "Replies" column in
[CAPABILITIES.md](CAPABILITIES.md#outputs). A `to` that can never reply is refused when the
route starts, because every message would be acked and nothing forwarded. The exception is
`forward_to: {}`: the response is discarded anyway, so any endpoint may be the target. On error or timeout the **original** message is forwarded instead of a
response, so nothing is lost — distinguish the two downstream with a [`switch`](#switch) on a
status key such as `http_status_code`.

For batch input, requests still run individually because each needs its own reply. They run
concurrently unless `to` requires ordered publishing, in which case they are issued one at a
time in source order. Their responses and error fallbacks are restored to input order and
passed to `forward_to` in one `send_batch` call. Batch-capable sinks such as MongoDB can
therefore use their native bulk write for the forwarding leg.

Where `to` answers a whole batch in one call (`openai_embeddings`, `openai_chat` with
`messages_per_request`, an `http_bulk` query, a database query in list form: SQL or ClickHouse
`key IN (…)`, MongoDB `$in`), put a [`buffer`](#buffer) with
`max_delay_ms: 0` on `to`. The concurrent requests of a batch then reach it as one batch,
and each message still gets its own answer or error:

```yaml endpoint
output:
  request:
    to:
      openai_embeddings: { model: text-embedding-3-small, input: "%{payload:text}" }
      middlewares:
        - buffer: { max_messages: 500, max_delay_ms: 0 }
    forward_to: { file: { path: "vectors.jsonl", format: payload } }
```

```yaml endpoint
output:
  request:
    to:
      sqlx:
        url: "postgres://localhost/crm"
        table: "customers"
        lookup_query: "SELECT id, name, tier FROM customers WHERE id IN (%{payload:customer_id}::bigint)"
      middlewares:
        - buffer: { max_messages: 500, max_delay_ms: 0 }
    forward_to: { response: {} }
```

To only add the answer to the message, or replace its payload with it (`into: $`), use
[`lookup`](#lookup) instead: it batches such a query without a `buffer`.

Whatever `forward_to` returns is passed back up. A plain sink acks, `forward_to: {}` (the
`null` endpoint, also spelled `null`) discards, and `forward_to: { response: {} }` replies to
the origin of the current request — which is how a [`fanout`](#fanout) branch answers the
caller.

The error fallback never becomes that reply: when `forward_to` would answer the caller, a
failed request surfaces the error instead of echoing the original back as a success. The route
then nacks (HTTP `500`), and a [`retry`](#retry) or [`dlq`](#dlq) middleware on the endpoint
sees the failure as usual. Forwarding-to-a-sink still acks, so the `switch` pattern above is
unchanged.

### `response`

Replies to the origin of the current request. Output only, and the recommended way to build
request/reply routes.

```yaml route
http_echo:
  input: { http: { url: "0.0.0.0:8080" } }
  output: { response: {} }
```

Takes no options. Requires an input that carries a reply channel (`http`, `websocket`, `grpc`,
or a request/reply `nats`/`mongodb`/`memory`). With an `http` or `websocket` input and no
middleware, `response` (and `static`) enables an inline fast path that skips the normal route
pipeline. See [Request / reply](https://marcomq.github.io/mq-bridge/tutorials/request-reply.html).

### `reader`

An output endpoint that **ignores the incoming payload** and instead reads one message from
the wrapped consumer, returning it as the response. The inbound message is purely a trigger.

```yaml route
# HTTP GET pulls the next message off a Kafka topic.
poll_api:
  input: { http: { url: "0.0.0.0:8080", method: "GET" } }
  output:
    reader:
      kafka: { topic: "queue", url: "localhost:9092" }
```

The value is a single nested endpoint, which must be valid as a **consumer**. The message read
is acknowledged immediately, before the caller has necessarily received it — so a crash in
between loses it. Use it for polling APIs, not for guaranteed delivery.

The reply carries the triggering request's message id, which is what matches it to its caller.
The id of the message that was read is in the metadata `mqb.reader.message_id`.

A single trigger waits until the source has a message. To bound that wait, put a
[`timeout`](#timeout) middleware on the output; the trigger then fails as retryable. Triggers
that arrive as a batch are answered in order with the messages the source returns for one
read; a trigger left without a message fails as retryable, it is not acknowledged empty.

### `sequence`

Reads several inputs one after another. Each is drained before the next begins, and the last
one streams until the route stops. Input only.

The motivating case is a change-data-capture backfill — snapshot a table, then tail its
replication stream — but the shape fits any history-then-live pair.

#### For a CDC backfill, reach for the endpoint's own `consume` first

**You usually do not need to write a `sequence` by hand.** Both CDC endpoints spell
"backfill, then follow changes" the same way, as one field:

```yaml endpoint
input:
  postgres_cdc:
    url: "postgres://user@localhost/shop"
    publication: "orders_pub"
    consume: capture_all          # page the tables by primary key, then stream changes

input:
  mongodb:
    url: "mongodb://localhost:27017"
    database: "shop"
    collection: "orders"
    consume: capture_all          # page the collection by _id, then stream changes
```

`postgres_cdc: consume: capture_all` **expands to exactly the `sequence` below** — it reads the
publication's tables, takes each table's primary key as the cursor, and appends the CDC phase. One
difference: the expanded back fill renders values as the CDC phase does (bytea as base64, `NaN` as a
string, arrays element by element), while a hand-written `sqlx` phase keeps the `sqlx` rendering. Use
the explicit form only when that expansion cannot serve you:

| Situation | Spelling |
|---|---|
| Back fill a Postgres or MongoDB CDC source | `consume: capture_all` on the endpoint |
| A table with a composite or non-integer primary key | `sequence`, with your own `cursor_column` |
| Back fill from somewhere else entirely — a file, an S3 prefix, a different database | `sequence` |
| A custom snapshot query, or only some of the publication's tables | `sequence` |

#### Fields

| Field | Type | Default |
|---|---|---|
| `endpoints` | list of endpoints | required |
| `cursor_id` | string | none |
| `checkpoint_store` | string | none |

```yaml route
# The explicit form. This is what `postgres_cdc: consume: capture_all` becomes.
orders_to_search:
  input:
    sequence:
      endpoints:
        - sqlx: { url: "postgres://user@localhost/shop", table: "orders", cursor_column: "id" }
        - postgres_cdc: { url: "postgres://user@localhost/shop", publication: "orders_pub", slot_name: "orders_slot" }
      cursor_id: "orders_backfill"
      checkpoint_store: "/var/lib/mqb/orders-phase.json"
  output:
    meilisearch: { url: "http://localhost:7700", index: "orders", primary_key: "id" }
```

**The order of operations is what makes this gapless.** Before the first phase reads anything,
every later phase is asked to pin the position it will resume from. For `postgres_cdc` that
creates the replication slot, so Postgres retains WAL from that moment while the snapshot runs,
and the stream later resumes from the slot's own consistent point. Endpoints with nothing to
pin — a table scan, a file, a queue — are left alone.

Consequences worth knowing:

* **Delivery is at-least-once across the handoff.** A row changed while the snapshot was running
  is read twice: once by the snapshot, once from the stream. The sink must be idempotent — an
  upsert keyed on the primary key, which is what a search index or a `ON CONFLICT` sink already
  does. There is no exported-snapshot mode that would deduplicate this.
* **A phase must be able to drain.** An intermediate phase is always run in drain mode, and its
  first empty batch is the handoff signal; only the last phase inherits the route's own
  `exit_on_empty`. An endpoint that never reports empty would never hand off. The handoff then
  waits, for up to 30 seconds, until the batches of that phase are acknowledged. If one of them
  failed, the phase is polled again and the `cursor_id` marker is not advanced, so a restart
  re-enters the phase.
* **For a broker phase, "empty" means "nothing arrived for a moment".** A blocking source
  reports empty after `MQ_BRIDGE_DRAIN_IDLE_TIMEOUT_MS` (1 second by default) without a
  message. A rebalance or a slow connection can look the same, and with a marker the unread
  rest of that phase is then not read. Use a source with a real end (SQL cursor, file, object
  store) for intermediate phases, or raise the timeout.
* **`postgres_cdc` needs `temporary_slot: false`** when it follows another phase. A temporary
  slot is dropped when the route stops, so a restart would resume with no retained WAL and
  silently skip every change made while the earlier phase ran. This is rejected at startup, for
  `consume: capture_all` as well as for a hand-written `sequence`.
* **Without `cursor_id` + `checkpoint_store` every restart re-enters the first phase.** Whether
  that re-reads anything is then up to that phase's own cursor — a `sqlx` phase with its own
  `cursor_id` picks up where it left off. The marker records which phase was reached, so a
  restart skips the earlier ones outright.
* **The marker belongs to one list of endpoints.** It stores the endpoint types next to the
  phase, and a `sequence` whose types differ refuses to start. Use a new `cursor_id` or remove
  the marker after replacing or reordering `endpoints`.
* Phases connect lazily — a later phase opens no connection while an earlier one is still
  running, so a long snapshot does not hold a replication stream open.

**Which endpoints can be a phase: all of them.** Any endpoint valid as an input works in any
position — there is no per-endpoint support list. An intermediate phase is run in drain mode, and every consumer either returns an empty
batch when idle (the poll-style sources: `sqlx`, `clickhouse`, `object_store`, `aws`, `ibm_mq`)
or surfaces one after a short idle timeout — the same mechanism `--drain` uses. That timeout
defaults to 1s and is set process-wide by `MQ_BRIDGE_DRAIN_IDLE_TIMEOUT_MS`, so a handover costs
about a second on a blocking source.

**What differs per endpoint is the pin** — whether the last phase can guarantee it resumes from
before the backfill rather than from "now":

| Last phase | Pinned by | Gapless |
|---|---|:---:|
| `postgres_cdc`, or `sqlx` with a `publication` | Creating the replication slot, so the server retains WAL for the whole backfill | ✅ |
| `mongodb` with `consume: capture_all` | Nothing — it already captures a resume token, snapshots, then streams from that token, inside the consumer | ✅ |
| `kafka`, `nats` JetStream, `redis_streams` | Not pinned. These retain history themselves, so start the consumer at the earliest position rather than relying on a pin | n/a |
| Everything else | Nothing to pin | ⚠️ |

⚠️ means the handover is only as gapless as the source's own retention: a change made *during*
the backfill is missed if the source does not keep it. For a queue or a log that is not a
concern — nothing is dropped while you are not reading. It matters for sources that only expose
"what is true now".


### `static`

A fixed, pre-rendered message. Usable as an output (a constant reply) or an input (a constant
source).

| Field | Type | Default |
|---|---|---|
| `body` | string | required |
| `raw` | bool | `false` |
| `metadata` | map string→string | `{}` |

Accepts either a bare string or the full map form:

```yaml endpoint
output: { static: "OK" }                       # shorthand, body JSON-encoded

output:
  static:
    body: '{"status":"ok"}'
    raw: true                                  # send verbatim, do not JSON-encode
    metadata: { content-type: "application/json" }
```

`raw: true` sends `body` byte-for-byte; the default JSON-encodes it as a string. Like
`response`, a `static` output enables the HTTP inline fast path.

As an input it produces the message without end. In a drain (`mqb copy --drain`,
`exit_on_empty`) it emits one batch and ends.

#### Placeholders

`body` is a template compiled **once at startup**; rendering a message never re-parses it.
Tokens use the `${namespace:selector}` form:

| Token | Resolves to |
|---|---|
| `%{payload:a.b.c}` | a field of the incoming JSON payload (dotted path; array indices allowed) |
| `%{metadata:key}` | a metadata value |
| `%{message:id}` | the message id (UUID string) |
| `%{message:payload}` | the whole payload as text (invalid UTF-8 replaced; use `\| base64` for binary) |
| `%{gen:uuid}` | a fresh UUID v7 |
| `%{gen:now}` / `%{gen:timestamp}` | current time (RFC3339 UTC / Unix epoch ms) |
| `%{gen:counter}` | a per-endpoint counter, starting at 0 |
| `%{gen:random(1,100)}` | a random integer in `[min, max]` |
| `${env:VAR}` | not a template token: the app replaces it with the variable when it loads the config; the library leaves it as written |

`payload`/`metadata`/`message` read the request, so they are the useful ones on an **output**
(e.g. an error reply that echoes the request); on an **input** (load-test source) only
`gen` produces values. When the body's `content-type` metadata is a JSON type,
interpolated request values are **JSON-escaped by default**, so external data cannot break out of
a quoted string. A token without quotes is not protected: in `[%{payload:id}]` the value `0,1`
adds an array element, so quote it or check that the value is a number first. Append
`| raw` to a token to splice it verbatim, or `| base64` to emit it as standard base64
(`%{message:payload | base64}` encodes the payload bytes as they are).
`| json_array` splices a value verbatim only if it is exactly one JSON array (for
`%{message:payload}`, also valid UTF-8), so a payload cannot add fields to a JSON body. Any
other value fails the whole body: an `http_bulk` query (and `openai_chat`) refuses the message
as non-retryable, and other endpoints get an empty body. The app refuses
`${env:VAR | json_array}` with a non-array value when it loads the config. To emit a literal, un-interpolated
`%{…}`, write `%%{…}` (a bare `%%` is left as-is); a token with an unknown namespace, and a
`%{…}` without a `namespace:`, is also left untouched. The older spelling `${payload:id}` still
works, with `$${…}` as its escape.

Escaping keeps a value inside its JSON string, URL part or SQL parameter, but it does not
change what the value means to the system that reads it. A value placed in a field that the
backend itself reads as a query language still works there as one: an Elasticsearch
`query_string`, a MongoDB `$regex` or a SQL `LIKE` pattern with `%` and `_`. Use exact matches
for such values, such as `term`, `$eq` or `=`, or check them with a `filter` first.

```yaml endpoint
output:
  static:
    body: '{"error":"not found","id":"%{message:id}","at":"%{gen:now}"}'
    raw: true
    metadata: { content-type: "application/json" }
```

### `stream_buffer`

An in-memory stream partitioned by correlation ID, used to carry streaming request/response
bodies between routes.

| Field | Type | Notes |
|---|---|---|
| `topic` | string | required; shared by publisher and consumers |
| `correlation_id` | string | **required on consumers, must be unset on publishers** |
| `capacity` | integer | default `100`, per partition |
| `idle_ttl_secs` | integer | default `3600`; `0` disables |

```yaml endpoint
output:
  stream_buffer: { topic: "responses" }        # publisher: no correlation_id

input:
  stream_buffer: { topic: "responses", correlation_id: "req-123" }   # consumer
```

A consumer without `correlation_id` is a startup error; a publisher *with* one logs a warning
and ignores it. Primarily wired up via `HttpConfig::stream_response_to`.

The publisher creates a partition on demand, but only a consumer's shutdown removes one, so
a correlation id whose reader never arrives would hold its buffered batches until the
process exits. `idle_ttl_secs` discards such a partition once nothing has published to it
for that long. A partition with a consumer attached is never discarded, however idle.

### `null`

Discards every message. Output only. This is the **default output** when a route omits one.

```yaml route
drain:
  input: { kafka: { topic: "noisy", url: "localhost:9092" } }
  output: null          # a bare YAML null
```

> Spelling trap: it is a bare YAML `null` (or `~`, or the explicit `"null": null`, quoted:
> the app's config loader rejects an unquoted `null:` key).
> **`null: {}` does not parse.** Omitting `output:` entirely gives the same result.

Useful for consume-and-handle routes where a handler does the work and there is nothing to
forward, and for benchmarking an input in isolation.

### `custom` (endpoint)

Delegates to a factory you registered programmatically.

| Field | Type | Required |
|---|---|---|
| `name` | string | yes |
| `config` | any JSON | yes |

```yaml endpoint
output:
  custom:
    name: "my_sink"
    config: { target: "internal://thing" }
```

Implement `CustomEndpointFactory` and register it before starting routes. Once registered,
the name also works as a bare endpoint key, since any unrecognised key is looked up in the
custom-endpoint registry:

```yaml endpoint
output:
  my_sink: { target: "internal://thing" }
```

Use the explicit `custom:` form if you validate configs against `mq-bridge.schema.json`,
which cannot know your key. Endpoints can also be written in Python (`register_endpoint`) or JavaScript
(`registerEndpoint`). See **[EXTENDING.md](EXTENDING.md)** for the full guide.

---

## See also

- [README.md](../README.md) — overview, data endpoints, request/response and CQRS patterns
- [CONFIGURATION.md](CONFIGURATION.md) — full YAML examples, env vars, TLS, IDE schema validation
- [DELIVERY.md](DELIVERY.md) — delivery guarantees, per-source identity, per-sink idempotency
- [ARCHITECTURE.md](ARCHITECTURE.md) — internals, batching/concurrency, extension traits
- [EXTENDING.md](EXTENDING.md) — writing your own endpoint or middleware, in Rust, Python or Node
