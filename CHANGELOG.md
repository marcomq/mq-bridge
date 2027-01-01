# Changelog

All notable changes to `mq-bridge`. Newest first.

## Unreleased

### Fixed

- **`memory` with `subscribe_mode`: a slower route lost messages.** All routes on a topic counted as
  one subscriber, so messages the fastest had acked were removed before the others read them. Each
  route is now a subscriber of its own.
- **`memory` with `subscribe_mode`: a route that restarted or was added later could stop receiving.**
  If older messages had already been removed, it failed and reconnected forever. A new route now
  starts with the oldest message that is still stored, and a restarted one goes on after its last ack.

### Documentation

- How a route feeds the channels of an existing Rust application.

## 2.2.0 (2026-12-22)

Most fixes below come from a systematic search for rare failures: cancelled reads, lost and silent
connections, failing disks, partly failed batches and middlewares in random combinations. The tests
behind it stay: they now run in CI on every pull request and every night.

### ⚠️ If you build or package mq-bridge yourself

For conda-forge, Linux distributions, and Rust applications that use the crate. The published
binaries, wheels and npm packages need no action.

- **Rust 1.95 or newer is required** for every feature set. It was 1.91, and 1.94.1 or 1.95 with
  some features.
- **`full-dynamic` / `link-dynamic` (conda-forge): no new library versions.** These builds keep the
  librdkafka and OpenSSL of the system. The minimum is still librdkafka 2.16.0, as since 1.7.0; a
  recipe that allows an older one, such as `librdkafka >=2.12.1`, should be raised.
- **`full` / `kafka-ssl`: the bundled OpenSSL is now 4.1** instead of 3.6. It is compiled in, so
  no OpenSSL needs to be installed.

### Testing

- **Random middleware stacks.** 7,000 generated combinations per run, on inputs, on outputs and in whole
  routes with `sequence`, `switch`, `fanout` and `request`, meet cancelled reads, nacks, read errors,
  failed commits, reconnects, stops and drains. No message may get lost and no route may hang. The
  nightly run tries new combinations each time.
- **Lost connections against real servers.** A proxy cuts, halves, stalls and silences the
  connections of a running route, for NATS, RabbitMQ, Kafka, Redis Streams, MongoDB, MQTT, MySQL,
  MariaDB, Postgres, Postgres CDC and SQS.
- **The delivery contract covers most input middlewares,** not only the sources, and its `nack` check
  now nacks while the next read waits. A custom endpoint tested with
  `mq_bridge::test_utils::contract` that misses such a nack now fails.
- **Mutual TLS is tested against servers that refuse a client without a known certificate:** Kafka,
  MongoDB, MySQL, MariaDB, Postgres, Postgres CDC, NATS, MQTT, HTTP, WebSocket, gRPC, `http_bulk`
  and ClickHouse join RabbitMQ and Redis.
- **The unit tests that need Postgres, MySQL, MariaDB or MongoDB run in CI.** Before, they were only
  run by hand.
- How the guarantees are tested: [DELIVERY.md](docs/DELIVERY.md#how-this-is-tested).

### Added

- **`zeromq::curve` provisions CURVE keys** for an application that creates its own identity:
  `generate_secret_z85`, `public_from_secret_z85` and `validate_public_z85`, as Z85 strings for
  `ZeroMqCurveConfig`. No direct `omq-tokio` dependency is needed; errors never contain the key.
  Only with `zeromq-omq`.
- **`mq_bridge::omq_tokio` re-exports the omq.rs crate** with `zeromq-omq`, as the other
  driver crates are.
- **`mqb mcp --transport http` can serve other hosts.** With `MQB_MCP_TOKEN` set, clients need
  `Authorization: Bearer <token>`; `--allowed-host` adds `Host` values besides localhost. Without
  a token, both `--allowed-host` and a non-local `--bind` log a warning; the next major version
  will refuse such a `--bind`.
- **`mqb copy --resume` works with plugin sources** that declare `x-mqb-resumable` in their schema
  (`CustomEndpointFactory::resumable_source`).

- **`aws`: `receive_concurrency` fills a batch with several SQS requests at the same time.** SQS returns
  at most ten messages per request. Default 1, as before; more can cost extra empty requests.

### Changed

- **`websocket`: a direct route without a handler no longer copies the request headers** of
  each handshake into metadata that nothing reads.
- **`sqlx`: the SQL Server code is removed.** The bundled drivers never included SQL Server, so
  `mssql://` URLs always failed with "no driver found". Only an application that registered its own
  driver with `use_host_sqlx_drivers` is affected. The
  [faucet plugin](https://github.com/marcomq/mq-bridge-faucet) reads SQL Server.
- **`aws`: batches are sent, deleted and returned to the queue about six times faster.** Up to
  eight SQS requests of ten messages each now overlap instead of running one after the other.
- **`zeromq` with `backend: zmq`: `raw` and `raw_framed` batches cross the socket together,** in both
  directions, instead of one message at a time: 2.5 instead of 0.09 million messages/s (64 bytes,
  PUSH → PULL). After a failed PUSH or PUB send, the rest of the batch is retried too, so its
  order is kept.
- **`zeromq`: `raw_framed` messages without metadata skip the JSON step,** about 20 % more throughput
  with the default backend.
- **`sled` queue (`delete_after_read`): a batch is taken in one transaction** instead of one per
  message. sled syncs to disk for every transaction, so after a large backlog was read, the next
  write to the database could wait for minutes. Small batches still cause more syncs.
- **`sled`, `grpc` and `ibmmq` inputs no longer wait to fill a batch.** The first message is handed
  on at once, with whatever else has already arrived. Before, a single message was held back for
  10 ms (`sled`), 15 ms (`grpc`) or `wait_timeout_ms`, 1 s by default (`ibmmq`).

### Security

- **`mqb mcp --transport http` checks the `Origin` header.** A web page from another origin than
  `localhost`, `127.0.0.1` or `[::1]` gets 403, as the MCP specification requires. Clients that
  send no `Origin`, so all that aren't browsers, are not affected.
- **`mqb mcp install` keeps the permissions of a client config** and follows a symlink to it. A
  config with mode 0600 became readable by others before. A new file is created with 0600.
- **New agent inboxes are private to their user** (mode 0700 on Unix). Existing folders stay as
  they are.
- **Logs and errors no longer show more kinds of credentials in URLs.** `http`, `websocket`,
  `mqtt` and others printed the signature of a presigned URL, `client_secret`, `key` and the like;
  `object_store` and `grpc` printed the URL as configured.
- **`mqb agent-listen` without `--to` writes a private file** (mode 0600 on Unix). It stops with an
  error if the file is a symlink or belongs to another user.
- **`mqtt` presents its client certificate on an `mqtts://` URL without `tls.required` too.** It
  was left out without a word, so only the broker could notice. A `cert_file` without its
  `key_file`, or the other way round, is now an error.

### Fixed

#### Messages lost

- **`file` with `mode: consume` and `delete: true` no longer loses records when a read is
  cancelled** at the moment it takes them from its reader. They stayed unread until a restart, and
  acks of later records deleted the wrong lines.
- **A drain of a `file` that can't be read fails.** After an I/O error it ended as if it had
  reached the end of the file, so the run succeeded with records missing. The source now tries
  again every second, and a drain (`exit_on_empty`) gives up after five errors in a row.
- **A resumed CSV `file` source no longer takes a record for the header** when reading the header
  fails with an I/O error.
- **A drain (`exit_on_empty`, `--drain`) with `weak_join` no longer loses messages.** It ended at the
  first batch that completed no group. The groups still open were not written, and with
  `ack: on_receive` their messages were already acknowledged.
- **`filter` on a source with ordered commits, such as Kafka, no longer acknowledges filtered-out
  messages ahead of kept ones.** A batch that was dropped completely while the filter refilled an
  output batch was committed at once, so a crash before delivery lost the messages kept before it.
- **A stop or drain no longer acknowledges past messages that were not delivered yet.** On a source
  with ordered commits, such as Kafka, the held-back acknowledgement of messages that `filter`,
  `deduplication`, `parallel` or a plugin middleware had dropped was sent although an earlier batch
  was still uncommitted. If that one failed, its messages were lost.
- **`filter` on an output fails only the message its expression can't read.** The whole batch failed,
  so without a `dlq` the route dropped the good messages too. It also keeps its own error when the
  sink fails the rest of the batch.
- **`filter` hands out the messages it has kept before it reports a failed or ended source.** They
  were dropped without an acknowledgement.

- **`buffer`, `parallel` and `weak_join` on a source with ordered commits, such as Kafka, commit
  nothing behind a failed commit.** A later one could move the source past the failed batch, and
  messages in it that were nacked or not delivered were lost. The same goes for the route itself.
- **A route reconnects when its source did not take a nack.** It went on, and the messages it should
  have got again stayed away until the next restart.
- **A `sequence` and a drain no longer move on while a message nacked behind `parallel` is open.** An
  empty read from before the nack was taken for the end of the source.

#### Messages delivered again

- **A compressed or encrypted `file` source no longer repeats all records** when looking up the
  file fails for a moment, as on a network mount: it took the file for truncated. A file that
  was deleted and written again at the same length is now read; it was taken for the old one.
- **An `object_store` source no longer reads an object twice** when the next read starts at the
  moment the last commit of an object finishes.
- **`dlq`: a failed DLQ send no longer repeats messages that were delivered.** When a sink rejected
  part of a batch and the DLQ failed too, the whole batch was sent again; now only the rejected
  messages are. If the DLQ lost its connection, the route restarts and still sends the whole batch
  again.
- **`grpc`: a refused message no longer repeats others with the same id** in its batch, and one that the
  server didn't answer is no longer taken for delivered because another with its id was.
- **A `file` sink with `fsync: periodic` survives log rotation.** A file moved away before its next
  sync failed that sync, so the route delivered the batch again. The moved file is now synced too,
  except on Windows.

#### Messages held back, and routes that hung or did not stop

- **A lost or silent connection no longer stops a route for good:**
  - `kafka`: a consumer keeps its group membership when a connection breaks. The route restarted it
    each time, and members left behind could hold partitions until their session timed out.
  - `sqlx`: claims and commits of a queue on Postgres, MySQL and MariaDB end after the 60-second
    lease when the server doesn't answer. An insert into a sink has no such limit; add a
    [`timeout`](docs/REFERENCE.md#timeout) middleware for that. On Postgres, a claim given up is also
    cancelled on the server; a drain could otherwise end while it still held the rows.
    A drain also waits for rows that a dropped read could no longer unlock in time.
  - `postgres_cdc`: a waiting source asks the server once a minute whether its stream still runs. It
    waited forever on a connection that the server had given up after its `wal_sender_timeout`. With
    `wal_sender_timeout = 0` the server never gives one up.
  - `aws`: each attempt of a request waits at most 40 seconds for the first byte of the answer. With
    retries, the whole request can take longer.
- **`aws`: a failed request no longer hides messages already received for the same batch** until
  their visibility timeout ends. They are now delivered.
- **`filter` on an input no longer holds back messages** when the source goes quiet right after a
  full batch. They waited until the next message arrived. On `ibmmq`, and in a drain of an
  `object_store` source, the route could stop for good: the source waited for the commit of the
  messages the filter was still holding.
- **Stopping a route no longer keeps queue messages of `sqlx` and `mongodb` locked for 60 seconds.** A
  read cancelled by the stop had often locked its rows already. They are now given back at once, so
  a restarted route, or a drain started right after, gets them. The same goes for messages that a
  middleware such as `filter`, `buffer`, `limiter`, `unpack`, `delay` or `weak_join` still held, for any
  batch dropped without a commit, and
  for a `mongodb` read that failed after it had locked its documents.
- **`sqlx`: a deadlock no longer keeps nacked or undelivered queue rows locked for 60 seconds.** When
  the database aborted the statement that unlocks them, it was not repeated.
- **`parallel` and `weak_join` no longer block their own commit** on a source with a single
  connection, such as a queue in SQLite. A read running between two batches kept the connection.
- **A drain of an `object_store` source ends when its last messages are dropped** by
  `deduplication`, `filter`, `parallel` or a plugin middleware. Their acknowledgement waited for a
  next message, and the source for the acknowledgement. On a quiet Kafka topic the offsets of such
  messages are now committed right after the ones before them, not with the next message.
- **A drain of a growing `file` ends at the end of the file it reached,** also when records
  appended since are already waiting. It went on to the next end of the file.
- **A drain of a `file` that was deleted or whose mount is gone ends with an error** after five
  tries. It waited for the file forever.
- **A `file` source no longer leaves a nacked record waiting while the file is idle.** A record
  nacked while the source already waited for new data was read again only once the file grew. It
  is now read again at once.
- **A `memory` or `file` source with subscribers no longer skips a nacked event.** An event nacked
  while the next read already waited was read again only after a new event arrived, or not until
  a reconnect. It is now read again at once. An event published just before a read began to wait
  could also be noticed late.
- **`memory` over IPC reads a nacked message again at once** (`enable_nack`), not only when the next
  message arrives.
- **`StreamCaller` can reconnect to a `stream_to` that allows only one consumer,** such as a bound
  port. It kept the lost consumer open while connecting the next one.
- **`deduplication` with a sled store can reopen it at once** after its route stopped or reconnected.
  The file lock stayed held for up to 2.5 seconds, so the new start failed.
- **`buffer`: closing the route no longer waits out `max_delay_ms`** for sends queued behind a
  running one.
- **The reader thread of a stopped `file` source ends.** With `mode: consume` and `delete: true`,
  or a compressed or encrypted file, it polled an idle file for as long as the process ran.
- **`ibmmq`: the thread of a stopped source ends** when its queue could not be opened. It kept
  trying for as long as the process ran.

#### Other

- **`mqb` on Windows no longer deletes a config or secret file before replacing it**, so a crash in
  between can't lose it.
- **`mqb mcp --transport http` no longer spins** when it can't accept connections, for example
  without free file descriptors.
- **Python and Node.js: config errors name the field.** An error raised from the engine kept only
  its outermost message, so a typo in a route config read `config could not be parsed as a single
  route body`. It now carries the cause, such as ``unknown field `group`, expected one of …
  `group_id` …``.
- **`file` with `delete: true` keeps the file's permissions and symbolic links** when it removes
  consumed records. A file with mode `0600` came back readable for others, and a link was replaced
  by a file, so its target was no longer read.
- **Closing a `filter` or plugin middleware input acknowledges the messages it dropped,** as at the
  end of a `sequence` phase or with `close()` in the bindings. They were read again after a restart.
- **A failed write leaves no temporary file behind** in the `file` source with `delete: true`, the
  `file` sink with `name_by: source_position` and the local `object_store` sink. On a full disk
  each retry added another one.
- **`weak_join` is no longer slowed down by open groups.** Each read looked through all of them.
- **`parallel`: a batch read ahead no longer exceeds the maximum** of a later, smaller read.
- **`dlq`: a message the DLQ didn't take comes back without the `mq_bridge.dlq.*` metadata.** A
  `retry` listed after the `dlq` could deliver it to the sink with them.
- **`sqlx`: MySQL no longer logs a failed index creation** on each reconnect to a queue table.
- **`sled`: a status request no longer blocks other tasks** while it writes to disk.

## 2.1.0 (2026-12-17)

### Security

- **`lookup` escapes values it puts into a request.** Until now a `payload` template and the
  `metadata` templates spliced `%{payload:…}`, `%{metadata:…}` and `%{message:…}` values
  verbatim, so a value from the message could add or override fields of a JSON request (for
  example `x","user_id":"admin`) or change the path or query of an `http` lookup (`1/../admin`,
  `1?role=x`). Now `http_path` and `http_query` percent-encode such values, and a JSON `payload`
  JSON-escapes them, as a `static` body does. A message whose value would make `.` or `..` a whole
  segment of `http_path`, as `..` or `../admin` do, fails without a retry, as encoding doesn't help
  there. A template with such a segment of its own, also as `%2e`, next to an escaped value is a
  startup error. JSON
  escaping protects tokens inside quotes only: an unquoted one, as in `[%{payload:id}]`, can still change
  the structure. A config that splices a path with `/`, a query string or a JSON fragment on
  purpose needs `| raw` on that token. Affects every release with `lookup`, 0.4.16 to 2.0.0.
  The new `metadata` middleware treats `http_path` and `http_query` the same way.
  `HttpRequestExt::query_int` now also reads a percent-encoded number (`%2B5`).

### Added

- **`mqb plugin install pulsar` or `… owner/repo[@version]` installs a native plugin** from its
  GitHub release into the user's plugin directory, where `mqb` finds it without further setup.
  Short names come from a list built into `mqb`. An archive that does not match the SHA-256
  GitHub lists is refused, and so is a library not named after the plugin, so that one plugin
  cannot replace another's files. New in the library: `plugin::user_plugin_dir()`.
- **New middleware `metadata` sets and removes message metadata,** on inputs and outputs:
  `metadata: { set: { tenant: "acme", order_id: "%{payload:id}" }, remove: ["correlation_id"] }`.
  On an output it keeps the `correlation_id` that every handler output gets out of the response,
  for example out of the HTTP headers.
- **A plugin sink can take packed messages (plugin ABI 1.7).** The new nullable
  `publisher_accepts_packed` entry passes `MessagePublisher::accepts_packed` across the ABI, so a
  source such as a CSV file or a Postgres cursor sends one message per block to a sink in a
  plugin, as it does to a built-in one. Until now only a plugin source could pack; a plugin sink
  always took one message per record. The SDK fills the entry in; a plugin without it keeps
  taking one message per record.
- **`endpoints::http::StaticFiles` serves a directory from a handler.** It keeps the files in
  memory (up to 64 MiB), compares them with the disk at most once per second and sends an
  existing `.gz` file to clients that accept gzip. Python has it as `mq_bridge.StaticFiles`.
- **Python: handlers can be `async def`.** This works for `with_handler`, `with_batch_handler` and
  `add_handler`. The calls run on one asyncio loop per process, so calls that wait overlap.
- **A source can answer requests without the route's read loop.** New provided trait methods
  `MessageConsumer::offer_direct` and `MessagePublisher::answers_requests`: a route with default
  options whose output answers on its own (`response`, `static`, with or without a handler) offers
  that output to its source, which may then call it from each connection. Custom endpoints can
  implement both; the defaults keep the read loop. Plugins don't see the offer yet.
- **`lookup_result: all` answers a database lookup with every record,** as an array, instead of
  the first one. `sqlx`, `clickhouse` and `mongodb` have it, per message and with a batched
  `IN (…)` / `$in` query, which groups the records by key. It also applies to
  `Publisher::request`, so a light host with the full plugin can run queries without a route.
- **`websocket`: `error_replies: true` answers a frame the route failed** with
  `{"error": "Message processing failed", "message_id": "…"}` instead of nothing, on the direct
  and the routed path and while the output reconnects. Off by default; the cause stays in the log.
- **`zeromq`: `curve` encrypts and authenticates a connection (CurveZMQ, RFC 26).** A server
  has a `secret_key` and, optionally, the `allowed_clients` it admits; a client has its own
  `secret_key` and the server's `server_key`. Keys are Z85 as libzmq and pyzmq write them, and
  libzmq peers work on either side. `secret_key` takes `${env:VAR}` and is handled as a secret.
  CURVE needs the `omq` backend: with `curve`, `try_omq` never falls back to `zmq`.
- **`zeromq` (omq): `linger_ms` hands queued sends to a peer on shutdown** instead of dropping
  them, for at most that long (and within the shutdown timeout). Default `0`, as before.

### Changed

- **`zeromq` (omq): a `pull` or `sub` socket takes every message already waiting into one
  batch,** up to `batch_size`, instead of one message per batch. With `raw` and `raw_framed`
  that is about 6 times the throughput (64-byte messages, PUSH → PULL); `json`, which already
  carries a batch per frame, is unchanged.
- **`amqp` publisher: the publishes of a batch are submitted together** instead of one after
  another, so lapin writes them in fewer socket writes. About 40 % more throughput with
  publisher confirms on (RabbitMQ 4.1, persistent messages). The order on the wire is
  unchanged. On a stuck channel every message of the batch now fails with the same
  "Timed out submitting" error.
- **`omq-tokio` 0.44** (was 0.42). `zeromq-omq` now needs Rust 1.92 instead of 1.93.

- **`http` server: about 9 % less CPU per request** on a handler route (Linux, `perf`). A reply
  reuses common header names and values instead of parsing and copying them, a request without a
  body skips collecting it, and metadata is read without checking its UTF-8 again.
- **A publisher or handler behind an `Arc` or `Box` no longer boxes each call a second time.**
  This saves an allocation per `send`, `send_batch`, `handle` and `handle_many` on every route
  that reaches its output or handler through one.
- **App: the web UI sends `Content-Security-Policy`, `X-Frame-Options: DENY` and
  `X-Content-Type-Options: nosniff`**, so another site can't frame it and inline scripts run
  only if they are the UI's own; `eval` is not allowed. Found by the new ZAP scan
  (`scripts/security/zap/`).
- **`nats` is built without `async-nats`' `nkeys` feature.** No configuration used NKey or
  creds-file authentication, and the feature pulled in `curve25519-dalek` 4 with
  RUSTSEC-2026-0620. Code that calls `ConnectOptions::with_nkey` or `credentials_file` on the
  re-exported `mq_bridge::async_nats` turns on the new `nats-nkeys` feature.
- **App: times in the web UI, in MCP results and in `mqb checkpoint` end with `Z`** instead of
  `+00:00` (still RFC 3339, same instant). The app no longer uses `chrono`, which is no longer
  maintained (RUSTSEC-2026-0543); it uses `jiff`.
- **`websocket`: a direct route answers all frames of one read with one write.** Clients that send
  several messages without waiting get about 4 to 6 times the throughput (16 in flight, 64
  connections, local test). A reply is not held back while a handler waits, nor for longer than
  1 ms plus the running handler call.
- **`grpc`: a served unary method calls the route's output directly** when the route has default
  options and no middleware. Its requests now run at the same time instead of one after the other,
  a failed one returns `INTERNAL` without affecting the others, and a handler stops when its client
  cancels the call. Set `concurrency` or `batch_size` to keep the read loop. The listener also
  sets `TCP_NODELAY`.
- **`grpc` servers, and direct `websocket` routes on Linux, serve each connection on one thread.**
  They start one single-threaded runtime per tokio worker (threads named `mqb-io`). A gRPC
  connection with 100 calls in flight needs about a quarter of the CPU time per call (local test).
  Handlers that wait, spawn tasks or compute for long run on the application's runtime; only those
  that answer at once stay on the connection's thread.
- **`grpc`: served unary methods scale with the number of threads.** All threads shared one
  protobuf descriptor and one method table, whose reference counts capped a server at about 0.5M
  calls/s however many cores it had. Each I/O thread now has its own (0.5M to 2.8M calls/s on 8
  threads, measured without the network).
- **Python: a `Message` no longer copies its metadata entry by entry.** Passing a message to a
  handler and taking its reply each copy one buffer; `Message.metadata` builds the dict when read.
- **`Publisher::request_batch` and lookups through a plugin run one query per batch** when the
  `sqlx`, `clickhouse` or `mongodb` query has its token inside `IN (…)` / `$in`. They ran one
  query per message before.
- **`lookup`: an empty array counts as not found.** `lookup.found` is `false` for `[]` from any
  source, for example `http`; the `[]` is still written into the payload. It was `true` before.
- **A drained route fails when its `file` source with `group_subscribe` can't save the offset** at
  the end. It only logged a warning and ended as completed. Any source can do the same: return
  `ConsumerError::Permanent` from `on_disconnect_hook`. Other errors there are still only logged.
  The sink sees the run as failed, so a `load_mode` load is rolled back.

### Fixed

- **`lookup` on an output hands a message that failed to send back with its original payload.**
  When the sink refused single messages, `retry` and `dlq` got the enriched ones. With `into: $`, a
  retry then looked up with the previous answer instead of the message, and could write a wrong
  record.
- **An invalid template in `lookup` stops the route** instead of reconnecting forever.
- **A drain (`exit_on_empty`) no longer gives up while it makes progress.** It stopped after
  ten failed passes in a row, counted as long as no pass stayed up for 30 s, so a long drain
  against a sink with an error every few seconds failed although every pass delivered rows. A
  source commit between two failures now starts the count again, like Kafka Connect's retry
  budget per stuck record. A pass that only replays what is behind a gap commits nothing, so it
  is still bounded.
- **The `sqlx` source with `cursor_column` reads far less twice after a reconnect.** With
  several workers, it resumed at the last batch committed in order and read again everything
  the other workers had delivered past it: about 3,500 duplicates for 3,000 rows at 3 % failed
  batches. Commits are now taken in any order, the batches delivered behind an open one are
  remembered for the run and skipped after a reconnect, and the checkpoint still only moves up
  to the first open batch. The same test now gives a few hundred.
- **An `http` input's 500 answer no longer carries the internal error text**; it is logged.
- **`file` with `mode: consume` and `delete: true` no longer deletes the wrong lines when
  several batches are open** (route `concurrency` above 1). An ack deleted as many lines from
  the front of the file as it acked, also when an earlier batch was nacked or not yet settled:
  it deleted that batch's lines, which were lost on a restart or reconnect, while its own lines
  were read again. A commit now deletes only the acked lines at the front; the lines behind an
  open batch stay until it is acked. Found by the new `out_of_order_commits` contract check.
- **`file` with `mode: consume` and `delete: true` no longer deletes records of a new file put
  at its path,** for example by `mv` or `sed -i`. Acked lines, and lines whose deletion had
  failed, were deleted by count from whatever file the path named then. On Linux and macOS the
  consumer now leaves the new file alone, reconnects and reads it from the start; on Windows it
  can't tell the files apart. Appending to the file from another program still loses lines in
  this mode: tail such a file with `subscribe` or `group_subscribe`, see
  [File](https://marcomq.github.io/mq-bridge/connectors/file.html).
- **A `file` source with `subscribe` or `group_subscribe` keeps the lines written to a log just
  before it was rotated.** After logrotate renamed the file, the lines the program still appended
  to it before reopening its log were lost: the source switched to the new file at once. It now
  reads the renamed file on for one second, like Fluent Bit's `rotate_wait`, then the new file
  from its start. While the file is unchanged, an idle source no longer opens it again every poll.
- **An `http` or served `grpc` route no longer reports a dropped message as delivered.** When the
  output, a handler or an output middleware such as `transform` failed a message for good, the
  caller got `202 Message processed` (gRPC: an acknowledgement or an empty reply). It now gets
  `500` (gRPC: `INTERNAL`, or a NACK for a Bridge client), as routes on the inline path already
  answered. The caller may therefore resend it; a `dlq` on the output still turns it into a
  success. Messages that an input middleware drops are still acknowledged.
- **A failed send no longer closes the port of an `http`, `websocket` or served `grpc` route for
  `reconnect_interval_ms`.** One failed database `lookup` made the listener unreachable for 5
  seconds and disconnected every WebSocket client. Now only the message concerned fails, also
  when a handler reports a retryable error for one message of a batch. After a lost connection, or
  once sends have failed for 5 seconds (at least 10) without a success in between, the route
  replaces its output only: the port stays open, and requests fail until the new output is there.
  Failures of the route's own handler and error statuses an HTTP target answers with never cause
  that, so a client can't trigger it.
- **An open HTTP connection gets `503` instead of `404` once the last route of its port is gone,**
  for good or until it reconnects.
- **A `websocket` input takes a `url` with `ws://` or `wss://` in a config file too,** as
  documented. `wss://` needs a certificate in `tls`, as with `tls.required`.
- **A `file` source with `group_subscribe` no longer loses a batch that failed while other workers
  delivered later ones.** With `concurrency` above 1 and a failed send, the saved offset moved on
  past the failed batch, so the reconnect skipped it and the route still ended as completed. The
  offset now stays in front of the first batch that was not delivered.
- **After a reconnect, a `file` source reads again only what was not delivered.** It went back to
  the first failed batch and repeated everything other workers had delivered behind it (19,000
  duplicates for 200,000 lines with `concurrency: 10`). It now keeps those ranges for the route's
  run and leaves them out. A send whose outcome is unknown can still repeat, and so can delivered
  rows read together with a blank line, which hides their place in the file.
- **A killed `group_subscribe` route repeats far fewer rows.** Every commit waited for its own sync
  of the offset file, so up to `commit_concurrency_limit` batches queued up behind it. A commit now
  writes the offset and one sync at a time follows in the background. After a power loss the
  offset can be as old as the last finished sync, which repeats rows but loses none. An offset
  that could not be written is written with the next commit or when the route stops.
- **A `file` source with `subscribe` or `read_from_tail` no longer skips a batch that failed before
  anything was committed.** The reconnect started at the end of the file again. It now goes on
  where the route started, and reads a file that was replaced meanwhile from its beginning.
- **After a log rotation, a reconnect keeps the progress in the new file.** It was saved under the
  old file, so `consume` repeated the new file and `subscribe` jumped to its end. A file replaced
  while the route reconnects is read from its beginning, also with `group_subscribe`.
- **Secrets in a map keep their names when they come back from the environment.** A header such as
  `Authorization` in the `custom_headers` of `http` or the `headers` of `http_bulk`, gRPC
  `metadata` and the `env` of an MCP server were used under their encoded name.
- **A stopped `grpc` server closes its connections.** Some stayed open and answered every call
  with `UNIMPLEMENTED`, also after the route had started again on the same address.
- **A direct `websocket` route no longer loops at full CPU while `accept` fails,** for example
  without free file descriptors.
- **Messages dropped shortly before a panic in the same sender are counted.** When a sink refused
  a message for good and the next send of that worker panicked, the message was acked, but could
  be missing from `RouteHandle::dropped()` and the route's error.

## 2.0.0 (2026-12-11)

See [Migrating to 2.0](docs/MIGRATING_TO_2.0.md).

### Breaking changes

- **`default-features = false` now leaves only the core.** Configurations, endpoints and
  middlewares are behind the new feature `config`, which is on by default. Every endpoint and
  middleware feature, `plugin`, `yaml`, `schema` and `test-utils` turn it on too, so applications
  that use `plugin` don't have to change anything. Without `config`, the core has about
  11,200 lines instead of 38,500 and 65 crates instead of 99, because `url` and four other
  crates are only needed with `config`. `UriSchema::config_from_uri` needs the feature `url`.
- **`default-features = false` needs the new feature `compat-2-0`,** as the MongoDB driver does
  with `compat-3-0-0`. `url`, `config` and `plugin-host` (so every endpoint, middleware and
  plugin feature) turn it on, so only a build with none of them has to add it. A later 2.x can
  then move code that is always compiled today behind a feature of its own without breaking you.
- **rdkafka moves to 0.40,** and the re-export `mq_bridge::rdkafka` with it. Code that uses
  its own `rdkafka = "0.39"` next to these types must move to 0.40 as well. The bundled
  librdkafka stays at 2.16.0, so `link-dynamic` still needs librdkafka 2.16.0 or newer.
- **`metrics` moves to 0.25.** Its recorder is global per crate version, so an application whose
  recorder or exporter still uses `metrics` 0.24 (for example `metrics-exporter-prometheus` 0.18)
  no longer sees mq-bridge's metrics, without an error. Move it to 0.25
  (`metrics-exporter-prometheus` 0.19).
- **The `rustls-ring` feature is removed.** rustls 0.23.48 deprecates its ring provider
  because ring has no post-quantum key exchange, and rustls 0.24 drops it. Use `rustls-aws-lc`;
  the `basic` sets of the Node.js and C bindings now bring it too. aws-lc builds C code, so a
  build needs a C compiler.
- **`enable_nack` now defaults to `true` for `memory://` too,** as it already did for IPC. A
  nacked message, or one that was received but never committed, is redelivered instead of dropped.
  If a requester is still waiting for the answer, it gets the error at once and the message isn't
  redelivered; this now also applies if `enable_nack: true` is set explicitly. On a `request_reply`
  input, a nacked request whose requester already gave up is dropped, not redelivered. The queue keeps a
  copy of each message until its batch is committed; `enable_nack: false` turns this off.
- **Message metadata has its own type, `Metadata`, instead of `HashMap<String, String>`.**
  It keeps all entries in one buffer, so a few small entries usually need one allocation instead
  of two per entry plus one for the map. Common keys such as `correlation_id` and `http_path` are
  stored as a number.
- **`set_metadata`, `with_metadata_kv`, `with_type_key` and `extend_metadata` take
  `impl AsRef<str>` instead of `impl Into<String>`,** so borrowed text is no longer copied into a
  `String` first. Calls with `&str` and `String` keep working; see the migration guide for the rest.
- **App: config routes run under their configured name** instead of
  `ui_collector_route_<hex>`. Defaults named after the route (dedup and aggregate stores, Redis
  stream, IBM MQ queue, Meilisearch index, Pulsar subscription, MQTT client id) change with it,
  so state kept under the old name isn't found any more. See the migration guide.
- **App: consumer names must be unique.** A config with two consumers of the same name is refused
  when it loads and when the UI saves it. Before, the second ran as `name#2`, and after a restart
  without the first one it took over the first one's dedup state and subscription. Routes written
  under `routes:` are still renamed `name_1` when they turn into consumers.
- **App (desktop): secrets from the OS key store no longer go into the process environment.**
  They are kept in memory and read when the config loads, so child processes don't inherit them.
  A set environment variable of the same name still wins.
- **App: environment references are stricter.** Config files, `mqb copy` URIs and plugin
  paths expand `${NAME}`, `${NAME:-default}`, `${env:NAME}` and `${env:NAME:-default}`. A bare
  `$NAME` is no longer expanded, so `$user` in a SQL query stays as written, and a variable that
  is unset and has no default stops the start with an error that names it, instead of staying
  in the config as text. The app now also expands `${env:NAME | base64}`, `| raw` and `| json_array`.
- **App: Pulsar is no longer compiled in.** Its build needed `protoc`, so a plain
  `cargo install mq-bridge-app` failed without it. Install the plugin instead
  (`brew install marcomq/tap/mq-bridge-pulsar` or `conda install -c marcomq mq-bridge-pulsar`);
  routes and `pulsar://` URIs work unchanged once it is installed.
- **`full` and `portable` no longer include the `zmq` ZeroMQ backend (`zeromq` feature).**
  ZeroMQ runs on `omq` (`zeromq-omq`), which the default `backend: try_omq` already chose. A config
  with `backend: zmq` needs a build with the `zeromq` feature. The `basic` sets of the Node and C
  bindings switch to `zeromq-omq` too.
- **`dir_spool` claims are OS file locks** instead of pid files (the `pidlock` crate is gone).
  The OS releases a lock when its process exits, so a crash no longer depends on a pid check,
  and containers on one host exclude each other. `PRODUCER` and `CONSUMER` now stay in the
  directory after the endpoint closes; a file nobody has locked is free.
- **The `avro` feature is removed.** It only pulled in `apache-avro`; no code used it. Avro over
  Redpanda Connect (`connect_avro`) is unaffected.
- **Templates no longer read environment variables.** `${env:VAR}` in a template
  (`static` body and others) stays as written, so a message can't reveal a variable it wasn't
  given. The app still expands `${env:VAR}` when it loads a config; library and binding users pass
  the value themselves. An `encryption` key still accepts `${env:VAR}`, because the config names the
  variable explicitly. A test now checks that `src/` reads only these and the documented
  `MQB_`/`MQ_BRIDGE_` settings.
- **The MongoDB sink no longer overwrites the metadata key `type`.** It used to store
  `type: json` or `type: text` there, replacing a user's own `type`. The tag is now the
  document field `payload_format`, next to `payload`; a binary payload has none. Documents written by 1.x keep their `type` and are read as before.

### Added

- **Kafka `producer_options` and `consumer_options` take a map,** such as
  `consumer_options: {auto.offset.reset: earliest}`, as well as the list of `[key, value]`
  pairs; a value such as `false` or `5` may be written without quotes. A map was rejected
  with an error that named the route, not the field.
- **`dlq` also dead-letters what the output's handler rejects** with a `NonRetryable` error,
  into the same endpoint as its send failures. `handler_errors: false` turns this off; the
  route then drops and counts such a message, as it does without a `dlq`. Before, a route with
  a `dlq` nacked it, so a source that redelivers delivered it again and again. The same holds
  for a custom middleware that dead-letters.
- **Message templates are written `%{payload:id}`.** `${payload:id}` still works, so no config
  has to change; the docs and examples use the new form, which Docker Compose, Spring and shell
  tools don't try to expand. `%%{…}` writes a literal `%{…}`, like `$${…}` does for `${…}`. A
  `%{…}` without a `namespace:`, such as `LIKE '%{a}'`, stays plain text. One scanner now reads
  the tokens of templates, `sqlx` and `clickhouse` queries and lookup queries.
- **Packed batches: a CSV source hands a schema-only `transform` whole blocks of records.**
  `transform` writes each cell straight into typed JSON instead of building a JSON object per row:
  CSV -> schema -> JSONL 16 to 32 % faster with 30 to 45 % less CPU and memory. It happens on its
  own when the chain allows it: a `file` CSV input without `source_metadata` or a consumer group,
  and a `raw` `file` sink behind `transform` with only `retry`, `timeout`, `delay`, `limiter` or
  `metrics` around it. The output is byte for byte the same. A custom endpoint or handler opts in
  with `MessagePublisher::accepts_packed`, `MessageConsumer::offer_packed` and
  `Handler::accepts_packed`; the defaults change nothing. They answer with `PackSupport`
  (`Accept`, `Disabled(reason)` or `Unsupported(reason)`), and the route logs once at start why
  a source that could pack doesn't: at info when the config turns it off, else at debug.
- **CSV -> Parquet in typed Arrow blocks.** With a schema-only `transform` (`on_error: reject`,
  plain `string`, `integer`, `number` and `boolean` properties, or `string` with JSON
  `contentMediaType`) in front of a sink that takes Arrow IPC streams, such as `object_store`
  with `format: parquet`, each block of CSV records becomes one typed Arrow block: at batch 1024
  about two thirds less CPU and 4.6 to 4.8 times as fast. The types come from the schema, so
  every file has the same ones: `number` is always a double, JSON content is text, and an
  integer beyond 64 bits fails its row. A record that doesn't convert fails alone, as on the
  row path. A schema-only `transform` written on the input, as its first entry, runs on the
  output instead when the route has no handler, no `dlq` and no `parallel` input, so it gets
  the blocks too (`mqb copy 'x.csv|transform…' out.parquet`: 2.9 → 8.5 M rows/s); with
  `--limit` a copy keeps it on the input.
- **CSV -> ClickHouse in Arrow blocks.** The `clickhouse` sink without `columns` takes the same
  blocks and inserts each batch as one `FORMAT ArrowStream`: about 40 % less CPU at batch 1024
  (17 % at 32768), and floats arrive exactly. Refused rows still fail alone.
- **CSV -> PostgreSQL in Arrow blocks.** The `sqlx` sink with `columns: auto` and `bulk_copy`
  takes the same blocks, and blocks from a PostgreSQL source, and writes each batch as one `COPY`
  straight from the columns, without JSON: at batch 1024 13 to 33 % less CPU and 13 to 27 %
  faster. Fields map to columns as on the row path; a refused row fails alone. With
  `extra_column`, rows stay on the row path.
- **`EndpointCapabilities::answers`:** whether an input sends the route's reply back to its caller,
  as a `response` output needs (`docs/CAPABILITIES.md`).
- **Python: `Caller.acall()` for asyncio.** `await caller.acall(path=key)` returns the answer
  without blocking the event loop or needing one thread per call. With 1,024 concurrent
  lookups on Postgres it reached ~150k calls/s, against ~45k for 1,024 threads calling
  `call()`.
- **Python: `Caller.from_str()`** deploys a caller from a YAML or JSON string, as Rust's
  `Caller::from_str` and `Publisher.from_str` already do.
- **`CanonicalMessage` has `get_correlation_id`, `set_correlation_id`, `get_original_id` and
  `set_original_id`.** The original id uses the new metadata key `mq_bridge.original_id`. Setting
  it doesn't change `message_id`.
- **`buffer` can now be used on `custom` inputs too.** Their consumer has to return `true` from the new
  `MessageConsumer::receive_is_cancel_safe`. The default is `false`, so nothing changes for
  existing consumers.
- **The feature `plugin-host` is `plugin` without `config`,** for a light host: 67 crates instead of 101.
- **`Route` and `Endpoint` work without `config`.** There, every endpoint and middleware is `custom`:
  a registered factory or a plugin serves it by name, and `{"kafka": {..}}` from YAML or JSON
  becomes `custom` too. `Route::new(..).run(..)`, `deploy`, `ref` and handlers work as with
  `config`. A middleware with no factory of its own name goes to the full plugin's
  `builtin_middleware`. `Endpoint::from_json` reads an endpoint in the form a configuration file uses.
- **A `custom` middleware can run above the `parallel` marker** if its factory returns `true` from the
  new `CustomMiddlewareFactory::can_run_in_parallel`. The default is `false`, so existing middlewares
  are still refused there. A plugin declares it with `"x-mqb-parallel": true` at the top of its
  middleware schema.
- **A `custom` middleware can say that it retries or dead-letters (plugin ABI 1.6).** The new
  `CustomMiddlewareFactory::retries` and `dead_letters` default to `false`. When one returns `true`,
  the route handles a failed send as it does behind `retry` or `dlq`: it redelivers a batch that
  still fails instead of reconnecting, and a message whose dead-lettering failed instead of
  dropping it. A plugin answers through the new nullable `middleware_delivery` entry. The full
  plugin uses it for `retry` and `dlq`, so a route without `config` handles them as one with `config` does.
- **`parallel` on an output works inside a plugin (plugin ABI 1.6).** A send now carries its
  batch's turn across the ABI (`publisher_takes_publish_turn`, `publisher_send_batch_in_turn`,
  `MqbPublishTurn`), so a marker that the plugin applies waits for the turn where it sits.
  Before, the host waited around the whole send, so a marker inside a plugin had no effect.
- **A plugin source can send packed blocks (plugin ABI 1.6).** The new nullable entry
  `consumer_offer_packed` passes `MessageConsumer::offer_packed` across the ABI with an
  `MqbPackOffer`, so a source in a plugin learns which formats the sink takes, such as Arrow
  IPC blocks, and sends one message per block. The SDK fills it in; a plugin without it sends
  one message per record, as before.
- **A sink can cap how many sends it takes at once (plugin ABI 1.6).** The new
  `MessagePublisher::max_concurrent_sends` defaults to `None`, no limit. When a sink returns a
  number, the route holds further sends right in front of it, so handlers and middlewares still
  run on all `concurrency` workers. `http` keeps its
  connections within half the open-file limit (`ulimit -n`): with 1024 and 64 workers it
  ran out of file handles before. The app raises the soft open-file limit to the hard one at
  startup, as Go programs do. A plugin answers through the new nullable
  `publisher_max_concurrent_sends` entry; the SDK fills it in.
- **The `object_store` sink can collect several batches into one object** with `roll_interval_ms`
  and `roll_bytes` (default 64 MiB). It needs `name_by: write_time`; the source is committed only
  after the object is written. Off by default.
- **`RouteHandle::dropped`** says how many messages a route dropped after a permanent sink
  rejection with no `dlq`, and how many of those a `transform` schema rejected as invalid data.
- **Endpoint traits: `MessageConsumer::set_redelivery_needed`,** with a default. The route
  tells a source whether a nacked message must come back in the same run; a source that
  redelivers from a copy of each batch can skip the copy.

### Changed

- **App: a `file` endpoint in a YAML/JSON config compresses by its extension,** as its URI
  form already did: `out.jsonl.gz` is written as gzip, `.zst` as zstd and `.lz4` as lz4 unless
  `compression` is set. Such a path used to get plain text. The engine logs a warning when a
  file name names a codec but `compression` is none.
- **A route naming an endpoint or middleware that no factory or plugin provides fails before
  anything connects,** with the missing name. It used to fail on the first connection, and
  when the other side was still connecting, only a startup timeout was reported.
- **A plugin call that runs past `MQB_PLUGIN_CALL_TIMEOUT_SECS` is cancelled.** It kept
  running before while the host already counted it as failed and, for a send, freed its send
  slot. The SDK now cancels it at its next `.await` and reports the timeout once it is gone.
- **App: routes default to one worker per CPU core, and `file`/`object_store` sinks to
  `batch_size: 8192`,** where they were 4 and 1024. Converting files with `mqb copy` gets
  1.5 to 2.3 times faster without flags (CSV → Parquet 559 → 1279 MB/s on 10 cores). An
  endpoint asks for its batch size with `x-mqb-default-batch-size` in its schema, typed
  variants too now. Written values and library routes (`1`/`512`) are unchanged.
- **App: `kafka` sinks default to `batch_size: 16384`.** With 1024 every batch became small
  produce requests and a copy into Kafka ran at about 200k rows/s; 16384 reaches about 550k.
- **A `kafka` sink enqueues one batch at a time.** Workers that enqueued into the producer at
  once only contended for its partition queues: four of them copied at about a quarter of the
  speed of one. Waiting for delivery reports still overlaps, so small batches keep their
  parallelism.
- **App: `mqb copy` reads and writes `-` as one bare payload per line,** like `cat`, where it
  wrote the message envelope (`{"message_id":…,"payload":…}`). `-?format=normal` keeps the
  envelope.
- **A `lookup` request dropped by a middleware on `from` skips that entry.** A `filter` (or
  `transform`, or a plugin middleware) on `from` that drops a request used to fail the message
  with "it must be request-capable"; now the entry's field and `found` flag stay as they were,
  as in Redpanda Connect's `branch`.
- **Small batches to a `file` sink cost about a third less CPU.** A batch of up to 1 MiB in a
  format other than CSV is encoded first, then opened, written and (on failure) rolled back in
  one blocking call instead of one per step (JSONL -> JSONL, batch 1: 47 -> 32 us per message).
- **The `file` sink keeps its file open between batches.** Before each batch it checks that the
  path still names the same file (device and inode), and opens it again after rotation, deletion
  or replacement, so these behave as before. On Windows it still opens the file for every batch.
  CSV -> JSONL, 1M rows: batch 128 about 85 % faster, batch 1024 about 25 % faster.
- **The `file` source reads and decodes at the same time.** One thread reads and finds the record
  ends, past the first record many at once with SIMD (CSV quotes included), while a second thread
  decodes the batch before. CSV -> JSONL, 1M rows: 4.48M -> 6.90M rows/s with both changes, for
  about 3 MiB more memory.
- **SQLite reads are about twice as fast.** The bundled SQLite is built with
  `SQLITE_DEFAULT_MEMSTATUS=0`, as SQLite recommends, so allocating and freeing a value no longer
  takes a global mutex (SQLite -> JSONL, 1M rows: 2.9 s -> 1.3 s). Builds from this repository,
  its CI and the app's Docker image get it through `LIBSQLITE3_FLAGS`; a crate that depends on
  `mq-bridge` sets the same variable to get it.
- **SQLite and Postgres cursor reads use several connections at once.** With an integer
  `cursor_column` and more than four ranges of rows left, the source reads four cursor ranges in
  parallel and hands them out in order: SQLite -> JSONL 36 to 43 % faster (1M rows: 1.29 s ->
  0.83 s), Postgres -> JSONL 21 to 78 % faster (1M rows: 2.51 s -> 1.59 s; batch 1: 5.99 s ->
  1.32 s), for more CPU and memory (about five batches of rows in flight). Postgres starts such a round only while no
  transaction is open on the server; otherwise it reads keyset pages as before, and asks again
  after twice as many keys each time it finds one open. No row can commit behind a range when
  the table's `xmin` is readable and the cursor values grow with each insert (a sequence or
  identity column); without a readable `xmin` (a view, some Postgres-compatible servers), rows
  that commit out of cursor order can be skipped, as with keyset pages.
- **SQL cursor reads encode each row as it arrives**, so the driver reads ahead while a row is
  encoded and each row is freed at once: 6 to 16 % faster on SQLite and Postgres -> JSONL, with
  about a quarter less memory.
- **`transform` with a `schema` is faster on objects whose keys repeat the previous one's order**
  (up to a quarter on 30 columns): it remembers where each key was found. Any order works as long
  as it repeats; only keys in a new order in every row are about 2 % slower. This also holds for
  objects with keys the schema doesn't declare (about 8 % faster), and defaults are rendered once
  rather than per message (about 8 % faster when two are filled).
- **CSV -> `transform` (schema) -> Parquet in `object_store` takes blocks of rows**, as the JSONL file
  sink already does: about 15 % less CPU with the same output; less memory at batch 1024, more at 32768.
- **The `file` sink copies less.** Each batch goes straight into one buffer, which is written in parts of
  about 1 MiB. Without CSV, records no longer get a buffer of their own first. The same applies to
  records in `object_store`.

### Fixed

- **One failing send logs its error once.** When several workers of a route failed together,
  each one after the first also logged a warning `Could not send error to main task ... Full`
  with the whole error again. The route stops for the first error either way; the others are
  now logged at `debug`.
- **The app's MCP tools `wait_route` and `route_status` report `dropped`.** A route whose sink
  refused messages for good, with no `dlq`, ended as `completed` and counted the lost messages
  in `messages`; the loss was only in the `error` text, so an agent could take the run for a
  success. The CLI already exits with 1 in that case.
- **A panic in an ordered sink's send no longer lets the next batch overtake it.** The batch
  behind it was sent while the panicked one came back after the reconnect, so the sink got the
  two out of source order.
- **`RouteHandle::dropped` counts a refused message once.** It was counted before its batch
  was committed, so a batch that came back after a reconnect or a panic was counted again.
- **A Kafka batch larger than the producer's local queue waits for room.** It failed with
  `QueueFull` instead: the route reconnected, its source sent the batch again (duplicates in
  the topic), and a fast source could stall the copy. `delayed_ack` sends already waited.
- **A `file` source goes on where it was after a reconnect.** When a sink failed for a moment,
  the route reconnected and a `file` source read the file again from its first line (6,400
  duplicates for a 30,000-line file in a RabbitMQ restart). It now remembers, for the route's
  run, the end of what was committed and resumes there; a CSV header stays a header. After a
  nack it stops remembering, so at worst rows come again, never fewer. Compressed or encrypted
  files still start over, a pipe or piped stdin reads on from where it is, and
  `group_subscribe` keeps its own offset file.
- **A CSV `file` source that starts past the header decodes its rows with the file's header.**
  `group_subscribe` resuming from its offset file and `subscribe`, which starts at the end of
  the file, took the first row they read for the header: that row was lost and every later row
  got its values as column names.
- **A `file` source sends a nacked line again.** It ignored nacks, so with `retry` on the output
  a line that still failed was lost while the route went on, and the copy reported it as copied.
  A drain that nacked lines after its source ended now reads the source again for them.
- **A Parquet batch of only empty objects (`{}`) fails instead of being lost.** The sink wrote
  an object without rows and acked the batch. `{}` next to a row with fields is still kept.
- **A Parquet field that holds only empty objects is written as JSON text.** A field such as
  `"meta": {}` (or `{"inner": {}}`, `[{}]`) in every row of a batch failed the whole batch with
  "Parquet does not support writing empty structs"; it is now written like a field of mixed types.
- **An error is classified once in its message.** An error passed through several layers read
  `non-retryable error: non-retryable error: non-retryable error: …`; the class now appears once.
- **A `sqlite://` dedup, checkpoint or aggregate store creates its file.** It failed to start
  with "Failed to connect deduplication store" unless the file already existed, as the SQLite
  sink already did.
- **`mqb copy - -` ends when stdin ends**, also when stdin is redirected from a regular file
  (`< data.csv`), which a continuous copy kept tailing.
- **A SQL sink no longer drops and acknowledges every row when its table is missing.** Without
  `insert_query` it now checks its `table` at start and the route does not start. A table or
  schema that goes missing later, or a write that is not allowed (`42501`), is retried without
  an ack; before, each row failed as a bad message and a Kafka source committed past it.
- **Python, Node and C: deleting an object no longer breaks the connections it shared.** Every
  publisher, consumer and route had its own Tokio runtime, and a connection two of them shared
  ran on the runtime of the one that opened it. Once that one was deleted, the other failed with
  `publish failed: channel closed` (NATS) or `A Tokio 1.x context was found, but it is being
  shutdown` (Postgres). All objects of a process now run on one runtime, so a process also no
  longer starts a thread pool per object.
- **Python and C: `Route.stop()` and `mqb_route_stop` return once the route has ended,** so a
  route with the same name can start right after it. They used to return at once, and a
  `start()` that followed could fail with "A route named '…' is already running". Called from
  a handler of any route (in C, from inside any Tokio runtime) they still only ask and return
  at once, since waiting there could block the route: the name stays reserved until the route
  has shut down. Node's `stop()` still returns at once, so as not to block the event loop;
  `await route.wait()` frees the name.
- **A core NATS input (`no_jetstream: true`) starts without `stream`,** as the docs showed. It
  names its queue group after the subject then; with a `stream` the name stays as it was.
- **If `connect` panics before it returns, the route reconnects instead of ending.**
- **An ordered sink behind a `parallel` output marker keeps the batch order when a batch
  doesn't reach the marker,** for example because a handler only acks it. Its turn let the next
  batch go at once, which could then overtake a batch that was still sending.
- **A `file` tail notices a replaced file** (rotation by rename) on Unix, even when the new file is
  already longer than the read position, and reads it from the start. Before, only a shorter file
  was noticed, and a longer one was read from the middle. A replaced or truncated CSV file's first
  line is read as its header again, not as a record.
- **A batch that doesn't reach a `parallel` marker no longer counts as sending while it waits for
  the batch ahead,** so a slow predecessor doesn't make the route report a stalled send.
- **`lookup.found` is `false` when an entry was skipped** because a middleware on its `from`
  dropped the request; it is `true` only when every entry found a result. A skipped entry
  leaves its own `lookup.<into>.found` as it was, and when every entry is skipped,
  `lookup.found` stays as it was too.
- **A route task that panics during shutdown shows the panic in the route's status,** not only
  as a failed outcome. A panic on a `load_mode` route no longer logs "while draining", and a
  commit that fails after a failed send is logged as a warning instead of at debug level.
- **App: starting a consumer whose save failed no longer starts its old saved configuration,**
  and Start starts the consumer it was clicked for, even if another one is selected while the
  save runs. A consumer that fails to start no longer keeps its route name.
- **App: `env_vars` that name each other in a cycle with `:-` defaults** resolve to the same
  values on every load: inside the cycle the other keys count as unset.
- **App: the config schema lists each endpoint once.** The `http_bulk` presets (`elasticsearch`,
  `llm_agent`, ...) appeared a second time in `Endpoint`, so a strict validator rejected valid
  configs.
- **App: a consumer that listens, such as a `unix://` IPC socket, starts at boot again.** A status
  check opened a second consumer of the same source while the route started, so the route found
  the socket in use and started only after a 5-second retry. A start now waits for that check.
- **App: `mqb copy` uses the packed CSV blocks and Arrow blocks** as routes in a config do. Its row
  counter around the source didn't pass the offer on, so every copy read one message per record.
  With `--limit` a copy still reads single rows.
- **App: `mqb copy` no longer counts rows the sink dropped as copied.** The error said
  `3 of 4 rows` when only two arrived.
- **App: a `transform` on the `copy` destination that rejects a row counts it as not copied,**
  as one on the source does, instead of failing the copy: it exits 0, where it exited 1. A row
  the sink refuses still fails it.

## 1.8.0

### Added

- **The app's built-in Pulsar endpoint (`mq-bridge-pulsar` 0.3) has more settings:** `auth` (token),
  `tls`, `subscription_type`, `receiver_queue_size` and `dead_letter` on inputs, and compression.
  Compressed messages are read whatever the producer.

### Changed

- **A `pulsar://` URI now maps by the endpoint's schema:** `url` is `scheme://host:port`, without
  the path, and a path is the `topic`. `pulsar://host:6650/?topic=orders` gives
  `url: pulsar://host:6650`.

### Fixed

- **Security: `serde_json` 1.0.157** fixes RUSTSEC-2026-0649, RUSTSEC-2026-0650 and
  RUSTSEC-2026-0659.
- Dependency updates, among them `rustls` 0.23.48 and `omq-tokio` 0.42 (the ZeroMQ backend still
  needs Rust 1.93).

## 1.7.1

### Changed

- **The deprecation of `CanonicalMessage::metadata` and `MessageContext::metadata` now warns by
  default.** It was announced in 1.5 but only active with `--cfg mqb_deprecate_metadata`. Use
  `get_metadata` / `set_metadata` / `remove_metadata` / `metadata_iter`; see
  [MIGRATING_TO_2.0.md](docs/MIGRATING_TO_2.0.md).

### Fixed

- **Security: `Bridge` now also covers the `tools` of an `llm_agent`.** Their endpoints skipped the
  policy (`PolicyHook`), and their topics and `ref` names didn't get the namespace prefix. So a
  tool could use an endpoint that the policy forbids or that is outside its namespace.
- **`random_panic` now needs `allow_fault_injection: true` in an `llm_agent` tool, in a `lookup` and in
  the `stream_response_to` of an `http` endpoint too,** as it does elsewhere.
- **The check for clashing secret names now also covers the `stream_to`, `cancel_from` and
  `stream_response_to` endpoints.** If two `switch` cases in one of them shared a name for their
  secrets (`a-b` and `a_b`), one secret silently replaced the other. Now it's an error, as elsewhere.
- **A route with `retry` no longer spins when a batch keeps failing and the input redelivers at once,**
  as IPC `memory` and a `memory` input with `enable_nack: true` do. If nothing in the batch succeeds,
  it waits after the nack: 10 ms, doubled each time up to 1 s. Any success resets this.
- **A connection that hangs after a startup timeout is now stopped,** and a route whose reconnect hangs
  isn't reported healthy again in the meantime.
- **`run_until_err` checks the route options first,** so `concurrency: 0` is an error instead of a panic.
- **An idempotent sink behind a `ref` keeps `EffectivelyOnce`,** unless a handler sits on a `ref` on the
  way or the `ref`s form a cycle.
- **A gRPC `Unauthenticated` status is always an authentication failure,** also with an empty message.
- **A display name that contains the quoted route key is no longer changed twice.**
- **`load_mode` inside a `sequence`, a `reader` or an `llm_agent` tool is now refused at start,** as it
  already was inside `fanout`, `switch`, `request`, `ref` and `dlq`. Only the route output commits a
  load, so the rows an agent's tool wrote this way were never committed.
- Dependency updates, among them `omq-tokio` 0.40 (the ZeroMQ backend still needs Rust 1.93).

## 1.7.0

### Added

- **`llm_hosted_agent` endpoint: the provider runs the tool and MCP loop.** One request per message to
  OpenAI's Responses API (also Azure, xAI, etc) or Anthropic's Messages API with its MCP
  connector; `mcp_servers` lists the remote servers the model may call. The answer is the final
  text, or with `answer: full` the whole response. A failed, incomplete or refused response fails
  its message. Amazon Bedrock Agents is not supported; Bedrock models work through `openai_chat`
  and `llm_agent`.
- **`llm_agent` endpoint: mq-bridge runs the tool loop itself.** Tools are endpoints that answer
  (`tools`) or the tools of MCP servers, over Streamable HTTP (`url`) or as a local process over
  stdio (`command`). Speaks the OpenAI Responses API, Anthropic Messages and Chat Completions
  (Ollama, vLLM, Groq, Bedrock, the Gemini and Cohere compatibility APIs). The history stays in
  the provider's format, so reasoning and thinking blocks go back unchanged. A failing tool
  answers the model with an error; `max_rounds` bounds the loop; the answer carries
  `llm_rounds` and token counts. Feature `llm-agent` (rmcp 3.12 as MCP client), in the full
  plugin. The app's MCP server moves to rmcp 3.12 as well.
- **`Bridge`: named instances for embedding applications.** Routes, publishers, callers, `ref`
  endpoints and in-process topics get their own namespace, so two parts of an application can
  use the same names. An optional `PolicyHook` approves every endpoint, nested ones included,
  before it is used, and an optional `AuditSink` receives lifecycle events. This separates
  names and is not a security boundary. The top-level API is unchanged.
- **Applications can install their own sqlx drivers.** SQL endpoints panicked if the application
  had already called `sqlx::any::install_drivers()`. Call
  `mq_bridge::endpoints::sqlx::use_host_sqlx_drivers()` first, and mq-bridge leaves the drivers alone.
- **Delivery contract for built-in and plugin endpoints.** `mq_bridge::test_utils::contract`
  (feature `test-utils`) runs one check catalog against any endpoint and reports every check
  as passed, failed or skipped. It adds parallel sends with rejects, reconnects, batch sizes,
  writes before a consumer exists, repeated open and close, payload fidelity, a large backlog
  and sink-only targets. `scripts/contract.sh` runs it per broker and removes the containers.
- **Process scenarios for any endpoint.** The CLI suite runs SIGTERM, `kill -9` and broker
  restart scenarios against a plugin through `MQB_TEST_PLUGIN` and `MQB_TEST_TARGET`, and
  against another `mqb` build through `MQB_TEST_BIN`.
- **`StreamCaller`: request/reply with a streamed answer.** It sends a request to an
  `openai_chat` or `http_bulk` endpoint with `stream_to` and reads that request's tokens. A
  reply always ends with one last token, a retried attempt does not end it, and dropping an
  unfinished reply cancels the request. One caller serves parallel requests under different
  correlation ids. `StreamToken` reads and writes the `mqb.stream.*` format.
- **`Publisher::blocking_send`** sends from a plain OS thread and returns once the message was
  accepted.
- **Named outputs for blocking handlers.** `ThreadedHandler::builder` declares a handler's
  `Publisher`s, and `ctx.output(name)` reads them. Unlike `ctx.emit`, they add no `correlation_id`,
  so a cancel does not skip what they send.
- **`Topology` wires routes up in one place.** It starts them in declaration order, stops them in
  reverse or in an explicit order, cleans up after a failed start and names the failing route.
  `stop()` leaves a route alone that was deployed again since. `diagram()` shows each route with
  its handler's declared outputs.
- **`Route::handled_by(input, handler)` declares a route that ends in its handler**, without a
  placeholder `Endpoint::null()` output.
- **`http_bulk` queries log token usage.** At `DEBUG`, each non-streaming response with an
  OpenAI-style `usage` logs `prompt_tokens`, `cached_tokens` and `completion_tokens`.

### Changed

- **`sqlx`: a `${payload:x}` integer above the `BIGINT` range keeps every digit.** It was
  bound as a float and silently rounded. It now binds as text, as `columns: auto` already
  does. A query writing such a value into a PostgreSQL `float8` or `numeric` column without
  a cast now fails with error `42804`; write `CAST(${payload:x} AS numeric)` there.
- **The minimum Rust version is 1.91**, up from 1.89: amq-protocol 10.8 and newer need it.
- **`link-dynamic` / `full-dynamic` needs librdkafka 2.16.0 or newer.** rdkafka-sys moves to
  4.11 (bundled librdkafka 2.16.0), and its build script now probes pkg-config for
  librdkafka >= 2.16.0. A build against an older system or conda-forge librdkafka fails;
  update librdkafka there first. rdkafka itself stays at 0.39: 0.40 would force every
  crate that uses rdkafka next to mq-bridge to move as well, since only one librdkafka can
  be linked. A project whose `Cargo.lock` still pins rdkafka-sys 4.10 fails to resolve
  ("failed to select a version for `rdkafka-sys`") when it upgrades mq-bridge; run
  `cargo update -p rdkafka-sys` first (likewise `cargo update -p uuid` for apache-avro's
  uuid 1.29 floor), or plain `cargo update`. Also bumps async-nats 0.53, apache-avro 0.23 and omq-tokio 0.39. async-nats
  now refuses a server that offers no TLS when `tls.required` is set, before the handshake
  instead of during it. The re-export `mq_bridge::async_nats` follows: code that mixes it
  with its own `async-nats = "0.52"` must move to 0.53 as well.

### Fixed
- **`ThreadedHandler` no longer runs a queued message whose caller gave up.** After a timeout or an
  aborted route, the message ran anyway and then again when it was redelivered.
- **`openai_chat`: a `system` prompt that names its own answer format no longer breaks
  `messages_per_request`.** The model followed that format instead of the `answers` array, so
  a bundle of 15 messages was split into 12 requests and could lose a message. A bundle now
  sends a `json_schema` with one numbered entry per input, and each entry's field is `result`.
  A server that refuses the schema needs another `response_format` in `options`, e.g.
  `{ type: text }`.
- **`openai_chat`: a bundle keeps the answers it got.** A response with missing entries used
  to be discarded and asked again in halves. Now only the missing messages are asked again.
- **`sled` output and `deduplication`: concurrent sends no longer hang.** Concurrent
  `flush_async` calls deadlock in sled 0.34, so a route could stop for good without an error.
  The flush now runs on a blocking thread.
- **`ibmmq` input: a partly filled batch no longer stalls.** An empty queue did not end the
  batch, so each remaining slot waited `wait_timeout_ms` again. With the defaults, one message
  could take over 8 minutes to arrive. The batch now ends at the first empty wait.

## 1.6.2

### Fixed

- **Plugin sources: a receive cancelled mid-call nacks its batch.** A batch the plugin
  delivered after the caller stopped waiting (a `buffer` deadline, a route stopping) was
  released unacknowledged, so its messages stayed leased until the broker's timeout
  (NATS `ack_wait`: 30 s), and repeated cancellations could hold them indefinitely. Such
  a batch is now nacked and comes back at once.
- **`http`: a decimal `message-id` header is read as decimal.** `42` became 66 because
  unprefixed hex was tried first. IDs are now read as on `websocket` and `grpc` (UUID,
  `0x` hex, decimal), with unprefixed hex as the last fallback, so `ff` still reads as 255.
  A client that sends all-digit hex IDs without `0x` gets a different id now.
- **`file` and `object_store`: a record that cannot be framed fails instead of being lost.**
  Under `csv.quote: none`, a row of one empty field was written as a blank line, which
  the reader skips. A `json`, `normal` or `text` record ending in the start of a
  multi-byte delimiter (such as `}|`) completed it one byte early and was read back cut.
- **`postgres_cdc` `capture_all`/`snapshot`: back-filled rows read like streamed ones.** The
  snapshot rendered `bytea` as hex and `NaN`/`Infinity` as `null`, the CDC phase as base64 and
  strings. Snapshot rows now use the CDC rendering, array elements included.
- **`kafka`: a nack no longer replays the acks before it.** A batch with any nack committed
  nothing, so messages acked ahead of the nack were delivered again. Each partition now
  commits up to its first nack before the consumer reconnects.
- **`sqlx` queue table: with `delete_after_read: true`, a nacked row is read again at once.** It
  stayed locked until `locked_until` expired, 60 seconds later. With the default `false`, a
  nacked row still stays locked until then, and a consumer that dies still waits for the lock.
- **`mqtt`: acks committed right before a consumer closes reach the broker.** The event loop
  stopped 100 ms after the consumer closed, or at once when a message arrived meanwhile, so
  queued PUBACKs could be lost and the broker delivered those messages again. It now runs
  until every queued ack is written, for up to 2 seconds.
- **`sqlx` sink: an `insert_query` with a second `VALUES` tuple keeps it per message.** A
  batch wrote `INSERT … VALUES (${payload:v}), ('audit')` with one `audit` row in total; it
  now falls back to one insert per message. `bulk_copy` rejects such a query, and copies into
  the `insert_query`'s table instead of `table` when the two differ.
- **`sqlx` sink: an upsert batch that updates one key twice is written message by message.**
  PostgreSQL rejects it (SQLSTATE `21000`), which was retried unchanged and failed again.
- **`sqlx` cursor reader on SQLite: generated columns are part of the row.**
- **`sqlx` cursor reader: a nack during the idle wait is read again before an empty batch.**
  The empty batch could end an `exit_on_empty` route with the rewound rows unread.
- **`sqlx`: `status` checks the connection with a ping.** A connection the server had closed
  was reported healthy. Pools differing only in `test_before_acquire` are no longer shared,
  and a repeated `sslmode` counts by its last value, as the driver applies it.

## 1.6.1

### Changed

- **Python: `Caller.call()` and JSON handlers encode faster.** A `str`, `int`, `float` or
  `bool` field no longer goes through failed conversions first, and `call()` encodes its
  fields and decodes the answer once instead of twice.
- **`parallel` and `buffer` no longer copy every message's outcome when they settle a
  batch.** Each answer, metadata included, was cloned once per merged commit; on a batched
  lookup behind a `Caller` that was about a third of the route's CPU.
- **Python: handler threads keep their Python thread state.** Each handler call created
  and freed one, including a fresh frame stack, which was about a third of the handler
  thread's time. An HTTP route answering from a Python handler went from ~78k to ~87k
  req/s at 8 connections.
- **`filter`: `number(field)` compared with a number takes the fast path.** Expressions
  like `number(amount) > 50` used to build a JSON value for every message and run the
  expression engine; now only the named field is parsed. Results are unchanged.

### Fixed

- **Python and Node: a drain ends with a custom middleware on the input.** A middleware
  registered with `register_middleware` / `registerMiddleware` did not pass `exit_on_empty`
  on to the source, so a route reading from `memory`, Kafka, NATS or another waiting source
  never exited once it was empty.
- **Python and Node: a custom middleware keeps the endpoint's ordering, flush and hooks.**
  Behind a middleware on the output, a `file` sink with `concurrency` above 1 could write
  batches out of order, and a sink that only makes its writes durable on flush had the
  source's commits released before that flush. The endpoint's connect and disconnect hooks
  and its status were not passed on either, on input and output.
- **An ordered sink gets nothing past a failed batch.** With `concurrency` above 1, a failed
  send to a `file` or `object_store` output stopped the route, but the batches already read
  behind it were still written. After the reconnect the failed batch came again and landed
  behind them. Those batches are now handed back unsent, with or without a `parallel` marker
  on the output.
- **Postgres cursor reads are fast again.** Since 1.0.1 the check that holds back rows of
  transactions still open made each page's query look so expensive to the planner that
  Postgres JIT-compiled it every time, which made a page several times slower than its
  rows. The check now runs once per page with a cheap estimate; which rows are read is
  unchanged. On older releases, `ALTER ROLE <reader> SET jit = off` avoids the cost.

## 1.6.0

### Added

- **`load_mode` for SQL sinks: load a drain as one unit.** `atomic_append` writes every row of
  a drain into one transaction and commits it when the route completes; `replace` deletes the
  old rows first, in the same transaction. Readers see the old rows until the commit, and a
  failed or interrupted run leaves the table unchanged. Set it as `load_mode:` on a sqlx
  output, `?load_mode=` on a URI, or with `mqb copy --load-mode`, which implies `--drain`.
  Needs `exit_on_empty` and a source that reads the full data set on every run; opt-in, other
  routes are unchanged.
- **Builders for a batched lookup route in code.** `LookupMiddleware::new(from)` with
  `with_into`, `with_payload`, `with_metadata` and `with_concurrency`;
  `ParallelMiddleware::new(max_in_flight)`; `Endpoint::with_lookup(…)` and
  `Endpoint::with_parallel(n)`, which append in the order written; `with_lookup_query` on
  `SqlxConfig` and `ClickHouseConfig`; and `From<EndpointType> for Endpoint`. A `Caller`
  with a batched lookup no longer needs YAML or struct literals:
  `Endpoint::new_memory("users", 4096).with_lookup(LookupMiddleware::new(db).with_into("$")).with_parallel(16)`.
  Several lookups in parallel: `LookupMiddleware::with_entry(LookupEntry::new(from, into))`,
  with `with_payload` and `with_metadata` on `LookupEntry`.
- **`Caller::builder(name)`.** Builds a caller route without naming its memory input or
  `response` output: `Caller::builder("users").with_lookup(…).with_parallel(16).deploy().await?`.
  Also `add_middleware`, `with_batch_size`, `with_concurrency`, `with_request_timeout_ms`,
  `with_capacity`, `with_handler` and `with_output`.
- **`From<…Config>` for `EndpointType` and `Endpoint`** for every endpoint config, so
  `LookupMiddleware::new(db)` takes a `SqlxConfig` directly.
- **`before_load` and `after_load` on a SQL sink with `load_mode`.** SQL run in the load's
  transaction before its first row and just before it commits; several statements are
  allowed. A failing `after_load` rolls the load back, so loading a staging table and a
  `MERGE` into the real one commit together.
- **`load_mode: replace` for a MongoDB sink.** A drain loads into a staging collection that
  replaces the collection with one `renameCollection` when the route completes, keeping its
  indexes and options. Readers see the old documents until then; a failed or interrupted
  run leaves the collection unchanged. Each run gets its own staging collection; one left
  behind by a crashed run is dropped by the next load, found through an expired lease in
  `mqb_load_leases`. Also `?load_mode=replace` and `mqb copy --load-mode replace`.

### Changed

- **`columns: auto` spends less CPU per row.** The `INSERT` text is built once per batch shape
  instead of every batch, and a record is read without building a JSON map first. A 1M-row
  CSV load into PostgreSQL with `--load-mode` took 4.1 s instead of 5.0 s.
- **A route logs the first 10 dropped messages one by one, then only counts them.** A load
  with a bad column printed one `ERROR` line per row; the route's error still reports the
  total and the causes.
- **`mqb copy` reports progress when stderr is not a terminal**, as one line every 10 s, so
  a copy in a log or CI shows that it is moving.
- **sqlx's slow-statement log is at `debug` level.** A statement over 1 s was logged at
  `WARN` with its full text, which for a batch `INSERT` is up to a megabyte on one line.
- **A PostgreSQL type mismatch (`42804`) says how to fix it:** cast the value in
  `insert_query`, or use `columns: auto`.
- **Docs and warnings say `format: payload` instead of `format: raw`.** Both names mean the
  same and `raw` keeps working; `payload` says what ends up in the file.
- **A MongoDB change stream handles a dropped, renamed or replaced collection.** It reconnected
  after 5 s instead: without `cursor_id` it missed the changes made meanwhile, with one it
  replayed the end forever. Without `cursor_id` it now reads on right after the `invalidate`
  (`startAfter`) with a warning; with one the route ends with a permanent error.
- **Documented: deleting rows with a SQL sink.** `insert_query` runs an `UPDATE` or `DELETE` per
  message; the PostgreSQL page shows CDC deletes routed by `postgres.operation`.

## 1.5.0

### Added

- **`Caller`: call a route like a function.** `Caller::from_file("routes.yaml", "users")`
  (or `from_str`, `from_config`, `Caller::deploy(name, route)`) deploys a route with a
  `memory` input, and `let user: User = users.call([("path", key)]).await?` sends the fields
  as one JSON object and parses the answer. A route loaded this way may leave out its
  `input` (or give only its `middlewares`) and its `output`: the caller then feeds it and
  it answers with the message. `call_message` takes and returns a `CanonicalMessage`.
  Everything a route does applies: middlewares incl. `lookup` and `parallel`, plugin
  endpoints and middlewares, the handler, ordered sinks. Calls made at the same time are
  read as one batch, so a batched `lookup` queries once for all of them; the input holds
  4,096 waiting calls unless `capacity` is set. A failed message
  comes back as an error at once; the route keeps running. `call_many` /
  `call_many_messages` send several as one batch and return one answer or error per
  request, in order. The bindings have it too: `Caller` in Python and Node (`call(path=key)`
  / `call({ path: key })`), `mqb_caller_*` in the C API (additive, `MQB_API_VERSION`
  unchanged) and `route.caller()` in Nim.
- **`parallel` middleware, on an input or an output.** It lets the middlewares above it
  work on several batches at once; routes without it behave as before.
  - *On an input*, the entries above `- parallel: { max_in_flight: N }` run on up to N
    batches at once, each lane on its own task, and batches still leave and commit in read
    order. Only stateless middlewares (`transform`, `lookup`, `id`, `compression`,
    `encryption`) may sit above it. `transform` (schema) goes from 0.9M to 3.6M msg/s and a
    static `lookup` from 0.4M to 1.2M msg/s on 8 cores. While a lane is busy, a read
    smaller than a quarter of the batch size waits for more messages or a free lane, so
    more lanes do not split a batched SQL `lookup` into many small queries.
  - *On an output* in front of a sink that keeps source order (`file`, `dir_spool`,
    `http_bulk` with changes), the entries above `- parallel: {}` run on every route worker
    at once; the entries below it and the sink still get batches in source order. Before,
    the whole output chain waited for its turn, so a `lookup` there ran one batch at a time
    at any `concurrency`. On a sink that takes batches in any order the marker has no
    effect and the route logs a warning. New `MessagePublisher::takes_publish_turn`
    (default `false`) lets a custom wrapper pass the marker through.
- **Plugin middleware can wrap the endpoint (plugin ABI 1.5).** A middleware exported with
  `wrap_middleware:` gets the inner consumer or publisher itself, lent by the host, so a
  plugin can now do anything a built-in middleware does: hold messages back, keep state
  across commits, end the stream. The C helpers (`MQB_WRAPPING_MIDDLEWARE`,
  `examples/c-plugin/take.c`) and the Nim binding (`Plugin.wraps`, `wrapConsumer`,
  `wrapPublisher`) support it too, and `conformance::run_wrapped` checks one. Existing
  plugins and map/drop middleware are unchanged.
- **The full plugin also serves the built-in middleware.** A host built without
  `dedup`, `compression`, `encryption`, `filter` or `aggregate` applies them from
  `libmq_bridge_full` with the same route configuration. `metrics` and `otel` still need
  the host's own feature. `filter`, `compression` and `encryption` run there as a batch
  map (`builtin_map_middleware`): the host keeps the endpoint and its commits, and a batch
  crosses into the plugin once. `deduplication` and `aggregate`, which act on commits, wrap
  the endpoint.

### Changed

- **A batched SQL `lookup` takes one round trip instead of two.** On Postgres, `id IN
  (${payload:id}::bigint)` runs as `id = ANY($1::bigint[])` with all keys in one parameter:
  one cached statement for any batch size (64 concurrent callers: 28-40k instead of 27-30k
  keys/s; 4,096: 210-220k instead of 180-190k). This needs the element to be the token,
  optionally with a cast; without one, the keys must share a type. Other databases cache lists
  of up to 16 keys.
- **`lookup` writes its answers into the payload without parsing the whole document.**
  Untouched fields are copied as they are, which makes a static lookup on an input about
  1.5x faster. Fields keep their order. `aggregate` now uses the same writer, so an `into`
  field that already exists in the payload keeps its place instead of moving to the end.
- **Rust plugin calls that are ready complete without a thread handoff.** The SDK polls
  each async call once on the calling thread before handing it to the plugin's runtime.
  A wrapping middleware at batch 1 is about 10x faster. Plugin code before its first
  waiting `.await` now runs on the host's worker, like a built-in middleware.
- **Map middleware from a plugin no longer blocks a host thread (plugin ABI 1.5).** The
  new, nullable `middleware_apply_async` entry writes one verdict per message (kept,
  dropped, replaced) into a buffer the host reuses from batch to batch, and returns as soon
  as it is done. Only a middleware that has to wait returns `MQB_PENDING` and completes
  through a callback. Kept and dropped messages allocate nothing on either side. A plugin
  that leaves it null keeps the blocking `middleware_apply`. The Rust SDK fills it in. A
  message the middleware returns unchanged comes back as the host's own payload and
  metadata instead of a copy, and a failed send hands the sink's retry the message as it
  was before the middleware.
- **A Rust plugin middleware can read the batch without copying it.** `BatchFilter`
  gains `on_receive_ref` / `on_send_ref`, which get the host's messages as `MessageRef`s
  (payload, metadata, id) and return a `Verdict` per message: `Keep` passes it on with
  nothing copied in either direction, `Drop` drops it, `Replace` sends a new one. The
  defaults copy and call `on_receive` / `on_send`, so existing plugins are unchanged. The
  full plugin uses it for a list of only `filter`s.
- **The release also packages the existing full plugin.** `plugins/full` (every built-in
  endpoint as one plugin library) now ships as `mq-bridge-full`: a GitHub release archive
  per platform, in the Homebrew tap, on conda and on crates.io. A Rust host built without
  endpoint features can install it
  instead of compiling `full`.

### Deprecated

- `CanonicalMessage::metadata` and `MessageContext::metadata` as direct `HashMap` fields;
  use `get_metadata` / `set_metadata` / `remove_metadata` / `metadata_iter`. The field
  becomes an opaque `Metadata` type in 2.0. 1.5 does not warn by default;
  `RUSTFLAGS="--cfg mqb_deprecate_metadata"` lists every use (see
  [MIGRATING_TO_2.0.md](docs/MIGRATING_TO_2.0.md)).

### Fixed

- **`mq-bridge-app` keeps `$$` in config files.** Expanding environment variables turned
  `$$` into `$`, so MongoDB variables such as `$$NOW`, Postgres `$$` blocks and the literal
  escape `$${…}` reached the engine changed. `${VAR}` and `$VAR` expand as before.
- **A memory request/reply caller gets its answer at once.** A requester waiting on a
  memory topic used to sit out its whole `request_timeout_ms` when the route acked the
  message without a reply, or nacked it with `enable_nack` off. It now gets `Sent::Ack` or
  an error right away. A memory input with `request_reply: true` answers each failed
  message with its error text, the way an HTTP input answers 502, and keeps running
  instead of restarting the route. A failed request whose requester stopped waiting is
  dropped; another failed message with `enable_nack` is redelivered after a 5 s pause,
  not at once in a loop.
- **`columns: auto` on PostgreSQL reuses its prepared statement.** Each batch used to be
  parsed and planned again, which made a 1M-row CSV load slow. The bind
  type of every column is now part of the SQL, so the statement is cached like on the other
  databases.
- **`insert_query` keeps batching with expressions in `VALUES (…)`.** A tuple such as
  `(CAST(${payload:id} AS bigint), ${payload:name})` used to fall back to one INSERT per
  row. It is now repeated per row in one multi-row INSERT.
- **Plugin discovery serves built-in endpoints this build leaves out.** With discovery on,
  a `kafka:` (or any other built-in) endpoint whose feature is off is now looked up in the
  installed plugin libraries. Before, the host had to load the library providing it by name
  or path first.

## 1.4.0

### Added

- **Nim binding (`bindings/nim`, nimble package `mq_bridge`).** Publishers, consumers,
  routes with single, batch and per-kind handlers, and custom endpoints and middleware
  written in Nim, over the C library. Handlers run on the thread that starts the route,
  or on a thread of their own with `start(worker = true)`. See
  [bindings/nim/README.md](bindings/nim/README.md).
- **`tls.ca_file: "$.os"` and `"$.bundled"` pick the trusted CAs.** `$.os` is the
  operating system's CA store, `$.bundled` the Mozilla roots built into mq-bridge. Without
  `ca_file` every endpoint keeps its default. Where a driver cannot take a value (`$.os` on
  `mongodb`, `sqlx`, `postgres_cdc` and on Android; `$.bundled` on `kafka` and `amqp`) the
  endpoint fails to start and says so. The table per endpoint is in
  [CONFIGURATION.md](docs/CONFIGURATION.md#tls--security-hardening).
- **Feature `sqlite`: the `sqlx` endpoint with only the SQLite driver.** `sqlx` still
  brings PostgreSQL, MySQL/MariaDB and SQLite. Without the PostgreSQL driver, `bulk_copy`
  is unavailable.
- **Python: `Route.with_batch_handler` gets the whole batch.** `handler(messages)` returns one
  result per message, in order, so a batch can share one database transaction. Node has it as
  `Route.withBatchHandler`, C as `mqb_route_set_batch_handler`, where the handler fills an
  `out` array and returns one status for the batch. It sets
  `prefers_batches`, so on an `http` → `response` route the requests that arrive while a
  batch runs form the next batch. An exception or a result list of the wrong length fails
  every message in the batch. In `scripts/twelve-dollar` a create took 46 instead of 102 µs
  of CPU with one SQLite transaction per batch.
- **`forward_headers` on an `http` input limits which request headers become metadata.**
  Names match case-insensitively; method, path, query and version are always set, and a
  listed credential header still goes to `mqb.src.http_<name>`. Unset keeps every header.
  Each header left out saves two allocations per request (43 → 35 with only `host` kept).
  Builder: `HttpConfig::with_forward_headers`.
- **`openai_chat` streams with `stream_to`.** Each text delta goes to that endpoint as it
  arrives, with `correlation_id`, `mqb.stream.attempt`, `mqb.stream.index` and `mqb.stream.end` metadata; the
  last one carries `mqb.stream.status` (`complete`, `cancelled`, `error`). The whole answer is
  still the response, so the input is committed after it and a retry starts a new attempt.
  `cancel_from` stops a running request by `correlation_id` and answers with the text so
  far; a cancel that arrives before its request starts is kept for 30 s. Every attempt
  ends with a last token message, also one that fails before the stream starts, unless a
  send to `stream_to` failed: then that attempt sends no further tokens.
  `messages_from_payload: true` sends the payload as the `messages` array, e.g. a
  whole conversation; a payload that is not exactly one JSON array is refused, so it
  cannot add fields such as `model` to the request. The new template filter
  `| json_array` does that check. Code that builds `OpenAiChatConfig` without
  `..Default::default()` needs the three new fields.
- **`http_bulk` `query` streams with `stream_to`.** With `per_message: true` each answer is
  read as server-sent events; `value`, `error` and `stop_reason` apply to each event, and
  `stream_done` names the data that ends the stream (e.g. `[DONE]`). Token metadata and
  `cancel_from` work as for `openai_chat`, which is now this query with the fields filled
  in, so Anthropic's `/v1/messages` streams as a recipe. A response that is not
  `text/event-stream`, or an error event before the first text, fails for good;
  keepalives and events that are not JSON are skipped. `HttpBulkPublisher::new` refuses
  `query.stream_to`; build it through the endpoint factory. Code that builds
  `HttpBulkQuery` without `..Default::default()` needs the three new fields.
- **`unregister_endpoint(name)` removes an endpoint added with `register_endpoint`,** so
  `ref: "name"` stops resolving.
- **App: every publisher is a named endpoint.** `ref: "<publisher name>"` resolves to it;
  a renamed or deleted publisher stops resolving on save.
- **C library archive for Linux arm64.** `mq-bridge-c-aarch64-unknown-linux-gnu` is built
  on a native arm64 runner with the same glibc floor (2.35) as the x86_64 archive.
- **Feature `portable` includes `zeromq-omq`.** ZeroMQ endpoints in a `portable` build now
  use the faster `omq` backend by default (`backend: try_omq`); `zmq` stays available.
- **`load_installed_plugin(name)` loads one installed plugin and nothing else.** It opens
  `libmq_bridge_<name>` from the plugin search path (Homebrew, conda, `MQB_PLUGIN_DIR`, …) and
  registers what it exports. In Python `mq_bridge.load_installed_plugin`, in Node and Nim
  `loadInstalledPlugin`, in C `mqb_load_installed_plugin`. It works with discovery off.
- **Nim example `connect_access_log.nim`**: a Redpanda Connect `generate` input with a Nim
  handler. The examples README now says how to build the library and run each example.

### Fixed

- **The library no longer loads installed plugins on its own.** A program embedding
  mq-bridge (Rust, Python, Node, C, Nim) used to load any `libmq_bridge_<name>` it found
  for an unknown endpoint name. Discovery is now off until the host calls
  `enable_plugin_discovery()` (`enablePluginDiscovery()` in Node and Nim,
  `mqb_enable_plugin_discovery()` in C) or sets `MQB_PLUGIN_DISCOVERY=1`; `=0` still turns it
  off everywhere. `mqb` and the desktop app turn it on at startup, so they behave as before.
  A route naming an endpoint that no factory provides now says how to load its plugin.
- **A handler's new message lost its source position.** An `object_store` sink with the
  default `name_by` then rejected every record of a handler route reading a file, Kafka,
  CDC or SQL cursor. The response now keeps the record's `mqb.src.*` metadata, unless the
  handler set its own.
- **The C library could not open any TLS or HTTP endpoint** ("Failed to create rustls
  client config"): it installed no crypto provider. It now installs the one it is built with.
- **`http_bulk` (incl. `openai_chat`) and `clickhouse` could not connect over HTTPS on
  Android.** They checked certificates with the OS verifier of reqwest, which panics on
  Android unless the app initialised it through JNI, and refused `tls.ca_file` there.
  On Android they now use the bundled roots, or `tls.ca_file`. Affected since 0.3.4
  (`clickhouse`) and 0.4.18 (`http_bulk`); other platforms are unchanged.
- **`config_schema::flatten` keeps a recursive definition as a `$ref`.** It inlined one again
  on every path into the cycle, so an endpoint schema with an `Endpoint` field (`openai_chat`
  `stream_to`) grew the app's `/schema.json` to 5.6 MB and the UI took seconds to start.
- **A `stream_to` reader gets a last token when a streaming request panics.** It is sent
  with `mqb.stream.status: error` (if `stream_to` still accepts sends) and the message fails
  for good; before, the reader waited forever.
- **App: the publisher and consumer forms load in a fraction of the time.** An endpoint
  nested in another one (fanout, switch, request, lookup, dlq, ...) is a `ref` field in the
  form; before, each was expanded into a full endpoint form, which took seconds. Inline nested
  endpoints still work in the YAML/JSON editor.

### Performance

- **An `http` input that runs through the route pipeline allocates less per request.** The
  reply goes back over the request's channel directly instead of through a boxed closure: 78
  instead of 81 allocations and ~2% less CPU per request. An `http` → `response` route takes
  the inline path and is unchanged.
- **The routed `http` input sizes each batch to the requests waiting, not to `batch_size`.**
  It used to reserve room for a full batch on every receive (~80 KB at `batch_size` 512, even
  for one request). CPU per request is unchanged with mimalloc and with the macOS system
  allocator.

## 1.3.0

### Added

- **`ThreadedHandler` runs a blocking handler with `&mut` state on its own thread.**
  Implement `BlockingHandler` (or pass a closure); no `Mutex`, no `spawn_blocking`. The
  `HandlerContext` can `emit` any number of messages per input and reports
  `is_cancelled()` once a `CancelHandle` cancels the message's `correlation_id`; queued
  messages with a cancelled id are acked without running. See `mq_bridge::blocking_handler`.
- **`Handler::prefers_batches` lets an HTTP handler batch.** An `http` → `response` route
  answers requests inline, so `handle_many` only ever got one message. A handler returning
  `true` now gets the requests that arrive while a batch is in flight as its next batch,
  still on the inline path; a `websocket` input in `auto` mode runs routed for it. One
  SQLite transaction per batch halved CPU per request in `scripts/twelve-dollar`.
- **`buffer` works on an `http` input.** Its read can be cancelled safely, so a `buffer`
  with `max_delay_ms` above 0 now collects requests there instead of refusing to start.
- **`UriSchema::uri_template` is now documented.** It returns the URI shape a plugin's schema
  reads, such as `rp://<url>/<topic>?<param>=<value>`; it shipped hidden in 1.2.1.

### Performance

- **Smaller binaries.** `Endpoint::clone` was inlined into every codegen unit; a lean
  build (`default-features = false`) shrinks by ~450 KB (5.7 → 5.3 MB stripped).
  `futures` no longer pulls in `futures-executor`, which was unused.

- **`lookup` with `into: $` passes the answer on unparsed.** A valid JSON answer becomes the
  payload as `from` sent it, after a check that allocates nothing; it used to be parsed and
  written again. The JSON is the same, but whitespace and escapes now stay as `from` wrote
  them. A 4 KB SQLite feed reply costs ~6 µs less (80 → 74 µs per request).

- **sqlx and ClickHouse parse only the payload fields they read.** Sinks and lookups used to
  parse every payload in full, even when every value came from metadata; now they skip the
  parse in that case and otherwise build only the fields their tokens name. http_bulk does the
  same for delete ids and stream cursors (`read.cursor.item`). Malformed text in a field that
  is not read no longer turns the row's payload values into NULL.

## 1.2.1

### Changed

- **Config mode logs each route's internal name at start**, as
  `Route 'orders_cdc' runs as 'ui_collector_route_<hex>'`. Defaults named after the route
  (the dedup and aggregate stores, the MQTT client id, ...) use that internal name; the CLI
  reference now lists them.

### Fixed

- **Kafka `delayed_ack: true` could lose messages.** Sends were acked before the broker
  confirmed them, and a failed delivery was dropped silently. A route now holds the source's
  commits until the publisher's flush has seen every delivery report (about every 100 ms); a
  failed or unconfirmed delivery fails the flush and the source redelivers. Sends still
  return without waiting for the broker.
- **MongoDB `consume: delete` drain could end before a crashed run's documents came back.**
  Documents a killed process had claimed stay locked for their 60 s lease, and a drain
  started in that window read the collection as empty and exited, leaving them behind. A
  draining consumer now waits for those claims to lapse, at most the lease plus 2 s.
- **A second `mqb` instance failed to start on the implicit metrics port.** When nothing set
  `metrics_addr` and `127.0.0.1:9090` was taken, the start failed. The bridge now logs a
  warning and runs without the Prometheus endpoint; an address set in the config or with
  `--metrics-addr` must still be free.
- **A plugin URI set `url` on endpoints that have no `url` field.** When a plugin's schema
  positioned no field, the URI up to the query was always written to `url`. That now happens
  only if the schema declares no properties or declares `url` itself.
- **`mqb list` and `mqb describe` showed a generic URI for plugin endpoints.** They printed
  `<scheme>://<address>?<param>=<value>` whatever the plugin's schema mapped. They now show
  the shape it reads, such as `rp://<url>/<topic>?<param>=<value>`.

## 1.2.0

### Added

- **`fsync` and `fsync_interval_ms` on the local `object_store` sink.** `periodic` (the default)
  syncs staged objects in groups every `fsync_interval_ms` (default 1000); objects become
  visible and the source is committed after that sync, so a shorter interval trades
  throughput for latency. `batch` syncs each object before its ack (the 1.1.0 behaviour),
  `off` never syncs (the 1.0.3 behaviour). Remote stores ignore both.
- **`Handler::observe` for handlers that only watch messages.** Returning
  `Some(Passthrough::Forward)` or `Some(Passthrough::Ack)` publishes or acks the batch
  unchanged, without calling `handle`, cloning messages or adding a `correlation_id`. The
  default returns `None` and keeps the existing behaviour. The app's collector routes use it.

### Changed

- **Plugins load only when a route names them.** A route loads the plugins it names before its
  startup checks, using the library named for the endpoint first and a full scan only if that
  misses. The app no longer loads every installed plugin at start; only `--schema`, the UI
  schema, `list`, `describe` and unknown URI schemes scan.
- **App routes from config files and the UI default to `concurrency: 4` and `batch_size: 1024`,**
  like `copy` and MCP already did; a sink's own preferred batch size still wins. Before, they
  got the library's `1` and `512`. A written value is kept, so a route that needs source order
  sets `concurrency: 1`. The library defaults are unchanged.
- **`concurrency: 1` reads the next batch while the current one is sent.** Sends stay one at a
  time in source order. On a clean stop the batch read ahead is sent; after an error it is
  returned to the source.

### Fixed

- **Local `object_store` sink slowed down by per-object fsync (1.1.0).** 1.1.0 synced every
  object and its directory on a `file://` / `local-store://` sink, one by one. The sink now
  writes objects under a hidden staging name and syncs them in groups about once a second
  (`fsync: periodic`, the new default), committing the source only after that sync, so
  durability is unchanged. Write-time names behind an input that reads everything from the
  start on each run skip syncing. See docs/DELIVERY.md.
- **`file` part files (`name_by: source_position`) are synced in groups.** Each part used to
  cost two syncs of its own. Parts now wait under a hidden `.stage-<id>` name and are synced
  together every `fsync_interval_ms` (default 1000) before the source is committed;
  `fsync: batch` keeps the per-part sync.
- **Secrets in a `switch`'s `when` cases were left in the config.** They are now extracted
  like those in `cases` and `default`, as `…__SWITCH__WHEN__<n>__TO__…`, and checked for
  key collisions like them.
- **Kafka `delayed_ack` failed fast inputs with `QueueFull`.** A send that found the local
  producer queue full failed the batch, and the retries wrote duplicates. It now waits for
  room, as an awaited send does, and fails as retryable if the queue stays full for 330 s.
- **A `sled` queue stalled after about a thousand writes.** While the consumer was busy, its
  change watcher stopped draining sled's event buffer; once that filled, every write to the
  tree blocked, including the consumer's own (`delete_after_read` drains hung) and in-process
  publishers.
- **`file` `subscribe` with `delete: true` lost and corrupted lines.** Acked lines were removed
  in the background, so a drain exited with many of them still in the file; they are now
  removed before the commit returns. Past 100,000 buffered lines the store dropped unread
  lines and deleted them from the file; it now keeps them and reads at most 10,000 lines
  ahead. Lines appended while others were unacked were partly skipped or read from mid-line.
- **A plugin scan no longer reopens libraries it already loaded.** A library whose file name
  differs from its endpoint names was parsed, hashed and logged again on every scan. A
  library named for an endpoint that is already registered is now loaded anyway, so its
  other names (such as `connect_mapping`) register; the taken name is skipped.

## 1.1.0

### Added

- **Sinks that replace their target are checked at route start.** A custom sink declares
  `requires_full_replay`, and the route then only starts behind an input that reads the full
  data set each run (a custom source declares `replays_from_start`). Plugins answer through two
  new ABI 1.4 `factory_delivery` bits. See docs/DELIVERY.md.
- **Deferred commits.** A publisher whose acks only become durable with its next `flush`
  returns `Some(interval)` from `MessagePublisher::deferred_commit_interval`. The route then
  commits the source only after a successful flush, which it runs at least every
  `interval`; a failed flush commits nothing and the source redelivers. Wrapping middleware
  forwards the value. Plugins declare it through `publisher_deferred_commit_interval_ms`
  (plugin ABI 1.4); an older plugin commits at once, as before.
- **`file` `fsync: periodic` no longer loses acknowledged batches on power loss.** The source
  is committed only after the sync that covers a batch, instead of right after the write.

- **`${message:payload}` and `| base64` in templates.** The token is the whole payload;
  `| base64` encodes any token as standard base64, the payload as its raw bytes.
- **`http_bulk` sends payloads that are not JSON.** An `upsert.document` without
  `{document}` is the whole document, e.g. `{"data":"${message:payload | base64}"}`.
- **`http_bulk` `auth.login`.** A JSON login request whose answer holds a bearer token, with
  an optional `expires_at` or `expires_in`; renewed before expiry and after a 401.
- **`http_bulk` reads wrapped and encoded records.** `read.payload` points to the payload in
  each document, `read.payload_encoding: base64` decodes it, and `read.cursor.add` adds to a
  numeric `cursor.item`, for APIs that take the next offset.
- **MongoDB `aggregate_query` for `lookup`.** An Extended-JSON aggregation pipeline template
  (`$group`, `$lookup`, `$setWindowFields`, …) that answers with its first result, the
  MongoDB counterpart of a SQL `lookup_query`. With the token in a `$match` `$in`, one
  aggregation answers the whole batch; results match by the `$in` field or by `_id`. In that
  form, stages that would mix keys (`$limit`, `$count`, a `$group` on another field, …) are
  refused at startup. The `$in` expression (`{"$in": [value, array]}`) no longer counts as a
  key list, in `find` too; a `find` whose `$in` lists the token with other values now runs
  per message instead of failing at startup.
- **`lookup` can replace the payload with `into: $`.** The response becomes the new payload
  while the message keeps its id and metadata, on an input or an output; the incoming payload
  need not be JSON. It must be the only lookup of its middleware. A missing or empty `into`
  is still refused.
- **`mqb --config config.yml --drain` runs a config file as a batch job.** Every enabled
  route gets `exit_on_empty`, and the process exits once all have drained, non-zero if one
  failed or did not start — as `copy --drain` does. The file is not changed; implies `--no-ui`.

### Changed

- **A `file` sink behind a saved read position syncs.** When the input saves its position to a
  checkpoint or replication slot, an appending `file` sink with `fsync: off` runs with
  `fsync: periodic`, so a power loss can no longer leave the saved position ahead of the
  written data and make a resume skip rows. Paths that are not regular files, such as
  `/dev/stdout`, are left as they are. Other `fsync: off` sinks log the risk at info.
- **Middleware ordering is documented as one rule:** a message passes a `middlewares:` list
  from the bottom up, on the input and the output alike. REFERENCE.md explains it with a
  diagram, a table and the common mistakes; behaviour is unchanged.
- **ARCHITECTURE.md explains when to use an endpoint, a middleware or a structural endpoint**,
  and how `lookup` and `request` relate.
- **`transform` with a `schema` is up to 6x faster on large payloads.** The pass that copies
  untouched fields verbatim now also walks into nested objects and arrays, and handles
  `required` and `default` itself instead of parsing the whole payload. A ~180 KB document
  with root `required` goes from 84 to 507 MiB/s; one with a typed 2,000-item array from 73 to
  122 MiB/s. As at the top level, values the schema never names are copied unparsed, so a
  number like `1e400` there is passed through rather than rejected, and duplicate keys,
  whitespace and large integers there are left as they are. A message that breaks the schema in
  several places now always reports the first violation in schema order; before, the
  shortcut could name a different field.

- **The MCP tool list is about 17 KB instead of about 495 KB.** `publish`, `start_route`,
  `generate_cli_command`, `agent_listen` and `agent_send` no longer inline every
  connector's config schema in their endpoint arguments; those are typed as an object
  keyed by connector type, and `describe` returns a connector's fields on demand. Configs
  are validated as before. A client loading the tools pays about 4k tokens, not about 120k.
- **Clearer MCP tool descriptions.** `stop_route`, `publish`, `describe`, `list_routes`
  and `route_status` say when to use them and when to use another tool. `stop_route`
  and `publish` carry safety hints for clients.
- **An `object_store` source decodes a Parquet object as it is consumed.** Rows are turned
  into JSON messages one batch at a time instead of all at once, so memory stays near the
  file's size rather than a multiple of it as JSON, and the fetched object is no longer
  copied. The cursor still moves on only after every row of the object is acked. The
  `max_object_bytes`-derived bound on decoded output now applies per chunk, not to the whole
  object. If a later part of a Parquet file fails to decode, `on_decode_error: skip` delivers
  the rows read so far and skips the rest; `fail` stops the route.

### Fixed

- **`flush()` reaches the sink through every middleware and structural endpoint.**
  `retry`, `compression`, `encryption`, `limiter`, `delay`, `metrics`, `cookie_jar`,
  `random_panic`, `dlq`, `fanout`, `switch` and `request` returned `Ok` without
  flushing what they wrap, so a `Publisher::flush()` from the API or a binding did nothing.
- **An output's status shows the sink behind its middleware.** `retry`, `compression`,
  `encryption`, `limiter`, `delay`, `metrics`, `cookie_jar`, `transform`, `random_panic`
  and `buffer` reported themselves healthy, even with a broken sink behind them.
- **`file` `fsync` and `fsync_interval_ms` work in config files.** The URI form and
  `mqb describe` knew them, but a config file failed with "unknown field `fsync` in file
  endpoint".
- **Local `object_store` writes survive a power loss.** With a `file://` URL each object and
  its directory are now synced before the write counts as done, as a remote PUT is.
- **`file` sink durability gaps.** With `fsync: batch` or `periodic`, a batch that starts a
  new file also syncs the directory, so the file is not lost on power loss. `periodic` runs
  a final sync when the route stops instead of leaving the last interval unsynced.
- **Config files take the names the CLI shows.** `sqlite`, `postgres`, `postgresql`, `mysql`
  and `mariadb` are aliases for `sqlx`; before, they were read as plugin names and failed
  with "Custom endpoint factory 'sqlite' not found". An `object_store` `url` may use the
  CLI's `local-store://`, stored as `file://`.
- **Clearer `object_store` and `file` errors.** A URL that cannot be opened now says why and
  lists the supported schemes. `file` with `format: parquet` is rejected when the config is
  read, not when the route starts, and the error points to `object_store`.
- **`bridge_status` works on macOS when `$TMPDIR` is not set**, as with MCP clients that
  start servers with a reduced environment. It failed with "no private per-user runtime
  directory is available"; the per-user temp directory is now asked from the OS.

## 1.0.3

### Changed

- **The MCP server is registered as `io.github.marcomq/mq-bridge`** instead of
  `io.github.marcomq/mq-bridge-app`. The Docker image label and the `mcp-name` line follow;
  the package names `mq-bridge-app` (crates.io) and `ghcr.io/marcomq/mq-bridge-app` stay.
  The registry entry now names the repository by id and points to `apps/mq-bridge-app`.
- **The root `LICENSE` pointer is gone**, so GitHub detects the license from `LICENSE-MIT` and
  `LICENSE-APACHE`. The licensing is unchanged: MIT OR Apache-2.0. The C library archive
  ships the two license texts without the pointer.

## 1.0.2

### Added

- **A `kafka` source reads several topics.** `topic` takes a list (`[orders.eu, orders.us]`)
  or a comma-separated string, and one consumer group shares the partitions of all of them;
  `--drain` ends once every listed topic is read to its end. A name starting with `^` is a
  librdkafka regex. It already reached librdkafka before, but a drain over it could not see
  the partitions its peers held or a late group join, and could end early; a drain now
  refuses a pattern. A `kafka` output with a list or a
  pattern fails at startup instead of writing to a topic named after it. On the CLI the list
  is `?topic=a,b`. Over several topics, a record without an mq-bridge id gets a fallback id
  that includes its topic, so the same partition and offset in two topics stay apart.
- **An agent skill for the CLI.** `apps/mq-bridge-app/agent-skills` teaches Claude Code,
  Codex and other agents that read `SKILL.md` to use `mqb list`, `describe`, `copy` and
  config files. Install it with `npx skills add marcomq/mq-bridge`.
- **A `lookup` through a plugin is one call per batch.** A plugin with ABI 1.2 or newer
  answers the whole batch in one `send_batch`, and each request fails on its own. An older
  plugin, or a batch with repeated message ids, is still asked one request at a time.
- **`transform`, `filter` and plugin middlewares on a lookup's `from` keep it batched.**
  They used to turn a batching `from` into one request per message. A request the middleware
  drops fails as before; a plugin that fails the batch falls back to one request at a time.
- **`x-mqb-uri: filepath` for plugin schemas.** Like `path`, but the leading `/` stays, so
  `x:///models/a.onnx` gives `/models/a.onnx`. A plugin that uses it needs this release:
  1.0.1 refuses to load it.

### Fixed

- **The JSON schema accepts the descriptive format names.** `format: envelope`, `payload`,
  `envelope_json` and `envelope_text` no longer show as invalid in an editor that validates
  against `mq-bridge.schema.json`, and `mqb describe` lists them. The UI keeps showing one
  entry per format.

## 1.0.1

### Added

- **`mqb list` and `mqb describe <name>`** show the endpoints and middlewares this build
  supports: URI form, an example and the typed parameters, as text or with `--json`. The MCP
  server offers the same data as the `describe` tool.
- **`aggregate` `fields` take `decayed_count(half_life)` and `decayed_sum(path, half_life)`.**
  Counts and totals that fade instead of dropping out of a window: at a steady rate they
  settle at about the last 1.44 half-lives. A short and a long half-life side by side show
  whether a key's activity rises above its own usual level.
- **`mqb.aggregate.overwrite: true` metadata folds a message as the newest one**, even if it is
  older: `last` takes its value and the state's clock moves to its time. It repairs a state
  that a wrong `time` pushed into the future.
- **`http_bulk` `delete.line` works in every shape.** It is a template per id
  (`${payload:_rev}` works) and becomes an array entry with `envelope` or a list entry with
  `{ids}` in the path, e.g. a quoted PostgREST `in.(…)` list or CouchDB `_deleted` documents.
  A line that is no JSON fails only its message.
- **`http_bulk` `upsert.max_documents`** caps the documents per request.
- **`http_bulk` `result.items.index`** matches entries by the position they name, so a response
  may list only the failures (BigQuery `insertErrors`).
- **`http_bulk` `result.items.success`** fails an entry whose status is not the given value,
  even without an error text (SES `Status` other than `SUCCESS`).
- **`http_bulk` reads follow next-page URLs**: `read.cursor.next_url` (a URL in the body) or
  `read.cursor.link` (the `Link` header's `rel="next"`). The next URL is checkpointed; one on
  another host stops the read, so credentials stay with the configured host.
- **`openai_chat` and `openai_embeddings` take `auth`** (`oauth2` or `aws_sigv4`) as `http_bulk`
  does, e.g. for Amazon Bedrock.
- `StubHttpServer::start_with_headers` in `plugin::test_support` adds response headers.
- **CLI URIs take `mongodb+srv://`, `redis+unix://`, `valkey://`, `valkeys://` and
  `valkey+unix://`** directly, without the `url=` escape.

### Changed

- **A late message in `aggregate` `fields` now counts with the weight it would have had by
  then**, 0.5 per half-life it is late, instead of fully. `ema`, `ema_stddev` and
  `ema_variance` with a half-life now give the same result in any arrival order, across
  batches and instances too. `ema(path, alpha)` is unchanged.
- **With `time` or a half-life field, `last` keeps the value of the newest message**; a late
  message used to overwrite it.

### Fixed

- **A PostgreSQL `cursor_column` source no longer skips a row whose transaction commits
  after a later row was read.** A `serial` id taken by a long transaction used to be passed
  by the cursor and never read. Each page now stops before the first row written by a
  transaction that is not older than every open one; a view, which has no `xmin`, keeps the
  old behaviour and logs a warning. While a write transaction stays open on the server, newer
  rows wait for it.
- **A Kafka drain restarted right after a crash no longer fails** with "was not assigned a
  partition". The dead member holds the group for `session.timeout.ms` (45 s), longer than the
  30 s the drain waited; the wait now outlasts the configured session timeout by 15 s.
  `MQ_BRIDGE_DRAIN_JOIN_TIMEOUT_MS` still overrides it.
- **`postgres_cdc` no longer pins WAL while its published tables are quiet.** Writes to other
  tables advanced the confirmed position in memory, but it reached the server only with the
  next batch, so the slot stayed put and the server kept every WAL segment since. The position
  is now reported as soon as the stream is idle.
- **A NATS JetStream drain started right after a crash no longer ends early.** What the crashed
  run had pulled stays unacked until the consumer's `ack_wait` (30 s) runs out, so a drain
  started sooner saw nothing, reported success and left those messages for the next run. An
  idle drain now waits, at most `ack_wait`, while the consumer still has undelivered messages
  or unacked ones this process does not hold.
- **A Kafka drain no longer ends while another member's partitions still lag.** A member that
  finished its own partitions could report success just before the rebalance gave it those of
  a member that had left, and the rows stayed for the next run. Before ending, a drain now
  compares the group's committed offsets on the other partitions with their targets and waits
  while any lag, at most the join wait (`session.timeout.ms` + 15 s); past that, a live member
  owns them and the drain ends as before.

### Performance

- **The `http` output spends 1.5 to 2.4 µs less per request.** It keeps its own connection
  pool instead of hyper's legacy client: idle HTTP/1 connections are reused most recently used
  first, and an HTTP/2 connection negotiated by ALPN is shared by all requests.
  `pool_idle_timeout_ms` (default 90 s) and `tcp_keepalive_ms` apply as before.

## 1.0.0

The first stable release. It follows a production-readiness review of the core engine, the
structural endpoints, every built-in endpoint and the plugin host; most entries below are
its findings. Several change behaviour, so read "Behaviour changes" before upgrading from
0.4.

### Upgrading from 0.4 (Rust API)

No type, field, variant or path of the public API was renamed or removed, so code written
against 0.4 compiles unchanged, with two exceptions:

- Several configuration structs gained a field (among them `ObjectStoreConfig`,
  `PostgresCdcConfig`, `WebSocketConfig`, `KafkaConfig`, `FileConfig`, `CsvConfig` and
  `RedisStreamsConfig`). A struct literal that lists every field of one of them needs the
  new field or `..Default::default()`; one built with `::new(..)`, a builder or
  `..Default::default()` is not affected.
- `Middleware::Filter` holds a `FilterMiddleware` instead of a `String`. Code that builds
  the variant adds `.into()`; code that matches it reads `filter.expression`.

What 1.0 adds is the promise, and what it leaves open:

- **Stable API:** the crate root and the modules `models`, `traits`, `errors`, `outcomes`,
  `extensions`, `plugin` (the SDK), `type_handler`, `publisher`, `route` and `checkpoint`.
  `endpoints`, `middleware`, `support` and `test_utils` are implementation and may change
  in a minor release, and so may the major version of a re-exported driver crate
  (`mq_bridge::sqlx`, `mq_bridge::rdkafka`, ...).
- **A minor release may add** a field to a configuration struct, a variant to a
  configuration or error enum, and raise the minimum Rust version. Write config structs
  with `..Default::default()` and give a `match` on these enums a `_` arm, and such a
  release compiles unchanged.
- **Minimum Rust version:** 1.89 (declared `rust-version` was 1.85, which the
  dependencies in the lock no longer build with). The features `aws`, `sqlx` and
  `postgres-cdc`, and so `full`, need 1.94.1; `zeromq-omq` needs 1.93.
- **Edition 2024.** The crate, the bindings and the `full` plugin are built with edition
  2024. The edition of a dependency does not affect yours. The plugin export macro now
  emits `#[unsafe(no_mangle)]`.

### Behaviour changes

- **`http_bulk` and its presets: a request fails after 300 s without a response byte.**
  It applies when `request_timeout_ms` is unset and affects `meilisearch`, `typesense`,
  `elasticsearch`, `qdrant`, `openai_chat` and `openai_embeddings`; a `read.stream` is
  not affected. A server that refuses a large request early (a 401 before the body was
  read) and keeps the connection open left the next request on it without an answer, and
  the route stood still without a log line. `request_timeout_ms: 0` is no timeout; set
  a value above 300 s for a response that takes longer to start.
- **`mqb copy`: a SQL or MongoDB dedup store without a table gets `mqb_dedup_copy_<id>`.**
  The default was `mqb_dedup_<route>`, and a copy's route name is new on every run, so
  each run made its own table and no run saw the keys of the one before. The id comes
  from source, destination and `--filter` without credentials, like the one of
  `--resume`. The `mqb_dedup_copy_<uuid>` tables of earlier runs can be dropped. A
  `sqlite://` store has no place for a table name and is not changed.
- **`mqb checkpoint set`: a SQL cursor value that the reader cannot read is refused.**
  `--value 1000` in place of `int:1000` was stored and reported as set.
- **`mqb copy` to stdout: a closed stdout ends the copy with one line and exit code 1**
  (`mqb copy … - | head -2`). It printed about ten log lines, among them `failed before
  it delivered anything`.
- **`redis_streams`: a warning when a new consumer group starts behind existing entries.**
  A copy from a stream that holds entries reported `copied 0 rows` and nothing pointed to
  `read_from_start`.
- **`sqlx` cursor source: a stored cursor that cannot be read stops the start.** It was
  ignored with a warning and the whole table was copied again, for example after
  `mqb checkpoint set --value 1000` in place of `int:1000`. The error names the value and
  the two forms, `int:<number>` and `str:<text>`.
- **`nats`: a message over the server's payload limit fails alone, as non-retryable.** It
  was retryable, so a route without `retry` and `dlq` sent the messages around it again
  and again and never got past it.
- **`mqb`: a URI with a user name and no password is logged as `***@host`.**
  `nats://<token>@host` is the NATS form for a token, and `copy -v` printed it.
- **App: the AMQP client's line for a returned message is not logged by default.** It
  printed every unroutable message with its whole payload at `warn`; the bridge reports
  the return itself. Setting `RUST_LOG` shows it again.
- **`amqp`: a reply the broker returns as unroutable no longer fails the request.** When
  the `reply_to` queue is gone (the requester timed out and left), the reply is dropped
  with a warning and the request is acked. It used to be redelivered and handled again
  without end. A reply that fails for another reason (broker nack, timeout, lost
  connection) still fails the commit.
- **`object_store` source: the first object that cannot be decoded stops the route.** As
  long as a source has not decoded one object, a decode failure (after five tries) is a
  permanent error that names `format`, `compression` and `encryption`, and the checkpoint
  does not move. A wrong setting used to skip every object and leave the checkpoint behind
  the whole prefix. After the first decoded object a bad one is skipped as before, and so
  it is for a source that resumes from a saved checkpoint.
- **`http_bulk` input: an empty string where `read.cursor.response` points ends the read**,
  like `null`. It used to become the next position, and an API that ends its listing that
  way was read from the first page again without end.

- **`grpc` client: TLS follows the URL scheme.** `tls.required` with a URL that is not
  `https://` is an error; it used to connect without TLS. An `https://` URL now uses
  `tls.ca_file`, `tls.cert_file` and `tls.key_file` also without `tls.required` (they were
  ignored), and the bundled web roots are trusted next to `ca_file`. A certificate without
  a key and `tls.cert_password` are refused.

- **`http` output: `host`, `connection`, `keep-alive`, `proxy-connection` and `upgrade`
  are no longer taken from message metadata.** In an `http -> http` route they were the
  client's and reached the upstream. Set a fixed `Host` with `custom_headers`.
- **`http`: metadata that is no valid header is left out** (a space in the name, a line
  break in the value), in a request and in a reply. It used to fail the message, or
  answer 500.

- **`sled`: a stored value that is no mq-bridge message is delivered as a raw payload**,
  with a warning. It used to be a connection error that the route ran into again and again.

- **`clickhouse`: a row ClickHouse refuses (HTTP 400) fails alone as non-retryable.** The
  batch is halved and sent again until the refused rows stand alone; the others are
  inserted. The whole batch used to be retried without end. Without a `dlq` the refused
  row is logged and dropped, as for every non-retryable failure.
- **`clickhouse`: a payload that is no JSON object (without `columns`) fails alone**, no
  longer together with the other messages of its batch.
- **`clickhouse`: `tls.required` with an `http://` URL is an error**, and `tls.cert_file`
  / `tls.key_file` are sent as the client certificate. Both were ignored; `tls.cert_password`
  and a key without a certificate are refused.

- **`zeromq`: a `pub` socket sends a topic frame first**: its `topic` (the option is no
  longer consumer-only), or an empty frame with `raw_framed` when none is set. A `sub`
  consumer always dropped the first frame as the topic, so `raw_framed` PUB/SUB between two
  mq-bridge instances lost the metadata, and a `topic` filter matched nothing. A foreign
  subscriber now sees `[topic, metadata, payload]` instead of `[metadata, payload]`.
- **`zeromq` (`zmq` backend): a REP request that was never settled is answered with an empty
  array**, no longer with the text `consumer_failed`, which the REQ side took for a response.

- **`ibm_mq`: a message larger than `max_message_size` is a consumer error.** Its first
  `max_message_size` bytes used to be delivered as a message, again on every read, because
  the message never left the queue. Raise `max_message_size` to read it.

- **`ibm_mq` and `aws` (SQS): a redelivered message keeps its `message_id`.** It is the
  hash of the MQMD `MsgId`, or the SQS `MessageId`; both used to get a fresh id on every
  read. A sink keyed on `${message_id}` and a `deduplication` without a `key` now absorb
  the replay after a backout or a visibility timeout. An IBM MQ producer that reuses a
  `MsgId` for different messages gives them one id.

- **`mongodb`: the publisher no longer writes `seq`** and no longer keeps the
  `<collection>:sequencer` counter document. Nothing has read `seq` since `consume:
  subscriber` was removed in 0.4.0; every batch saves one write. Documents and the counter
  already in a collection stay as they are; the index `seq_1` can be dropped.
  `meta_collection` no longer has an effect.
- **`mongodb`: the queue is read in insert order, no longer in `_id` order.** The
  publisher writes a UUIDv7 into the new field `insert_order` of each wrapped document,
  and `consume: delete` sorts by it. A message whose `message_id` is no UUIDv7 (`ibm_mq`,
  `aws`, `postgres_cdc`, a Kafka key) used to land at a random place in the queue. The
  consumer creates the index `{insert_order: 1, _id: 1}` at startup, which takes a moment
  on a large collection. Documents without the field are read first, in `_id` order, so
  during a rolling upgrade those of a publisher on the older version are read ahead of
  the new ones.
- **`mongodb`: the destructive queue mode is named `consume: delete`.** `consume: consumer`
  is still read. The schema lists only `delete`, and a config saved by this version is
  not read by an older one.

- **`aws`: a consumer decodes a body sent with `binary_payload_mode`.** A message with the
  attribute `aws_binary_encoded: true` arrives as the original bytes, without the attribute.
  It used to arrive as base64 text.
- **`aws`: metadata SQS and SNS cannot carry is left out**: an entry with an empty value, or
  a key that is no valid attribute name. A message with more than 10 attributes (SQS), an
  empty body, or a payload that is not UTF-8 without `binary_payload_mode` fails as
  non-retryable. All of these used to be retried without end.

- **`redis_streams`: an entry the consumer still holds is not re-claimed.** After
  `redelivery_timeout_ms` it used to be delivered a second time while the sink was still
  working on the first. A nacked entry is re-claimed as before.
- **`redis_streams`: a read without a reply within `block_ms` + 5 s is a connection error**,
  no longer treated as an empty read.
- **`redis_streams`: an encrypted `tls.key_file` is an error that names the file.** The
  driver reads no key password, so the connection used to fail with a parse error.

- **`mqtt`: a nacked message is delivered again at once.** It used to stay unacked until the
  next reconnect and held a slot of the broker's inflight window, so a route stopped
  receiving after `max_inflight` nacks. Not with `delayed_ack: true` or QoS 0.
- **`mqtt`: a publisher without `client_id` is named `mq-bridge-<route>-out`**, no longer
  `mq-bridge-<route>`, which is the consumer's default. A broker ACL on the old id needs the
  new one, or set `client_id`.

- **`amqp`: a publish the broker cannot route is an error.** Messages are published with
  `mandatory`, so a queue that is missing (with `no_declare_queue: true`) or an `exchange`
  without a binding for the routing key fails the send as retryable. Before, the broker
  confirmed the publish and the message was gone. Not in `subscribe_mode` and not with
  `delayed_ack`.
- **`amqp`: `tls.required: true` turns an `amqp://` URL into `amqps://`.** Without a port in
  the URL the connection now goes to 5671. An `amqps://` URL uses the `tls` block
  (`ca_file`, `cert_file`, `key_file`) without `tls.required`.
- **`amqp`: integer, float and timestamp headers of a received message become metadata.**
  Only strings, booleans and 32-bit integers did.

- **`nats`: a JetStream consumer replies to the `reply_to` header.** The reply used to be
  published to the message's ack subject, where nobody read it and where a body starting
  with `-NAK` or `+TERM` acted as an ack command. A message without a `reply_to` header gets
  no reply. Core NATS still replies to the native reply subject.
- **`nats`: the durable consumer of a wildcard subject has a new name.** `*` is written
  `_any_` and `>` `_all_`; the old name contained the wildcard and the server refused it.
  Names for subjects without a wildcard are unchanged.
- **`nats`: `tls.required: true` without `ca_file` trusts the public CAs** instead of none, a
  client key may be PKCS#1 or SEC1 as well as PKCS#8, and a client certificate no longer
  limits the connection to TLS 1.3.

- **An endpoint type policy checks a `custom` endpoint by its factory name.** `check_consumer`
  and `check_publisher` used to let every `custom` endpoint through, so a plugin could stand
  in for a type the list left out. Add the names of the custom endpoints you use, such as
  `pulsar`, to the allowed list.
- **An endpoint type policy also checks the endpoints inside `dlq` and `lookup`
  middlewares.** A type the list leaves out could still be used as a dead-letter target or a
  lookup source. A `ref` to a publisher registered from Rust code is still not checked; it
  has no type.
- **`retry` and `dlq` on an input fail at start.** They only logged a warning and did
  nothing, so a route ran without the retries or dead-lettering its config asked for. Move
  them to the output. An endpoint that is shared between an input and an output through a
  `ref` must keep them on the `ref` of the output.
- **A second IPC consumer on a socket that is in use fails at start** (Unix). It used to
  delete the socket file of the running consumer and take over, and that consumer stopped
  receiving without an error. A stale socket file is still replaced.
- **`Middleware::Filter` holds a `FilterMiddleware`, not a `String`** (Rust API). Config
  files are unaffected. Rust code that builds the variant adds `.into()`; code that matches
  it reads `filter.expression`.
- **Route options that cannot run are refused at start:** a `batch_size` above 100,000,000,
  a `concurrency` above 1,000,000, and a `reconnect_interval_ms` or `startup_timeout_ms` of
  `0`. A product of `batch_size` and `concurrency` above 100,000,000 logs a warning.
- **A config with a top-level `config` key next to other keys is refused as ambiguous.** The
  other keys used to be discarded without a word. A route can no longer be named `config`.
- **Saving a config fails when two names map to the same secret key**, such as routes
  `a-b` and `a_b`. One secret used to overwrite the other. Rename one of them. The save API
  answers `400` and leaves the running consumers untouched.
- **A header is treated as a secret by whole words for `key`, `auth` and `apikey`.**
  `X-Author` or `X-Keyboard` used to be moved out of the config; `X-Api-Key` and
  `Authorization` still are. `token`, `secret`, `password` and `cookie` match anywhere.
- **A new SQL or MongoDB source with a name such as `public.orders` gets a cursor table with
  a hash suffix** (`mqb_cursors_public_orders_<hash>`), so it no longer shares one with
  `public_orders`. A cursor table that already exists under the old name keeps being used.
- **A request that the output only acknowledges is committed, with a warning.** A message
  with `reply_to` set whose output returned no reply was nacked, so a source that redelivers
  sent it again and again to a sink that had already taken it. It is now acked and a warning
  names the message. An output that fails still nacks.
- **A route with ordered commits stops reading when `commit_concurrency_limit` is reached.**
  The limit used to bound only sources that commit independently. With an ordered source
  (Kafka, files, CDC) one stalled commit let the route read and send without bound, and all
  of it was redelivered after a restart. The route now pauses reading once the limit, plus
  the batches it is sending, wait for their commit. The default of `4096` is unchanged.
- **`deduplication`: a copy waits for as long as the first delivery is in flight**, up to
  five minutes; it gave up after 11 seconds and was processed as a duplicate. A holder that
  died still frees its key after five seconds.

- **A store URL in an error no longer shows its password.** A `checkpoint_store`, a
  `deduplication` store or an `aggregate` store that could not be reached or parsed put its
  full URL, password included, into the error, which reaches the log and the route status.
- **`websocket`: a client has 10 seconds to send its upgrade request.** A connection that
  never sent one was held open without limit.
- **`mqtt`: an `mqtts://` or `ssl://` URL connects with TLS.** Without `tls.required: true`
  the scheme only chose port 8883 and the connection, credentials included, was not
  encrypted.
- **More warnings about exposed connections.** `amqp`, `mqtt`, `nats`, `mongodb`,
  `redis_streams` and `sqlx` warn at start when a password or token would cross the network
  without TLS (not for a server on `localhost` or a loopback address). `nats`, `mongodb`,
  `kafka`, `clickhouse`, `http_bulk`, `ibmmq`, `sqlx` and `postgres_cdc` warn when
  `tls.accept_invalid_certs` is set, and `amqp` warns that it ignores the setting. Nothing else changes; see "TLS
  through the URL" in `docs/CONFIGURATION.md`.
- **`sqlx` on MySQL or MariaDB checks the host name when `tls.ca_file` is set.**
  `tls.required` with a `ca_file` used `ssl-mode=VERIFY_CA`, which accepts any certificate of
  that CA for any host. It is now `VERIFY_IDENTITY`, as without a `ca_file`. A server reached
  by IP address or by a name that is not in its certificate fails at start; put
  `ssl-mode=VERIFY_CA` in the URL to keep the old check. An `ssl-mode` in the URL now wins
  over the `tls` block; the block used to override it.
- **`postgres_cdc` renders dates in the ISO form whatever the role's `DateStyle` is.** The
  stream sets `datestyle=ISO` on its own session. With a role default such as `SQL, DMY` a
  date arrived as `04/03/2026`; it is now `2026-03-04`. Nothing changes for a role that
  already used ISO.
- **`kafka`: a topic the publisher creates gets the cluster's replication factor.** It was
  created with replication factor 1 on any cluster. The request now asks for the broker's
  `default.replication.factor`, which needs Kafka 2.4 or newer; an older broker refuses the
  request and the publisher reports it. The partition count is still `partitions`
  (default 6).
- **`kafka` `--drain`: a late group join is no longer an empty source.** A drain that got no
  partition within 30 s ended with exit code 0 and nothing copied, also when the join was
  only waiting for a crashed member of the group. It now asks the broker: if the topic has
  partitions the route reports a connection error and retries; only a missing topic ends
  the drain as empty.
- **`mongodb` change streams without `cursor_id` deliver a nacked change again.** The change
  was skipped until the process restarted, and then it was gone. The reader now reopens its
  stream after the last acknowledged change, so the nacked change and the ones after it are
  delivered again. A restart still starts at the current position; that needs `cursor_id`.
- **`websocket`: a `wss://` output connects with TLS.** It connected without TLS and sent its
  upgrade request, headers included, in the clear before the server rejected it. The server
  certificate is checked against the public roots or `tls.ca_file`. `tls.required: true` with
  a `ws://` URL is refused at start.
- **A CSV sink fails the write when the file's header cannot be read.** It used to take the
  columns from the first message instead, with a warning, and append rows that did not match
  the header already in the file. The write now fails as retryable and the file is untouched.
- **`csv.on_mismatch: fail` rejects a record whose keys differ from the columns.** A CSV sink
  writes such a record with missing columns empty and extra keys dropped, and logs once per
  process. With `on_mismatch: fail` the record fails as non-retryable instead, so a `dlq`
  takes it; with `csv.columns` set, only a missing column counts. The default, `warn`, is the
  behaviour so far. Sinks only: a source with `fail` is refused at start. `models` gains the
  type `CsvMismatch` and `CsvConfig` the field `on_mismatch`.
- **A CSV file read with `delete: true` keeps its header line.** The header was deleted with
  the first acknowledged row, and after a restart the next row was taken for the header: one
  row lost and wrong column names for the rest. A queue file now ends as the header alone.
- **File sources with `delete: true` hold back a final record that has no delimiter yet**
  until it has been unchanged for 100 ms. A line that was still being written used to be
  delivered in part and the full line deleted on ack.
- **`reader`: a trigger the source has no message for fails as retryable.** When triggers
  arrived as a batch and the source returned fewer messages, the rest were acknowledged with
  no reply. Bound the wait of a single trigger with a `timeout` middleware on the output.
- **`fanout: []` and a `switch` with a `metadata_key` but neither `cases` nor `default` are
  refused at start.** Both acknowledged every message without sending it. Use `null` to
  discard on purpose.
- **`sequence` hands off to the next phase only after the batches of the current phase are
  acknowledged**, waiting up to 30 seconds. It used to hand off, and save the `cursor_id`
  marker, on the first empty batch; a batch that failed afterwards was skipped for good after
  a restart. After a failed batch the phase is polled again and the marker is not advanced.
- **`dir_spool` sources report the end of the queue only after delivered chunks are
  settled**, and wait for that with a warning every 30 seconds. A `--drain` run or a
  `stop_on_done` source could end as complete while a chunk was still in flight, and a nack
  after that was not redelivered in the run. A batch whose commit never runs, or is
  cancelled part-way, puts its unsettled chunks back in the queue.
- **A `dir_spool` `naming_pattern` with a digit or another placeholder directly after the
  sequence is refused at start**, for example `{seq:09}{timestamp}`. A producer reopening
  such a spool read both numbers as one and restarted the sequence at 0. Put a separator in
  between: `{seq:09}_{timestamp}`.
- **The `group_subscribe` offset file of a `file` source holds a 20-digit zero-padded
  number**, is written in place and synced to disk on every commit. Files written by earlier
  versions are still read.
- **A `group_subscribe` commit stores the offset only up to the first nacked message** and
  fails when the offset file cannot be written. It stored the highest acknowledged offset,
  so a nacked message before it was skipped after a restart, and write errors were only logged.
- **A `request` whose `to` can never reply is refused at start**, unless `forward_to` is
  `null`. It used to start, ack every message and forward nothing. This concerns `to`
  endpoints such as `kafka`, `file` or `amqp`, and `memory`/`nats` without
  `request_reply: true` or `sqlx`/`clickhouse` without `lookup_query`. The new
  `docs/CAPABILITIES.md` lists which endpoints reply.
- **`switch` reports unhealthy when one of its destinations is.** It always reported healthy.
  The status details list each destination as `{case, status}` in key order (`when[n]` for
  predicate cases), then `{default: true, status}`, and `unmatched` counts the messages that
  matched no case while no `default` was set. The count does not make the route unhealthy.
- **`sequence` refuses a phase marker that was stored for other endpoints.** The marker now
  holds the endpoint types next to the phase. Replacing or reordering `endpoints` under the
  same `cursor_id` used to resume at the stored index of the new list. Use a new `cursor_id`
  or remove the marker. A marker written by an earlier version is still read.
- **`emit_done: success` writes the sentinel when every failed chunk write was repeated
  successfully.** One failed write used to hold the sentinel back for the rest of the run,
  even when `retry` wrote the message a moment later, and a `stop_on_done` consumer waited
  forever. A message that was never written still holds it back.
- **A `dir_spool` source drops `mqb.src.*` keys found in a sidecar.** They are reserved for
  the source that reads a message, as on the other endpoints.
- **`lookup` reads the status of an `http` source itself**, whether or not
  `pass_through_status` is set. Without it, a 404 failed the message where the reference
  promised `null`, and a 401 or 403 on an input still acked and dropped every message; the
  0.4.20 fix covered only sources with `pass_through_status: true`. An `http` source behind a
  `ref` keeps its own setting.
- **Plugin SDK: a middleware's permanent error stays permanent.** A `BatchFilter` that
  returns `ProcessingError::NonRetryable` or `ConsumerError::Permanent` now fails the batch
  for good. Every error was reported as retryable, so a message the filter could never
  handle was retried without end. Any other error is retryable as before.
- **App: middlewares on a `null` output run.** The config kept them since 0.4.17, but the
  route acknowledged each message before the output, so a `limiter`, `delay`, `metrics` or
  `random_panic` there did nothing. The same holds for `start_route` of the MCP server.
- **App: an unknown top-level key in the config file logs a warning** at start, such as
  `route:` for `routes:`. It was ignored without a word, and still is otherwise.
- **`object_store`: a source under a path with `~` or `%` reads each object once.** The
  resume key was encoded a second time, so the listing began at the top again and a drain
  did not end. A Windows short path such as `RUNNER~1` was enough.

### Added

- **`set_route_display_name(route, display)`.** An embedder that runs a route under a
  generated name can give it a readable one. Log lines, error text and the DLQ metadata
  key `mq_bridge.dlq.route` show the display name; the route name stays the key for the
  registry, metric labels and default store tables.
- **`CanonicalMessage::get_metadata`, `set_metadata`, `remove_metadata` and
  `metadata_iter`.** The recommended way to read and write metadata; they return `&str`
  and take anything that converts to `String`. The public `metadata` map stays.
- **Constructors for config structs without `Default`:**
  `DeduplicationMiddleware::new(ttl_seconds)`, `DelayMiddleware::new(delay_ms)`,
  `TimeoutMiddleware::new(timeout_ms)`, `LimiterMiddleware::new(messages_per_second)`,
  `BufferMiddleware::new(max_messages, max_delay_ms)`,
  `WeakJoinMiddleware::new(group_by, expected_count, timeout_ms)`,
  `DetailedMappingRule::new(path)`, `SequenceConfig::new(endpoints)`,
  `SwitchCase::new(condition, to)`, `RequestForwardConfig::new(to, forward_to)`.
  `PackMiddleware`, `MetricsMiddleware` and `SwitchConfig` implement `Default`.
- **`object_store`: `on_decode_error`.** `skip` (default) moves past an object that cannot
  be decoded once the source has decoded at least one object, and stops the route when the
  first one fails. `fail` stops the route at every such object. URI:
  `?on_decode_error=fail`. Rust code that
  builds `ObjectStoreConfig` with a struct literal needs the new field or
  `..Default::default()`.
- **`openai_chat` and `openai_embeddings` endpoints**, for any API that speaks the OpenAI
  wire format (OpenAI, Ollama, vLLM, …). `openai_chat` sends one chat completion per
  message, with `json: true` parsing the answer; `openai_embeddings` sends one request per
  batch. Both answer a `lookup`. URIs: `openai://host?model=…&prompt=…` and
  `openai-embeddings://host?model=…&input=…`. Run against Ollama, not against OpenAI. See the
  [LLM cookbook](docs/book/cookbook/llm.md).
- **`qdrant` endpoint.** Upserts points, deletes them by id and reads a collection by
  scrolling: `qdrant://host:6333/<collection>`. Upserts and the read
  were run against Qdrant 1.19, a delete through this endpoint was not.
- **`openai_chat`: `messages_per_request`.** Sends that many messages as numbered inputs
  of one completion and hands each message its own answer, so the system message is paid
  for once per request. Each answer carries the number of its input and is matched by it.
  Answers that cannot be matched, or a request refused with 400, 409, 413 or 422, are
  asked again in halves until the message at fault stands alone. Off by default. Not run
  against OpenAI; how many inputs a model keeps apart was not measured.
- **`http_bulk`: `query.max_messages`, `query.responses_text`, `query.index`,
  `query.stop_reason`, `query.split_on_reject` and `{index}` in `query.request`**, the
  parts `messages_per_request` is made of.
  `query.concurrency` now also applies without `per_message` (default 1 there): the
  requests of one batch can be in flight together.
- **`lookup`: a batched `from` can fail single messages.** A new trait method,
  `MessagePublisher::lookup_each`, answers one result per request; `lookup` asks it before
  `lookup_batch`. `http_bulk` implements it, so a lookup whose answer is an error fails
  alone and the batch is no longer asked again one request at a time.
- **`http_bulk`: `query.per_message`.** One request per message instead of one per batch,
  for an API that takes one question at a time. `query.concurrency` (default 8) bounds the
  requests in flight; `query.parse_value` parses an answer that is JSON text.
- **`qdrant`, `openai_chat`, `openai_embeddings`, `typesense`, `elasticsearch` and
  `meilisearch` are endpoint types of their own.** `EndpointType` has a variant for each,
  with a typed config (`QdrantConfig`, `OpenAiChatConfig`, …) that converts into an
  `Endpoint` with `.into()`. A route file names them by their key (`qdrant: {..}`) and is
  written back that way; they are in `mq-bridge.schema.json`, the UI and the Python
  config types, and need no `register_preset`. Code that matches `EndpointType`
  without a `_` arm needs the six new variants. An API key moved out of a config file is
  now stored under the endpoint's key, e.g. `…__QDRANT__API_KEY`.
- **`http_bulk`: `read.cursor.end_when_missing`.** With `cursor.response`, a response
  without the field ends the read (Google's `nextPageToken`). Off by default: such a
  response stops the route, which also catches a mistyped pointer.
- **`http_bulk`: `upsert.split_on_reject`.** Without `upsert.result`, a request refused
  with 400, 409, 413 or 422 is sent again in halves until the refused documents stand
  alone, so one bad row no longer fails its whole request. Off by default; the PostgREST
  recipe turns it on.
- **`postgres_cdc`: `split_key_change`.** An update that changes the primary key is sent
  as a `delete` of the old key followed by the `update`, so a sink that upserts and deletes
  by key needs no extra step. Off by default. URI: `?split_key_change=true`. Rust code that
  builds `PostgresCdcConfig` with a struct literal needs the new field.
- **`zeromq` (`zmq` backend): a warning at start for a `pull` or `rep` socket that
  connects.** The `zeromq` crate does not reconnect these; the warning says to bind on that
  side or to use the `omq` backend.

- **Plugins: `MQB_PLUGIN_CRASH_HANDLER=0`.** With it the host installs no signal handler
  when the first plugin loads, for a process that has its own crash reporter. A plugin's
  `register_crash_handler` then gets `MQB_ERR_UNSUPPORTED`. Unset, nothing changes.
- **`websocket`: `basic_auth` and `max_connections`.** A listener with
  `basic_auth: [user, password]` answers an upgrade request without these credentials with
  `401`; a publisher with it sends them. `max_connections` limits the connections a listener
  holds at once, and one more gets `503` (behind TLS it is closed before the handshake, and
  so is one that arrives while 64 refusals are still being answered).
  Both are unset by default. URI: `?basic_auth=["user","password"]&max_connections=1000`.
  Rust code that builds `WebSocketConfig` with a struct literal needs the two new fields or
  `..Default::default()`.
- **`redis_streams` has a `tls` block.** `ca_file` trusts a private CA, and `cert_file` with
  `key_file` presents a client certificate. Before, only a server with a publicly trusted
  certificate could be reached over TLS. `tls.required: true` turns a `redis://` URL into TLS.
- **`kafka`: `create_topic`.** `create_topic: false` (URI: `?create_topic=false`) stops the
  publisher from asking the broker to create its topic at start. The default, `true`, is the
  behaviour so far.
- **`fsync` on the `file` sink:** `off` (default, as before), `batch` (sync before each batch
  is acknowledged) or `periodic` (sync every `fsync_interval_ms`, default 1000). Without it a
  power loss can lose acknowledged batches. Rust code that builds `FileConfig` with a struct
  literal needs the two new fields or `..FileConfig::new(path)`.
- **Endpoint capabilities in one place.** `docs/CAPABILITIES.md` lists for every endpoint
  type whether it is an input or an output, whether it acknowledges, whether it commits in
  order, whether it replies, whether it publishes in order, and how it is encrypted and
  authenticated. The same table is in code: `mq_bridge::endpoints::capabilities::capabilities()`
  and `EndpointType::capabilities()`. The document is rendered from the code table.
- **`tls` on the `websocket` endpoint.** A listener with `tls.required`, `tls.cert_file` and
  `tls.key_file` serves `wss`; `tls.ca_file` adds mutual TLS. A `wss://` source on the command
  line is accepted and sets `tls.required`. The `websocket` Cargo feature now pulls in
  `rustls`. Rust code that builds `WebSocketConfig` with a struct literal needs the new field
  or `..Default::default()`.

### Changed

- **`mqb`: the cargo feature `meilisearch` is removed.** It compiled the
  `mq-bridge-meilisearch` plugin crate into the CLI in place of the built-in
  `meilisearch` endpoint. The built-in endpoint stays; for the options only the plugin
  has, install it and set `MQB_PLUGIN_OVERRIDE=meilisearch`.
- **`Debug` of a config no longer prints its secrets.** Passwords, tokens, keys, the
  user info of a URL and sensitive headers show as `***` in `{:?}` of an endpoint config
  and of everything that contains one (`Endpoint`, `Route`, `Config`). The fields print
  under their config-file names.
- **`deduplication`: `sled:///path?durable=true`** flushes the markers to disk before every
  source ack, so a killed process does not reprocess its last messages. It costs one disk
  sync per batch and is off by default; a sled store otherwise writes about every 500 ms.
- **`on_error` on `encryption`, `compression` and `unpack` inputs** chooses between `fail`
  (stop the route) and `drop` (log, acknowledge, read on) for a message that cannot be
  decoded. The defaults are what each did before: `drop` for `encryption`, `fail` for the
  other two. Rust code that builds `EncryptionConfig`, `CompressionMiddleware` or
  `UnpackMiddleware` with a struct literal needs the new field or `..Default::default()`.
- **`filter` accepts a map**, `{ expression: "amount > 100", on_error: drop }`. With
  `on_error: drop` a message the expression cannot evaluate is logged and dropped instead of
  stopping the route. The bare string form and its behaviour are unchanged. The app's config
  form edits both forms as an expression field and an `on_error` choice.
- A `batch_size` above 32768 no longer reserves memory for a full batch per worker at start.
- The "no route named" and "no publisher named" errors list the names the file has.
- The error for a middleware whose Cargo feature is off names the middleware and the feature.
- `compression` and `unpack` on an input log one `info` line at start when no size limit
  (`max_decompressed_bytes`, `max_messages`) is set. The defaults are unchanged.

### Fixed

- **`kafka`: TLS and SASL work.** The bundled librdkafka was built without OpenSSL, so a
  connection with `tls.required`, or with `username` and `password`, failed at start with
  `OpenSSL not available at build time`. The new feature `kafka-ssl` builds OpenSSL in
  (`rdkafka/ssl-vendored`), which also makes `SCRAM-SHA-256` and `SCRAM-SHA-512` available
  through `producer_options` / `consumer_options`. `full` enables it, so the prebuilt
  `mqb`, the Python wheels and the Node packages have it; `kafka` alone stays without, and
  so does `full-dynamic`, where the system librdkafka brings its own. Building `kafka-ssl`
  needs perl and make.
- **`kafka`: TLS without `ca_file` finds the system's CA certificates** (`ssl.ca.location`
  is `probe`). A built-in OpenSSL does not know where the system keeps them.
- **`nats`: `url` takes a comma-separated list of servers**, as documented. It used to fail
  with `invalid port number`.
- **`mq-bridge-app`: logs and DLQ metadata no longer show `ui_collector_route_<hex>`.** A
  consumer's route is shown as `ui_` plus the last 8 characters of its id, for example
  `ui_3e9a41c7`, instead of a 90-character name. Default store tables keep their names,
  so no stored state is lost.
- **`mongodb` change capture stores its position before the first change.** A
  `capture_new` source with a `cursor_id` saves where its stream begins when it starts,
  and a `capture_all` source saves it once the snapshot is delivered and when a drain
  ends. Until a change had arrived nothing was stored: `capture_new` lost a change made
  between two runs, and `capture_all` copied the collection again at every start.
- **`nats`: a consumer and a publisher that start together on a new stream both start.**
  The one that lost the creation of the stream failed with `stream name already in use`
  (error 10058) and was reported as a configuration mismatch.
- **`redis_streams`: a drain takes back every pending entry that has timed out.** One
  pass claimed at most one batch, so a drain ended with the rest still pending.
- **`sqlx` cursor source on Postgres: a timestamp, `numeric`, `uuid` or `date` cursor
  column works.** The second page failed with `operator does not exist: timestamp with
  time zone > text`.
- **`file` source: a UTF-8 byte-order mark at the start of a file is dropped.** It
  stayed on the first line, which then failed a `filter`. CSV already dropped it.
- **`file` sink on a pipe: a failed write no longer logs `Failed to truncate file`.**
- **MCP server: `agent_listen` and `agent_send` are not offered without `--agent-bus`.**
  They were listed and could be called; only the instructions text followed the flag.
- **App: a config saved through the UI with route options that cannot run is refused**
  with 400. It was saved, and the consumer then did not start, without a message.
- **`http_bulk` input: a batch that is dropped without a commit is read again.** Its
  documents used to be skipped, and the next checkpoint was saved behind them.
- **`elasticsearch`, `typesense`, `meilisearch`: a `tls` option** (`ca_file`, `cert_file`,
  `key_file`, `required`, `accept_invalid_certs`), passed on to `http_bulk`. An object in
  YAML, JSON text in a URI. The presets could not reach a server with a private CA.
- **`http_bulk`: TCP keepalive on the client**, so a request without `request_timeout_ms`
  ends when the server is gone.

- **`http -> http`: a compressed upstream response is no longer sent on decoded but with
  `Content-Encoding`.** The publisher drops `content-encoding` and `content-length` from
  the response metadata once it decoded the body.
- **`http` `stream_response_to`: a sink failure inside the first chunk no longer sends the
  request again** and publishes the records before the failure twice. A record without an
  end is capped at 256 MB, as on the request side.
- **`http` TLS listener: 10 s limit for the handshake**, and `TCP_NODELAY` as on the plain
  listener.
- **`http`, `grpc`, `websocket` listeners warn when `tls.cert_file` is set but
  `tls.required` is off**: they serve without TLS.
- **`grpc` Bridge input: a subscription the server closed is opened again.** The server
  closes a subscriber that fell more than 1024 messages behind; the route used to end
  there. It now subscribes again under its `consumer_id` and gets the retained messages.
- **`grpc` Bridge input: an ack is bound by `request_timeout_ms` / `timeout_ms`.**
- **`grpc` server: a `consumer_id` is free as soon as its client is gone**, not only
  after the next message on the topic.
- **`grpc` server: two routes starting together on one TLS listener** no longer fail with
  "address in use".
- **`grpc`: a missing rustls provider is an error**, no longer a panic inside tonic.
- **A `websocket` input and a `grpc` dynamic-client input are at-most-once.** Neither can
  give a message back to its sender: a `websocket` listener does not signal a rejected
  frame, and a server stream read through a descriptor set or reflection has no
  acknowledgement. Both were reported as at-least-once, so `required_delivery:
  at_least_once` accepted them. It now refuses such a route, and the route logs
  at-most-once at start. A Bridge client and a `grpc` server are unchanged.
- **`deduplication` without a `key` on a `mongodb` input with `consume` unset is warned
  about.** Unset means `capture_all`, which gives every read a new `message_id`; the
  warning only came with `consume` written out. `snapshot` is warned about as well.
- **`postgres_cdc` `capture_all` / `snapshot`: two tables that spell the same cursor id
  are refused.** `a_b.c` and `a.b_c` both gave `<cursor_id>_a_b_c`, so the second
  backfill resumed from the first table's position and skipped rows.
- **`postgres_cdc`: an update that changes the primary key names the old one** in the
  new metadata key `postgres.old_key`. The old key was dropped, so a sink that upserts
  by key kept the row under both keys.
- **`postgres_cdc`: the stream pins `extra_float_digits` and `IntervalStyle`**, as it
  does `DateStyle`. A role or database default could round `float8` values to 15 digits.
- **`postgres_cdc`: a row with another number of cells than its table has columns is an
  error.** The surplus was dropped without a word.
- **`websocket` output: a connection the server closed is seen before the next send.**
  The batch was written into the closed socket and acked. The output now reads its
  connection: it answers pings, drops what the server sends and connects again after a
  close. Connect, TLS and upgrade together are limited to 10 s.
- **`websocket` input: a client that does not read its replies is dropped after 10 s.**
  It used to hold the commit of its batch, and the route with it.
- **`websocket` input: open connections end with the listener** (close frame), not at
  their next frame.

- **`object_store` source with `exit_on_empty`: every object is read.** The run could end
  after the first object, or at an object without records (an empty file, a lone CSV
  header), and still report success.
- **`object_store` source: no wait of one `polling_interval_ms` between two objects**, and a
  batch dropped without a commit is read again instead of blocking the source.

- **`sled` (`delete_after_read`): a message whose commit never ran goes back to the queue.**
  It used to wait in the inflight tree until the process was restarted.
- **`sled`: no warning per message when a route's sink response cannot be sent as a reply.**

- **`clickhouse`, `sqlx` cursor sources: a batch that is dropped without a commit is read
  again.** Its rows used to be skipped, and the next checkpoint was saved behind them.
- **`clickhouse`: TCP keepalive on the client**, so a request without `request_timeout_ms`
  ends when the server is gone.

- **`zeromq` (`zmq` backend): a connecting `push`, `pub` or `req` socket reconnects after its
  peer restarted.** A `push` used to fail every send from then on, a `pub` sent to nobody.
  A connecting `pull` or `rep` on this backend still does not reconnect (see the connector
  page); the `omq` backend does.
- **`zeromq` (`zmq` backend): a consumer that is dropped frees its address.** A route with
  `bind: true` that was restarted failed with "Address already in use" until the next
  message arrived, and that message was lost.
- **`zeromq` (`zmq` backend): a bound `req` publisher works again after a timed-out
  request.**

- **`ibm_mq`: a consumer that is dropped ends its thread and its connection.** Each rebuild
  after a connection error used to leak both, and messages of a batch in flight stayed
  locked until the process exited.
- **`ibm_mq`: a batch dropped without a commit is backed out** instead of being committed
  together with the next batch.

- **`aws`: a batch whose bodies add up to more than one SQS request may carry is split**
  instead of being refused as a whole and retried forever.
- **`aws`: a received message attribute can no longer set `mqb.src.*` metadata.**
- **`aws`: no warning per message when a route's sink response cannot be sent as a reply.**

- **`redis_streams`: a message on an idle stream is delivered at once.** After a pause of
  more than 500 ms the next entries were taken by a read the client had already given up
  on, and arrived only after `redelivery_timeout_ms` (default 60 s; never with `0`).
- **`redis_streams`: a consumer that was dropped (a route rebuilds it after a connection
  error) no longer takes a batch of entries** that then waited for the reclaim pass.
- **`redis_streams`: a read error met while a batch was being filled is reported.**

- **`mqtt`: an mqtt-to-mqtt route on one broker without `client_id` no longer has its two
  clients disconnect each other.**
- **`mqtt`: a single `send` sees a session reset that happens right after the enqueue.**

- **`amqp`: `tls.required: true` with an `amqp://` URL no longer connects in the clear.**
  The scheme alone decided, so user, password and messages went out unencrypted.
- **`amqp`: `subscribe_mode` with `no_persistence` starts.** The subscriber declared the
  exchange durable and the publisher did not, which the broker refuses.
- **`amqp`: a metadata key, `reply_to` or `correlation_id` over 255 bytes is left out** with
  one warning. It corrupted the publish frame and the broker closed the connection.
- **`amqp`: a batch on a stuck channel fails at once** instead of waiting 5 s per message.

- **`nats`: `tls.required: true` is enforced.** The client followed the server: a server
  that did not ask for TLS got the connection, with user, password or token, in the clear.
- **`nats`: a metadata entry that cannot be a NATS header no longer panics the publisher.**
  A key with a space, a `:` or a non-ASCII character, or a value with a line break, is left
  out with one warning.

- **`clickhouse` cursor source: a nacked row is read again when later rows were already
  read.** With batches read ahead, the commit of a later batch saved a checkpoint beyond the
  nacked row, and a second nack overwrote the rewind of the first, so the row was skipped for
  the rest of the run and after a restart. Same fix as for the SQL cursor source.
- **`postgres_cdc`: a transaction larger than one batch is no longer cut short by a stop.**
  Every row carried the commit position of its transaction, so acking the first batch
  confirmed the whole transaction and the rows still waiting were skipped after a restart.
  Only the last row of a transaction confirms it now.
- **`postgres_cdc`: a nacked change is delivered again.** A later acked batch moved the
  confirmed position past it. After a nack the source now stops confirming and reconnects,
  as `kafka` does; the changes after the nack are delivered again too.
- **`postgres_cdc`: a checkpoint file behind the slot no longer stops the source from
  starting** with "cannot advance replication slot". The slot's own position applies and a
  warning is logged.
- **`postgres_cdc`: `sslmode` in the URL applies to the replication stream.** Only the
  control connection read it; with `sslmode=require` or stricter and no `tls` block the
  stream itself, password included, went out in plain text. `sslrootcert`, `sslcert` and
  `sslkey` are read too, and `tls.cert_file` with `tls.key_file` now sends a client
  certificate instead of being ignored with a warning.
- `postgres_cdc`: the slot's confirmed position follows the server while the published
  tables are quiet, so writes to other tables no longer hold WAL back without limit.
- `postgres_cdc`: a database name with percent-encoded characters is decoded, and `user`,
  `password`, `dbname`, `host` and `port` given as URL parameters are used for the stream
  as they are for the control connection. A URL that is not valid UTF-8 is refused.
- **`amqp`: `tls.ca_file` is used.** The path itself was handed to the client as if it were the
  certificate, so a broker with a private CA was never trusted and the connection failed.
- **`amqp`: `tls.cert_file` with `tls.key_file` is a PEM certificate and key**, as on every other
  endpoint. `key_file` was ignored and `cert_file` had to be a PKCS#12 bundle; without a
  `key_file` it is still read as one, with `tls.cert_password`.
- `stream_buffer`: a publish that raced with the last consumer of a topic going away could
  write into a partition no later consumer could reach.
- `file` sources with `delete: true` no longer deliver lines twice in one run after the file
  could not be rewritten. The lines stay in the file and are delivered again after a restart.
- `file` reader threads stop when their consumer is gone and the file cannot be opened. One
  thread per reconnect used to stay behind while the file was missing.
- `dir_spool` logs a warning when a sidecar holds a `message_id` it cannot read.
- **`fanout` reports a message that failed on several legs once.** It was listed once per
  leg, and a retryable failure of one leg could hide a permanent one of another. The error
  kept is the most recoverable one: connection, then retryable, then permanent.
- **`request` fails the batch when `forward_to` reports a failure it cannot match to a
  message** (a sink that changes message ids). Those messages were acknowledged as sent. Its
  disconnect hook now closes both `to` and `forward_to`.
- **A `sequence` phase that cannot connect at handoff reconnects** instead of stopping the
  route. A phase that cannot be an input still stops it.
- **`dir_spool` with `fsync: chunk` syncs the shard directories of new chunks**, and a failed
  directory sync fails the batch (Unix). Only the spool root was synced, and errors were
  ignored, so a power loss could drop acknowledged chunks of a sharded spool.
- **A compressed or encrypted file whose last record has no delimiter delivers that
  record**, once the file has not grown for 100 ms. It was never delivered, also not under
  `--drain`.
- **A compressed or encrypted CSV file that grows keeps its header.** Each re-read took the
  first new row for the header: one row lost and wrong column names for the rest.
- **Two `file` endpoints on one file under different spellings of its path** (`./a.jsonl`,
  a symlink) share one lock. They could interleave writes and lose records on delete.
- **Credentials in a URL query string are blanked in logs and errors:** `password`, `token`,
  `secret`, `api_key`, `apikey`, `access_token`, `sig` and `signature`.
- **A sink that requires ordered publishing gets its messages in order from
  `send_batch_helper`.** The helper sent up to 128 at once regardless.
- A file checkpoint store syncs its directory after the rename, so a power loss cannot undo
  a saved cursor (Unix).
- **A `filter` or `deduplication` that drops every message no longer stalls the source.** On
  a source with ordered commits (Kafka, files, CDC) the commit of a fully dropped batch
  waited for the next message that passed. With none, the consumer offset never moved, lag
  grew and a restart read the whole stretch again. Such a batch is now committed at once
  unless an earlier batch is still being written.
- **`deduplication.replay_response`: a stored reply is no longer discarded** after 1024
  consecutive batches of duplicates on a source with ordered commits.
- **`deduplication` no longer lets a duplicate through when the sink takes longer than five
  seconds.** The claim on a key lapsed after five seconds even while its delivery was still
  running, so a copy read in the meantime was processed too. The claim is now renewed until
  the delivery is committed or fails.
- **A route with `concurrency` above 1 no longer hangs when every worker fails at once.** With
  a sink that was down, the route stayed blocked on its full work queue: no reconnect, no
  status change, and a stop had to abort it. It now fails, nacks the batches no worker took
  and reconnects.
- **`retry`: a failed later attempt no longer fails the messages an earlier attempt
  delivered.** After a partial success, an error for the whole batch on a retry made the
  route redeliver, or `dlq` dead-letter, messages that had reached the sink. Only the rest
  of the batch fails now.
- **`dlq` no longer dead-letters a message that failed with a connection error** inside a
  partially failed batch. It stays with the route and is redelivered after the reconnect.
- **`deduplication`: a `key` template with a missing field no longer drops messages.**
  `${metadata:tenant}-${payload:id}` without an `id` gave every such message the key `t1-`,
  so all but the first were acked as duplicates. Such a message is now keyed on its
  `message_id`.
- **`retry` and `dlq` behind a `ref` output are honoured.** The route looked only at the
  output's own middlewares, so a failed message was dropped instead of nacked.
- **Two concurrent `Route::deploy` calls for one name no longer leave a route running**
  without a handle.
- **Secrets in a `sequence` input, a `lookup` middleware and a `deduplication` or `aggregate`
  `store` URL are extracted** like those of other endpoints. They stayed in an exported
  config.
- **`Unsupported consumer/publisher endpoint type` names the type only.** It printed the
  whole endpoint config, passwords included.
- `CanonicalMessage::from(serde_json::Value)` no longer panics on a payload whose `id` is
  not a valid message id, such as `{"id": -1}`; the message gets a generated id.
- A commit adapter that gets no disposition, or several, for its one message nacks it
  instead of acking it.
- A `limiter` with a very small `messages_per_second` no longer panics at start.
- A panic while the publisher registry is locked no longer breaks `get_publisher` for good.
- The file checkpoint store syncs a cursor file to disk before it replaces the old one.
- A config error in `http_bulk`, `sequence`, `lookup`, `transform` and six other built-in
  types names the wrong field instead of reporting an unknown custom type.
- `compression` and `encryption` on an output give a failed message its own payload back
  when another message in the batch has the same `message_id`.
- `buffer` on an output fails every message that shares a `message_id` with a failed one,
  instead of acking the second.
- `pack` no longer reports success when the transport fails an envelope it cannot match.
- `buffer` on an input settles the remaining sub-batches when one of their commits fails.
- `unpack` reconnects when acking an empty envelope fails, instead of stopping the route.
- A route waiting to reconnect stops as soon as it is asked to, not after the interval.
- `stop_all_routes` stops the routes together, so several stuck routes no longer add up
  their stop timeouts.
- `Publisher::request_batch` says how many messages failed and gives the first error.
- A `ref` cycle on an output is no longer reported as a fanout recursion.
- The memory event log no longer drops nacked events when a later batch is acked; the
  consumer used to fail with a `Gap` on its next read.
- A memory publisher with `request_reply` waits for the replies of a batch instead of
  acking it unanswered.
- A Unix IPC consumer no longer sets an existing socket directory such as `/tmp` to mode
  `0700`, and its socket file is removed with the last handle, not the first.
- `close()` on a Unix IPC transport takes effect while a read or write holds the socket.
- `close()` on a Unix IPC transport wakes a receive that is waiting on the socket.
- `buffer` on an output keeps working after a send panics. The batch fails with a connection
  error; every later send used to wait forever.
- A nack that a memory or IPC input drops because `enable_nack` is off is logged as such.
- `Route::stop` logs a warning when it aborts a route that did not stop within five seconds.
- An `ipc://name` socket name containing `..` is rejected.
- `lookup` treats HTTP 401 and 403 from its `from` endpoint as retryable. An expired credential
  used to count as a fault of the message, so an input-side `lookup` acked and dropped every one.
- `weak_join` no longer cancels the source's receive when a group times out; the receive stays
  pending and is resumed, so a source cannot lose messages it had already read.
- A `sqlx` output fails only the message a statement rejects (constraint violation, type
  mismatch). The whole batch used to fail as non-retryable, so every other message of it
  was dropped, or dead-lettered with a `dlq`. A rejected batch is written again one message
  at a time in one transaction.
- A `sqlx` `cursor_column` input no longer moves its cursor past a nacked row when a batch
  read after it is acked. The rows from the nacked one on are read again.
- `sqlx` passes `tls.cert_file` and `tls.key_file` to MySQL and MariaDB as `ssl-cert` and
  `ssl-key`; they used to be ignored with a warning.
- `sqlx` no longer appends `tls.cert_password` to the Postgres URL as `sslpassword`. The
  driver does not read it and logged the value in a warning. A warning now says that the
  key file must be unencrypted.
- A `sqlx` queue input on MySQL or SQLite reports an `id` column it cannot read as an error
  instead of panicking.
- A `kafka` output fails a record that exceeds the message size limit as non-retryable and
  on its own. It was reported as retryable, so it was nacked and replayed without end, and
  the rest of its batch was aborted with it.
- A `kafka` output starts when the client is not allowed to create topics. The refused
  creation stopped the publisher although the topic existed; it is now a warning.
- A `kafka` input with `--drain` fails when an assigned partition stays short of its end for
  `MQ_BRIDGE_DRAIN_JOIN_TIMEOUT_MS` (30 s). It ended the copy as complete with a warning.
  A consumer that is never assigned a partition still ends as empty.
- `kafka` passes `tls.cert_password` to librdkafka as `ssl.key.password`, and applies the
  `tls` block (`ca_file`, client certificate, `accept_invalid_certs`) when SASL credentials
  turn TLS on without `tls.required`.
- **`mongodb` `snapshot` and `capture_all`: nacked pages are read again.** With two pages
  delivered and both nacked, the second nack moved the read position past the first page and
  its documents were skipped. `mqb.src.mongodb_snapshot_index` now stays the same when a page
  is read again.
- **`mongodb` `capture_new`/`capture_all` with `cursor_id`: a nacked change is delivered
  again.** The stream went on past it until the next restart and stopped saving its resume
  token. After a nack the source now reconnects and resumes after the last acknowledged
  change, as `postgres_cdc` does.
- A `mongodb` output fails a document the collection refuses (schema validation, size, a
  duplicate on a unique index other than `_id`) as non-retryable and on its own. Such a
  document was retried without end, and a duplicate on any unique index was acknowledged as
  already stored without being written. A duplicate `_id` is still a success.
- **Plugins: a source is closed when its route ends.** A route never called `consumer_close`,
  so a plugin source kept its broker-side state until the process ended, and a source built
  with the SDK never ran its `on_disconnect_hook`. `consumer_close` is now called once at
  teardown, and the SDK runs the hook before `close`. Sources served by `plugins/full`
  (`postgres_cdc` among them) get their teardown back.
- **A plugin middleware no longer hides the endpoint it wraps.** Connect and disconnect hooks
  and the health status of the wrapped endpoint were dropped; they pass through now.
- A plugin middleware that drops a whole batch no longer acknowledges it ahead of earlier
  batches still being written. On a source with cumulative acknowledgements a crash in that
  window lost those batches. The acknowledgement is held as `filter` holds it.
- A non-blocking plugin call that finished while its caller was being cancelled leaked its
  result (a received batch, responses, the error text). It is handed back to the plugin.
- Plugin SDK: when a publisher reports a failed message that is not one of the batch, the
  whole batch fails. The other failures were marked and that one was acknowledged.
- Plugin SDK: the plugins of one library share one runtime. `plugins/full` started 20 worker
  pools; `MQB_PLUGIN_WORKER_THREADS` now sizes the one shared pool.
- `http` and `websocket` outputs refuse a `tls` block with only one of `cert_file` and
  `key_file`. They connected without a client certificate.
- An error that reaches the engine through `anyhow` keeps its classification. A handler
  returning `anyhow::Result` that failed with a `NonRetryable` (through `?`, or under a
  `.context(...)`) was retried as `Retryable`; so was a `Connection` error.
- `pack` / `unpack`: a packed batch with a flag this version does not know is refused. It
  was read with the known layout, which gives wrong messages once a flag adds a field.
- `UriSchema::config_from_uri` no longer prints the password of a URI it cannot parse.
- `support::stream_batch::next_batch` reserves at most 32768 slots up front. A large
  `batch_size` allocated that many slots for every batch.
- `EventStore::get_events_since(u64::MAX)` returns nothing instead of overflowing.
- Plugin conformance suite: a consumer that never returns fails the check at
  `receive_timeout`. The suite used to hang.

## 0.4.20

Kafka outputs publish faster with their default settings. If you depend on `mq-bridge` with
`default-features = false` and use the `file` or `dir_spool` endpoint, read "Behaviour
changes" first: both are Cargo features now.

### Behaviour changes

- **`mqb --ui` listens on `127.0.0.1:9091`, not on `0.0.0.0:9091`.** The UI has no login,
  and the old default put it on the network. The Docker image keeps `0.0.0.0:9091` through
  `ENV MQB_UI_DEFAULT_ADDR`. To reach the UI from another machine, set `ui_addr` in the
  config; a start on such an address logs a warning.
- **A web UI on a loopback address refuses a request with a foreign `Host` header** (403).
  This stops a web page from reaching the UI through DNS rebinding. Behind a reverse proxy
  or a port forward that sends another host name, list the names in `MQB_UI_ALLOWED_HOSTS`.
- **`GET /config` of the web UI no longer returns secrets** in any storage mode except
  `unencrypted` and `temporary_messages`. Each secret is shown as a reference to the key it
  is stored under, such as `${MQB__PUBLISHERS__<id>__HTTP__BASIC_AUTH__1}`; a URL keeps
  everything but its password. A save replaces each reference by the stored value, so
  cloning, copying and renaming an endpoint keep its secrets. A reference to a key that is
  not stored is refused with 400. A config exported from the UI holds references, and a
  script that read secrets from this endpoint no longer gets them.
- **An HTTP output with `tls.required: true` and an `http://` URL fails at start.** It sent
  its requests unencrypted before. An `http://` output to another host that carries
  `basic_auth` or custom headers logs a warning.

- **`file` and `dir_spool` are Cargo features: `file` and `dir-spool`.** Both endpoints
  were compiled into every build. They are now in the default features, and in `full` and
  `portable`; `object-store` enables `file`.
  - A dependency with default features, `full` or `portable` builds what it built before.
  - A dependency with `default-features = false` loses both endpoints. A route that names
    one fails at start with `Unsupported consumer endpoint type` (or `publisher`), and code
    that names `endpoints::file` or `endpoints::dir_spool` no longer compiles. To keep them:

    ```toml
    mq-bridge = { version = "0.4", default-features = false, features = ["file", "dir-spool"] }
    ```

  - The config types (`FileConfig`, `DirSpoolConfig`) and the `EndpointType` variants stay
    in every build, so a configuration still parses.
  - `mq-bridge-app`, the Python package and the Node.js package are unchanged; they enable
    both.

### Added

- **A C library.** The new `c/mq-bridge-c` crate builds `libmq_bridge` (shared and static)
  with the header `include/mq_bridge.h`: messages, publishers (send, batch, request/reply),
  pull consumers with commit and per-batch ack/nack, and routes with handlers, configured
  with the same YAML or JSON as the other bindings. Every call blocks. The header is
  generated and carries no ABI stability promise: it ships with its library, and
  `mqb_api_version()` detects a mismatch. Each GitHub release carries a prebuilt
  `mq-bridge-c-<target>` archive (shared library and header, every endpoint) for Linux
  x86_64, macOS arm64 and Windows x86_64; see `c/mq-bridge-c/README.md`.
- **Plugin tables registered from the host program.** `plugin::register_plugin_table`
  (C: `mqb_register_plugin`) registers an `MqbPluginVTable` that lives in the running
  program, so a C or C++ application defines custom endpoints and middleware without
  building a separate plugin library.
- **Live status in the CLI, the UI and MCP.** `mqb status` lists every route and consumer that
  any `mqb` process of your user is running on the machine, with state, current and average
  rate, total, pending and uptime. On a terminal it redraws every second; `--no-watch` prints
  once and `--json` prints the records. The
  UI has a **Status** tab with the same rows and the last 60 seconds of each rate, and the MCP
  server has a read-only `bridge_status` tool. `mqb copy` and headless config runs now report
  rates and totals too. Error text stays out of these records unless
  `MQB_STATUS_SHOW_ERRORS=1` is set for both the reporting and the reading process.
- **`http_bulk` reads an open stream.** `read.stream: sse` or `ndjson` sends one request and
  turns every server-sent event or line of the response into a message, instead of asking
  for pages. An SSE source resumes with `Last-Event-ID` from the last acknowledged event, an
  NDJSON source from a field named by `cursor.item`; both save the position in
  `checkpoint_store` and connect again when the response ends. With a stream,
  `request_timeout_ms` is the longest silence, not the length of the response. This is the
  way to consume a remote SSE feed or a one-response export; the `http` endpoint's
  `receive_streamable` and `stream_response_to` are unchanged.
- **Named `http_bulk` endpoints from your own crate.** `typesense` and `elasticsearch` are
  `http_bulk` configurations behind a name, and that table was closed.
  `endpoints::http_bulk::register_preset_with(name, schema, resolve)` registers one of your
  own as a `custom` endpoint; `preset_schema`, `preset_base_url` and `preset_segment` are the
  helpers the built-in ones use.
- **Every built-in endpoint as one plugin library.** The new `plugins/full` crate builds
  `libmq_bridge_full`, which registers a factory for each built-in endpoint under its own
  name. A host compiled without an endpoint's feature and with this library loaded keeps
  using `kafka:`, `file:` and the rest unchanged: a built-in the build has no feature for
  is now served by a factory registered under the same name, and fails as before when there
  is none. The library has its own engine, so `memory` channels, `ref` names and factories
  registered in the host are not shared with the endpoints it creates.
- **`plugin::disable_plugin_loading()`.** After this call the process opens no plugin
  library any more, neither by path nor by discovery, and there is no way to switch it back
  on. `MQB_PLUGIN_DISCOVERY=0` only covers discovery and has to be set in the environment;
  this is for a host that must rule out native code loaded at runtime.
- **HTTP input: `header_read_timeout_ms` and `max_body_bytes`.** The first closes an HTTP/1
  connection whose request head is not complete in time, the second sets the largest request
  body, also after decompression (default 256 MiB, as before). The timeout is off by default:
  with `30000` set, a debug build served about 15 to 20 % fewer requests per second on a
  `http` to `response` route. Set it on a listener that is reachable from an untrusted network.

### Changed

- **CSV files read at their 0.4.15 speed again.** The quote scan that decides where a CSV
  record ends had become about 15% slower in 0.4.16, when it learned to handle a record
  read in pieces. It now jumps from quote to quote instead of visiting every byte, with the
  same result. A 1,000,000-row CSV → JSONL copy on an Apple M1 takes 0.35 s, against 0.41 s
  with 0.4.19.
- **CSV files and objects are written faster.** A row whose keys follow the header's
  columns, as every row after the first usually does, is written without building a key
  map first, nested objects under `nested: flatten` included. A 1,000,000-row JSONL → CSV
  copy on an Apple M1 takes 1.12 s instead of 1.45 s, and 0.96 s instead of 2.03 s when
  each row flattens a nested object. The output is byte-identical.
- **`mqb copy --drain` exits within 5 ms of the last row.** It noticed the end of a route by
  polling every 50 ms, which added up to 50 ms to every copy, noticeable on short ones.
- **Kafka publishing no longer waits 5 ms per batch.** A Kafka output awaits the delivery of
  every batch, and the producer's `linger.ms` of 5 held each batch back for that long before
  sending it. The default is now 1 ms, which still sends a batch as one request per partition.
  With the defaults (`batch_size: 512`, `concurrency: 1`) a local broker took about 71,000
  messages per second instead of 29,000. `delayed_ack: true`, which awaits nothing, keeps
  5 ms; the producer a Kafka input uses for replies also moves to 1 ms. A
  `linger.ms` in `producer_options` overrides the default as before.

### Fixed

- `mq-bridge-app`: saving a config in `sensitive` or `durable` mode removes the secrets
  that an earlier `balanced` save left in the `.env` file.
- Desktop app: the list of stored secrets keeps the keys of earlier saves, so "delete
  secrets" also reaches the secret of a renamed or removed endpoint.
- **Passwords no longer appear in connect logs and error text.** The AMQP and MQTT connect
  lines at INFO printed the broker URL with its password. Errors from the HTTP and WebSocket
  outputs quoted it too. All now show `user:***@host`; the HTTP output's `status()` target
  does the same.
- **`mqb copy` hides more credentials.** The `copy route started` line now also blanks
  `basic_auth`, `custom_headers`, `headers`, API keys and the credentials of a nested endpoint
  URI (`fanout:?to=…`), percent-encoded or not. Errors about a URI or a middleware spec quote
  it with the same redaction instead of as typed.
- **`cookie_jar` stores every cookie of a response.** A response with several `Set-Cookie`
  headers left only the last one in the jar. The HTTP output now keeps them all in the
  `set-cookie` metadata, one per line, and an HTTP input that replies with that metadata
  sends one header per line.
- **HTTP `stream_response_to`: a response that breaks before its first item no longer writes
  to the stream.** The send already failed as retryable, but an error and an end marker went to
  the stream first, so its reader saw a closed stream and a retry refilled it behind the
  reader's back. Now nothing is written until the first item. A response that breaks later is
  unchanged: it ends with an item marked `http_stream_error` and the send is acknowledged.
- **`postgres_cdc`: a `truncate` event no longer carries `postgres.key`.** It had `[null]`, one
  `null` per key column, which a sink that deletes or upserts by key would take for a row. The
  event keeps a deterministic `message_id`, also on tables without a primary key; that id
  differs from the one earlier versions produced.
- **A large batch no longer fails a SQL output with an `insert_query`.** A batch that needed
  more bind parameters than the database takes in one statement (65,535 on Postgres) failed
  with `too many arguments for query`. It is now written as several statements in one
  transaction, as `columns: auto` already did.

## 0.4.19

CSV in more shapes: the reader takes other separators and quoting, and a CSV sink no longer
mixes JSON into its cells. The second is a behaviour change, listed below.

### Added

- **CSV dialects.** `format: csv` took only comma-separated, `"`-quoted files with a header. A
  `csv` block on the `file` endpoint and on an `object_store` source now sets `separator` (one
  character, `tab`, `space`, hex, or `auto`), `quote` (a character or `none`), `header` and
  `columns`. `separator: auto` is for sources and takes whichever of `,` `;` tab `|` occurs
  most often outside quotes in the first record. That covers Excel's semicolon exports, TSV
  from `mongoexport` and `psql`, and headerless dumps; the book's file page lists the setting
  per tool. On the command line it is one parameter, `csv={"separator":"auto"}`.
  `FileConfig` and `ObjectStoreConfig` gain the field `csv`, and `models` the types
  `CsvConfig` and `CsvNested`; code that builds either struct without `..Default::default()`
  needs the new field.
- **CSV to object storage.** An `object_store` sink rejected `format: csv`. It now writes each
  batch as a CSV file with its own header, taken from that batch's first row, in the dialect
  the `csv` block sets. Set `csv.columns` when every object must have the same columns.
- **A warning for short CSV rows.** A row with fewer fields than the header was read with the
  missing ones empty and nothing said, which is what a wrong `separator` looks like. It is now
  warned about once per process, as a row with too many fields already was.

- **`aggregate`: `on_error`, time-based averages, late-message detection, `read_only`.**
  - `on_error: drop | fail | skip` says what happens to a message that cannot be folded.
    `drop` is the default and what happened before: an input logs, acks and drops it, so an
    HTTP caller gets `202`. `fail` nacks it instead (HTTP `500`). `skip` leaves out only the
    entries that cannot be computed, runs the others, passes the message on and names the
    skipped entries in the metadata `mqb.aggregate.skipped`. Before, one missing field in one
    entry discarded the message for all entries.
  - `ema`, `ema_stddev` and `ema_variance` take a half-life in place of `alpha`
    (`ema(reading, 5m)`): a value counts half after that time, however many messages came.
    The new `time` names the payload field with the event time (epoch seconds or
    milliseconds, or RFC 3339); without it the clock is used.
  - With `time`, a message older than the newest one its state has seen is folded without
    decay and marked with the metadata `mqb.aggregate.late`. It is detected, not reordered.
  - `read_only: true` reads the states from the `store` and never changes them, for a dry run
    or a second route that only reads.
  - The error for a missing field now says `is missing or not a number`.
  - `AggregateMiddleware` gains the fields `time`, `on_error` and `read_only`, and `models`
    the enum `AggregateOnError`; code that builds the struct without `..Default::default()`
    needs the new fields.
- **Descriptive names for the file formats.** `format: raw` writes only the payload, which
  for JSON payloads is plain JSON lines, while `format: json` writes the whole message
  envelope; the names suggested the opposite. `payload`, `envelope_json`, `envelope_text`
  and `envelope` are now accepted for `raw`, `json`, `text` and `normal`, on `file`,
  `object_store` and `mongodb`. The old names keep working and are what is written back.
- **`mqb copy`: pipes, `--limit`, progress, compression by file name.**
  - `-` is stdin as the source and stdout as the target (`-?format=csv` takes parameters). A
    `file` source on a pipe, FIFO or terminal is read once without seeking, and its end ends
    the copy, with or without `--drain`. Before, `file:///dev/stdin` failed with `Illegal seek`.
    With stdout as the target the `copied …` summary goes to stderr.
  - `--limit N` stops after `N` rows reached the destination; with `--filter`, `N` matching rows.
  - On a terminal, a running row count is shown on stderr every two seconds.
  - A `file://` path ending in `.gz`, `.zst` or `.lz4` sets `compression`; `compression=none`
    overrides. A sink named `out.jsonl.gz` used to be written uncompressed.
  - A copy without `--drain` now exits when its route ends by itself, on a permanent error or
    the end of a stream. It used to wait for Ctrl-C.
- **SQL sink: `columns: auto` and `key`.** A SQL sink could write a record's fields into columns
  only through a hand-written `insert_query`, percent-encoded on the command line, and an upsert
  needed its own `ON CONFLICT` clause. With `columns: auto` each top-level JSON field goes into
  the table column of the same name, and `key: id` turns the insert into an upsert, so
  `mqb copy --from 'postgres://…?table=orders&cursor_column=id' --to 'postgres://…?table=orders&columns=auto&key=id'`
  copies a table and can be rerun.
  - The table must exist. A column a record does not name keeps its default (insert) or its
    value (update). A field without a column is not written and is logged once; with
    `extra_column: <name>` those fields go into that column as one JSON object.
  - PostgreSQL casts each value to the column type, so `numeric`, `timestamptz`, `uuid`,
    `jsonb`, enum and array columns take the text a SQL or CSV source delivers.
  - `bulk_copy` works with `columns: auto`, not with `key`. `columns` cannot be combined with
    `insert_query` or `auto_create_table`.
  - `SqlxConfig` gains the fields `columns`, `key` and `extra_column`, and `models` the type `SqlColumns`.
- **SQL source: `timestamps: rfc3339`.** A Postgres `timestamptz` column is read in Postgres's
  text form, `2026-10-04 09:15:23.923277+00`, which few other systems parse. With
  `timestamps: rfc3339` a `cursor_column` source renders it in UTC as
  `2026-10-04T09:15:23.923277Z`; a `timestamp` without zone gets the `T` and no offset. The
  default is unchanged. `SqlxConfig` gains the field `timestamps` and `models` the type
  `SqlTimestamps`.

### Behaviour changes

- **`aggregate`: states in memory only are opt-in.** An `aggregate` without
  a `store` kept its states in the process, lost on restart and wrong with two instances, and
  that was the default. It now needs `consistency: single_writer` next to it; with neither a
  `store` nor that, the route fails to start with an error naming both. Add
  `consistency: single_writer` to a config from 0.4.17 or 0.4.18 that has no `store` to keep
  what it did.
- **A CSV sink flattens nested objects.** A nested object used to be written as JSON text in
  one cell, so the output of `aggregate` (`{"stats":{"n":3,"avg":2.5}}`) came out as a mix of
  CSV and JSON. It now becomes one column per leaf, named by its path: `stats.n`, `stats.avg`.
  **A new file gets different columns than before; a file that already has a header keeps
  it.** Set `csv.nested: json` for the previous output. Arrays are still written as JSON text.
- **A drain does not wait for an endpoint.** With `exit_on_empty` (`mqb copy --drain`) a route
  that failed reconnected up to ten times, 5 s apart, before it gave up: about 50 s against a
  closed port, a WebSocket path that answers 404, a NATS subject outside every stream or a gRPC
  topic nobody serves. It now ends on the first failure when nothing has been delivered yet,
  with the endpoint's error. A drain that has delivered something keeps the ten reconnects, so
  a short outage in the middle of a long copy does not end it. Routes without `exit_on_empty`
  reconnect without limit, as before. Add a `retry` middleware to a drain that should wait for
  its sink.
- **A CSV file that ends inside a quoted field fails a drain.** The reader took everything
  after the open quote as one field and reported success. A drain now writes the records before
  it and fails, naming the byte offset of the open record; a tailing route waits for the writer
  to finish the record.
- **Blank lines in a line-based file are skipped.** `raw`, `json`, `text` and `normal` sources
  emitted an empty line as a message with an empty payload, which a SQL or Parquet sink then
  rejected. The CSV reader already skipped them. Row counts change for files with blank lines.
- **A `file` route whose source and sink are the same path is refused.** It doubled the file
  under a drain and would grow it without end otherwise.
- **SQLite `has no column named` is not retried.** A sink writing to a table without the
  expected columns retried for ever; it is now a non-retryable error like the same case on
  Postgres and MySQL.
- **An `object_store` source on a local path that does not exist fails a drain.** It reported
  `copied 0 rows`. An empty directory or cloud prefix still does. A drain of a local path also
  ends after one listing instead of waiting out the idle interval.
- **NATS: a missing `subject` or `stream` stops the route.** It was retried as a connection
  error until the start timeout.
- **Clearer errors and quieter logs.** A queue read on a plain SQL table names
  `cursor_column`; Postgres errors no longer end in `at line N` (a line of the server's source);
  a closed database port reports `Connection refused` at once; a `filter` that does not compile
  lists the operators, and one with a single `=` says so; a gRPC server names the topic it has
  no consumer for; the drop summary counts messages per cause; an unknown `aggregate` field
  lists the built-ins; `csv` settings without `format: csv` and an `insert_query` token that
  binds NULL each warn once. The WebSocket "falling back to routed mode" line is now DEBUG and
  the MQTT note on restart loss INFO.

### Fixed

- **`mqb copy --wait` reports a failed route at once.** A route that failed before it delivered
  anything was retried until the wait ran out, and a later empty attempt could then report
  success. `--wait` now retries only a drain that ended cleanly with nothing to copy.
- **`aggregate` with a shared `store` no longer keeps the state of a message it rejects.** A
  message whose result had no place in the payload (`into: a.b` where `a` is not an object) was
  counted in the store and then failed, so under `on_error: fail` every redelivery counted it
  again. It now fails before any state changes, as it already did without a shared store.

## 0.4.18

A new generic output for search engines, plus documentation and packaging work. This release
changes behaviour in several places, listed under "Behaviour changes": read that section before
upgrading.

### Added

- **`http_bulk`: a generic bulk document endpoint for search engines.** It sends a batch as one
  NDJSON or JSON-array request and deletes by id, and reads the outcome from the HTTP status,
  from one result line or array entry per document, or from a polled job. An action line per
  document, an envelope around the array and `gzip`/`zstd`/`lz4` request bodies are
  configuration too. The target is described in configuration, so no product is named in
  code; the book has tested recipes for Meilisearch, Typesense, Elasticsearch, Qdrant,
  PostgREST and CouchDB. On the command line it is `http-bulk:?config_file=<yaml>` or
  `http-bulk:?config=<YAML or JSON>`. As an input, `read` pages through a JSON listing by a
  cursor taken from the response, from the last document, or counted as an offset; the position
  is saved with `read.cursor_id` and `read.checkpoint_store` and works with `mqb copy --resume`. Reading
  was run against CouchDB's change feed, Qdrant, Meilisearch and PostgREST. Behind the new
  `http-bulk` feature, which `full` and `portable` include. `EndpointType` gains the variant
  `HttpBulk`. A polled job has a deadline, `result.job.timeout_ms` (default 5 minutes): when it
  passes, or the poll keeps failing that long, the documents of that request fail as retryable
  with the job id and the last state or poll error seen.
- **`http_bulk` answers lookups in bulk.** A `query` section makes the endpoint the `from` of a
  `lookup`: every message renders `request`, one HTTP request carries the whole batch
  (`ndjson`, or `json_array` inside an `envelope` with a `{requests}` marker), and the answers
  are matched by position in the array at `responses`, with optional pointers `value`, `found`
  and `error`. It covers Elasticsearch `_msearch` and `_mget` and Qdrant's batch search. A
  missing answer is `null`; an entry that reports an error makes the batch fall back to one
  request per message, with a warning, so only that message fails. `query` excludes `upsert`,
  `delete` and `operation`, and an output now needs `upsert` or `query`.
- **`http_bulk` authentication: OAuth2 client credentials and AWS SigV4.** `auth.oauth2`
  (`token_url`, `client_id`, `client_secret`, `scope`) fetches a token, caches it, replaces it
  before it expires and once more after a 401; concurrent batches share one token request.
  `auth.aws_sigv4` (`region`, `service`, optional static keys, else the default credential
  chain) signs each request and needs the `aws` feature. Both apply to upserts, deletes,
  queries, reads and job polls; the secrets are extracted like `headers`. The `aws` feature
  now depends on `aws-sigv4` directly, a crate the AWS SDK already brought in.
- **`http_bulk` partial updates.** `upsert.document` is a template around each document with a
  `{document}` marker, for `ndjson` and `json_array`. The `elasticsearch` endpoint gains
  `mode: update` (`{"doc":…,"doc_as_upsert":true}` behind an `update` action) and `auth`.
- **`typesense` and `elasticsearch` endpoints.** Each is an `http_bulk` output with the
  requests filled in, so it takes a few fields (`url`, `collection` or `index`, `api_key`,
  `operation`) and a URI of its own: `mqb copy … 'typesense://host:8108/books?api_key=…'`,
  with `typesense+https://` for HTTPS. `mqb` has both built in; a library registers one with
  `endpoints::http_bulk::register_preset("typesense")` and addresses it as a `custom`
  endpoint. An installed plugin of the same name replaces one through `MQB_PLUGIN_OVERRIDE`.
- **The Meilisearch book page covers bulk-load speed and embeddings.** Index settings before
  loading, batch sizes with measurements, pgvector columns as `_vectors`, Supabase, keeping
  joined fields current and a rebuild without downtime.
- **Book pages for the plugin connectors.** Apache Pulsar, Meilisearch and the Connect plugin
  (Redpanda Connect components) each have a connector page. The Connect inputs, outputs and
  processors are listed with their fields, generated by `dev/scripts/gen-connect-docs.py`.
- **Warehouse recipes in the cookbook.** Loading the Parquet that `object_store` writes into
  Snowflake, BigQuery and Databricks / Spark, querying it from Athena / Trino, and when to use
  the ClickHouse endpoint versus `s3()`.
- **`llms.txt`.** A capability index for agents, at the repository root and published with the
  book. The docs workflow fails if the book stops shipping it.
- **A Debezium recipe in the cookbook.** MySQL, MariaDB, SQL Server and Oracle change capture by
  running Debezium Server beside mq-bridge, handed over by HTTP or through a broker.
- **A feature-flag table on docs.rs.** The crate docs list each Cargo feature with what it
  enables, and link to the README's capabilities table.
- **Helpers for plugin authors.** A host now accepts the schema `#[derive(JsonSchema)]` gives
  an enum field (`support::config_schema::flatten`), so a plugin no longer hand-writes one.
  `SentBatch::from_outcomes` builds a partial result from per-message outcomes, and
  `support::ndjson::chunk` frames payloads as size-limited NDJSON request bodies.
  `support::http_status` classifies an HTTP status as retryable or not,
  `support::poll_job::poll_until` waits for an asynchronous job to end or a deadline to pass,
  `support::change_op::ChangeOp` sorts a change record into upsert, delete or truncate, and
  `plugin::test_support::StubHttpServer` replaces the remote system in a test. See
  [docs/PLUGINS.md](docs/PLUGINS.md#shared-helpers).
- **Plugin ABI 1.3: a loaded plugin learns how its route ended.** The host now calls
  `publisher_disconnect` with the outcome before it closes a publisher, so
  `disconnect_outcome()` returns `Completed`, `Stopped` or `Failed` inside a plugin's
  `on_disconnect_hook`. It returned `None` there before. Plugins built for 1.0 to 1.2 load
  unchanged. C plugins that use `MQB_NO_PUBLISHER` or `MQB_BLOCKING_PUBLISHER` get a stub.
- **An endpoint can ask for its own default batch size.** `mqb copy` and the MCP server's
  `start_route` use the top-level schema annotation `x-mqb-default-batch-size` of a custom
  output when no batch size is given. The general default stays 1,024; of the built-in
  endpoints only the `meilisearch` preset declares one, 50,000.
- **Plugin repository template.** [mq-bridge-plugin-template](https://github.com/marcomq/mq-bridge-plugin-template) holds a
  working endpoint with its npm and Python packages, conda recipe, Homebrew formula script and
  CI and release workflows, plus a script that renames it.

### Changed

- **`meilisearch` in `mqb` is now built on `http_bulk`; the plugin is no longer compiled in.**
  The built-in endpoint keeps the URI and the fields `url`, `api_key`, `index`, `primary_key`,
  `operation`, `delete_values`, `max_request_bytes`, `compression`, the timeouts and the input
  fields. It refuses `settings`, `method`, a template in `index`, `update_where`,
  `update_into`, `swap_into`, `create_index`, `wait_for_task` and `task_timeout_ms` at startup
  and names the `mq-bridge-meilisearch` plugin, which still has them: install it and set
  `MQB_PLUGIN_OVERRIDE=meilisearch`, or build with the cargo feature `meilisearch`, which
  `full` no longer includes. `delete_values` now defaults to `delete` and `d`.
- **Secret extraction covers custom endpoints and middlewares.** `extract_config_secrets` and
  the app's `balanced` config security mode now move credentials out of a `custom` config, such
  as a Connect, Pulsar or Meilisearch endpoint: fields named like a credential and URLs
  carrying `user:pass@`. They used to stay in the config file. The cookbook's Secrets page
  lists what is recognised and what is left in place.
- **Package metadata describes the ETL scope.** The crates.io, PyPI and npm descriptions,
  keywords and categories now cover CDC, Parquet and object storage as well as the brokers. The
  homepage points at the book instead of the repository.
- **`AGENTS.md` holds the contributor context** that was in `CLAUDE.md`, which now imports it.

### Behaviour changes

Each of these changes what an existing setup sees. Check them before upgrading.

- **Replies carry the request's message id.** On NATS, memory and MongoDB request/reply, and on
  the `static` and `reader` endpoints, a reply's `message_id` is now the request's id and no
  longer the responder's. **Anything that keyed on the responder's id sees new values: a
  `deduplication` on a `request` endpoint's `forward_to` starts from an empty history after the
  upgrade.** `reader` keeps the pulled message's own id in the metadata `mqb.reader.message_id`.
- **Unknown fields in a `file` or `object_store` endpoint are rejected.** `file: { path: x,
  fromat: raw }` used to load and run with the default format. It now fails with the field's
  name, as the other endpoints did.
- **The CSV sink keeps the first row's field order.** Columns were written alphabetically, so
  the column order of an existing CSV export changes. The order is read once per file.
- **The SQL cursor source emits Postgres `json`, `jsonb` and array columns as nested JSON.**
  They arrived as strings: `"j":"{\"k\": 1}"` is now `"j":{"k":1}`, and `"{1,2}"` is `[1,2]`.
  `numeric` stays a string, which keeps its precision.
- **`mqb copy` logs to stderr.** Only the `copied …` summary is on stdout, so a script can read
  it. `MQB_LOG_STDOUT=1` puts the log lines back on stdout.
- **`mqb copy` exits 1 when rows it read could not be decrypted**, for example an `encryption`
  with the wrong key. It printed `copied 0 of 1_000 rows` and exited 0. Rows a `transform`
  rejects are still reported in the summary with exit 0.
- **`mqb copy` reports dead-lettered rows separately**: `copied 0 rows, dead-lettered 1_000`
  where it said `copied 1_000 rows`. The exit code is still 0.
- **`mqb --config <file>` fails when the file does not exist.** It started with default
  settings and waited. The implicit `config.yml` is still optional.
- **`static` as a `--drain` source emits one batch and ends.** It never ended.
- **A SQLite sink creates its database file** when the URL names no `mode`. It failed with
  `unable to open database file` unless the URL carried `mode=rwc`.
- **`mqb copy --drain` stops at once on an authentication failure** (a wrong Postgres, MySQL,
  RabbitMQ or Redis password, MongoDB `capture_all` without a replica set) instead of retrying
  for the start window. A bridge keeps retrying, and so does an unreachable host.
- **An unreachable MQTT broker (sink) or Kafka broker (source) fails the start** after the
  start window, as other endpoints do. `copy --drain` used to retry until stopped.
- **A SQL cursor source without a checkpoint continues after a reconnect** instead of reading
  the table from the first row again. The position is held in memory for the life of the
  route, so a restart of the process still starts over unless `--resume` or a checkpoint is set.
- **A `null` output keeps its middlewares in the app's config.** `output: { "null": null,
  middlewares: [...] }` was loaded as no output at all.
- **`mqb copy` warns** when the target is `response:` and the source cannot take a reply, and
  when a SQL source has neither `cursor_column` nor `delete_after_read`, which leases the rows
  for a minute and leaves them in place.

### Fixed

- **Request/reply replies are matched in batches.** A reply from a `static` responder, and from
  NATS, memory and MongoDB request/reply, kept its own message id. A batch matches replies to
  requests by id, so in a batch larger than one the reply was dropped and an HTTP caller got
  `202 Message processed`. Replies now carry the request's id, as HTTP and SQL replies did.
- **MQTT: the first batch of a QoS 1/2 publisher is no longer sent twice.** The first CONNACK
  was treated as a session reset, so the batch was reported unconfirmed, retried after 5 s and
  delivered again.
- **Kafka: draining a group that is already at the end returns at once** instead of waiting out
  the 30 s join timeout, and the end-of-partition event is no longer logged as an `ERROR`.
- **MongoDB: `consume: snapshot` no longer returns the bridge's own `<collection>:sequencer`
  document** as a row.
- **A configuration that can never work fails at once with its reason**, instead of being
  retried for the 5 s start window: an invalid filter expression, a bad encryption key, a
  middleware on the wrong side, a `limiter` of 0, a directory as a file source.
- **Clearer errors.** A file sink that cannot be opened shows the OS reason; a start timeout
  with no recorded cause says an endpoint was still connecting; `${payload:…}` in a `copy` URI
  explains the `$%7B…%7D` spelling; the NATS publisher no longer warns that `stream` is ignored
  when it is used.
- **`mqb copy` reports the rate of delivered rows** after an `unpack`, not of packs read.
- **The `compression` middleware uses every core.** Batches of 256 messages and more are
  compressed and decompressed on the blocking pool, in order: zstd 316k → 1.29M rows/s, gzip
  160k → 400k, lz4 1.9M → 3.9M. The output is byte-identical.

## 0.4.17

### Added

- **Short Rust entrypoints, like the Python and Node bindings.** `Route::from_file(path, name)`,
  `Route::from_str` and `Route::from_config` load a route from a config document;
  `Publisher::from_file`/`from_str` load a publisher and `Publisher::send_json` sends any
  `Serialize` value. `mq_bridge::deploy_file(path)` deploys every route and registers every
  publisher of a file in one call. YAML needs the new `yaml` feature (in `full` and
  `portable`); JSON works without it. The existing API is unchanged.
- **gRPC server mode can serve a descriptor-defined unary method.** Set `descriptor_set_path`
  (or `descriptor_set_bytes`), `service_name` and `method_name` on a `server_mode` input. It
  serves that method next to `mqbridge.Bridge`. Each call arrives as JSON (the canonical proto3
  mapping), and a `response` output's JSON reply is encoded as the method's output message.
  Streaming methods are rejected. See [docs/GRPC.md](docs/GRPC.md#dynamic-server-method).
- **HTTP replies can carry trailers.** Reply metadata named `http_trailer.<name>` is sent as
  an HTTP trailer instead of a header, e.g. `http_trailer.grpc-status` for gRPC over HTTP/2.
- **`aggregate` middleware.** Keeps a running state per key in the process (sums, counters,
  moving averages) and writes it into each message, on an input or an output. The update is an
  expression over the payload, metadata and the previous `state`; an optional `output`
  expression shapes what the message carries, and `entries` update several keys from one
  message. `fields` offers built-in aggregates (`count`, `sum`, `min`, `max`, `last`, `mean`,
  `stddev`, `variance`, and `ema`, `ema_stddev`, `ema_variance` without start bias) that fold about 700k msg/s for five keys on one core. States
  live in memory, or with `store` in PostgreSQL, SQLite or MongoDB: `consistency: shared`
  (default) is correct with several instances, `single_writer` keeps the states in memory,
  writes them behind and acks a batch only once they are stored. `max_keys` (default one
  million per entry) bounds the states held in memory: the least recently used are dropped,
  and with `single_writer` loaded again from the store when their key returns. Needs the new `aggregate`
  feature (in `middleware`). See [REFERENCE.md](docs/REFERENCE.md#aggregate).
- **Batched writing `sqlx.lookup_query`.** A per-message `lookup_query` that writes (an upsert
  keeping a counter or moving average) runs a batch in order in one transaction, each message
  seeing the previous one's write. PostgreSQL runs it as one call to a per-connection
  temporary function, with the values bound as one `jsonb` parameter and an advisory lock
  that keeps concurrent batches from deadlocking; SQLite uses `BEGIN IMMEDIATE`. A rejected
  message answers `null` and does not fail the rest. On PostgreSQL rows are then encoded by
  `to_json`. See [REFERENCE.md](docs/REFERENCE.md#lookup).
- **Batched MongoDB `update` lookups.** A `mongodb` lookup with `find` and `update` (a keyed
  counter or moving average) answers with the updated document; set `update_batch_field` to
  a top-level field name starting with `_mqb` (e.g. `_mqb`) and all of a key's messages in a batch run as one
  atomic `update` call, up to 64 at a time, each answered with its own intermediate document.
  Distinct keys still run in parallel. `$set`, `$inc`, `$mul`, `$min`, `$max`, `$unset` on
  top-level fields and `$set`/`$addFields`/`$unset` pipelines fold; anything else runs one
  call per message, and so does a `find` that reads a field the `update` writes (a guard
  such as `balance >= 10`), so it is rechecked for every message. The field holds the
  batch's intermediate values and is never in answers; it is cleared after the batch on a
  best-effort basis, so an interrupted batch can leave them in the document until that key's
  next batched write. Folded `$inc`/`$mul` treat a `null` field as 0 and `$inc` adds to a date,
  where a single update rejects both.
- **SQLite math functions.** The bundled SQLite in `mqb`, the Docker image and the Python and
  Node packages is built with `exp`, `ln`, `pow` and the other math functions, e.g. for a
  time-decayed average in a `lookup_query`. Rust users set
  `LIBSQLITE3_FLAGS=SQLITE_ENABLE_MATH_FUNCTIONS` in their own build.
- **`mqb checkpoint show | reset | set`.** Inspect or edit a source's resume position without
  touching the store by hand. Name it with `--route NAME` from the config, or with the
  SOURCE, TARGET and `--filter` of a `copy --resume` job. `reset` prints the old value so
  `set --value` can undo it. Works for SQL, ClickHouse and object-store cursor readers and
  MongoDB change streams; Postgres CDC is refused, its slot is authoritative. See
  [Checkpoints](docs/book/cookbook/checkpoints.md#inspecting-and-editing-a-checkpoint).
- **`CheckpointStore::clear`**, implemented for the file, SQL, MongoDB and object-store
  backends. The default returns an error, so existing implementations still compile.

### Changed

- **Checkpoints record which source wrote them.** A position is now stored as
  `{"mqb_checkpoint":1,"source":…,"value":…,"updated_at_ms":…}`, the source being e.g.
  `sqlx:<table>:<cursor_column>`. A run refuses a position written by a different source,
  e.g. after `cursor_column` changed under the same `cursor_id`, instead of resuming from a
  value of another column. Plain values from 0.4.16 and older still load and are upgraded on
  the next save. **Downgrading loses the position:** an older mq-bridge cannot read the new
  format and starts from the beginning.
- **mq-bridge-app: a route keeps its identity across restarts.** A `routes:` entry, and a
  consumer or publisher without an `id`, got a random id on every start. Stores named after
  the route (`deduplication`, `aggregate`) therefore began empty after a restart. The id is
  now derived from the name. An `id` written in the config is used as before.

## 0.4.16

### Fixed

- **`postgres_cdc` `capture_all`/`snapshot`: a `checkpoint_store` without a `cursor_id` now
  resumes.** It used to persist nothing, so every restart re-ran the whole backfill. The
  cursor id now defaults to `slot_name`, as it already did for the change stream. A recurring
  `snapshot` job that sets only `checkpoint_store` therefore no longer re-exports every run;
  drop `checkpoint_store` to keep that.
- **`weak_join` no longer loses buffered messages.** Source messages used to be acked on
  receipt, so a crash with open groups dropped them. They are now acked once the joined
  message is committed, and nacked with it (`ack: on_join`, the default); ordered sources
  still commit in source order. `ack: on_receive` keeps the old behaviour for sources whose
  prefetch limit would stall on unacked messages. When one due commit fails on an
  unordered source, the others still run.
- **`lookup`: an incoming message no longer steers an `http` lookup.** Without a `payload`
  template the request copied the message's metadata, so its `http_method`, `http_path` and
  `http_query` chose the lookup's method and path. Those keys are now only set by the
  entry's `metadata`.
- **CSV files: quoting, framing and headers.** The `object_store` source no longer splits a
  quoted field that contains a line break into two rows. Values containing the record
  `delimiter` are quoted. A string with no UTF-8 spelling (a lone `\ud800`) fails its message
  instead of being written as an empty cell. Payloads whose keys carry JSON escapes keep their
  number spelling (`1e3` was rewritten as `1000.0`). A leading UTF-8 BOM (Excel's "CSV UTF-8")
  is stripped. Blank lines are skipped instead of read as rows of empty strings; a one-column
  row with an empty value is written as `""` to stay distinct from them. Appending to a
  non-empty file follows that file's header instead of the payload's sorted keys (plain,
  compressed and encrypted files). Long multi-line quoted fields are no longer re-scanned
  from the start on every line.
- **CSV: repeated header names get unique keys.** `a,a` used to produce a JSON object with
  the key `a` twice, which readers collapse to one value. Repeats are now named `a_2`,
  `a_3`, … (never colliding with a real column), and a warning is logged once.
- **JSON-lines files keep one message per record.** With `format: json`, a pretty-printed
  payload's line breaks are dropped (they are insignificant JSON whitespace). With a custom
  `delimiter`, `json`, `normal` and `text` records escape any occurrence of it inside a
  string as `\uXXXX`; a delimiter that would occur in JSON syntax itself (e.g. `,`) fails
  the message instead of writing a record the reader splits. `raw` is still written as is.
- **`transform`: `number` coercion keeps integers exact.** `"9007199254740993"` was rounded
  through f64; integral text now becomes an exact integer, so `"42"` gives `42` instead of
  `42.0`. Fractional text still goes through f64 (~17 significant digits). Error paths
  write keys containing `.`, `[`, `]` or quotes as `$['a.b']`.

### Changed

- **`postgres_cdc`: slot creation errors name the fix.** A missing `wal_level = logical`,
  missing replication rights or exhausted `max_replication_slots` now come with the command
  that resolves them (and the RDS equivalent).
- **`postgres_cdc` warns about published tables without a replica identity.** Postgres
  rejects `UPDATE`/`DELETE` on a published table with no primary key (or `REPLICA IDENTITY
  NOTHING`, or `USING INDEX` on a dropped index), which breaks the application's writes; the warning names those tables at startup.
- **The Python package is now `mq-bridge` on PyPI** (`pip install mq-bridge`), matching the
  crate and the npm package; `mq-bridge-py-basic` is now `mq-bridge-basic`. The import is
  still `mq_bridge`. A final `mq-bridge-py` release depends on `mq-bridge`, so existing pins
  keep working.
- **A CSV record `delimiter` may not contain `,` or `"`.** It separates rows, and those
  characters are CSV field syntax, so such a file could not be read back. It is now
  rejected when the endpoint is created. The field separator is always `,`.

### Added

- **Opt-in SHA-256 for derived message ids.** A string `message_id` that is not a UUID or
  number, and the `postgres_cdc` change id, are hashed into a `u128`. That hash is still
  FNV-1a by default, so ids match earlier releases and existing dedup state keeps working
  after an update. Set `id_hash: sha256` on `postgres_cdc`, and `set_string_id_hash(IdHash::Sha256)`
  or `MQB_ID_HASH=sha256` for string ids, to get collision-resistant ids. Switching changes
  every such id: a dedup store or unique-keyed sink filled under `fnv1a` then treats replays
  as new, so switch only with fresh dedup state.
- **`otel` middleware: OpenTelemetry spans per message.** Continues the W3C `traceparent` in
  metadata, on input and output. It activates itself when the host has installed a tracer
  provider and otherwise stays out of the chain. `mq-bridge-app` exports to OTLP when
  `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
- **`lookup` middleware: enrich a message from another endpoint.** Per message, it sends a
  request built from templates to any request-capable endpoint (e.g. HTTP) and writes the
  response at a payload path, with `lookup.found` in metadata. Several `entries` run in
  parallel per message. On an input the handler sees the enriched message; a retryable
  failure nacks the batch for redelivery, a non-retryable one drops only its message.
- **Read-by-key on MongoDB, SQLx and ClickHouse publishers**, for `lookup`: `mongodb.find`
  (a filter template) and `sqlx.lookup_query` / `clickhouse.lookup_query` answer each send
  with the first match and write nothing. ClickHouse sends `${payload:…}` / `${metadata:…}`
  tokens as typed query parameters.
- **Batched lookups.** With the token inside `id IN (…)` (or MongoDB `$in: […]`), one query
  answers a whole batch and rows are matched back by that column, instead of one query per
  message.

## 0.4.15

### Fixed

- **Plugin SDK: an endpoint is dropped inside the plugin's runtime.** Freeing a consumer,
  publisher, batch or middleware ran its `Drop` outside that runtime, so a `Drop` that spawns
  — the Pulsar client closing its producer — panicked and skipped its cleanup. Rebuild a
  plugin against this version to get the fix.

### Added

- **Helpers for endpoint and plugin authors.** `errors::InvalidConfig` marks a config error
  as permanent on either side, so the route stops instead of reconnecting;
  `support::stream_batch::next_batch` collects a batch from a message stream and ends a drain
  on an idle source; `SentBatch::from_failures` builds `Ack` or `Partial` from a failure list.
  The Pulsar, Meilisearch and connect plugins use them.
- **C header for the plugin ABI.** `include/mq_bridge_plugin.h` lets a plugin be written in C
  or C++, e.g. to wrap an existing C library as a middleware; `mq_bridge_plugin_helpers.h`
  fills in the entries a plugin does not implement. `examples/c-plugin/` has a ~35-line
  filter, and a plugin that wraps existing C libraries as both a middleware and an output.
  The header is generated from `src/support/plugin_abi.rs` and a test fails when it is stale.
  `middleware_apply`'s output may now point into its input, which the host already allowed.
- **Plugins may skip the optional ABI entries.** When a non-blocking, outcome, response or
  status entry returns `MQB_ERR_UNSUPPORTED`, the host now falls back to the blocking send,
  receive or flush (remembered per endpoint), or reports a default status. Before this, such
  a plugin failed every send with a permanent error.
- **Plugin ABI 1.2: request/reply and status.** A plugin publisher's responses now reach the
  route, so a plugin sink can answer a request. A plugin consumer receives
  `MessageDisposition::Reply` together with the reply message instead of a plain ack.
  `status()` of plugin endpoints reports what the plugin reports. Receive, commit, send and
  flush complete through a callback instead of holding a host blocking thread per call, so
  crossing the boundary is 1.3–1.6× faster, and 4.3× with 16 concurrent callers at batch 1
  (see docs/PLUGINS.md).
  Plugin `tracing` events and `metrics` samples are forwarded to the host (logs under the
  target `mq_bridge::plugin`; metrics need the `metrics` feature on both sides).
  One library can export several endpoints with `export_endpoint_plugins!`; they are
  registered together (`plugin::load_endpoint_plugins`) or not at all.
  A plugin's `idempotent_sink` / `acknowledges` overrides now count on the host too, so its
  delivery guarantee can depend on the config.
  Plugins built against 1.0/1.1 keep loading and behave as before.
- **A crashing plugin is reported instead of dying silently.** Once a plugin library loads,
  the host catches `SIGSEGV`/`SIGBUS`/`SIGILL`/`SIGFPE`/`SIGABRT` (Linux, macOS). It
  prints a backtrace plus each plugin's load address and build id to stderr, so a stripped
  plugin can be symbolized offline, then chains to the previous handler and dies.
  `MQB_PLUGIN_CRASH_REPORT=0` turns the dump off. Plugins can add their own report through
  `MqbHostVTable::register_crash_handler` (ABI 1.2; `mqb_register_crash_handler` in the C
  helpers).
- **`plugin::discover_all_endpoint_plugins` loads every installed plugin up front.**
  `mq-bridge-app` calls it at startup so the UI lists them. A file that does not export the
  plugin entry point, like a plugin's own helper library, is never opened. A route's own
  lookup still opens only the file named for its endpoint.
- **Discovery loads only libraries nobody else could have planted.** On Linux and macOS a
  discovered library and every directory above it must belong to the current user or root
  and must not be world-writable (sticky directories like `/tmp` are fine). As root, only
  root-owned libraries pass. Each discovered load is logged with its path and SHA-256. A
  library loaded by path is not checked. See "Which files discovery trusts" in PLUGINS.md.

### Changed

- A plugin endpoint that fails to start is now retried like a linked one, not stopped: only
  an error wrapped in `InvalidConfig` (or a permanent error class) stops the route. A broker
  that is down at startup used to stop a plugin route for good.

## 0.4.14

### Fixed

- **`deduplication` no longer loses a message that failed and came straight back.** A nacked
  key stayed reserved for five seconds, so a broker that redelivers at once (AMQP requeue,
  JetStream `Nak`) — or another instance on a shared store — had the redelivery acked as a
  duplicate, and the message was gone. A failed delivery now releases its key, and a copy that
  arrives while another is still in flight waits for it instead of being acked as a
  duplicate before the first one has succeeded.
- **`deduplication` writes its marker before acking the source**, not after. A crash between
  the two now replays a message that is already recognised.
- **`deduplication` on MongoDB no longer fails the route on every contested key.** The upsert
  reports a duplicate key as a command error, which was not recognised; the route reconnected
  and the batch it held was dropped. A store error now also hands the batch back to the source
  instead of dropping it.
- **A nacked Kafka batch is redelivered.** Kafka commits are cumulative, so the next batch's
  commit used to cover the nacked offsets and they were never read again. After a nack the
  consumer stops committing and reconnects, resuming from the last committed offset.
- **AMQP carries message identity.** The publisher now sets the `message_id` property, and the
  consumer accepts any string id (hashing a non-UUID one) and no longer falls back to the
  delivery tag, which restarts at 1 on every channel and gave fresh messages the ids of
  processed ones.
- **Python: Ctrl+C now stops a route blocked in `run()` or `join()`.** Signal handlers used
  to wait until the route ended by itself. Now a `KeyboardInterrupt`, or any exception a
  handler raises, stops the route cleanly and is re-raised.
- **`mq-bridge-app`: switching publishers, consumers and tabs is fast again.** Every switch
  re-parsed and re-compiled the whole config schema, which took 1–2 s per click and grew to
  several seconds in the desktop app. A parsed form is now reused per schema and only its data
  is swapped; only the first visit to each tab still builds its form.

### Added

- **`DeliveryGuarantee` and `required_delivery`.** Each route's inferred guarantee —
  `at-most-once`, `at-least-once` or `effectively-once` — is logged at startup and available as
  `Route::delivery_guarantee()`. Setting `required_delivery` on a route fails it at startup when
  its configuration cannot meet that guarantee. `at-most-once` is new: inputs without
  acknowledgement (`zeromq`, core NATS, MQTT QoS 0, HTTP `fire_and_forget`).
- **Sink rows keyed on the source position.** A SQL `insert_query` or Mongo `id_field` reading
  `mqb.src.*` position keys turns on the input's `source_metadata` automatically — the Kafka
  Connect `pk.mode=kafka` pattern — and counts as effectively-once over an input with a replay
  position.
- **Custom endpoints and plugins declare their delivery.** `CustomEndpointFactory` gains
  `idempotent_sink` and `acknowledges`, defaulting to the `x-mqb-idempotent-sink` /
  `x-mqb-acknowledges` annotations in the endpoint's config schema — so plugins take part without
  an ABI change, and existing factories keep reporting at-least-once.
- **`deduplication.replay_response`** (opt-in): answer a duplicate request with the reply its
  first delivery produced, stored next to the marker.
- A startup warning when `deduplication` keys on a `message_id` that its input mints fresh on
  every read.
- **Graceful shutdown in the library: `mq_bridge::shutdown`.** A process-wide latch
  (`request_shutdown()`, `shutdown_requested().await`) and `stop_all_routes()`. Rust apps can
  opt in to `install_signal_handlers(on_repeat)`, which sets the latch on SIGINT/SIGTERM and
  hands a second signal's exit code (130/143) to the caller. Call it before loading a Go
  plugin. The CLI now uses it in place of its own handlers.
- **Python and Node: `request_shutdown()` / `requestShutdown()`** and
  `is_shutdown_requested()` / `isShutdownRequested()`. Every route stops once shutdown is
  requested, so a host's own signal handling can drive it.
- **Node: `Route.wait()`**, a promise that resolves once the route stops. Unlike `join()`, it
  leaves the event loop running, so `process.on("SIGINT")` handlers still fire.
- **`mq-bridge-app`: edit the config as JSON or YAML.** The JSON view of a publisher, a
  consumer and the whole app config is now editable, with a JSON/YAML toggle, live syntax
  errors and an Apply button. It is a fallback for when the generated form gets in the way.

### Changed

- The startup inference no longer reports `effectively-once` for a sink keyed on `mqb.src.*`
  over an input that has no replay position.
- `DeduplicationMiddleware` has a new `replay_response` field; code building it as a struct
  literal must add `replay_response: false`. Configuration files are unaffected.
- The SQL dedup store marks an in-flight claim with a negative `expire_at` on the key's own
  row, so claiming stays one INSERT and committing one UPDATE; no migration. During a rolling
  upgrade an older instance's sweep deletes those claims, which can let a duplicate through —
  never a loss.

## 0.4.13

### Added

- **`postgres_cdc` gains `consume: capture_all` — back fill the tables, then follow changes.**
  The same field, the same values and the same meaning as `mongodb`'s, so the two CDC endpoints
  finally read alike:

  ```yaml
  input:
    postgres_cdc:
      url: "postgres://user@localhost/shop"
      publication: "orders_pub"
      consume: capture_all
  ```

  It pages each published table by its primary key and then streams changes, with the
  replication slot created **before** the backfill so the server retains WAL throughout —
  no gap, and no change lost in the handover. `snapshot` back fills only; `capture_new` is
  the default and is exactly what `postgres_cdc` has always done, so an upgrade never starts
  reading a table on its own. Tables and cursors are discovered from the publication; a table
  without a single-column primary key fails at startup naming that table, rather than reading
  it non-resumably. `temporary_slot: true` is rejected, since the slot must outlive the
  backfill. Needs the `sqlx` feature, which supplies the paging.

- **`sequence` input — read several endpoints in order, for a gapless CDC backfill.** Each
  phase is drained before the next begins and the last one streams until the route stops, so
  `sequence: { endpoints: [ sqlx table scan, postgres_cdc ] }` copies the existing rows and
  then follows the changes. Before the first phase reads anything, every later phase pins the
  position it will resume from: for `postgres_cdc` that creates the replication slot, so the
  server retains WAL for the whole snapshot and the stream resumes from the slot's own
  consistent point rather than from "now". Delivery across the handoff is at-least-once, which
  an upsert sink absorbs. Phases connect lazily, so a long snapshot never holds a replication
  stream open. `cursor_id` + `checkpoint_store` persist which phase was reached, so a restart
  resumes there instead of re-running the snapshot, and `postgres_cdc` with
  `temporary_slot: true` is rejected as a later phase — its slot would not survive the
  earlier ones. MongoDB needs none of this: `consume: capture_all` already does the same
  handoff inside the consumer. `consume: capture_all` above **expands to exactly this**, so
  reach for `sequence` only when the expansion cannot serve you: a composite or non-integer
  primary key, a custom snapshot query, only some of a publication's tables, or a backfill
  from somewhere else entirely. Any endpoint valid as an input can be a phase; what differs
  per endpoint is whether the last one can pin a resume position, which
  [REFERENCE.md](docs/REFERENCE.md#sequence) tabulates.

- **Meilisearch is a built-in endpoint of `mqb`.** `mq-bridge-meilisearch` is compiled
  into the CLI and registered at startup next to Pulsar, so a `meilisearch://` URI works
  wherever an endpoint URI is accepted — `mqb copy 'postgres://…/orders'
  'meilisearch://localhost:7700?index=orders&primary_key=id'` indexes a table with no
  config file and no `--plugin`. The output is a document sink that awaits the
  asynchronous task each write enqueues before acknowledging, so a committed source
  cursor means Meilisearch really applied the batch; the input is a resumable,
  non-destructive scan of an index. The crate stays a separate plugin as well, for hosts
  that load the `cdylib` instead — so it and Pulsar are cargo features of the app, both in
  `full`, and a lean build leaves them out and reaches them over the plugin search path
  instead. It declares its configuration schema, so `?wait_for_task=false` arrives as the
  boolean the endpoint wants rather than as text.

- **A plugin is found by the endpoint name a route asks for — installing the library is the
  whole setup.** An endpoint no factory is registered under is looked up as one file,
  `libmq_bridge_<name>.so` / `.dylib` / `mq_bridge_<name>.dll` (`-` becomes `_`, so `ibm-mq`
  is `libmq_bridge_ibm_mq.so`), on a search path that covers `MQB_PLUGIN_DIR`, the running
  binary's own directory and prefix, an activated conda environment (`$CONDA_PREFIX`),
  Homebrew (`$HOMEBREW_PREFIX`, plus `/opt/homebrew` and `/usr/local` for a service or
  container that never ran `brew shellenv`), and `~/.local/share/mq-bridge/plugins`. Both
  `lib/mq-bridge` and plain `lib` are searched under each prefix, so a brew formula or conda
  package needs no special layout. `brew install mq-bridge-<x>` followed by
  `mqb copy '<x>://…' …` therefore works with no `plugins:` entry, no `--plugin` and no
  `load_endpoint_plugin` call — in a config, in a URI scheme, and from every language binding.
  Directories are **never listed**: only the requested name is ever opened, so a library no
  route names is never loaded, and the lookup runs at all only after the registry has missed.
  A library that exists but fails to load is reported as a load failure rather than as an
  unknown endpoint, and a file whose name disagrees with the endpoint it provides is an error
  naming both. `MQB_PLUGIN_DISCOVERY=0` switches the search off entirely.
  `plugin::discover_endpoint_plugin_in(dirs, name)` runs the same lookup against directories
  the caller names, for a host that keeps its plugins somewhere it already knows.

- **`MQB_PLUGIN_OVERRIDE` — replace an endpoint `mqb` already has with an installed plugin.**
  Pulsar and Meilisearch are compiled into the `full` build, and a registered factory is found
  before the search path is ever consulted, so until now an installed newer copy was shadowed
  with no indication. The built-in still wins by default — one binary behaving the same
  wherever it runs — but `MQB_PLUGIN_OVERRIDE=meilisearch` (or `1` for every extension, or a
  comma-separated list) prefers the installed library instead, so an extension can be updated
  without waiting for a new `mqb` release. A plugin that is installed but not preferred is now
  reported at startup, naming the file and the variable that would use it, rather than being
  ignored in silence. Preference is by name, not by version — a plugin's version cannot be read
  without loading it, so an *older* installed plugin will replace a newer built-in.
  `MQB_PLUGIN_DISCOVERY=0` switches the search, the notice and the override off together. It is
  an environment variable rather than a flag or a config key because endpoints are registered
  once per process before any config is read: `mqb copy` between two URIs loads no config at
  all, and two routes in one process cannot hold different versions of one endpoint.

- **Plugin ABI 1.1 — ordered publishing, per-message publish outcomes, and a configuration
  schema.** Three entries appended to the vtable. `publisher_requires_ordered_publish` lets
  `MessagePublisher::requires_ordered_publish` cross the plugin boundary: a keyed sink
  loaded from a shared library gets its sends sequenced like a directly linked one,
  whatever the route's `concurrency`. Until now the flag was unreachable across the ABI
  and every plugin publisher silently took the trait default, `false`.
  `publisher_send_batch_outcomes` carries a `SentBatch::Partial` across: the host passes
  one byte per message and the plugin marks the ones that failed, so the route nacks or
  dead-letters only those and acknowledges the rest. Previously a partly failed batch was
  reported as the first failure's class, and retrying it re-sent every message that had
  already been published. A batch where *nothing* landed is still reported as a
  whole-batch error, so a connection-level failure still reconnects the endpoint.

  `factory_config_schema` lets a plugin describe its `config` object as a JSON Schema, which
  a host reads for two things: rendering a form for the endpoint instead of a blank text box,
  and turning a URI into configuration with the right **types**. The second is the bigger
  gain — a URI carries only text, so until now `?batch_size=100` reached a plugin as the
  string `"100"` and `?tls=true` as `"true"`, which made any plugin with a non-string config
  field unreachable from a URI. Where each field sits in a URI is a per-property annotation,
  `x-mqb-uri`, with the values `subscheme`, `origin`, `url`, `path` and `query`; JSON Schema
  reserves the `x-` prefix for annotations, so the document stays a plain schema.
  `subscheme` is for a plugin that is a gateway to a family of protocols rather than one
  transport: it takes the scheme's part after a `+`, so
  `connect+mqtt://localhost:1883/orders` names the plugin, the protocol and the address in
  one line — the spelling `git+ssh://` and `postgresql+psycopg2://` made familiar. The rest
  of the URI then describes the inner protocol, so `origin` and `url` are handed over
  carrying the inner scheme (`mqtt://localhost:1883`) rather than the compound one. One document serves both
  the form and the URI on purpose: a field renamed in one and not the other is a bug class
  nobody notices. `mq-bridge-app` builds the endpoint's entry in its own config schema from
  it, so a plugin the UI has never heard of gets a rendered form with labels, defaults and
  field descriptions instead of a blank text box — the hand-written Pulsar block is now just
  the fallback for an extension that predates the mechanism. Setting
  `MQB_PLUGIN_VALIDATE_CONFIG=1` additionally checks a route's config against the schema
  before the endpoint opens, turning a deserializer's complaint into ``unknown field `topci`;
  this endpoint takes batch_size, group, topic, url``. That is off by default and reuses the
  JSON Schema subset the `transform` middleware already validates against, so no new
  dependency; a schema needing more than that subset is logged as uncheckable and passed
  through rather than rejected. Return it from `CustomEndpointFactory::config_schema` — a defaulted method,
  so nothing existing has to change — and from `MiddlewareFactory::config_schema` for the
  middleware half. Nothing but JSON crosses the ABI, so a plugin may derive the document with
  `schemars`, hand-write it, or emit it from another language, with no version coupling to the
  host. Statically linked extensions answer through the same trait method, so they gain the
  same mapping. A schema the host cannot use — not an object, two fields claiming the same
  part of a URI, a misspelled annotation — is refused at load time rather than at whichever
  call site read it first.

  The bump is additive — the `mq_bridge_plugin_v1` entry symbol and the minimum accepted
  table size are unchanged, so **plugins built against 1.0 keep loading as they are**: the
  host cannot ask them about ordering, so it assumes unordered; it falls back to the
  all-or-nothing send; and it maps a URI the way it always has, `url` taking everything
  before `?` with every parameter a string. All three are what those plugins already do
  today. Rebuild against 1.1 to get any of them. See [PLUGINS.md](docs/PLUGINS.md).

## 0.4.12

### Changed

- **`mq-bridge` is now dual-licensed `MIT OR Apache-2.0`.** Every crate, the npm package,
  and the Python wheels carry the new SPDX expression; `LICENSE-MIT` and `LICENSE-APACHE`
  hold the two texts and `LICENSE` points at both. Recipients pick either arm, so nothing
  changes for existing MIT users — the Apache arm adds an express patent grant.

- **The file, `transform` and `filter` hot paths got substantially faster.** A CSV → JSONL
  conversion of 1,000,000 mixed-type rows (~116 MiB) sustains **2,824,858 rows/s** at
  ~28 MiB, and the same job with a typing `transform` runs at **1,636,661 rows/s**. Three
  changes carry it. CSV parsing and JSON escaping are fused, so a field is walked once and
  its unescaped runs are copied in bulk — a row costs one allocation rather than one per
  column. Each column's name is quoted and escaped once per file instead of once per row.
  And `filter` compiles a tree of single-field comparisons it can decide without building
  a `Value` for the payload or entering the expression VM, falling back to the full
  expression only where that tree cannot phrase the answer. Output is unchanged
  throughout; a metadata-only predicate no longer requires the payload to be JSON.

- **Independent per-message batch work is split across cores.** The file reader's record
  decoder and middleware batches both hand large batches to a worker pool. Results are
  concatenated in chunk order, so a caller cannot tell a parallel run from a sequential
  one — same messages, same order, same outcomes. Batches under 256 messages stay on the
  caller's thread, where splitting costs more in thread wake-ups than the work it saves.
  This is what helps a sink that requires ordered publishing, whose serialized `send_batch`
  means route `concurrency` cannot.

- **SQLite is always bundled, and is no longer part of the linkage choice.** Static versus
  dynamic linkage is a real packaging decision for librdkafka, where a distro or
  conda-forge build has to link the copy it ships so a security fix arrives through a
  rebuild. SQLite is a single-file amalgamation that compiles in seconds and has no such
  story, and coupling it to that pair made `--features sqlx` uncompilable on its own — the
  guard fired for every path reaching `sqlx` or `postgres-cdc` without naming a linkage,
  the bindings and `sqlite_test` included. Those build again.

- **`grpc` now carries `vendored-protoc`.** Every feature set containing `grpc` builds
  without a `protoc` installed. `build.rs` still prefers `$PROTOC` when it is set, so a
  distro or conda-forge build compiles against its own protobuf and the vendored binary
  goes unused.

- **Lint and doc builds use the `lint-all` feature set, not `--all-features`.**
  `--all-features` turns on `link-dynamic`, whose build script probes pkg-config for
  librdkafka and fails where none is installed. `lint-all` covers everything that gates
  code — `ibm-mq-static` included, since clippy never links and so needs no IBM SDK.

- **`mqb copy --wait` implies `--drain`.** Giving a deadline without also asking to drain
  was accepted and then ignored.

- **`full-static-ibm-mq` was removed.** It was a general-purpose feature set that bound
  `libmqm_r` at link time, which IBM's licence does not permit for a build offered this
  way. It was added during this cycle and never released. `ibm-mq-static` stays as a
  deliberate individual opt-in for someone who has accepted IBM's terms for their own
  build, and no `full*` set reaches it; IBM MQ still reaches every `full*` set through
  `ibm-mq`, the dlopen path, which is unaffected.

### Added

- **`Route::run_without_resume` runs a route while skipping optional cursor/checkpoint state.**
  Resume setup, warnings, and errors are suppressed for cursor-based ClickHouse, SQL, MongoDB
  change-stream, and object-store sources. `Route::run` is unchanged, and native broker offsets
  and CDC slots are unaffected.
- **`mqb copy --no-resume` explicitly opts out of optional checkpoint state.** Cursor-based
  ClickHouse, SQL, MongoDB CDC, and object-store sources skip resume configuration, warnings,
  and errors when a full copy is intentional. It conflicts with `--resume` and does not alter
  native queue offsets.

- **`full-dynamic` links the librdkafka you already have.** `full` is unchanged: it compiles
  librdkafka from bundled sources and needs nothing installed. `full-dynamic` adds
  `link-dynamic`, which links the shared library found via pkg-config — what a conda-forge
  recipe or a distro package wants, so the library stays patchable. The two are purely
  additive; enabling both gives you the dynamic one.

- **An opt-in agent bus in the MCP server, and `mqb agent-listen` for clients that have
  none.** `mqb mcp --agent-bus` offers two extra tools; without the flag neither is
  registered and `server_info` reports no bus, so a client that never asked for agent
  messaging does not see it. `mqb mcp install --agent-bus` bakes the flag into the
  registered command. With the bus on, `agent_listen` opens this server's inbox under
  `~/.mqb-agents` (or `$MQB_AGENTS_DIR`) so other agents on the machine can send to it, or
  over a broker when given a connector; `agent_send` delivers to a named inbox;
  `server_info` reports who is listening here and which peers have one. One inbox per
  server — calling `agent_listen` twice is an error. `mqb agent-listen <NAME>` holds the
  same inbox open from the command line and needs no flag, so an agent with no MCP client
  can join with one command.

- **A `.justfile` covering the build, lint, test and packaging tasks**, with
  `just check-native-deps` to diagnose the native prerequisites. When it finds librdkafka
  missing it searches where `pixi global install` and `conda install` actually put it —
  `~/.pixi/envs/*`, `$CONDA_PREFIX`, the in-project `.pixi/envs/*`, `build/conan`, and both
  Homebrew prefixes — because those expose binaries, not libraries, so "MISSING" usually
  means "installed, but pkg-config cannot see it". It then leads with the export that fixes
  it rather than a list of packages to install, and prints where pkg-config is looking,
  distinguishing `PKG_CONFIG_LIBDIR` from `PKG_CONFIG_PATH`. Every failure carries
  remediation, and each leads with `just build-static` — wanting `full-dynamic` is a
  packaging requirement, so someone who just wants a working build is told the shorter way
  out first.

- **A CSV → DuckDB comparison in the ETL benchmark harness**, alongside the existing
  baselines. Methodology and reporting rules are in `benches/ETL_BENCHMARKS.md`.

### Fixed

- **ClickHouse URL credentials now behave as advertised.** HTTP clients read percent-decoded
  `user:password@` credentials from the endpoint URL, while explicit `username` / `password`
  fields still take precedence, and strip userinfo from the request URL.

- **`--features kafka` alone has gzip again.** The dependency sets `default-features = false`
  to stop libz-sys probing for a *system* zlib — that probe emits `-L /usr/lib64`, which on a
  conda toolchain shadows the sysroot's libc and breaks the link — but re-adding only `tokio`
  dropped zlib, which then came back solely through the static linkage feature. So anyone
  building with `--features kafka` on its own lost gzip-compressed topics, silently. Verified
  against librdkafka's generated `config.h` rather than inferred from the feature graph.

- **The IBM MQ rpath is back on the dlopen build.** It had been narrowed to the static build
  on the premise that dlopen never consults the link search path. Half true — `rustc-link-search`
  is build-time only, but the rpath is not: glibc resolves `dlopen("libmqm_r.so")` against the
  calling object's `DT_RPATH` before `LD_LIBRARY_PATH`, `DT_RUNPATH`, `ld.so.cache` and the
  default directories. A stock `/opt/mqm` install with neither `MQB_IBM_MQ_LIB` nor
  `MQ_INSTALLATION_PATH` set had stopped resolving. The static build gets the rpath too.

- **The Python `just` recipes survive a stale `CONDA_PREFIX`.** `pixi global install` exports
  one pointing at an environment with no `bin/python`, and pyo3-ffi picks it over a working
  interpreter on `PATH` without falling through, while maturin refuses outright when
  `$VIRTUAL_ENV` and `$CONDA_PREFIX` are both set — which `uv run` guarantees. `uv` owns this
  project's interpreter, so the recipes now unset `CONDA_PREFIX`.

## 0.4.11

### Changed

- **The Python and Node packages ship third-party licence notices.** Each wheel and npm
  package now carries a `THIRD_PARTY_LICENSES.txt` covering its bundled Rust dependencies,
  and the Node package gained the `LICENSE` file it was missing. Nothing about the code
  changes; this is the attribution the binary distributions always owed.

- **PyPI publishing is its own release job.** It previously rode along with another
  publish step, so a skip upstream could strand the wheels while the rest of a release went
  out. Splitting it lets the PyPI upload succeed or fail on its own.

## 0.4.10

### Added

- **`dir_spool` endpoint — a crash-safe directory FIFO queue.** Each message becomes a
  payload file plus a JSON metadata sidecar, written to a `.tmp` name and renamed into place
  so a reader never observes a partial chunk (`atomic`, on by default). `naming_pattern`
  templates the chunk name from `{seq}` / `{seq:06}` / `{timestamp}` / `{message_id}`, and
  `fsync` chooses how hard a write works to survive power loss. It is the endpoint to reach
  for when the queue has to be a plain directory that another process — or another vendor's
  tool — can read.

  A flat directory is the wrong shape past a few hundred thousand chunks, so `shard_depth`
  and `shard_width` spread them over subdirectories keyed on the leading digits of the
  sequence number: depth 2 / width 3 writes chunk 1 as `000/000/001.bin`, capping every
  directory at 1000 entries. **Both ends must agree on these** — a consumer descends only as
  far as its own depth, so a mismatch reads the spool as permanently empty, and it warns when
  a scan finds subdirectories it is not configured to enter.

  Producer and consumer take their own lock file (`producer_file` / `consumer_file`), and the
  producer's lock doubles as the "producer finished" signal. `emit_done` is three-valued —
  `never`, `success`, `end` — controlling when the `done_file` is written, and `stop_on_done`
  lets a reader end its stream when it sees one. `dir_spool` is **not idempotent**: every
  write consumes a fresh `{seq}`, so a replay creates a new chunk even when the pattern
  contains `{message_id}`. Pair it with downstream deduplication or an idempotent sink.

- **`object_store` reads and writes local directories.** The `fs` backend is now enabled, so
  the same endpoint that talks to S3, GCS and Azure also works against a plain path —
  `file:///var/lib/mqb/incoming` in YAML, or `local-store://` on the CLI, which distinguishes
  it from the single-file `file` connector.

- **Conda packaging for `mq-bridge-app`.** A recipe and a release workflow publish the app
  through conda alongside the existing Homebrew and cargo-binstall paths.

### Security

- **AEAD nonces are now counter-based, not random.** A random 96-bit nonce caps `aes256gcm`
  at the ~2^32 messages of NIST SP 800-38D — under an hour on a busy route, after which a
  repeat leaks the XOR of two plaintexts and can expose the authentication key. Each `Crypto`
  now draws a random prefix once and appends a counter, so nonces are unique for its lifetime
  and the budget is gone. The nonce travels in the envelope verbatim, so the wire format,
  existing at-rest files, and key rotation are all unaffected.

- **`authenticate_metadata` binds metadata to the ciphertext.** Listed metadata keys stay in
  the clear but are folded into the AEAD tag, so altering, removing or adding one in transit
  fails decryption exactly like a tampered payload — no extra field and no second key, since
  the tag already is the checksum. Such envelopes also cover the cleartext header, and are
  tagged version 2 so version 1 envelopes keep opening unchanged. The default is an empty
  list, which is byte-identical to previous releases. Both sides must configure the same
  list; the at-rest `encryption` fields of `file` / `object_store` reject it, since there is
  no per-message metadata at that layer.

### Fixed

- **A Kafka drain no longer loses its tail.** `enable.partition.eof` is now set, and the
  consumer tracks the end-of-partition offset each partition reports. A drain finishes when
  every partition has actually delivered up to its high watermark, rather than when a batch
  happens to come back empty — a buffer still in flight inside librdkafka or the prefetch
  task used to read as "nothing left" and silently truncate the run.

- **A route that fails to start reports the real cause.** The recorded cause is now read
  *before* the task is aborted. Aborting drops the `OutcomeGuard`, which overwrites the cause
  with its panicked-or-aborted fallback as soon as the task is next polled; under load that
  landed first, so an actionable error — an unusable filter expression, say — was replaced by
  a generic one.

- **Five pieces of process-wide state are now reclaimed.** The event store dropped timed-out
  subscribers from its ack math but kept them in the map, so ephemeral subscribers — which
  use a fresh id per instance — grew it with churn. A `stream_buffer` partition created by
  the publish path for a correlation id whose reader never arrived was only ever removed by a
  consumer's shutdown, holding its buffered batches until the process exited; the new
  `idle_ttl_secs` discards those, never one with a consumer attached. The cookie jar had no
  expiry at all, so a server rotating cookie names grew it without bound; `Max-Age=0` now
  deletes, and `max_cookies` (default 256) caps it. The checkpoint path-lock map is pruned
  like the file one already was.

- **A cancelled memory request-reply no longer wedges its correlation id.** The waiter was
  removed on every error path but not when the `send()` future itself was dropped, as route
  shutdown or an outer timeout does. Since duplicate registrations are rejected, a
  caller-supplied correlation id was then unusable for the life of the process. Cleanup is
  now an RAII guard, so it covers cancellation too.

### Changed

- **Filter and `switch` expressions infer the numeric cast.** Comparing a text-typed field
  against a numeric literal now reads it as a number, so `meta.retry_count > 3` and
  `amount >= 50` work on metadata, CSV, and a SQL source's `numeric`/timestamp columns without
  `number()`. The literal is what decides, so `zip == "01234"` still compares as text. `number()`
  is unchanged and stays required where no literal names the intent (`meta.a > meta.b`,
  `amount > 100 * 2`); text that is not a number still fails with the hint that names the field.
  A side effect is that `meta.retries == 3` now matches at all — it previously compared a string
  against a number on the fast path and could never be true.

- **`zen-expression` upgraded from 0.55 to 2.0.** This is the engine behind `filter` and
  `switch` expressions. Expressions that worked before are expected to keep working; the
  numeric-cast inference above is the behaviour change worth re-reading a config for.

- **Less allocation on hot paths.** The metrics middleware resolved its counter and histogram
  from the registry — allocating both label strings — on every message; the handles are now
  built once per wrapped endpoint. (Recorders must therefore be installed before routes
  start.) The encryption middleware keeps failure-path plaintexts in a `Vec` rather than
  building a `HashMap` per batch, `retry` moves the batch on its final attempt instead of
  deep-copying metadata for a re-send that cannot happen, and `weak_join` expires groups in
  one pass without cloning keys.

## 0.4.9

### Fixed

- **Completed drain routes no longer retain stale connection failures.** A finite source that
  finishes before its ready signal or recovery timer is processed now reports a healthy,
  successful terminal status. Errors for messages dropped without a DLQ remain visible.

## 0.4.8

### Added

- **Dynamic gRPC sinks.** The descriptor keys now work on a route's `output` too: a unary method
  makes one call per message and returns the reply as its response, a client-streaming method
  streams a batch into one call. Server-streaming and bidirectional methods, and `request`, are
  rejected there. Status codes that mean "never going to succeed" are non-retryable, so such a
  message is dead-lettered instead of replayed.

- **gRPC server reflection, on both sides.** `reflection: true` discovers descriptors from the
  remote server instead of a descriptor file, and server mode hosts reflection v1 and v1alpha,
  so `grpcurl` can introspect an embedded server.

- **Metadata and credentials for dynamic gRPC calls.** `metadata`, `binary_metadata`,
  `bearer_token`, and `api_key`/`api_key_name`, sent on the reflection call as well. They never
  appear in errors or logs, and are startup errors on Bridge and server mode rather than a silent
  unauthenticated connection — authenticate that with TLS client certificates.

- **Separate gRPC deadlines.** `connect_timeout_ms`, `request_timeout_ms`,
  `idle_stream_timeout_ms` (retryable: the route reconnects), and `overall_timeout_ms` (terminal:
  reconnecting would reset the cap). All default to disabled.

- **`descriptor_set_bytes`** passes a compiled gRPC `FileDescriptorSet` straight from embedded
  Rust callers, with no temporary file.

- **Provenance on dynamic gRPC responses.** A deterministic id per response, plus `grpc.service`,
  `grpc.method`, `grpc.response_index`, and `grpc.ack_guarantee=none` metadata.

- **[docs/GRPC.md](docs/GRPC.md).** The full gRPC guide, including why a generic
  descriptor-driven server is intentionally not implemented. The Bridge contract moved to
  `src/endpoints/grpc/proto/mqbridge/bridge.proto`, unchanged on the wire, and CI now checks a
  generated Python client against server mode.

### Changed

- **Adding the dedicated gRPC deadline fields is a breaking Rust API change for exhaustive
  `GrpcConfig` struct literals.** Downstream Rust callers must specify the new fields or use
  `..Default::default()` / `GrpcConfig::new`. A downstream compile fixture now locks the complete
  literal shape so future additions cannot make this break silently.

- **gRPC `bearer_token` and `api_key` now require an `https://` endpoint.** A credential sent over
  plaintext h2c is rejected rather than put on the wire in the clear. Deployments that terminated
  TLS at a sidecar and spoke plaintext gRPC to it must point the endpoint at `https://`.

- **The gRPC endpoint's `timeout_ms` and `server_streaming` are deprecated but still accepted.**
  `timeout_ms` stays the fallback for connection and request setup; it no longer bounds a dynamic
  stream, which needs the dedicated keys. RPC shape comes from the descriptor, so a disagreeing
  `server_streaming` warns instead of failing startup.

- **gRPC descriptor keys on an `output` select the dynamic publisher.** They were previously
  ignored there and the Bridge publisher was used.

- **gRPC failures preserve code, message, and trailing metadata** in a `GrpcStatusError`. Its
  `Display`/`Debug` omit trailer values so a peer's credentials cannot leak into logs.

- **Filtering and structural forwarding retain bulk writes where possible.** An input `filter`
  now reads additional full source batches after dropping rows until it refills the requested
  batch size; a naturally short source batch remains a flush boundary so live routes do not
  wait indefinitely. A `request` still performs its request/reply calls individually and
  concurrently, unless its `to` endpoint requires ordered publishing; ordered requests run one
  at a time. Results are restored to input order and responses plus error fallbacks are sent to
  `forward_to` in one `send_batch` call. Batch-capable destinations such as MongoDB can
  therefore continue using `insert_many` through both paths.

- **Buffered concurrent routes warn that destination order is not guaranteed.** Buffering
  preserves order within each batch, but with route `concurrency > 1` separate destination
  writes may complete out of source order. Route validation now recommends `concurrency: 1`
  when destination order matters.

## 0.4.7

### Changed

- **The startup failure message distinguishes its two causes.** A route that never became ready
  reports `failed to start: did not become ready within {n}ms`; a route whose task ended before
  signalling ready reports `failed to start: ended before it signalled ready (outcome: ...)`.
  The second case returns immediately and never involved the timeout, so reporting it as one
  sent the reader looking for a stall that never happened. Both now carry the cause the
  reconnect loop recorded, which the old message dropped. Code matching on the old
  `failed to start within {n}ms or encountered an error` text needs updating; the substring
  `failed to start` is unchanged.

### Fixed

- **A route that ran to completion is no longer reported as one that failed to start.** The run
  task signals ready before its consume loop, so a drain over a small source can reach its
  terminal while that signal is still buffered — leaving the reconnect loop's `select!` with two
  ready branches and free to take the terminal one, dropping the startup channel unread.
  `Route::run()` then returned an error for a drain that had already written its output, and
  `mqb copy --drain` exited non-zero on a successful copy. Both terminal arms now forward a
  ready signal that was already emitted.

- **A completed route reports the messages it dropped even after an earlier reconnect failure.**
  The drop report was suppressed whenever `EndpointStatus::error` was already set, including by a
  transient failure the route recovered from. Only a `Failed` route's cause now outranks it.

- **A plugin endpoint that rejects its config no longer reconnects forever.** `create_consumer`
  and `create_publisher` flattened the plugin's status into a bare message, and the reconnect
  loop decides by downcasting to `ConsumerError`/`PublisherError` — so every failure to open
  looked like a connection fault worth retrying. A plugin answering `MQB_ERR_INVALID_CONFIG`,
  `MQB_ERR_UNSUPPORTED`, `MQB_ERR_PERMANENT` or `MQB_ERR_PANIC` now stops the route with that
  cause; `MQB_ERR_CONNECTION` and `MQB_ERR_RETRYABLE` still get the reconnect loop.

## 0.4.6

### Added

- **`filter` middleware.** Keeps only the messages matching an expression and drops the rest,
  on the input or the output: `- filter: "amount > 100"`. Payload fields are read by bare name
  (`amount`, `order.status`), metadata under `meta.` and always as text, so a numeric comparison
  needs a cast (`number(meta.http_status_code) >= 400`); `&&`/`||` and `and`/`or` both work. A
  metadata-only expression never parses the payload. **Prefer the input** — a filter there drops
  the message before the rest of the route touches it and acks it at the source. Requires the
  new `filter` feature (it pulls the `zen-expression` engine), which is part of `middleware` and
  `full` but **not** of `portable`.

- **Predicate mode for `switch`.** `when: [{ if, to }, ...]` routes on the same expression
  language, first match wins, so overlapping thresholds are safe to write and a payload-derived
  key no longer has to be promoted into metadata first. A `switch` uses exactly one of `when` or
  `metadata_key`/`cases`; naming both or neither is a startup error, as is a `when` list in a
  build without the `filter` feature. Value lookup stays the cheaper mode when the key is
  already in metadata.

- **`expression` on `transform`.** A Zen expression producing the output document, applied after
  `mapping` and before `schema` — for values that have to be calculated rather than copied.
  Needs the `zen` feature.

- **A `fanout` can reply.** If one branch produces a response — a `response` or `static` leg, or
  a `request` whose `forward_to` replies — that response goes back to the caller, so a
  request/reply input can fan a message out and still answer. Only one branch may answer: if
  several do, the first in list order wins, and the route warns once rather than on every
  message. A branch that *fails* nacks the whole fan-out, so the caller gets a `500` rather than
  an answer that hides a lost message; opt out per branch with a `request` whose `forward_to`
  does not reply, or a `dlq` on a plain branch.

- **`pass_through_status` on the `http` endpoint.** On a **publisher**, a non-2xx response
  becomes response data instead of a publisher error, so a route can branch on
  `http_status_code` with a `switch` rather than treating every 404 as a failed send. Transport
  failures and unreadable responses are still errors. On a **consumer**, once every output sink
  opts in, a transient sink failure answers the request with `502` instead of stopping and
  reconnecting a non-streaming request/reply route. Composite outputs such as `fanout` need the
  flag on every leaf sink — a mixed output keeps the normal stop-and-reconnect policy — and
  streamable HTTP inputs keep their protocol-specific error frames.

### Changed

- **A middleware that empties a batch no longer acknowledges ahead of the route.** `filter` and
  `deduplication` can filter a batch down to nothing, and acking that straight away jumps ahead
  of batches the route is still writing on a source with cumulative acks — the ordered sequencer
  only sees the commits `receive_batch` returns, so a crash in that window lost them. On those
  sources the emptied batch's commit is now held and runs from inside the next retained batch's
  commit, which the sequencer does order.

- **An `object_store` sink on `name_by: auto` switches to `write_time` names when a row-dropping
  middleware is on the route.** A source-range name covers one *contiguous* run of positions, so
  a batch with holes punched in it would be written as one object per surviving run — a filter
  keeping 80% of rows turns one upload into roughly a hundred. The route logs one line at
  startup saying it made the switch. This covers `filter`, `deduplication`, `weak_join`,
  `transform` with `on_error: reject`, and a `switch` in `when` mode with no `default`. Set
  `name_by: source_position` explicitly to keep replay-safe names and accept the fragmentation.

- **`filter` expressions and a `switch`'s `when` cases are compiled when the config is loaded.**
  An invalid expression is now a startup error naming the expression, instead of a per-message
  failure that only surfaces once traffic arrives.

### Fixed

- **`switch` forwards connect and disconnect hooks to its destinations**, `cases` and `default`
  alike, and one failing teardown no longer skips the rest.

- **A failed `request` whose `forward_to` answers the caller surfaces the error** instead of
  echoing the original message back as a success. The route then nacks (HTTP `500`) and a
  `retry` or `dlq` on the endpoint sees the failure as usual. Forwarding to a plain sink still
  acks, so routing a status with a `switch` is unchanged.

- **Concurrent MongoDB consumers no longer claim documents out from under each other.** Two
  consumers polling within the same second write the same `locked_until`, which is all the claim
  query had to work with, so one poll could read back documents another had just taken. Each
  claim now carries a unique `claim_token`, and the read-back, unlock, ack and delete are all
  scoped to it — an expired lease that was re-claimed elsewhere is no longer deleted from under
  its new owner.

## 0.4.5

No library changes: CI workflow timeouts and a version bump.

## 0.4.4

### Breaking

- **`idempotency` on the `file` and `object_store` sinks is replaced by `name_by`.** The old
  field described a consequence rather than the thing it set. What it actually chooses is how
  written objects and parts are *named*, and everything else — sortability, replay dedup,
  whether `date_partition` applies, how errors are reported — follows from that name:

  | `name_by` | Name | Consequence |
  | --- | --- | --- |
  | `write_time` | `<uuidv7>.<ext>`, optionally under `YYYY/MM/DD/` | unique per write, sorts by write order |
  | `source_position` | `part-<topic>-<partition>-<start>-<end>.<ext>`, zero-padded, flat | repeats exactly on a replay, sorts by source order |
  | `auto` (new default) | `source_position` where the input carries a replay position, else `write_time` | see below |

  `idempotency: true|false` is still read and still means
  `name_by: source_position|write_time`, so v0.4.x configs keep loading. An explicit `name_by`
  wins over it.

- **An `object_store` sink now defaults to `source_position` naming over a replayable input**
  (Kafka, Postgres CDC, a SQL cursor, a MongoDB change stream, or a file). Key order is the
  only order a bucket has, so this is what makes `mqb copy orders.csv s3://…` come back in
  source order at any `concurrency` without configuring anything — and it is what removed the
  `concurrency > 1` warning from that route. Three consequences to know about:
  - **A re-run into the same prefix writes nothing — where the source repeats its
    positions.** The names repeat, and a repeat is a no-op. That covers a re-read of the same
    file, Kafka offsets, a SQL cursor and a CDC stream. A file source in `subscribe` or
    `group_subscribe` mode is the exception: it stamps a per-run epoch, so its names stay
    distinct across runs and a re-run writes a second copy. Where the no-op does apply it is a
    change of behaviour — the same command used to append a second copy under fresh uuid
    names. Use a fresh prefix, or `name_by: write_time`, if you want the old behaviour. The
    no-op also needs the prefix listing to succeed: a replay whose batches fall on different
    boundaries names different objects, so where the listing is denied the sink can only catch
    a repeat that lands on the exact same name and the rest is written twice.
  - **`date_partition` does not apply** under `source_position`; parts are written flat.
  - **Do not mix the two families in one prefix.** uuid names and `part-…` names do not sort
    correctly against each other. A prefix written by an older version keeps working on its
    own; point the upgraded route at a new prefix if a reader depends on listing order.

- **The `file` sink stays on `write_time` under `auto`** and must be told
  `name_by: source_position` explicitly. There, positional naming turns `path` from a file
  into a *directory* of part files — a change of structure, not of name, and not something to
  derive on the operator's behalf.

- `object_store` `date_partition` is now `Option<bool>` (unset = on, and only for
  `write_time`). Side effect: the "`date_partition` is a publisher-only option" warning used
  to fire for *every* `object_store` consumer, because the field defaulted to `true` and the
  check could not tell that from an explicit setting. It now fires only when the field was
  actually set.

### Changed

- **The `object_store` sink lists its prefix only on the `source_position` write path**, and
  only once per publisher, immediately before its first write rather than when it opens. A
  `write_time` sink never lists at all; a `source_position` restart into a populated prefix
  pays for exactly one `LIST` and then skips the rest of the replay without re-encoding or
  re-uploading. The listing cannot be deferred any further than this: `PutMode::Create` only
  catches a repeat that lands on the same object name, so a replay whose batches fall on
  different boundaries collides with nothing and would otherwise write every record a second
  time under overlapping names. A listing that fails is retried on the next batch, unless it
  failed for a reason retrying cannot clear (a denied `ListObjects`), in which case the sink
  warns once and falls back to same-name-only deduplication.
- **The `concurrency > 1` warning now fires only for a `write_time` name**, which is the only
  case where write order is not source order — under `auto` over a replayable input that is
  now nobody. It names `name_by: source_position` where the input carries a replay position
  and `concurrency: 1` otherwise, rather than pointing at a setting that would fail on an
  input with no position.
- The `source_position` write path reports `SentBatch::Partial` like the ordinary path does.
  A record that cannot be encoded splits the run instead of failing the whole batch: the
  offsets around it are written under names covering exactly what went in, and the bad record
  goes to the DLQ. (Encode failures are unreachable in practice today; this removes an
  asymmetry rather than fixing an observed bug.)

### Fixed

- A failed prefix listing no longer fails an `object_store` batch. The error was propagated as
  non-retryable, which dropped a replay's batch on a bucket that denies `ListObjects`, or on a
  transient listing hiccup. It is now logged and the sink degrades to same-name-only
  deduplication: a transient failure is retried on the next batch, while a denied `ListObjects`
  is latched after one warning and not retried.

- A route rejected for `name_by: source_position` over an input that carries no replay position
  no longer leaves a directory behind at a `file` sink's `path`. The publisher opens before the
  consumer, and the part-file sink creates its directory as it opens, so the rejected route used
  to turn the operator's output *file* into an empty directory — after which a corrected run
  failed on the leftover. The requirement is now checked before any sink opens.

## 0.4.0

### Breaking

- **Changed defaults.** Four defaults were chosen for safety or speed rather than history.
  Set the field explicitly to keep the old behaviour:
  - `batch_size` is **512** instead of 1. Batches fill opportunistically — the consumer waits
    for one message and takes whatever else is already there — so this raises throughput
    without adding idle latency. It does widen the blast radius of a failed batch, and
    nothing caps a batch by bytes, so lower it on routes carrying large payloads.
  - MongoDB `consume` defaults to **`capture_all`** instead of `consumer`. The old default
    claimed, re-fetched and **deleted** each document, so pointing a route at a collection to
    read it destroyed it — and it only ever worked on collections written by the mq-bridge
    MongoDB publisher. `capture_all` is non-destructive, reads arbitrary collections, and is
    ~5x faster. On a replica set it snapshots, then follows the change stream; a one-shot
    `exit_on_empty` / `--drain` job finishes once that stream goes quiet.
    **`capture_all` and `capture_new` now require a replica set** (a single-node one is enough)
    and refuse to start without one. `capture_all` used to fall back to paging `_id` forward on
    a standalone `mongod`; that reader only ever matches ids above its high-water mark, so any
    document a concurrent writer commits below it was dropped — silently, with no error and no
    gap in the delivery count. On a standalone server use the new `consume: snapshot`, or
    `consume: consumer` for a work queue.
  - MongoDB `consume: subscriber` and the `MongoDbSubscriber` type are **removed**. It polled
    `seq > last_seq` and advanced the watermark to the highest seq it saw, so a batch whose seq
    block was reserved first but committed second was skipped for good — the same silent loss as
    above, and present on a replica set too. Once a replica set is required it is also redundant:
    `consume: capture_new` without a `cursor_id` is ephemeral fan-out from now on, and reads
    arbitrary collections rather than only the bridge's own wrapped documents. The deprecated
    `change_stream: true` boolean now resolves to `capture_new` instead of `subscriber`.
  - ZeroMQ `format` defaults to **`raw_framed`** instead of `json`: binary-safe payloads with
    a JSON metadata frame in front, so headers still travel. This is a wire-format change —
    a 0.4 peer and a 0.3 peer no longer interoperate on the same socket unless one sets
    `format: json`.
  - ZeroMQ `backend` defaults to **`try_omq`**, which uses the faster omq backend when the
    `zeromq-omq` feature is compiled in and falls back to `zmq` otherwise. Naming `omq` or
    `zmq` explicitly still makes that backend a hard requirement.
- `extensions::register_endpoint_factory` and `register_middleware_factory` return
  `anyhow::Result<()>` instead of `()`, and registering a name that is already taken is now an
  error instead of silently replacing the previous factory. A duplicate name meant one of the
  two registrations was quietly ignored, which is impossible to diagnose from a route that then
  behaves like the wrong endpoint. Existing callers add `?` or `.unwrap()`; anything that relied
  on re-registering the same name must pick distinct names.

### Added

- MongoDB `consume: snapshot` — a one-shot, non-destructive read that pages the collection by
  `_id` and ends the route on drain. It needs no replica set, reads arbitrary collections, and is
  the supported way to read a standalone `mongod` without deleting anything. Its contract is
  deliberately narrow: it delivers what exists when the run starts, and it is **not** a tail.
  `cursor_id` is rejected at startup — resuming above a stored `_id` would skip whatever a
  concurrent writer commits below that mark, and `_id` is assigned client-side before the insert,
  so it does not follow commit order. Incremental reads need commit order, i.e. the oplog, i.e. a
  replica set.
- gRPC consumers can call arbitrary unary and server-streaming services without generated
  Rust clients. Point an endpoint at a compiled protobuf `FileDescriptorSet`, name the
  service and method, and provide the request as JSON; responses are decoded dynamically
  with `prost-reflect` and emitted using protobuf's canonical JSON representation. The
  existing generated `mqbridge.Bridge` protocol remains the default.
- The omq ZeroMQ backend covers **REQ/REP** as well as PUSH/PULL and PUB/SUB, so the whole
  `zeromq` endpoint surface — including request-reply — works on either backend. REQ exchanges
  are serialised and bounded by `request_timeout_ms`, and a timed-out socket is rebuilt rather
  than reused, because ZMTP requires strict send/recv alternation.
- Custom endpoints and middleware can be written in Python and Node.js, not just Rust —
  `register_endpoint` / `register_middleware` in both bindings, with the same batch, ack and
  request-reply semantics as a Rust `CustomEndpointFactory`. See [EXTENDING.md](docs/EXTENDING.md).
- Native endpoint plugins. An endpoint can live in its own crate and package and be loaded
  into any mq-bridge process at runtime — `mq_bridge::plugin::load_endpoint_plugin(path)` in
  Rust, `mq_bridge.load_endpoint_plugin(path)` in Python, `loadEndpointPlugin(path)` in
  Node.js — so a broker's dependencies stay out of curated mq-bridge builds while every
  language runs the same implementation and delivery semantics. The `plugin` feature (part of
  `full` and `portable`) provides the loader; `plugin-sdk` provides the authoring side:
  `export_endpoint_plugin!`, which exports an ordinary `CustomEndpointFactory` through the
  stable C ABI with no handwritten `unsafe`, and a conformance suite to run against the
  endpoint both linked directly and loaded as a plugin. A plugin can provide a
  middleware too (`export_middleware_plugin!`, or `middleware:` alongside an
  endpoint): it returns one entry per message — `None` drops it — while the
  wrapper around the endpoint stays on the host side, so nothing calls back
  across the boundary. See [PLUGINS.md](docs/PLUGINS.md).

### Fixed

- The built-in `mqbridge.Bridge` gRPC transport now commits messages with real ACK/NACK
  RPCs instead of a no-op. Embedded publishers wait for downstream processing to commit
  before receiving an ACK, and unacknowledged subscription messages are retained in memory
  and redelivered to the same `consumer_id`. This provides at-least-once delivery while the
  server process is running; durable restart recovery and exactly-once processing still
  require persistent state or downstream deduplication by message ID. Arbitrary dynamic
  services retain the delivery semantics of their own API because protobuf descriptors do
  not define a generic acknowledgement operation.
  Retention is capped (1024 messages per subscriber, 64 subscribers per route, oldest
  evicted first) so a consumer that never acknowledges cannot grow the server without bound.
  `consumer_id` defaults to a fresh id per consumer rather than to the topic, so competing
  consumers on one topic no longer share a retention set; set it explicitly to be
  redelivered unacknowledged messages after a reconnect.
- A **non-retryable handler failure no longer discards the rest of its batch**. The default
  `Handler::handle_many` aborted the remaining messages after any failure; for retryable and
  connection errors that is right (the batch is nacked and redelivered together), but a
  non-retryable message is dropped and never redelivered, so every healthy message behind it
  was silently lost. How many depended purely on `batch_size` — at the old default of 1 the
  collateral was zero, which is why this went unnoticed. The behaviour now matches what
  `CommandPublisher::send_batch` already documented and tested.
- ZeroMQ REQ/REP with `format: raw` or `raw_framed` decoded the reply using that format, but the
  REP side always answers with a JSON array of canonical messages, so the caller got one message
  whose payload was the JSON text instead of the decoded replies. Both backends now decode replies
  as JSON. This was invisible while `json` was the default format.

## 0.3.10


### Changed

- DLQ and output middleware now run around the publish step, not inside the handler, so a
  handler failure is no longer retried by the output chain. The tradeoff: a handler failure
  now skips the output middleware entirely, so `dlq` on the output endpoint cannot capture
  it — only publish failures reach the DLQ. Put a `dlq` on the input endpoint to catch
  handler failures.
- Errors carry their full cause chain instead of only the outermost context.
- `deduplication` on an **output** endpoint is now a startup error instead of a warning and a
  silent no-op. Move it to the route's input endpoint.
- `limiter` paces a single `send_batch` by its own message count, so one large batch is no
  longer a free burst. Sustained throughput is unchanged.
- A `message_id` that is neither a UUID nor a `u128` is hashed to a stable id rather than
  making the whole JSON envelope unparseable.

### Performance

- **Kafka consumer**: a long-lived prefetch task reads librdkafka continuously into a bounded
  channel, instead of rebuilding the stream inside every `receive_batch`. librdkafka only keeps
  requesting records while its queue is drained, so every pause the pipeline took — a transform,
  a slow sink — was also a pause in fetching, and the fetch rate collapsed to well under what the
  broker could serve. Batch offsets are also recorded once per partition rather than once per
  message, which was O(n²) in the batch and allocated two `CString`s per record.
  Kafka → transform → file: **192,854 → 824,983 rows/s** on the 1M-row, four-partition
  benchmark, from 0.35x to 1.51x Arroyo on identical output. A 16,384-message passthrough
  batch went from 11.5s to 2.2s, and from 10.4s to 0.9s of CPU.
- **Postgres / sqlx**: `test_before_acquire(false)` on the pool, zero-copy row encoding via
  a prebuilt `JsonRowSchema`, and prebuilt first/next page queries on the cursor path.
- **Command handler**: `send_batch` no longer loops per-message `send()` (≈8x on batched routes).
- **File**: single-pass byte-array decode, faster CSV writes, compression sniffing.
- **Deduplication**: the two-phase reserve/commit no longer writes to the store twice per
  message. Reservations are held in memory — sled takes an exclusive file lock on its directory,
  so a claim only ever has to be visible to this process — leaving one write per message, on
  commit.

### Fixed

- `insert_query` batch inserts dropped anything but a bare token from the `VALUES` tuple, so
  `decode(${payload:x}, 'base64')` and casts were silently discarded — a binary (`bytea`)
  column could not be written. The batch path now keeps the user's SQL and falls back to
  iterative inserts when the tuple contains an expression.
- A payload string containing an embedded NUL byte was dropped by the driver and stored as
  SQL `NULL` while the route reported success. It is now rejected as non-retryable.
- Database errors were rendered twice, because `sqlx` errors already display their own
  source. Cause chains now skip a link an earlier one already contains.
- `cookie_jar`'s `inject_metadata` resolved only a bare stored name, so the namespaced
  `cookie.<name>` / `value.<name>` spelling that `export_metadata_prefix` reports back
  injected nothing. Both spellings now work.
- MQTT publishes are confirmed by PUBACK/PUBCOMP and guarded against session resets, which
  took chaos-test message loss to zero.
- Postgres CDC advances its replication slot durably on shutdown instead of leaving the
  feedback unflushed.
- `deduplication` could silently drop a message after a crash. The reservation was written to
  the store *before* the message was processed, so a redelivery arriving within the 5s pending
  TTL was classified as a duplicate and acked — without ever having been written to the sink.
  Reservations are now in-memory and die with the process, so the redelivery is reprocessed.
- A Kafka record with no value — a tombstone, which is ordinary traffic on a compacted topic —
  failed the whole batch. Its offset was never committed, so the route reconnected onto the same
  record forever: one tombstone wedged the consumer permanently, and a compacted topic could not
  be consumed at all. Tombstones now arrive as an empty payload flagged `mqb.kafka.tombstone`.
- `--drain` on a Kafka source could report success having copied only part of a topic, or none
  of it. An idle wait was taken to mean "source exhausted", but an idle channel means nothing on
  its own: before the first fetch lands, or in an ordinary gap between fetches, it looks exactly
  the same as the end of the data. The shorter the idle timeout the more went missing — at 1ms a
  1,000,000-row topic landed 0 rows, and the copy still exited successfully. A drain now
  completes only once every assigned partition has reached the offset it held when the drain
  began, and lands all 1,000,000 rows at every idle timeout including 0.
- Drain no longer hangs on an empty source, and reconnect attempts are bounded.
- CSV reader handles quoted newlines; file endpoints fail fast on an unopenable path.
