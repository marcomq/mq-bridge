//! HttpArena entry for mq-bridge (Rust).
//!
//! One catch-all `http -> response` route per listener, dispatching on the
//! request's `http_method` / `http_path` / `http_query` metadata and replying
//! through mq-bridge's inline-response fast path. `/echo` is its own route on the
//! same listener, answered without a handler; `/spec/headers` is its own route
//! because it needs every request header, not only `accept-encoding`.
//!
//! | Endpoint | Reply | Profiles |
//! |---|---|---|
//! | `GET  /delay/{ms}`              | `ms`, after `ms` ms   | async |
//! | `GET  /baseline11?a=&b=`        | `a+b`                 | baseline |
//! | `POST /baseline11?a=&b=` + body | `a+b+body`            | baseline |
//! | `GET  /baseline2?a=&b=`         | `a+b`                 | baseline-h2, baseline-h2c |
//! | `GET  /json/{count}?m=`         | processed dataset     | json-comp, json-tls, json-h2c |
//! | `POST /json?k=` + JSON          | the document, arrays reordered | json |
//! | `POST /echo` + body             | the body, unchanged   | 8gbit |
//! | `GET  /async-db?min=&max=&limit=` | `items` rows        | async-db |
//! | `GET  /static/{file}`           | file from `StaticFiles` | static-tls, static-h2 |
//! | `GET  /fortunes`                | rendered HTML table   | fortunes |
//! | `/spec`, `/spec/headers`        | compliance contract   | spec h1, h2 |
//!
//! Listeners: 8080 HTTP/1.1 + h2c (auto), 8082 h2c-only, 8443 h2-over-TLS,
//! 8081 HTTP/1.1-over-TLS. TLS ports bind only when certs are mounted.
//!
//! Harness inputs: `DATASET_PATH`, `STATIC_DIR`, `DATABASE_URL`,
//! `DATABASE_MAX_CONN`. A missing database is non-fatal — the DB-backed
//! endpoints degrade rather than blocking the cleartext profiles.

use askama::Template;
use bytes::Bytes;
use mq_bridge::endpoints::http::{
    HttpRequestExt, StaticFiles, HTTP_STATUS_CODE, SENSITIVE_HEADER_METADATA_PREFIX,
};
use mq_bridge::models::{
    Endpoint, EndpointType, HttpConfig, HttpServerProtocol, MetadataMiddleware, Middleware,
    TlsConfig,
};
use mq_bridge::sqlx::postgres::{PgPoolOptions, PgRow};
use mq_bridge::sqlx::types::Json;
use mq_bridge::sqlx::{self, PgPool, Row};
use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const SERVER: &str = "mq-bridge";

// ---------- models ----------

#[derive(Deserialize)]
struct Rating {
    score: i64,
    count: i64,
}

#[derive(Deserialize)]
struct DatasetItem {
    id: i64,
    name: String,
    category: String,
    price: i64,
    quantity: i64,
    active: bool,
    tags: Vec<String>,
    rating: Rating,
}

#[derive(Serialize)]
struct RatingOut {
    score: i64,
    count: i64,
}

#[derive(Serialize)]
struct ProcessedItem<'a> {
    id: i64,
    name: &'a str,
    category: &'a str,
    price: i64,
    quantity: i64,
    active: bool,
    tags: &'a [String],
    rating: RatingOut,
    total: i64,
}

#[derive(Serialize)]
struct JsonResponse<'a> {
    items: Vec<ProcessedItem<'a>>,
    count: usize,
}

/// One `items` row, borrowed from the sqlx row buffer for the duration of the
/// response, in the item shape `/async-db` specifies.
#[derive(Serialize)]
struct DbItem<'a> {
    id: i32,
    name: &'a str,
    category: &'a str,
    price: i32,
    quantity: i32,
    active: bool,
    tags: &'a RawValue,
    rating: RatingOut,
}

#[derive(Serialize)]
struct DbResponse<'a> {
    count: usize,
    items: Vec<DbItem<'a>>,
}

struct AppState {
    dataset: Vec<DatasetItem>,
    static_files: StaticFiles,
    pool: Option<PgPool>,
}

fn load_dataset() -> Vec<DatasetItem> {
    let path = std::env::var("DATASET_PATH").unwrap_or_else(|_| "/data/dataset.json".to_string());
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

// ---------- replies ----------

fn reply_bytes(body: Bytes, content_type: &str) -> CanonicalMessage {
    CanonicalMessage::new_bytes(body, None).with_metadata_kv("content-type", content_type)
}

fn text(body: String) -> CanonicalMessage {
    reply_bytes(Bytes::from(body), "text/plain")
}

fn json(body: Vec<u8>) -> CanonicalMessage {
    reply_bytes(Bytes::from(body), "application/json")
}

fn status(code: u16, body: &str) -> CanonicalMessage {
    text(body.to_string()).with_metadata_kv(HTTP_STATUS_CODE, code.to_string())
}

fn unavailable() -> CanonicalMessage {
    status(503, "Service Unavailable")
}

fn not_found() -> CanonicalMessage {
    status(404, "Not Found")
}

// ---------- json profile ----------

/// Serialized fresh per request — no response caching. The library compresses
/// it per request when the client advertises an encoding (see `make_http`), so
/// `json` and `json-comp` measure real serialization and compression work.
fn serve_json(state: &AppState, count: usize, m: i64) -> CanonicalMessage {
    let count = count.min(state.dataset.len());
    let items: Vec<ProcessedItem> = state.dataset[..count]
        .iter()
        .map(|d| ProcessedItem {
            id: d.id,
            name: &d.name,
            category: &d.category,
            price: d.price,
            quantity: d.quantity,
            active: d.active,
            tags: &d.tags,
            rating: RatingOut {
                score: d.rating.score,
                count: d.rating.count,
            },
            total: d.price * d.quantity * m,
        })
        .collect();
    json(serde_json::to_vec(&JsonResponse { count, items }).unwrap_or_default())
}

/// `POST /json?k=`: every array, at every depth, reversed and then rotated right by `k`.
fn json_round_trip(msg: &CanonicalMessage) -> CanonicalMessage {
    let Ok(mut doc) = serde_json::from_slice::<Value>(&msg.payload) else {
        return status(400, "Bad Request");
    };
    reorder_arrays(&mut doc, msg.query_int("k").unwrap_or(0).max(0) as u64);
    json(serde_json::to_vec(&doc).unwrap_or_default())
}

fn reorder_arrays(value: &mut Value, k: u64) {
    match value {
        Value::Array(items) => {
            items.reverse();
            let len = items.len() as u64;
            if len > 0 {
                items.rotate_right((k % len) as usize);
            }
            items.iter_mut().for_each(|item| reorder_arrays(item, k));
        }
        Value::Object(members) => members.values_mut().for_each(|v| reorder_arrays(v, k)),
        // serde_json reads the integer `-0` as -0.0; whole numbers are always sent as integers.
        Value::Number(n) if n.is_f64() && n.as_f64() == Some(0.0) => *n = 0.into(),
        _ => {}
    }
}

// ---------- compliance (/spec) ----------

const SPEC_ALLOW: &str = "GET, HEAD, POST, OPTIONS";

fn spec(msg: &CanonicalMessage) -> CanonicalMessage {
    match msg.http_method() {
        "GET" | "HEAD" => text("spec ok".to_string()),
        "POST" => reply_bytes(msg.payload.clone(), "application/octet-stream"),
        "OPTIONS" => text(String::new()).with_metadata_kv("Allow", SPEC_ALLOW),
        "PUT" | "DELETE" | "PATCH" | "TRACE" | "CONNECT" => {
            status(405, "Method Not Allowed").with_metadata_kv("Allow", SPEC_ALLOW)
        }
        _ => status(501, "Not Implemented"),
    }
}

/// The request headers, one `Name: Value` per line, without the request line the library adds.
fn spec_headers(msg: &CanonicalMessage) -> CanonicalMessage {
    let mut out = String::new();
    for (key, value) in msg.metadata.iter() {
        let name = match key.strip_prefix(SENSITIVE_HEADER_METADATA_PREFIX) {
            Some(name) => name,
            None if key.starts_with("http_")
                || key.starts_with("tls_")
                || key.starts_with("mqb.") =>
            {
                continue;
            }
            None => key,
        };
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push('\n');
    }
    text(out)
}

// ---------- database ----------

macro_rules! item_cols {
    () => {
        "id, name, category, price, quantity, active, tags, rating_score, rating_count"
    };
}

/// Borrows straight into the serializer: no `serde_json::Value` tree, and
/// `tags` (jsonb) is re-emitted verbatim instead of being parsed into a
/// `Vec<String>` and re-serialized. Positional access skips sqlx's per-field
/// name lookup; every query below selects `item_cols!()` in this order.
fn row_to_item(row: &PgRow) -> DbItem<'_> {
    DbItem {
        id: row.get(0),
        name: row.get(1),
        category: row.get(2),
        price: row.get(3),
        quantity: row.get(4),
        active: row.get(5),
        tags: row.get::<Json<&RawValue>, _>(6).0,
        rating: RatingOut {
            score: row.get::<i32, _>(7) as i64,
            count: row.get::<i32, _>(8) as i64,
        },
    }
}

async fn async_db(state: &AppState, msg: &CanonicalMessage) -> CanonicalMessage {
    const SQL: &str = concat!(
        "SELECT ",
        item_cols!(),
        " FROM items WHERE price BETWEEN $1 AND $2 LIMIT $3"
    );
    const EMPTY: &[u8] = br#"{"items":[],"count":0}"#;

    let Some(pool) = state.pool.as_ref() else {
        return json(EMPTY.to_vec());
    };
    let rows = sqlx::query(SQL)
        .bind(msg.query_int("min").unwrap_or(10) as i32)
        .bind(msg.query_int("max").unwrap_or(50) as i32)
        .bind(msg.query_int("limit").unwrap_or(50).clamp(1, 50))
        .fetch_all(pool)
        .await;
    let Ok(rows) = rows else {
        return json(EMPTY.to_vec());
    };

    let items: Vec<DbItem> = rows.iter().map(row_to_item).collect();
    json(
        serde_json::to_vec(&DbResponse {
            count: items.len(),
            items,
        })
        .unwrap_or_default(),
    )
}

// ---------- fortunes profile ----------

/// Named-entity HTML escaper, selected for `.html` templates by `askama.toml`.
///
/// Askama's built-in escaper emits numeric entities (`&#60;`), but the profile's
/// validator greps the body for the literal `&lt;script&gt;`, so correctly
/// escaped output would still be rejected.
#[derive(Copy, Clone)]
pub struct NamedHtmlEscaper;

impl askama::filters::Escaper for NamedHtmlEscaper {
    fn write_escaped_str<W: std::fmt::Write>(&self, mut dest: W, s: &str) -> std::fmt::Result {
        let mut last = 0;
        for (i, b) in s.bytes().enumerate() {
            let replacement = match b {
                b'<' => "&lt;",
                b'>' => "&gt;",
                b'&' => "&amp;",
                b'"' => "&quot;",
                b'\'' => "&#39;",
                _ => continue,
            };
            dest.write_str(&s[last..i])?;
            dest.write_str(replacement)?;
            last = i + 1;
        }
        dest.write_str(&s[last..])
    }
}

/// Borrowed from the sqlx rows, so rendering 201 rows allocates the page and
/// nothing else. The runtime row's `&'static str` coerces into the same slot.
struct Fortune<'a> {
    id: i32,
    message: &'a str,
}

#[derive(Template)]
#[template(path = "fortunes.html")]
struct FortunesTemplate<'a> {
    fortunes: Vec<Fortune<'a>>,
}

/// Query, append the runtime row in memory, sort by ordinal byte order (never
/// locale-aware — that reorders per runtime), then render per request.
async fn fortunes(state: &AppState) -> CanonicalMessage {
    let Some(pool) = state.pool.as_ref() else {
        return unavailable();
    };
    let Ok(rows) = sqlx::query("SELECT id, message FROM fortune")
        .fetch_all(pool)
        .await
    else {
        return status(500, "Internal Server Error");
    };

    let mut fortunes: Vec<Fortune> = rows
        .iter()
        .map(|row| Fortune {
            id: row.get(0),
            message: row.get(1),
        })
        .collect();
    fortunes.push(Fortune {
        id: 0,
        message: "Additional fortune added at request time.",
    });
    fortunes.sort_by(|a, b| a.message.as_bytes().cmp(b.message.as_bytes()));

    match (FortunesTemplate { fortunes }).render() {
        Ok(html) => reply_bytes(Bytes::from(html), "text/html; charset=utf-8"),
        Err(_) => status(500, "Internal Server Error"),
    }
}

// ---------- dispatch ----------

async fn handle(state: Arc<AppState>, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
    let out = match (msg.http_method(), msg.http_path()) {
        ("GET", "/baseline11") | ("GET", "/baseline2") => {
            text((msg.query_int("a").unwrap_or(0) + msg.query_int("b").unwrap_or(0)).to_string())
        }
        ("POST", "/baseline11") => {
            let body = std::str::from_utf8(&msg.payload)
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let sum = msg.query_int("a").unwrap_or(0) + msg.query_int("b").unwrap_or(0) + body;
            text(sum.to_string())
        }
        ("GET", "/async-db") => async_db(&state, &msg).await,
        ("GET", "/fortunes") => fortunes(&state).await,
        ("POST", "/json") => json_round_trip(&msg),
        (_, "/spec") => spec(&msg),
        ("GET" | "POST", "/spec/headers") => spec_headers(&msg),
        ("GET", p) if p.starts_with("/delay/") => {
            let ms: u64 = p["/delay/".len()..].parse().unwrap_or(0);
            // A runtime timer rather than a blocked task, so the bridge keeps draining the queue
            // while this reply waits.
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            text(ms.to_string())
        }
        ("GET", p) if p.starts_with("/json/") => {
            let count = p["/json/".len()..].parse().unwrap_or(0);
            serve_json(&state, count, msg.query_int("m").unwrap_or(1))
        }
        ("GET", p) if p.starts_with("/static/") => {
            (state.static_files)
                .serve(&p["/static/".len()..], msg.accepts_gzip())
                .await
        }
        _ => not_found(),
    };
    Ok(Handled::Publish(out))
}

// ---------- setup ----------

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let state = Arc::new(AppState {
        dataset: load_dataset(),
        static_files: StaticFiles::new(
            std::env::var("STATIC_DIR").unwrap_or_else(|_| "/data/static".to_string()),
        ),
        pool: connect_pool().await,
    });

    let listen = env_addr("MQB_LISTEN", 8080);
    let mut handles = Vec::new();
    serve(make_http(listen, None), &state, "httparena", &mut handles).await?;

    // `Http2Only` makes 8082 refuse HTTP/1.1, satisfying the h2c-only
    // anti-cheat — a dual-serving port is rejected.
    let h2c = make_http(env_addr("MQB_H2C_LISTEN", 8082), None)
        .with_server_protocol(HttpServerProtocol::Http2Only);
    serve(h2c, &state, "httparena-h2c", &mut handles).await?;

    if let Some(tls) = tls_config() {
        let h2 = make_http(env_addr("MQB_TLS_LISTEN", 8443), Some(tls.clone()));
        serve(h2, &state, "httparena-tls", &mut handles).await?;

        // ALPN `http/1.1` only, so the json-tls load generator negotiates
        // HTTP/1.1 rather than upgrading to h2.
        let h1 = make_http(env_addr("MQB_H1TLS_LISTEN", 8081), Some(tls))
            .with_server_protocol(HttpServerProtocol::Http1Only);
        serve(h1, &state, "httparena-json-tls", &mut handles).await?;
    }

    for handle in handles {
        handle.join().await?;
    }
    Ok(())
}

fn env_addr(var: &str, default_port: u16) -> String {
    std::env::var(var).unwrap_or_else(|_| format!("0.0.0.0:{default_port}"))
}

/// Pool size comes from `DATABASE_MAX_CONN`, as the async-db profile requires.
/// A failure is logged, not fatal: the DB-backed endpoints then degrade.
async fn connect_pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let max = std::env::var("DATABASE_MAX_CONN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256);
    match PgPoolOptions::new()
        .max_connections(max)
        .connect(&url)
        .await
    {
        Ok(pool) => Some(pool),
        Err(e) => {
            eprintln!("Postgres connection failed ({e}); DB endpoints degrade");
            None
        }
    }
}

/// `None` (and a log) when certs aren't mounted, so a plaintext-only run works.
fn tls_config() -> Option<TlsConfig> {
    let cert = std::env::var("TLS_CERT").unwrap_or_else(|_| "/certs/server.crt".to_string());
    let key = std::env::var("TLS_KEY").unwrap_or_else(|_| "/certs/server.key".to_string());
    if !Path::new(&cert).is_file() || !Path::new(&key).is_file() {
        eprintln!("TLS certs not found ({cert} / {key}); serving plaintext only");
        return None;
    }
    // rustls needs a process-default crypto provider before any TLS endpoint.
    if let Err(provider) = rustls::crypto::aws_lc_rs::default_provider().install_default() {
        eprintln!("rustls aws-lc provider not installed; a default is already set ({provider:?})");
    }
    let mut tls = TlsConfig::new();
    tls.required = true;
    tls.cert_file = Some(cert);
    tls.key_file = Some(key);
    Some(tls)
}

fn make_http(listen: String, tls: Option<TlsConfig>) -> HttpConfig {
    let mut http = HttpConfig::new(listen).with_inline_response_fast_path(true);
    http.concurrency_limit = Some(65_536);
    http.internal_buffer_size = Some(16_384);
    // The library negotiates the codec per request (zstd > gzip > lz4), so zstd
    // is used whenever a client offers it. The HttpArena generators send only
    // `Accept-Encoding: gzip, br`, so the measured path here is gzip.
    http.compression_enabled = Some(true);
    http.compression_threshold_bytes = Some(256);
    // The handler reads only `accept-encoding`; the other headers would be copied for nothing.
    http.forward_headers = Some(vec!["accept-encoding".to_string()]);
    http.custom_headers
        .insert("Server".to_string(), SERVER.to_string());
    if let Some(tls) = tls {
        http.tls = tls;
    }
    http
}

/// Runs the routes of one listener: `/echo` without a handler, `/spec/headers` with every
/// request header, the rest through [`handle`]. A route with a path wins over the catch-all.
async fn serve(
    http: HttpConfig,
    state: &Arc<AppState>,
    name: &str,
    handles: &mut Vec<mq_bridge::route::RouteHandle>,
) -> anyhow::Result<()> {
    let echo = Route::new(
        Endpoint::new(EndpointType::Http(
            http.clone().with_path("/echo").with_method("POST"),
        )),
        Endpoint::new_response(),
    );

    // A handler's reply always carries a `correlation_id`; the profiles have no use for it.
    let output =
        Endpoint::new_response().add_middleware(Middleware::Metadata(MetadataMiddleware {
            remove: vec!["correlation_id".to_string()],
            ..Default::default()
        }));
    let mut all_headers = http.clone().with_path("/spec/headers");
    all_headers.forward_headers = None;
    let routes = [
        (format!("{name}-spec-headers"), all_headers),
        (name.to_string(), http),
    ];

    handles.push(echo.run(&format!("{name}-echo")).await?);
    for (route_name, http) in routes {
        let state = state.clone();
        let route = Route::new(Endpoint::new(EndpointType::Http(http)), output.clone())
            .with_handler(move |msg| handle(state.clone(), msg));
        handles.push(route.run(&route_name).await?);
    }
    Ok(())
}
