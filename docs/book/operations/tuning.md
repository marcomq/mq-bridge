# Performance tuning

`mq-bridge` is fast by default and stays out of your way until you need more. This page is the
map of the knobs that trade throughput against latency, memory, and ordering — what each one
does, when raising it helps, and when it hurts.

## Philosophy: fast by default, safe knobs

The engine is optimized around **batch-shaped APIs** on every endpoint, even when the backend
only has a single-message primitive. Batching costs nothing when there is nothing to batch: a
route waits for one message and then takes whatever else is already queued, so a busy pipeline
fills large batches while an idle one still ships each message as it arrives. Parallelism is
the knob that stays opt-in.

Two different starting points are worth knowing:

- **Library routes** default to `batch_size: 512`, `concurrency: 1` — the engine primitive
  default. One batch is sent at a time, in source order, while the next is read.
- **Routes the app runs** — `copy`, the MCP server, config files and the UI — default to
  `batch_size: 1024` and one worker per CPU core the process may use (`--batch-size` /
  `--concurrency` on `copy`), unless the sink asks for another batch size: `file` and
  `object_store` ask for 8192, `kafka` for 16384, `meilisearch` for 50000. Write `concurrency: 1` for a route whose sink must
  see batches in source order. The benchmark numbers below use `copy`.

When throughput matters, **`batch_size` is almost always the first knob to try.**

## `batch_size` — the single most important knob

`batch_size` is the maximum number of messages a route gathers per iteration before handing the
batch to the sink. Larger batches amortize per-call overhead (network round-trips, SQL
statement prep, file syscalls) across many rows.

| Field | Default (library) | Default (`copy`) |
|---|---|---|
| `batch_size` | `512` | what the sink asks for, else `1024` |

**When bigger helps:** row-oriented and high-latency sinks — SQL `INSERT`, HTTP POST, object
storage, ClickHouse. These pay a fixed cost per call, so moving from 1 to 128–1024 rows per
call is often a 10–100x throughput change. Databases especially: one multi-row insert beats a
thousand single-row inserts.

**When bigger hurts:**

- **Memory.** Nothing caps a batch by bytes — only by message count. The whole batch is held in
  memory (and, over IPC, written as one frame — frames over 100 MB are rejected), so on a route
  carrying MB-scale payloads the limit is set by payload size and `batch_size` has to come down.
- **Redelivery granularity.** A nack redelivers at batch granularity on some transports, so a
  big batch means more replayed work after a failure — and a batch that fails as a whole takes
  more healthy messages down with it.
- **Latency under load.** A route never waits to fill a batch, so an idle bridge is unaffected.
  Once the source is faster than the sink, though, a message queued behind a large in-flight
  batch waits for that batch to ship. Where that matters, keep `batch_size` small — or use a
  [`buffer`](../engine/reference.md#buffer) middleware with a `max_delay_ms` bound.

### Choosing `batch_size`

| Workload | Recommended `batch_size` |
|---|---|
| Bulk DB → file / file → DB ETL | `512`–`1024` |
| File format conversion (CSV, JSONL, Parquet) | `8192`–`32768`, see [Converting files](#converting-files-csv-jsonl-parquet) |
| Broker → DB sink (row inserts) | `128`–`512` |
| Low-latency request/response or event bridge | `1`–`16` |
| Large payloads (MB-scale) | keep small; watch peak RSS and the 100 MB IPC frame cap |

## `concurrency` — sequential vs. worker pool

`concurrency` is the number of route worker tasks that process batches in parallel.

| Field | Default (library) | Default (`copy`) |
|---|---|---|
| `concurrency` | `1` | one per CPU core the process may use (`4` if unknown) |

**When it helps:** high-latency **handlers** or **sinks** where a worker spends most of its time
awaiting I/O — HTTP calls, remote databases. More workers keep the pipeline full while others
wait.

**A sink may take fewer sends at once.** Handlers and middlewares run on every worker, but a
sink that slows down when many workers call it holds the extra calls back in front of
itself. `http` opens a connection per request in flight (`batch_concurrency`, 20 per send) and keeps
them within half the open-file limit, `ulimit -n`: 500 connections at the Linux default of
1024. That budget belongs to each `http` output, not to the process: several of them together
may open more. The app raises that soft limit to the hard one at startup, so there the cap rarely binds;
a program that embeds the library keeps whatever limit it sets.

**Ordering implications.** With `concurrency > 1`, batches are processed in parallel, so
**strict per-key ordering across the route is not guaranteed.** Commits are still sequenced for
cumulative-ack brokers (a later batch cannot ack over an earlier unresolved one), but the *order
of side effects* at the sink can interleave. If you need ordering, keep `concurrency: 1` or
partition upstream so each key lands on one route.

**Library routes start at `concurrency: 1`.** A route built with the library is slower than
the same route run by `copy` when its sink pays a fixed cost per batch: an object store,
a remote database, HTTP. Set `concurrency` (and `batch_size`) explicitly; for file
conversions, see the measurements in [Converting files](#converting-files-csv-jsonl-parquet).

**When it does *not* help.** Concurrency does not speed up sources that fetch serially. A
**MongoDB source** fetches batches serially — `concurrency` only widens the downstream side, not
the read. A single-connection cursor read is likewise source-bound. Raising `concurrency`
against a serial source just adds idle workers.

### Choosing `concurrency`

| Workload | Recommended `concurrency` |
|---|---|
| CPU-light copy, fast local sink | `1`–`4` |
| Per-message HTTP call / remote sink (I/O-bound) | `4`–`16` |
| Order-sensitive stream | `1` |
| MongoDB / serial-read source | `1` (widen downstream instead) |

`commit_concurrency_limit` (default `4096`) caps in-flight commit operations, whether queued
through ordered sequencing or run concurrently for independent-ack transports. Once that many
batches wait for their commit, the route stops reading until one finishes. It is also what a
crash can replay: the batches sent but not yet committed come again on the next run, so a
source whose commit is slow (a remote ack, a checkpoint in a database) can replay up to that many
batches waiting for their commit, plus the batch being sent. Lower it to bound the duplicates after a crash; throughput drops only once
commits, not sends, are the slow part. The limit covers a crash of the process. After a power
loss, a `file` source with `group_subscribe` can replay more: its commits return once the offset
is written, and the sync to disk follows in the background, so batches whose commit finished
after the last sync come again as well.

## `parallel` — input middlewares on several batches

`concurrency` widens the output side only. Input middlewares run in the route's reader, one
batch at a time, so a `transform` or `lookup` on an input caps the route at what one core
does. Put a `parallel` marker below them and they run on up to `max_in_flight` batches at
once (default: the number of cores). Batches still leave and commit in read order.

```yaml
input:
  kafka: { topic: "orders", url: "localhost:9092" }
  middlewares:
    - lookup:
        from: { http: { url: "http://customers.internal" } }
        metadata: { http_path: "/customers/%{payload:customer_id}" }
        into: customer
    - transform: { schema_file: "order.json" }
    - parallel: { max_in_flight: 8 }
    - deduplication: { store: "memory://orders", ttl_seconds: 3600, key: "%{payload:order_id}" }
```

Here `lookup` and `transform` run in parallel; `deduplication` does not. Entries below the
marker sit nearer the source and handle each batch first, one at a time. `deduplication`
must stay there: it checks each message against the keys of earlier batches, so it has to
see the batches one after another, in read order. Only stateless
middlewares (`transform`, `lookup`, `id`, `compression`, `encryption`) may sit above the
marker. Deduplicating first also skips the lookup for duplicates. Each lane builds
its own copy, so a `lookup` above it opens its `from` endpoint once per lane. On 8 cores, an
input `transform` (schema) went from 0.9M to 3.6M msg/s, a static `lookup` from 0.4M to
1.2M msg/s. See [`parallel`](../engine/reference.md#parallel).

## Writing to a Postgres table

A SQL sink writes in one of three ways, and on Postgres they differ in speed:

| Mode | Writes | Use it for |
|---|---|---|
| [`columns: auto`](../connectors/postgres.md#writing-by-column-name) | each field into the column of the same name | table → table copies; nothing to write by hand |
| `insert_query` with `%{payload:field}` tokens | the fields you name, as one multi-row `INSERT` | the fastest `INSERT`, and full control of the statement |
| neither | the whole message into one `payload` column | a queue table that an `mq-bridge` consumer reads back |

- **Batch size.** Between about 1,000 and 8,000 rows per batch is enough. Above that a multi-row
  `INSERT` gains nothing, and with `concurrency: 4` it got slower.
- **`bulk_copy`** switches the sink to `COPY FROM STDIN`. It pays off only with large batches: at
  32,768 rows `columns: auto` with `bulk_copy` was 15–19 % faster than without; at 1,024 rows it
  was ~5 % slower. `COPY` cannot upsert, so it does not combine with `key` or an `ON CONFLICT`
  clause.
- **`columns: auto` costs nothing measurable.** In the benchmark it was as fast as an
  `insert_query` with `bulk_copy` on the same rows.

The measurements are in
[scenario 1 of the benchmark README](https://github.com/marcomq/mq-bridge/blob/main/apps/mq-bridge-app/benches/etl/README.md#larger-batches-and-the-write-path).

## Converting files: CSV, JSONL, Parquet

A file or object-store conversion spends its time per row, which the engine already spreads
over all cores inside each batch, and per batch: every batch is one write call, and to an
object store one object, with its own Parquet footer. Small batches make that fixed cost
dominate, so both knobs matter. The routes the app runs raise them: `file` and
`object_store` sinks ask for `batch_size: 8192`, and `concurrency` defaults to one worker per
core. Raise them further for a bulk job:

```bash
mqb copy 'file:///data/in.csv?format=csv' 's3://bucket/out/?format=parquet' \
  --batch-size 32768 --concurrency 8 --drain
```

- **`batch_size`.** 8,192–32,768 rows. Every batch is held in memory, so with wide rows keep
  it lower.
- **`concurrency`.** 8 lets several batches encode and upload at once. A `file` sink still
  writes its batches in source order, whatever the value.
- **Parquet objects.** Without `roll_interval_ms`, an `object_store` sink writes one object per
  batch, uncompressed. Larger batches give fewer, larger objects. For files other tools read
  often, set `compression`, which works on its own, and collect several batches into one object
  with `roll_interval_ms` (needs `name_by: write_time`), capped by `roll_bytes`; see
  [Writing](../connectors/object-store.md#writing-sink). Both cost write time, and how much is
  your call.

Measured on an Apple M5 (10 cores): 1M rows of seven columns, CSV 121 MB, JSONL 187 MB. Each
figure is the median of three runs, in MB/s of the text side, including process start. The
typed rows apply a JSON-Schema `transform`. DuckDB and Polars ran on the same files with their
own defaults; their figures are the median across the five runs of the table.

The first two columns are the defaults a route starts with; the last three keep
`batch_size: 32768` and vary only `concurrency`.

| Conversion | library (`concurrency: 1`, `batch_size: 512`) | `copy` (`concurrency: 10`, one per core; `batch_size: 8192`) | 32768, `concurrency: 1` | 32768, `concurrency: 4` | 32768, `concurrency: 8` | DuckDB | Polars |
|---|---|---|---|---|---|---|---|
| CSV → JSONL | 856 | 957 | 957 | 948 | 975 | 703 | 739 |
| CSV → JSONL, typed | 399 | 822 | 841 | 833 | 825 | 653 | 586 |
| JSONL → CSV | 373 | 1046 | 1105 | 1117 | 1091 | 751 | 653 |
| CSV → Parquet | 126 | 1350 | 542 | 1340 | 1360 | 682 | 699 |
| CSV → Parquet, typed | 171 | 955 | 490 | 968 | 1028 | 698 | 594 |
| Parquet → JSONL (977 objects; 123 for `copy`) | 963 | 1343 | 1059 | 1079 | 1057 | 1362 | 1154 |

- **`batch_size` is the knob for a `file` sink.** It writes in source order whatever the
  `concurrency`, so JSONL → CSV goes from 373 to 1105 MB/s with larger batches alone and
  barely moves with more workers.
- **`concurrency` is the knob for an object store.** It writes one Parquet object per batch,
  and with `concurrency: 1` every object waits for the one before: CSV → Parquet runs at
  542 MB/s with one worker, at 1340 with four, at 1360 with eight.
- **The library defaults are the slowest column.** A library route that converts files
  should set both knobs explicitly; the `copy` defaults reach most of the gain.

Read the Parquet rows with the output size in mind: `mq-bridge` wrote ~110 MB uncompressed,
DuckDB and Polars 17–33 MB with compression, which costs them time. With `compression: zstd`,
`mq-bridge` writes 25 MB at about 1060 MB/s with the `copy` defaults, still ahead of both. Untyped CSV → JSONL gains
little beyond the `copy` defaults, because reading the CSV already takes all the cores. To
repeat the comparison, run
[`benches/data_path/tools.py`](https://github.com/marcomq/mq-bridge/blob/main/benches/data_path/tools.py)
with `--batch` and `--concurrency`. Those two set the measured route only. The Parquet input is
written once by `mqb` itself and cached per batch size under `benches/data_path/.work/`:
`--parquet-batch 1024` writes the 977 objects, the default (8192, the sink's batch size) the 123.

## Connection pooling / reuse

Publishers targeting the same server **share one underlying transport client by default** —
consolidating TCP connections, background threads, and batching, following each driver's own
guidance (one shared producer / client / pool per application). Sharing applies to **Kafka,
NATS, MongoDB, SQLx, HTTP, and gRPC**, keyed by connection-level settings (URL, auth, TLS),
never by topic/subject/collection.

Set `shared: false` on a publisher for a dedicated connection when sharing works against you:

- **Kafka** — isolate a latency-sensitive topic from a high-throughput one so they don't share
  one internal send queue (head-of-line blocking).
- **SQLx** — a shared pool's `max_connections` is a budget spread across every route on that
  database; give a hot route its own pool.
- **gRPC** — a shared channel multiplexes over one HTTP/2 connection; at very high concurrency
  its max-concurrent-streams cap can bottleneck.

See [Connection sharing](../engine/configuration.md#connection-sharing).

## Retry & backoff

The [`retry`](../engine/reference.md#retry) middleware retries only `Retryable` and
connection errors, with exponential backoff (`initial_interval_ms`, `multiplier`,
`max_interval_ms`). Tuning notes:

- Backoff caps at `max_interval_ms`, so retries don't stall a route indefinitely; pick a cap
  that matches your latency budget.
- Retry interacts with [`dlq`](../engine/reference.md#dlq): once attempts are exhausted the
  error is marked permanent so a following `dlq` captures it. **Put `dlq` after `retry`** on the
  output (last = outermost). Without a `dlq`, an exhausted message is dropped.
- Several endpoints already retry connection/timeout errors internally, so `retry` adds backoff
  *on top* — you don't need huge `max_attempts`.

## Compression & encryption cost

- **Compression** trades CPU for smaller output, whether it's the `file` / `object_store` batch
  field (`compression: none|gzip|lz4|zstd`) or the
  [`compression` middleware](../engine/reference.md#compression) compressing payloads over the
  wire. `lz4` is cheapest; `zstd` compresses best; `gzip` is roughly 33% slower than zstd at
  similar ratios in practice. The middleware frames **per message**, so it pays its codec cost
  far more often than the batch field — prefer the endpoint field when the sink is a file or
  object. See the [Compression](../cookbook/compression.md) recipe.
- **Encryption** costs an AEAD seal/open per batch. Do **not** stack the
  [`encryption`](../engine/reference.md#encryption) middleware on top of a sink's batch
  `compression` — ciphertext does not compress; use the file endpoints' own compress-then-encrypt
  fields instead. See [Encryption at rest](../cookbook/encryption.md).
- A `buffer` middleware in front of a compressing sink increases batch size, which improves
  compression ratio and amortizes the codec cost.

## Measuring

Never trust a single number without its methodology. Measure with a **release build** (a debug
build reports dramatically slower rates — if you're driving the [MCP server](../MCP.md),
call `server_info` first to confirm the build profile), record CPU/cores/RAM, and report the
exact `batch_size` / `concurrency` next to every figure.

- Attach the [`metrics`](../engine/reference.md#metrics) middleware and scrape the
  [Prometheus endpoint](observability.md) for live throughput/latency/error rates.
- For the MCP server, read `average_messages_per_second` for a **finished** job and
  `messages_per_second` for a **running** one (see [MCP route status](../MCP.md#route-status)).
- The like-for-like ETL/CDC methodology and fixed parameters are in
  [`benches/etl/README.md`](https://github.com/marcomq/mq-bridge/blob/main/apps/mq-bridge-app/benches/etl/README.md).

### Reference numbers

Measured through `mq-bridge-app`'s `copy` CLI (the zero-code path) on an Apple M5, 10 cores,
16 GB RAM. **Numbers are hardware-dependent — treat them as shape, not guarantees.**
MB/s are derived from rows/s and input bytes, not measured separately. They come from a
different harness than the [file conversion table](#converting-files-csv-jsonl-parquet) above, so the
two disagree (CSV → JSONL ~841 against 856–975 MB/s); compare within one table only.

<!-- Pulled from the benchmark harness README, which is the single source of truth for
     every measured number. Do not paste a copy here — update it there. -->
{{#include ../../../apps/mq-bridge-app/benches/etl/README.md:reference_numbers}}

All rows measured with the mimalloc allocator used by the shipped binaries. It is
the default-on `mimalloc` cargo feature (also implied by `bench`); build with
`--no-default-features` and without it in the feature list to fall back to the
system allocator on platforms where mimalloc is unsupported. All rows are
mq-bridge 2.0.0.

Two things the table shows:

- **Typing has a real but modest cost.** Adding a `transform` that coerces `id` to an integer
  and decodes an embedded JSON document costs ~0.10 µs/row — CSV→JSONL drops from 6.90M to 4.15M
  rows/s, about 1.66x, but every output record is fully typed.
- **Peak RSS does not scale with dataset size**, because rows stream in batches rather than
  being buffered whole — at the fixed batch size and concurrency above, ~34 MiB for a
  passthrough copy however large the input. It is not a constant: batch size, connector-side
  buffering, allocator retention and transforms all move it. The
  typing `transform` is the exception: its per-row JSON decode and buffering push peak RSS to
  ~69 MiB, still far leaner than tools that materialize the dataset.

> **Keyset cursor needs an index.** The Postgres bulk-copy reader uses keyset pagination
> (`WHERE id > $cursor ORDER BY id LIMIT batch`). Without an index on the cursor column it does
> a full scan per batch (near-quadratic). `CREATE INDEX ON <table>(id)` first.

## A tuning checklist

1. Start from the defaults. Confirm correctness before tuning.
2. Raise `batch_size` (128 → 512 → 1024) and re-measure. This is usually the biggest win.
3. If the sink or handler is I/O-bound and order doesn't matter, raise `concurrency`.
4. Add `buffer` if the source emits singles but the sink prefers batches.
5. For hot Kafka/SQLx/gRPC publishers colliding with others, set `shared: false`.
6. Add `retry` + `dlq` for resilience; keep `max_attempts` modest.
7. Measure on a release build, with metrics, and record the parameters.
