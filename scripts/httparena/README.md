# HttpArena entries for mq-bridge

Entries for [HttpArena](https://github.com/MDA2AV/HttpArena) (the spiritual
successor to TechEmpower), shaped to drop into a fork of that repo under
`frameworks/`. Each protocol variant is its own framework directory, because
HttpArena models a "framework" as one binary opting into a set of test profiles
via `meta.json`.

## Frameworks in this directory

| Directory                | Language | Port  | Profiles |
|--------------------------|----------|-------|----------|
| `frameworks/mq-bridge/`            | Rust   | 8080-8082 + 8443 | baseline, async, latency-1m, latency-10k, connections-1m, uneven-con, json, limited-conn, json-comp, json-tls, 8gbit, static-tls, async-db, fortunes, baseline-h2, static-h2, baseline-h2c, json-h2c; spec h1, h2 |
| `frameworks/mq-bridge-websocket/`  | Rust   | 8080 | echo-ws, echo-ws-pipeline, echo-ws-limited; spec ws |
| `frameworks/mq-bridge-grpc/`       | Rust   | 8080 + 8443 | unary-grpc, unary-grpc-tls |
| `frameworks/mq-bridge-py/`         | Python | 8080-8082 + 8443 | baseline, latency-1m, latency-10k, connections-1m, uneven-con, limited-conn, json, json-comp, 8gbit, async-db, fortunes, json-tls, baseline-h2, static-tls, static-h2, baseline-h2c, json-h2c, async; spec h1, h2 |

## Endpoint contract (implemented)

A catch-all `http -> response` route dispatches on `http_method` /
`http_path` / `http_query` metadata. `POST /echo` (answered without a handler) and
`/spec/headers` (which forwards every request header) are their own routes on the
same listeners:

| Route                          | Behaviour                                            | Profiles            | Entries |
|--------------------------------|------------------------------------------------------|---------------------|---------|
| `GET  /baseline11?a=&b=`       | `a+b`                                                | baseline            | Rust, Python |
| `POST /baseline11?a=&b=`+body  | `a+b+body`                                           | baseline            | Rust, Python |
| `GET  /baseline2?a=&b=`        | `a+b`                                                | baseline            | Rust, Python |
| `GET  /json/{count}?m=`        | processed dataset JSON, `total = price*quantity*m`   | json-comp / json-tls / json-h2c | Rust, Python |
| `POST /json?k=`+JSON           | the document, every array reversed and rotated by `k` | json               | Rust, Python |
| `POST /echo`+body              | the request body, unchanged                          | 8gbit               | Rust, Python |
| `GET  /delay/{ms}`             | `ms`, after waiting `ms` ms                          | async               | Rust, Python |
| `GET  /async-db?min=&max=&limit=` | Postgres `items` rows as JSON                     | async-db            | Rust, Python |
| `GET  /fortunes`               | rendered HTML table                                  | fortunes            | Rust, Python |
| `GET  /static/{file}`          | file from `/data/static` via `StaticFiles`           | static-tls / static-h2 | Rust, Python |
| `/spec`, `/spec/headers`       | the compliance contract: echo, `HEAD`, `OPTIONS`, header echo | spec h1 / h2 | Rust, Python |

Harness inputs: dataset from `/data/dataset.json` (`DATASET_PATH`), static assets
from `/data/static` (`STATIC_DIR`), Postgres from `DATABASE_URL`. A missing DB is
non-fatal — `/async-db` returns `{"items":[],"count":0}` so the cleartext
profiles still run.

## How it works

- **HTTP/1.1 and h2c on one port.** mq-bridge's default HTTP server uses
  hyper-util's `AutoBuilder`, which negotiates HTTP/1.1 **and** HTTP/2
  prior-knowledge (h2c) on the same plaintext port. The `mq-bridge` entry
  serves every listener from one process with the same handler.
- **HTTP/2 over TLS (`baseline-h2`, `static-h2`).** The library advertises ALPN
  `h2` on the TLS listener, so conformant clients negotiate HTTP/2; the TLS route
  reads its cert/key from `/certs/server.crt` + `/certs/server.key` (overridable
  via `TLS_CERT` / `TLS_KEY`) and is skipped when the certs are absent, so a local
  plaintext-only run still works. Uses the `aws-lc-rs` crypto provider.
- **json-comp via response compression.** Setting `compression_enabled: true` (with a
  256-byte threshold) makes the server gzip bodies when the client advertises
  `Accept-Encoding: gzip`, identity otherwise — so the one `/json` handler serves
  both `json` and `json-comp`.
- **echo-ws via `websocket -> response`.** mq-bridge's WebSocket consumer turns
  each inbound frame into a message tagged with `ws_message_type` (text/binary);
  the handler returns it unchanged and the Response output replies on the same
  socket, preserving frame type.
- **gRPC without generated service code.** `build.rs` compiles `benchmark.proto` to a
  descriptor set; the library decodes each call to proto3 JSON and encodes the reply.
- **async-db without the sqlx *endpoint*.** mq-bridge's `sqlx` endpoint models a
  table as a message queue (publisher `INSERT`, consumer polling `SELECT`), which
  has no per-request parameter or request↔reply correlation. So the handler owns
  a pool directly (`sqlx::PgPool`, Rust entry), running
  `SELECT ... FROM items WHERE price BETWEEN $1 AND $2 LIMIT $3`.
- **Off-GIL (Python).** All HTTP framing and the inline response stay in Rust;
  the Python handler runs only the per-request dispatch and JSON assembly.

## Caveats — what is *not* reachable on the stock library

These profiles are intentionally **not** included, because the library cannot
serve them faithfully without further work:

- **HTTP/3 / QUIC.** No `quinn`/`h3` transport in the library; HTTP/3 would need a
  new UDP/QUIC listener, not a config change.

> **HTTP/2 over TLS is now supported.** Earlier revisions of these entries
> excluded it because `create_rustls_server_config` did not set
> `alpn_protocols`. The library now advertises ALPN `h2` on the TLS listener, so
> the core entry covers `baseline-h2` / `static-h2` on 8443 directly — no separate
> `mq-bridge-tls` framework needed.

## Layout

```text
scripts/httparena/frameworks/
  mq-bridge/           Cargo.toml  Dockerfile  meta.json  src/main.rs   # core: 8080 (H/1.1 + h2c) + 8443 (h2 over TLS)
  mq-bridge-websocket/ Cargo.toml  Dockerfile  meta.json  src/main.rs   # echo-ws on 8080
  mq-bridge-grpc/      Cargo.toml  Dockerfile  meta.json  src/main.rs  build.rs  proto/   # 8080 (h2c) + 8443 (TLS)
  mq-bridge-py/        Dockerfile  meta.json  requirements.txt  server.py   # Python core on 8080
```

## Submitting upstream

1. Pin the version: the Rust entries pin tag `v2.1.0` of this repo in `Cargo.toml` and
   `Cargo.lock`, the Python entry pins `mq-bridge==2.1.0` in `requirements.txt` —
   bump to the release you want to benchmark.
2. HttpArena is the source of truth once an entry is merged there: maintainers
   edit `meta.json` (e.g. retiring profiles), and entries get reworked in PRs on
   that repo. Copy the arena's `frameworks/<name>/` back here before changing an
   entry, or the two copies drift and later changes do not apply. The only intended
   difference is the `[workspace]` table in each Rust `Cargo.toml` here: leave it out
   in the arena.
3. Fork `MDA2AV/HttpArena` and copy each `scripts/httparena/frameworks/<name>/`
   into the fork's `frameworks/<name>/`.
4. On the PR, validate and benchmark per framework:
   `/validate -f mq-bridge`, `/benchmark -f mq-bridge` (repeat for `-grpc`,
   `-websocket`, `-py`).
