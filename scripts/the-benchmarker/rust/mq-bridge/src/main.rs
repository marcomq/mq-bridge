//! the-benchmarker/web-frameworks server for mq-bridge (Rust).
//!
//! Implements the suite's v2 scenario on `0.0.0.0:3000`:
//!
//! | Method | Path                   | Response                                   |
//! |--------|------------------------|--------------------------------------------|
//! | GET    | `/`                    | 200, empty body                            |
//! | GET    | `/user/:id`            | `{"id":"00000042"}`                        |
//! | POST   | `/user`                | 200, empty body                            |
//! | GET    | `/serialization?seed=` | array of 100 `{"seed":"abcdefgh"}`         |
//! | POST   | `/deserialization`     | `{"count":100,"checksum":4950}`            |
//! | POST   | `/upload`              | first byte, last byte and SHA-256 of a file |
//!
//! Design notes
//! ------------
//! * mq-bridge's HTTP path filter is an exact match, so it can't express the
//!   `/user/:id` path parameter. A single catch-all `http -> response` route
//!   reaches the handler, which dispatches on the request's method and path.
//! * The route uses the inline-response fast path: HTTP framing runs on the
//!   Tokio multi-thread runtime, one task per connection, bypassing the route
//!   worker/disposition pipeline.
//! * The handler reads only `content-type`, so no other header is copied into
//!   the metadata.
//! * A `metadata` middleware on the output drops the `correlation_id` header.

use std::fmt::{self, Write};
use std::marker::PhantomData;

use mq_bridge::endpoints::http::{HttpRequestExt, HTTP_STATUS_CODE};
use mq_bridge::models::{
    Endpoint, EndpointType, HttpConfig, HttpServerProtocol, MetadataMiddleware, Middleware,
};
use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route};
use serde::de::{Deserialize, Deserializer, Error, IgnoredAny, MapAccess, Visitor};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USER_PREFIX: &str = "/user/";
const ITEM_COUNT: usize = 100;
const MAX_ID: f64 = 1_000_000.0;

const BAD_REQUEST: &str = "400";
const NOT_FOUND: &str = "404";
const UNSUPPORTED_MEDIA_TYPE: &str = "415";

/// The reply, or the status code of an error.
type Reply = Result<CanonicalMessage, &'static str>;

#[derive(Serialize)]
struct User<'a> {
    id: &'a str,
}

#[derive(Clone, Copy, Serialize)]
struct Seed<'a> {
    seed: &'a str,
}

#[derive(Serialize)]
struct Summary {
    count: usize,
    checksum: u64,
}

#[derive(Serialize)]
struct Upload {
    first_byte: Option<u8>,
    last_byte: Option<u8>,
    checksum: String,
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "lowercase")]
enum Key {
    Items,
    Id,
    #[serde(other)]
    Other,
}

/// One field of a JSON object: `items` if `ITEMS`, else `id`. A derived struct
/// would also accept a JSON array.
struct Field<const ITEMS: bool, T>(T);

type Items = Field<true, Vec<Field<false, f64>>>;

impl<'de, const ITEMS: bool, T: Deserialize<'de>> Deserialize<'de> for Field<ITEMS, T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<const ITEMS: bool, T>(PhantomData<T>);

        impl<'de, const ITEMS: bool, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<ITEMS, T> {
            type Value = Field<ITEMS, T>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut found = None;
                while let Some(key) = map.next_key()? {
                    match (key, ITEMS) {
                        (Key::Items, true) | (Key::Id, false) => found = Some(map.next_value()?),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                found
                    .map(Field)
                    .ok_or_else(|| M::Error::missing_field(if ITEMS { "items" } else { "id" }))
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

fn empty() -> CanonicalMessage {
    // A fresh message, so no request metadata is echoed.
    CanonicalMessage::new(Vec::new(), None)
}

fn json<T: Serialize + ?Sized>(value: &T) -> Reply {
    let body = serde_json::to_vec(value).map_err(|_| "500")?;
    Ok(CanonicalMessage::new(body, None).with_metadata_kv("content-type", "application/json"))
}

/// The `content-type` without its parameters, in lower case.
fn media_type(msg: &CanonicalMessage) -> String {
    let value = msg.get_metadata("content-type").unwrap_or("");
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn user(raw_id: &str) -> Reply {
    let id = percent_encoding::percent_decode_str(raw_id)
        .decode_utf8()
        .map_err(|_| BAD_REQUEST)?;
    if id.len() != 8 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BAD_REQUEST);
    }
    json(&User { id: &id })
}

fn serialization(query: &str) -> Reply {
    let mut params = form_urlencoded::parse(query.as_bytes());
    let (Some((name, seed)), None) = (params.next(), params.next()) else {
        return Err(BAD_REQUEST);
    };
    if name != "seed" || seed.len() != 8 || !seed.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err(BAD_REQUEST);
    }
    json(&[Seed { seed: &seed }; ITEM_COUNT][..])
}

fn deserialization(msg: &CanonicalMessage) -> Reply {
    let media = media_type(msg);
    if !matches!(
        media.as_str(),
        "application/json" | "text/x-json" | "application/jsonrequest"
    ) && !media.ends_with("+json")
    {
        return Err(UNSUPPORTED_MEDIA_TYPE);
    }
    if !msg.http_query().is_empty() {
        return Err(BAD_REQUEST);
    }
    let Field(items): Items = serde_json::from_slice(&msg.payload).map_err(|_| BAD_REQUEST)?;
    let valid = |id: f64| (0.0..=MAX_ID).contains(&id) && id.fract() == 0.0;
    if items.len() != ITEM_COUNT || !items.iter().all(|item| valid(item.0)) {
        return Err(BAD_REQUEST);
    }
    json(&Summary {
        count: items.len(),
        checksum: items.iter().map(|item| item.0 as u64).sum(),
    })
}

/// Whether `boundary` follows RFC 2046: up to 70 of these characters, the last not a space.
fn is_boundary(boundary: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"'()+_,-./:=? ".contains(&b);
    (1..=70).contains(&boundary.len()) && boundary.bytes().all(allowed) && !boundary.ends_with(' ')
}

async fn upload(msg: &CanonicalMessage) -> Reply {
    if media_type(msg) != "multipart/form-data" {
        return Err(UNSUPPORTED_MEDIA_TYPE);
    }
    let content_type = msg.get_metadata("content-type").unwrap_or("");
    let boundary = multer::parse_boundary(content_type).map_err(|_| BAD_REQUEST)?;
    if !is_boundary(&boundary) {
        return Err(BAD_REQUEST);
    }
    let body = Ok::<_, std::convert::Infallible>(msg.payload.clone());
    let mut form = multer::Multipart::new(futures_util::stream::iter([body]), boundary);

    let mut reply = None;
    while let Some(mut part) = form.next_field().await.map_err(|_| BAD_REQUEST)? {
        // An empty filename is a file input without a selected file.
        if part.name() != Some("file") || part.file_name() == Some("") {
            continue;
        }
        if part.file_name().is_none() || reply.is_some() {
            return Err(BAD_REQUEST);
        }
        let (mut first_byte, mut last_byte, mut hash) = (None, None, Sha256::new());
        while let Some(chunk) = part.chunk().await.map_err(|_| BAD_REQUEST)? {
            first_byte = first_byte.or(chunk.first().copied());
            last_byte = chunk.last().copied().or(last_byte);
            hash.update(&chunk);
        }
        let mut checksum = String::with_capacity(64);
        for byte in hash.finalize() {
            let _ = write!(checksum, "{byte:02x}");
        }
        reply = Some(Upload {
            first_byte,
            last_byte,
            checksum,
        });
    }
    json(&reply.ok_or(BAD_REQUEST)?)
}

async fn handle(msg: CanonicalMessage) -> Result<Handled, HandlerError> {
    let reply = match (msg.http_method(), msg.http_path()) {
        ("GET", "/") | ("POST", "/user") => Ok(empty()),
        ("GET", "/serialization") => serialization(msg.http_query()),
        ("POST", "/deserialization") => deserialization(&msg),
        ("POST", "/upload") => upload(&msg).await,
        ("GET", path) => match path.strip_prefix(USER_PREFIX) {
            Some(id) => user(id),
            None => Err(NOT_FOUND),
        },
        _ => Err(NOT_FOUND),
    };
    Ok(Handled::Publish(reply.unwrap_or_else(|status| {
        empty().with_metadata_kv(HTTP_STATUS_CODE, status)
    })))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let listen = std::env::var("MQB_LISTEN").unwrap_or_else(|_| "0.0.0.0:3000".to_string());

    // No method/path filter: every request reaches the handler, which routes it.
    let mut http = HttpConfig::new(listen).with_inline_response_fast_path(true);
    http.forward_headers = Some(vec!["content-type".to_string()]);
    http.server_protocol = HttpServerProtocol::Http1Only;
    http.concurrency_limit = Some(65_536);
    http.internal_buffer_size = Some(16_384);

    let input = Endpoint::new(EndpointType::Http(http));
    let output =
        Endpoint::new_response().add_middleware(Middleware::Metadata(MetadataMiddleware {
            remove: vec!["correlation_id".to_string()],
            ..Default::default()
        }));

    let route = Route::new(input, output).with_handler(|msg| handle(msg));
    let handle = route.run("the-benchmarker").await?;
    handle.join().await?;
    Ok(())
}
