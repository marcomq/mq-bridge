//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Placeholder interpolation for template bodies (currently used by the `static`
//! endpoint). A template is **compiled once** at endpoint construction into a list
//! of literal/token segments; rendering a message never re-parses the template and
//! parses the payload JSON at most once (only when a `%{payload:…}` token exists).
//!
//! ## Token syntax
//!
//! Tokens use the `${namespace:selector}` form (the same convention as the
//! ClickHouse `columns` mapping):
//!
//! | Token | Resolves to |
//! |-------|-------------|
//! | `%{payload:a.b.c}` | nested field of the incoming JSON payload (dotted path; array indices allowed) |
//! | `%{metadata:key}` | a metadata string value |
//! | `%{message:id}` | the message id (canonical UUID string) |
//! | `%{message:payload}` | the whole payload as it is, JSON or not |
//! | `%{gen:uuid}` | a fresh UUID v7 |
//! | `%{gen:now}` | current time, RFC3339 UTC |
//! | `%{gen:timestamp}` | current time, Unix epoch milliseconds |
//! | `%{gen:counter}` | a per-template monotonic counter (starts at 0) |
//! | `%{gen:random(1,100)}` | a random integer in `[min, max]` |
//!
//! The library never reads environment variables: `${env:…}` is left as written, like any
//! other unknown namespace. The mq-bridge app expands it when it loads a config.
//!
//! `${payload:id}` is the older spelling of `%{payload:id}` and still works. To emit a literal
//! `%{…}` or `${…}`, write `%%{…}` or `$${…}` (a bare `%%` or `$$` is left untouched). A token
//! whose namespace is not one of the above is emitted verbatim, and a `%{…}` without a
//! `namespace:` is plain text, so existing bodies keep their meaning. See `pieces`.
//!
//! ## Escaping
//!
//! The escape context is derived **once at compile time** from the body's
//! `content-type`. When it is a JSON type, resolved `payload`/`metadata`/`message`
//! values are JSON-string-escaped so external data can never break the surrounding
//! structure. Append `| raw` to a token (`%{payload:x | raw}`) to splice it
//! verbatim instead, or `| base64` to insert its standard base64 encoding.
//! `| json_array` splices verbatim only a value that is exactly one JSON array;
//! any other value fails the whole render (`render` then yields an empty body).
//! `gen` values are framework-generated and are never escaped. `compile_url` percent-encodes
//! instead, for a URL path or query, and also encodes the output of `| base64`.

use anyhow::{Context, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Deserialize;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::canonical_message::{CanonicalMessage, format_message_id};

/// How resolved external values are escaped before being spliced into the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscapeMode {
    /// No escaping: values are inserted verbatim (plain text / unknown content type).
    None,
    /// JSON string escaping: safe to splice into a quoted string in a JSON body.
    Json,
    /// Percent-encoding of every byte but RFC 3986 unreserved ones: safe in a URL path segment
    /// or a query key or value.
    Url,
}

impl EscapeMode {
    fn from_content_type(content_type: Option<&str>) -> Self {
        match content_type {
            Some(ct) if ct.to_ascii_lowercase().contains("json") => EscapeMode::Json,
            _ => EscapeMode::None,
        }
    }
}

/// A dynamic value generated fresh on every render (independent of the message).
#[derive(Debug, Clone)]
enum Gen {
    Uuid,
    Now,
    Timestamp,
    Counter,
    Random(i64, i64),
}

/// Where a token's value comes from.
#[derive(Debug, Clone)]
enum Source {
    /// A dotted path into the incoming JSON payload (empty = whole payload).
    Payload(String),
    /// A metadata key.
    Metadata(String),
    /// The message id.
    MessageId,
    /// The raw payload bytes.
    MessagePayload,
    /// A per-render generated value.
    Gen(Gen),
}

/// The optional `| filter` of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    None,
    /// Bypass the template's escape mode and splice verbatim.
    Raw,
    /// Standard base64 of the value's bytes.
    Base64,
    /// Verbatim, but only if the value is exactly one JSON array; otherwise the render fails.
    JsonArray,
}

/// Why a render produced no output.
enum Unrendered {
    Missing,
    NotJsonArray,
}

/// One JSON array and nothing after it, checked without building it.
fn is_json_array(value: &str) -> bool {
    value.trim_start().starts_with('[') && serde_json::from_str::<ValidJson>(value).is_ok()
}

/// Validates any JSON value, decoding every string so bad escapes fail. `IgnoredAny` skips
/// string escapes unchecked, so a lone surrogate would pass it.
struct ValidJson;

impl<'de> Deserialize<'de> for ValidJson {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(ValidJsonVisitor)
    }
}

struct ValidJsonVisitor;

impl<'de> Visitor<'de> for ValidJsonVisitor {
    type Value = ValidJson;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }
    fn visit_i64<E>(self, _: i64) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }
    fn visit_u64<E>(self, _: u64) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }
    fn visit_f64<E>(self, _: f64) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }
    fn visit_str<E>(self, _: &str) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }
    fn visit_unit<E>(self) -> Result<ValidJson, E> {
        Ok(ValidJson)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ValidJson, A::Error> {
        while seq.next_element::<ValidJson>()?.is_some() {}
        Ok(ValidJson)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ValidJson, A::Error> {
        while map.next_entry::<ValidJson, ValidJson>()?.is_some() {}
        Ok(ValidJson)
    }
}

#[derive(Debug, Clone)]
struct Token {
    source: Source,
    filter: Filter,
}

#[derive(Debug)]
enum Segment {
    Literal(Box<[u8]>),
    Token(Token),
}

/// A body template compiled once, then rendered per message with no re-parsing.
#[derive(Debug)]
pub struct CompiledTemplate {
    segments: Vec<Segment>,
    escape: EscapeMode,
    /// True if any token reads the payload, so it is parsed once per render.
    needs_payload: bool,
    /// The path of the only `%{payload:…}` token, when there is exactly one. Rendering then
    /// extracts that one field instead of materializing the whole document.
    single_payload_path: Option<String>,
    /// `single_payload_path` split into its segments.
    single_payload_segments: Vec<String>,
    /// Backs `%{gen:counter}`; shared across clones via the enclosing `Arc`.
    counter: AtomicU64,
    /// Sum of literal byte lengths, used to pre-size the render buffer.
    literal_len: usize,
}

impl CompiledTemplate {
    /// Compile `body` against the escape context implied by `content_type`.
    /// Returns an error for malformed tokens (unknown namespace fields, bad
    /// `gen`/`env` specs, unknown filters) so config mistakes fail at startup.
    pub fn compile(body: &str, content_type: Option<&str>) -> anyhow::Result<Self> {
        Self::compile_with(body, EscapeMode::from_content_type(content_type))
    }

    /// Compile a URL path or query template: resolved `payload`/`metadata`/`message` values are
    /// percent-encoded, so `/`, `?`, `&` or `#` in a value cannot change the URL's structure.
    pub fn compile_url(body: &str) -> anyhow::Result<Self> {
        Self::compile_with(body, EscapeMode::Url)
    }

    /// Whether a value that is not marked `| raw` ends up in the output.
    pub(crate) fn has_escaped_values(&self) -> bool {
        self.segments.iter().any(|segment| {
            matches!(segment, Segment::Token(token)
                if token.filter != Filter::Raw && !matches!(token.source, Source::Gen(_)))
        })
    }

    /// Whether the template itself has a `.` or `..` path segment, whatever its tokens resolve to.
    pub(crate) fn has_fixed_dot_segment(&self) -> bool {
        let path: String = (self.segments.iter())
            .map(|segment| match segment {
                Segment::Literal(text) => String::from_utf8_lossy(text),
                Segment::Token(_) => "x".into(),
            })
            .collect();
        has_dot_segment(&path)
    }

    fn push_base64(&self, bytes: &[u8], out: &mut Vec<u8>) {
        let encoded = BASE64.encode(bytes);
        match self.escape {
            EscapeMode::Url => percent_encode_into(&encoded, out),
            _ => out.extend_from_slice(encoded.as_bytes()),
        }
    }

    fn compile_with(body: &str, escape: EscapeMode) -> anyhow::Result<Self> {
        let mut segments: Vec<Segment> = Vec::new();
        let mut lit = String::new();
        let mut needs_payload = false;

        for piece in pieces(body) {
            let (inner, span) = match piece {
                Piece::Token { inner, span } => (inner, span),
                Piece::Text(text) | Piece::Unclosed(text) => {
                    lit.push_str(text);
                    continue;
                }
            };
            match parse_token(inner)? {
                Parsed::Verbatim => lit.push_str(&body[span]),
                Parsed::Token(tok) => {
                    needs_payload |= matches!(tok.source, Source::Payload(_));
                    if !lit.is_empty() {
                        segments.push(Segment::Literal(
                            std::mem::take(&mut lit).into_bytes().into_boxed_slice(),
                        ));
                    }
                    segments.push(Segment::Token(tok));
                }
            }
        }
        if !lit.is_empty() {
            segments.push(Segment::Literal(lit.into_bytes().into_boxed_slice()));
        }

        let literal_len = segments
            .iter()
            .map(|s| match s {
                Segment::Literal(b) => b.len(),
                Segment::Token(_) => 0,
            })
            .sum();

        let mut payload_paths = segments.iter().filter_map(|s| match s {
            Segment::Token(Token {
                source: Source::Payload(path),
                ..
            }) => Some(path.clone()),
            _ => None,
        });
        let single_payload_path = match (payload_paths.next(), payload_paths.next()) {
            (Some(path), None) => Some(path),
            _ => None,
        };

        let single_payload_segments = single_payload_path
            .as_deref()
            .map(path_segments)
            .unwrap_or_default();

        Ok(Self {
            segments,
            escape,
            needs_payload,
            single_payload_path,
            single_payload_segments,
            counter: AtomicU64::new(0),
            literal_len,
        })
    }

    /// Whether this template contains any tokens at all. Callers can skip
    /// rendering entirely (send the body verbatim) when this is false.
    pub fn is_dynamic(&self) -> bool {
        self.segments.iter().any(|s| matches!(s, Segment::Token(_)))
    }

    /// The payload path, when the whole template is one `%{payload:path}` token.
    pub fn sole_payload_path(&self) -> Option<&str> {
        match self.segments.as_slice() {
            [Segment::Token(_)] => self.single_payload_path.as_deref(),
            _ => None,
        }
    }

    /// Whether any token reads the message: its payload, metadata or id.
    pub fn reads_message(&self) -> bool {
        self.segments.iter().any(|segment| {
            matches!(
                segment,
                Segment::Token(Token {
                    source: Source::Payload(_)
                        | Source::Metadata(_)
                        | Source::MessageId
                        | Source::MessagePayload,
                    ..
                })
            )
        })
    }

    /// Whether any token is a `%{gen:counter}`.
    pub(crate) fn has_counter(&self) -> bool {
        self.segments.iter().any(|segment| {
            matches!(
                segment,
                Segment::Token(Token {
                    source: Source::Gen(Gen::Counter),
                    ..
                })
            )
        })
    }

    /// Whether every token is derived from data that remains stable across message replays.
    pub fn has_only_replay_stable_tokens(&self) -> bool {
        self.segments.iter().all(|segment| match segment {
            Segment::Literal(_) => true,
            Segment::Token(token) => {
                matches!(
                    token.source,
                    Source::Payload(_) | Source::Metadata(_) | Source::MessagePayload
                )
            }
        })
    }

    /// Render the template against an optional message. On the source side (no
    /// input message) `payload`/`metadata`/`message` tokens resolve to empty.
    /// A `| json_array` token whose value is not exactly one JSON array renders nothing at all.
    pub fn render(&self, msg: Option<&CanonicalMessage>) -> Vec<u8> {
        self.render_inner(msg, false).unwrap_or_default()
    }

    /// Like [`Self::render`], but an error when a `| json_array` value is not one JSON array.
    pub fn render_checked(&self, msg: Option<&CanonicalMessage>) -> Result<Vec<u8>, String> {
        self.render_inner(msg, false)
            .map_err(|_| "a '| json_array' value is not exactly one JSON array".to_string())
    }

    /// Render, but `None` as soon as a token has no value for this message.
    ///
    /// Use this when the result is a key or an identity rather than a body. [`Self::render`]
    /// substitutes an empty string for a missing selector, so `"%{payload:a}-%{payload:b}"`
    /// still yields `"x-"` when `b` is absent — a non-empty value that every such message
    /// shares. Only a whole-template check catches that.
    pub fn render_resolved(&self, msg: Option<&CanonicalMessage>) -> Option<Vec<u8>> {
        self.render_inner(msg, true).ok()
    }

    fn render_inner(
        &self,
        msg: Option<&CanonicalMessage>,
        strict: bool,
    ) -> Result<Vec<u8>, Unrendered> {
        let mut payload = self.parse_payload(msg);

        let mut out = Vec::with_capacity(self.literal_len + 16);
        for seg in &self.segments {
            match seg {
                Segment::Literal(b) => out.extend_from_slice(b),
                Segment::Token(tok) => {
                    if let (Filter::Base64, Source::MessagePayload, Some(msg)) =
                        (tok.filter, &tok.source, msg)
                    {
                        self.push_base64(&msg.payload, &mut out);
                        continue;
                    }
                    if let (Filter::JsonArray, Source::MessagePayload, Some(msg)) =
                        (tok.filter, &tok.source, msg)
                    {
                        if !std::str::from_utf8(&msg.payload).is_ok_and(is_json_array) {
                            return Err(Unrendered::NotJsonArray);
                        }
                        out.extend_from_slice(&msg.payload);
                        continue;
                    }
                    let value = match self.resolve(tok, msg, &mut payload) {
                        Some(value) => value,
                        None if strict => return Err(Unrendered::Missing),
                        None => String::new(),
                    };
                    match tok.filter {
                        Filter::Base64 => self.push_base64(value.as_bytes(), &mut out),
                        Filter::Raw => out.extend_from_slice(value.as_bytes()),
                        Filter::JsonArray if is_json_array(&value) => {
                            out.extend_from_slice(value.as_bytes())
                        }
                        Filter::JsonArray => return Err(Unrendered::NotJsonArray),
                        Filter::None => match self.escape {
                            EscapeMode::None => out.extend_from_slice(value.as_bytes()),
                            EscapeMode::Json => json_escape_into(&value, &mut out),
                            EscapeMode::Url => percent_encode_into(&value, &mut out),
                        },
                    }
                }
            }
        }
        Ok(out)
    }

    /// Parse as little of the payload as the template actually asks for.
    fn parse_payload(&self, msg: Option<&CanonicalMessage>) -> Payload {
        if !self.needs_payload {
            return Payload::None;
        }
        let Some(msg) = msg else {
            return Payload::None;
        };
        match &self.single_payload_path {
            Some(_) => Payload::Field(pick_path(&msg.payload, &self.single_payload_segments)),
            None => match serde_json::from_slice(&msg.payload) {
                Ok(doc) => Payload::Doc(doc),
                Err(_) => Payload::None,
            },
        }
    }

    /// `None` when the token has nothing to resolve against — an absent payload path or
    /// metadata key, or no message at all. A token that resolves to a genuinely empty value
    /// is `Some("")`.
    fn resolve(
        &self,
        tok: &Token,
        msg: Option<&CanonicalMessage>,
        payload: &mut Payload,
    ) -> Option<String> {
        match &tok.source {
            Source::Payload(path) => match payload {
                // The one payload token of the template, so the value can be moved out.
                Payload::Field(value) => value.take().map(|value| match value {
                    Value::String(text) => text,
                    other => value_to_string(&other),
                }),
                Payload::Doc(doc) => walk(doc, path).map(value_to_string),
                Payload::None => None,
            },
            Source::Metadata(key) => msg.and_then(|m| m.get_metadata(key)).map(str::to_owned),
            Source::MessageId => msg.map(|m| format_message_id(m.message_id)),
            Source::MessagePayload => msg.map(|m| String::from_utf8_lossy(&m.payload).into_owned()),
            Source::Gen(generator) => Some(match generator {
                Gen::Uuid => format_message_id(fast_uuid_v7::gen_id()),
                Gen::Now => rfc3339_utc_now(),
                Gen::Timestamp => unix_millis().to_string(),
                Gen::Counter => self.counter.fetch_add(1, Ordering::Relaxed).to_string(),
                Gen::Random(min, max) => {
                    let span = (*max as i128 - *min as i128 + 1) as u128;
                    (*min as i128 + (rand::random::<u64>() as u128 % span) as i128).to_string()
                }
            }),
        }
    }
}

/// A piece of a template, as [`pieces`] splits it.
#[derive(Debug, PartialEq)]
pub(crate) enum Piece<'a> {
    /// Text kept as written; an escape gives its literal `%{` or `${`.
    Text(&'a str),
    /// A token: the text between the braces, and the byte range of the whole token.
    Token { inner: &'a str, span: Range<usize> },
    /// A `${` with no closing brace: the rest of the text.
    Unclosed(&'a str),
}

/// Splits `text` at its `%{…}` and `${…}` tokens; `%%{` and `$${` give a literal `%{` or `${`.
/// A `%{` without a closing brace or a `namespace:` stays text, so `LIKE '%{a}'` keeps its meaning.
pub(crate) fn pieces(text: &str) -> impl Iterator<Item = Piece<'_>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at;
        for i in start..text.len() {
            if let Some((piece, end)) = piece_at(text, i) {
                if i > start {
                    at = i;
                    return Some(Piece::Text(&text[start..i]));
                }
                at = end;
                return Some(piece);
            }
        }
        at = text.len();
        (start < text.len()).then(|| Piece::Text(&text[start..]))
    })
}

/// `text` as a rendering writes it: an escaped `%%{` or `$${` becomes `%{` or `${`.
#[cfg_attr(
    not(any(feature = "sqlx", feature = "clickhouse", feature = "mongodb")),
    allow(dead_code)
)]
pub(crate) fn unescaped(text: &str) -> String {
    pieces(text)
        .map(|piece| match piece {
            Piece::Text(text) | Piece::Unclosed(text) => text,
            Piece::Token { span, .. } => &text[span],
        })
        .collect()
}

/// Whether `text` holds a token in either form.
#[cfg_attr(
    not(any(feature = "sqlite", feature = "mongodb", feature = "http-bulk")),
    allow(dead_code)
)]
pub(crate) fn has_token(text: &str) -> bool {
    pieces(text).any(|piece| !matches!(piece, Piece::Text(_)))
}

fn piece_at(text: &str, i: usize) -> Option<(Piece<'_>, usize)> {
    let sigil = *text.as_bytes().get(i)?;
    if sigil != b'$' && sigil != b'%' {
        return None;
    }
    let rest = &text.as_bytes()[i + 1..];
    if rest.starts_with(&[sigil, b'{']) {
        return Some((Piece::Text(&text[i + 1..i + 3]), i + 3));
    }
    if rest.first() != Some(&b'{') {
        return None;
    }
    let body = &text.as_bytes()[i + 2..];
    let len = if sigil == b'$' {
        let Some(len) = body.iter().position(|b| *b == b'}') else {
            return Some((Piece::Unclosed(&text[i..]), text.len()));
        };
        len
    } else {
        // A `%{` in plain text doesn't take the `}` of a later token, and isn't searched past it.
        let opens = |j: usize| matches!(body[j], b'$' | b'%') && body.get(j + 1) == Some(&b'{');
        let stop = (0..body.len()).find(|&j| body[j] == b'}' || opens(j))?;
        if body[stop] != b'}' {
            return None;
        }
        stop
    };
    let inner = &text[i + 2..i + 2 + len];
    let end = i + 3 + len;
    let token = Piece::Token {
        inner,
        span: i..end,
    };
    (sigil == b'$' || inner.contains(':')).then_some((token, end))
}

enum Parsed {
    /// Not a recognized token; emit the original `${…}` text verbatim.
    Verbatim,
    /// A per-message token.
    Token(Token),
}

/// Parse the text between `${` and `}` into a token or a verbatim marker.
fn parse_token(inner: &str) -> anyhow::Result<Parsed> {
    // Split off an optional `| filter`. Validate it only after the namespace is
    // recognized, so an unknown namespace stays verbatim even with a bogus filter.
    let (spec, filter) = match inner.split_once('|') {
        Some((spec, filter)) => (spec.trim(), Some(filter.trim())),
        None => (inner.trim(), None),
    };

    let (ns, selector) = match spec.split_once(':') {
        Some((ns, sel)) => (ns.trim(), sel.trim()),
        None => (spec, ""),
    };

    let source = match ns {
        "payload" => Source::Payload(selector.to_string()),
        "metadata" => Source::Metadata(selector.to_string()),
        "message" => match selector {
            "id" => Source::MessageId,
            "payload" => Source::MessagePayload,
            other => bail!(
                "unknown message field '%{{message:{other}}}' (only 'id' and 'payload' are supported)"
            ),
        },
        "gen" => Source::Gen(parse_gen(selector)?),
        // Unknown namespace: leave the text untouched for backward compatibility,
        // regardless of any filter.
        _ => return Ok(Parsed::Verbatim),
    };

    let filter = validate_filter(filter, inner)?;
    Ok(Parsed::Token(Token { source, filter }))
}

/// Validate the optional `| filter` for a recognized namespace.
fn validate_filter(filter: Option<&str>, inner: &str) -> anyhow::Result<Filter> {
    match filter {
        None => Ok(Filter::None),
        Some("raw") => Ok(Filter::Raw),
        Some("base64") => Ok(Filter::Base64),
        Some("json_array") => Ok(Filter::JsonArray),
        Some(other) => bail!(
            "unknown token filter '{other}' in '%{{{inner}}}' (only 'raw', 'base64' and 'json_array' are supported)"
        ),
    }
}

fn parse_gen(spec: &str) -> anyhow::Result<Gen> {
    match spec {
        "uuid" => Ok(Gen::Uuid),
        "now" => Ok(Gen::Now),
        "timestamp" => Ok(Gen::Timestamp),
        "counter" => Ok(Gen::Counter),
        _ => {
            let args = spec
                .strip_prefix("random")
                .map(str::trim)
                .and_then(|s| s.strip_prefix('('))
                .and_then(|s| s.strip_suffix(')'))
                .ok_or_else(|| anyhow!("unknown gen token '%{{gen:{spec}}}'"))?;
            let (min, max) = args
                .split_once(',')
                .ok_or_else(|| anyhow!("gen:random expects 'random(min,max)'"))?;
            let min: i64 = min
                .trim()
                .parse()
                .context("gen:random min is not an integer")?;
            let max: i64 = max
                .trim()
                .parse()
                .context("gen:random max is not an integer")?;
            if max < min {
                bail!("gen:random max ({max}) is less than min ({min})");
            }
            Ok(Gen::Random(min, max))
        }
    }
}

/// Milliseconds since the Unix epoch.
fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Current UTC time as an RFC3339 string (`YYYY-MM-DDTHH:MM:SSZ`), dependency-free.
fn rfc3339_utc_now() -> String {
    format_rfc3339((unix_millis() / 1000) as i64)
}

/// Format `secs` (Unix epoch seconds) as an RFC3339 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`). Pure, so it is unit-testable.
fn format_rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Convert days-since-Unix-epoch to a `(year, month, day)` civil date
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Walk a dotted path into a JSON value. Empty path returns the whole value.
/// What a single render needs from the payload.
enum Payload {
    /// No payload token, no message, or the payload did not parse.
    None,
    /// The whole document, walked per token (two or more payload tokens).
    Doc(Value),
    /// The one field the template asked for, already extracted.
    Field(Option<Value>),
}

/// The non-empty segments of a dotted payload path.
fn path_segments(path: &str) -> Vec<String> {
    path.split('.')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Deserialize only the value at `segments`, skipping every other field.
///
/// Equivalent to `walk(&serde_json::from_slice(bytes)?, path)` — the picked subtree is built
/// as a normal `Value`, so rendering is byte-identical — but the rest of the document is
/// discarded as it is scanned instead of being allocated.
pub(crate) fn pick_path(bytes: &[u8], segments: &[String]) -> Option<Value> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let picked = Pick(segments).deserialize(&mut de).ok().flatten();
    // Keep `from_slice`'s strictness: trailing garbage is still a parse failure.
    de.end().ok()?;
    picked
}

/// Deserialize only the top-level fields `wanted` accepts, as an object.
///
/// Equivalent to keeping those keys of `serde_json::from_slice(bytes)` (`None` when the
/// document is malformed or not an object), without allocating the rest of the document.
/// Like `pick_path`, bad escapes or UTF-8 inside a skipped string go unnoticed.
#[cfg_attr(
    not(any(
        feature = "sqlite",
        feature = "sqlx",
        feature = "clickhouse",
        feature = "http-bulk"
    )),
    allow(dead_code)
)]
pub(crate) fn pick_fields(bytes: &[u8], wanted: impl Fn(&str) -> bool) -> Option<Value> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let picked = PickFields(&wanted).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(Value::Object(picked))
}

#[cfg_attr(
    not(any(
        feature = "sqlite",
        feature = "sqlx",
        feature = "clickhouse",
        feature = "http-bulk"
    )),
    allow(dead_code)
)]
struct PickFields<'f, F>(&'f F);

impl<'de, F: Fn(&str) -> bool> DeserializeSeed<'de> for PickFields<'_, F> {
    type Value = serde_json::Map<String, Value>;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de, F: Fn(&str) -> bool> Visitor<'de> for PickFields<'_, F> {
    type Value = serde_json::Map<String, Value>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut picked = serde_json::Map::new();
        while let Some(key) = map.next_key_seed(WantedKey(self.0))? {
            match key {
                // Last occurrence wins, matching how `Value` folds duplicate keys.
                Some(key) => {
                    picked.insert(key, map.next_value()?);
                }
                None => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(picked)
    }
}

/// An object key, kept only when `wanted` accepts it.
#[cfg_attr(
    not(any(
        feature = "sqlite",
        feature = "sqlx",
        feature = "clickhouse",
        feature = "http-bulk"
    )),
    allow(dead_code)
)]
struct WantedKey<'f, F>(&'f F);

impl<'de, F: Fn(&str) -> bool> DeserializeSeed<'de> for WantedKey<'_, F> {
    type Value = Option<String>;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_str(self)
    }
}

impl<'de, F: Fn(&str) -> bool> Visitor<'de> for WantedKey<'_, F> {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an object key")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok((self.0)(v).then(|| v.to_owned()))
    }
}

#[derive(Clone, Copy)]
struct Pick<'a>(&'a [String]);

impl<'de, 'a> DeserializeSeed<'de> for Pick<'a> {
    type Value = Option<Value>;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        match self.0.split_first() {
            None => Value::deserialize(de).map(Some),
            Some((head, rest)) => de.deserialize_any(PickVisitor { head, rest }),
        }
    }
}

struct PickVisitor<'a> {
    head: &'a str,
    rest: &'a [String],
}

// Scalars are left to the default `Visitor` methods, which error. `pick_path` maps that to
// `None`, which is what `walk` returns when a path runs into a scalar.
impl<'de, 'a> Visitor<'de> for PickVisitor<'a> {
    type Value = Option<Value>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object or array")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(matched) = map.next_key_seed(KeyEq(self.head))? {
            if matched {
                // Last occurrence wins, matching how `Value` folds duplicate keys.
                found = map.next_value_seed(Pick(self.rest))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(found)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let want: Option<usize> = self.head.parse().ok();
        let mut found = None;
        let mut idx = 0usize;
        loop {
            if Some(idx) == want {
                match seq.next_element_seed(Pick(self.rest))? {
                    Some(value) => found = value,
                    None => break,
                }
            } else if seq.next_element::<IgnoredAny>()?.is_none() {
                break;
            }
            idx += 1;
        }
        Ok(found)
    }
}

/// Compares an object key against a wanted name without allocating it.
#[derive(Clone, Copy)]
struct KeyEq<'a>(&'a str);

impl<'de, 'a> DeserializeSeed<'de> for KeyEq<'a> {
    type Value = bool;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<bool, D::Error> {
        de.deserialize_str(self)
    }
}

impl<'de, 'a> Visitor<'de> for KeyEq<'a> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an object key")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<bool, E> {
        Ok(v == self.0)
    }
}

fn walk<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for part in path.split('.') {
        if part.is_empty() {
            continue;
        }
        cur = match cur {
            Value::Object(map) => map.get(part)?,
            Value::Array(arr) => arr.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Stringify a resolved JSON value: strings unquoted, null as empty, everything
/// else via its JSON representation (numbers/bools bare, objects/arrays as JSON).
fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Append `s` JSON-string-escaped (without surrounding quotes) to `out`.
fn json_escape_into(s: &str, out: &mut Vec<u8>) {
    // serde_json emits a fully-quoted string; strip the surrounding quotes.
    let quoted = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    let inner = &quoted.as_bytes()[1..quoted.len() - 1];
    out.extend_from_slice(inner);
}

/// Whether a URL path has a `.` or `..` segment, which a server may resolve to another path.
/// Percent-encoding doesn't prevent that: `%2E` means the same as `.`, and some servers decode
/// `%2F` before they resolve the segments, so both count in either spelling.
pub(crate) fn has_dot_segment(path: &str) -> bool {
    let mut rest = path.as_bytes();
    // How many dots the segment has so far; `None` once it holds anything else.
    let mut dots = Some(0usize);
    loop {
        let (byte, tail) = match rest {
            [] | [b'?' | b'#', ..] => return matches!(dots, Some(1 | 2)),
            [b'%', b'2', b'e' | b'E', tail @ ..] => (b'.', tail),
            [b'%', b'2', b'f' | b'F', tail @ ..] => (b'/', tail),
            [byte, tail @ ..] => (*byte, tail),
        };
        dots = match (byte, dots) {
            (b'/', Some(1 | 2)) => return true,
            (b'/', _) => Some(0),
            (b'.', Some(n)) => Some(n + 1),
            _ => None,
        };
        rest = tail;
    }
}

fn percent_encode_into(s: &str, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b);
        } else {
            out.extend_from_slice(&[b'%', HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_str(
        body: &str,
        content_type: Option<&str>,
        msg: Option<&CanonicalMessage>,
    ) -> String {
        let tpl = CompiledTemplate::compile(body, content_type).unwrap();
        String::from_utf8(tpl.render(msg)).unwrap()
    }

    fn msg_with(payload: &str, metadata: &[(&str, &str)]) -> CanonicalMessage {
        let mut m = CanonicalMessage::new(payload.as_bytes().to_vec(), None);
        for (k, v) in metadata {
            m.set_metadata(k, v);
        }
        m
    }

    /// Valid, odd and broken payloads the pick helpers must read exactly like a full parse.
    const PAYLOADS: [&[u8]; 22] = [
        br#"{"id":42,"name":"bob","amount":1.50,"created_at":"2026-01-01T00:00:00Z"}"#,
        br#"{"a":{"b":{"c":"deep"}},"z":1}"#,
        br#"{"a":{"b":["x","y","z"]}}"#,
        br#"{"dup":1,"dup":2}"#,
        "{\"esc\\\"key\":\"v\",\"s\":\"line\\nbreak é\"}".as_bytes(),
        br#"{"n":null,"t":true,"obj":{"k":[1,2]},"arr":[{"q":9}]}"#,
        br#"{"big":123456789012345678,"neg":-0.0,"exp":1e3}"#,
        "{\"unicode\":\"héllo ☃\"}".as_bytes(),
        // A key spelled with \u escapes: must still match the plain path "id".
        br#"{"\u0069\u0064":7}"#,
        // Keys where one is a prefix of another.
        br#"{"id":1,"identity":2,"i":3}"#,
        // Surrogate pair, escaped solidus, tab and a control char, all as \u escapes.
        br#"{"emoji":"\ud83d\ude00","sl":"a\/b","tab":"a\tb","ctl":"a\u0001b"}"#,
        br#"{"empty":{},"earr":[],"nested":{"a":{"a":{"a":1}}}}"#,
        br#"[10,20,30]"#,
        br#"42"#,
        br#""bare""#,
        br#"{"a":1} trailing"#,
        br#"{not json"#,
        b"",
        // Invalid UTF-8: JSON must be UTF-8, so both paths must reject these identically.
        &[b'{', b'"', b'a', b'"', b':', b'"', 0xff, 0xfe, b'"', b'}'],
        &[0xff, 0xfe, 0xfd],
        // Lone surrogate and a truncated escape.
        br#"{"a":"\ud83d"}"#,
        br#"{"a":"\u00"}"#,
    ];

    /// The whole safety argument for `pick_path`: it must agree with parsing the document and
    /// walking it. A disagreement would silently change rendered dedup keys, and an existing
    /// on-disk dedup store would stop matching after an upgrade.
    #[test]
    fn pick_path_matches_a_full_parse_and_walk() {
        let paths = [
            "id",
            "name",
            "amount",
            "a",
            "a.b",
            "a.b.c",
            "a.b.1",
            "dup",
            "esc\"key",
            "s",
            "n",
            "t",
            "obj",
            "arr.0.q",
            "big",
            "neg",
            "exp",
            "unicode",
            "identity",
            "i",
            "emoji",
            "sl",
            "tab",
            "ctl",
            "empty",
            "earr",
            "empty.x",
            "earr.0",
            "nested.a.a.a",
            "0",
            "2",
            "9",
            "missing",
            "a.missing.x",
            "",
        ];

        for payload in PAYLOADS {
            for path in paths {
                let expected = serde_json::from_slice::<Value>(payload)
                    .ok()
                    .and_then(|doc| walk(&doc, path).cloned());
                let actual = pick_path(payload, &path_segments(path));
                assert_eq!(
                    actual,
                    expected,
                    "pick_path disagreed for payload {} and path {path:?}",
                    String::from_utf8_lossy(payload)
                );
            }
        }
    }

    /// `pick_fields` must keep exactly the wanted top-level keys of a full parse.
    #[test]
    fn pick_fields_matches_a_full_parse() {
        let wanted: [&[&str]; 4] = [
            &["id"],
            &["dup", "esc\"key", "missing"],
            &["a", "n", "obj"],
            &[],
        ];
        for payload in PAYLOADS {
            for names in wanted {
                let expected = match serde_json::from_slice::<Value>(payload) {
                    Ok(Value::Object(doc)) => Some(Value::Object(
                        doc.into_iter()
                            .filter(|(key, _)| names.contains(&key.as_str()))
                            .collect(),
                    )),
                    Ok(_) => None,
                    // Malformed text in a skipped string is not detected (see `pick_fields`).
                    Err(_) => continue,
                };
                let actual = pick_fields(payload, |key| names.contains(&key));
                assert_eq!(
                    actual,
                    expected,
                    "pick_fields disagreed for payload {} and fields {names:?}",
                    String::from_utf8_lossy(payload)
                );
            }
        }
        // A malformed value that is picked still fails, as do broken documents.
        for payload in [
            &br#"{"a":"\ud83d"}"#[..],
            br#"{"a":"\u00"}"#,
            br#"{not json"#,
            b"",
        ] {
            assert_eq!(pick_fields(payload, |key| key == "a"), None);
        }
        let invalid_utf8: &[u8] = &[b'{', b'"', b'a', b'"', b':', b'"', 0xff, b'"', b'}'];
        assert_eq!(pick_fields(invalid_utf8, |key| key == "a"), None);
    }

    /// A second payload token disables the single-field path; both spellings must render alike.
    #[test]
    fn one_and_two_payload_tokens_render_the_same_field() {
        let msg = msg_with(r#"{"id":42,"amount":1.50,"s":"a\"b"}"#, &[]);
        assert_eq!(render_str("${payload:id}", None, Some(&msg)), "42");
        assert_eq!(
            render_str("${payload:id}-${payload:amount}", None, Some(&msg)),
            "42-1.5"
        );
        // Escaping still applies to the extracted field in a JSON context.
        assert_eq!(
            render_str(
                r#"{"v":"${payload:s}"}"#,
                Some("application/json"),
                Some(&msg)
            ),
            r#"{"v":"a\"b"}"#
        );
    }

    #[test]
    fn no_tokens_is_verbatim_and_not_dynamic() {
        let tpl = CompiledTemplate::compile("plain body", None).unwrap();
        assert!(!tpl.is_dynamic());
        assert_eq!(String::from_utf8(tpl.render(None)).unwrap(), "plain body");
    }

    /// `render` cannot distinguish "field absent" from "field empty" — both come out as an
    /// empty substitution — so key/identity callers need `render_resolved` instead.
    #[test]
    fn render_resolved_rejects_any_unresolved_token() {
        let msg = msg_with(r#"{"tenant":"acme","blank":""}"#, &[]);

        let resolved = |body: &str| {
            CompiledTemplate::compile(body, None)
                .unwrap()
                .render_resolved(Some(&msg))
                .map(|out| String::from_utf8(out).unwrap())
        };

        assert_eq!(resolved("${payload:tenant}"), Some("acme".to_string()));
        // A present-but-empty value is resolved; it is the caller's business whether to use it.
        assert_eq!(resolved("${payload:blank}"), Some(String::new()));
        assert_eq!(resolved("${payload:missing}"), None);
        // The cases a plain emptiness check misses, because the render is non-empty.
        assert_eq!(resolved("${payload:tenant}-${payload:missing}"), None);
        assert_eq!(resolved("order-${payload:missing}"), None);
        assert_eq!(resolved("${metadata:absent}"), None);
        // `render` keeps substituting empty, so existing bodies are unaffected.
        assert_eq!(
            render_str("order-${payload:missing}", None, Some(&msg)),
            "order-"
        );
    }

    #[test]
    fn payload_nested_path_and_array_index() {
        let msg = msg_with(r#"{"a":{"b":["x","y"]}}"#, &[]);
        assert_eq!(render_str("${payload:a.b.1}", None, Some(&msg)), "y");
    }

    #[test]
    fn metadata_and_message_id() {
        let msg = msg_with("{}", &[("k", "v")]);
        assert_eq!(render_str("${metadata:k}", None, Some(&msg)), "v");
        let out = render_str("${message:id}", None, Some(&msg));
        assert_eq!(out, format_message_id(msg.message_id));
    }

    #[test]
    fn missing_fields_resolve_empty() {
        let msg = msg_with("{}", &[]);
        assert_eq!(
            render_str("[${payload:nope}][${metadata:nope}]", None, Some(&msg)),
            "[][]"
        );
    }

    #[test]
    fn json_escape_is_default_for_json_content_type() {
        let msg = msg_with(r#"{"name":"a\"b\nc"}"#, &[]);
        let out = render_str(
            r#"{"n":"${payload:name}"}"#,
            Some("application/json"),
            Some(&msg),
        );
        // The embedded quote and newline are escaped, keeping the body valid JSON.
        assert_eq!(out, r#"{"n":"a\"b\nc"}"#);
        assert!(serde_json::from_str::<Value>(&out).is_ok());
    }

    #[test]
    fn raw_filter_bypasses_escaping() {
        let msg = msg_with(r#"{"frag":{"k":1}}"#, &[]);
        let out = render_str(
            r#"{"x":${payload:frag | raw}}"#,
            Some("application/json"),
            Some(&msg),
        );
        assert_eq!(out, r#"{"x":{"k":1}}"#);
    }

    #[test]
    fn a_value_that_is_not_one_json_array_fails_the_render() {
        let template =
            CompiledTemplate::compile(r#"{"items":[${payload:items | json_array}]}"#, None)
                .unwrap();
        let ok = msg_with(r#"{"items":[1,2]}"#, &[]);
        assert_eq!(
            template.render_checked(Some(&ok)).unwrap(),
            br#"{"items":[[1,2]]}"#
        );
        for payload in [r#"{"items":{"a":1}}"#, r#"{}"#] {
            let bad = msg_with(payload, &[]);
            assert!(template.render_checked(Some(&bad)).is_err(), "{payload}");
            assert!(template.render(Some(&bad)).is_empty(), "{payload}");
        }
        assert!(is_json_array(r#" [1,"a😀",{"ki":[null,true]}]"#));
        for bad in [
            r#"["\ud83d"]"#,
            r#"[{"\udc00":1}]"#,
            r#"["\u00"]"#,
            "[1] x",
            "{}",
        ] {
            assert!(!is_json_array(bad), "{bad}");
        }
    }

    #[test]
    fn base64_filter_encodes_the_raw_payload_and_fields() {
        let binary = CanonicalMessage::new(vec![0xff, 0x00, b'"', 0x80], None);
        let template = CompiledTemplate::compile(
            r#"{"p":"${message:payload | base64}"}"#,
            Some("application/json"),
        )
        .unwrap();
        assert_eq!(template.render(Some(&binary)), br#"{"p":"/wAigA=="}"#);
        assert!(template.has_only_replay_stable_tokens());

        let msg = msg_with(r#"{"name":"a\"b"}"#, &[("k", "v")]);
        let out = render_str(
            r#"${payload:name | base64} ${metadata:k | base64} ${message:payload}"#,
            Some("application/json"),
            Some(&msg),
        );
        assert_eq!(out, r#"YSJi dg== {\"name\":\"a\\\"b\"}"#);

        let url = CompiledTemplate::compile_url("/p/${message:payload | base64}").unwrap();
        assert_eq!(url.render(Some(&binary)), b"/p/%2FwAigA%3D%3D");
    }

    #[test]
    fn an_unknown_filter_is_refused() {
        assert!(CompiledTemplate::compile("${message:payload | hex}", None).is_err());
    }

    #[test]
    fn no_escape_without_json_content_type() {
        let msg = msg_with(r#"{"name":"a\"b"}"#, &[]);
        assert_eq!(render_str("${payload:name}", None, Some(&msg)), "a\"b");
    }

    #[test]
    fn dollar_dollar_brace_escapes_token() {
        assert_eq!(
            render_str("cost is $${payload:x}", None, None),
            "cost is ${payload:x}"
        );
    }

    #[test]
    fn percent_tokens_render_like_dollar_tokens() {
        let msg = msg_with(r#"{"id":7}"#, &[("k", "v")]);
        assert_eq!(
            render_str(
                "%{payload:id}-${metadata:k} %%{payload:id}",
                None,
                Some(&msg)
            ),
            "7-v %{payload:id}"
        );
        assert_eq!(
            render_str("LIKE '%{a}' 100%{ %{unknown:x}", None, Some(&msg)),
            "LIKE '%{a}' 100%{ %{unknown:x}"
        );
        assert_eq!(
            render_str("progress %{; id=${payload:id}", None, Some(&msg)),
            "progress %{; id=7"
        );
    }

    #[test]
    fn unescaped_decodes_escapes_and_keeps_tokens() {
        assert_eq!(
            unescaped("tag = '%%{payload:tag}' $${x} ${payload:id} 100%"),
            "tag = '%{payload:tag}' ${x} ${payload:id} 100%"
        );
    }

    #[test]
    fn pieces_split_both_forms() {
        let found: Vec<_> = pieces("a%{p:x}b$${c${d").collect();
        assert_eq!(
            found,
            [
                Piece::Text("a"),
                Piece::Token {
                    inner: "p:x",
                    span: 1..7
                },
                Piece::Text("b"),
                Piece::Text("${"),
                Piece::Text("c"),
                Piece::Unclosed("${d"),
            ]
        );
        assert!(!has_token("50% {x} $$ %{a} %{"));
    }

    #[test]
    fn bare_dollar_dollar_is_left_untouched() {
        // Only `$${` is an escape; a plain `$$` must survive (money, shell PID, …).
        assert_eq!(render_str("pay $$5 now", None, None), "pay $$5 now");
        assert_eq!(render_str("pid=$$", None, None), "pid=$$");
    }

    #[test]
    fn format_rfc3339_matches_known_timestamps() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap day and end-of-year boundary.
        assert_eq!(format_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_rfc3339(1_735_689_599), "2024-12-31T23:59:59Z");
    }

    #[test]
    fn unknown_namespace_is_verbatim() {
        assert_eq!(
            render_str("${FOO} ${bar:baz}", None, None),
            "${FOO} ${bar:baz}"
        );
    }

    #[test]
    fn unknown_namespace_with_bogus_filter_is_verbatim() {
        // An unrecognized namespace renders unchanged even when it carries a
        // filter that would be rejected on a recognized namespace.
        assert_eq!(
            render_str("${bar:baz | nope}", None, None),
            "${bar:baz | nope}"
        );
    }

    #[test]
    fn gen_counter_increments_and_is_shared() {
        let tpl = CompiledTemplate::compile("${gen:counter}", None).unwrap();
        assert_eq!(String::from_utf8(tpl.render(None)).unwrap(), "0");
        assert_eq!(String::from_utf8(tpl.render(None)).unwrap(), "1");
        assert_eq!(String::from_utf8(tpl.render(None)).unwrap(), "2");
    }

    #[test]
    fn gen_random_within_range() {
        let tpl = CompiledTemplate::compile("${gen:random(5,7)}", None).unwrap();
        for _ in 0..100 {
            let v: i64 = String::from_utf8(tpl.render(None))
                .unwrap()
                .parse()
                .unwrap();
            assert!((5..=7).contains(&v), "value {v} out of range");
        }
    }

    #[test]
    fn gen_uuid_is_fresh_each_render() {
        let tpl = CompiledTemplate::compile("${gen:uuid}", None).unwrap();
        let a = String::from_utf8(tpl.render(None)).unwrap();
        let b = String::from_utf8(tpl.render(None)).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36); // canonical UUID string
    }

    #[test]
    fn env_tokens_are_left_as_written() {
        for text in [
            "${env:PATH}",
            "Basic ${env:PATH | base64}",
            "${env:PATH:-x}",
        ] {
            assert_eq!(render_str(text, None, None), text);
        }
    }

    #[test]
    fn bad_gen_spec_errors_at_compile() {
        assert!(CompiledTemplate::compile("${gen:bogus}", None).is_err());
        assert!(CompiledTemplate::compile("${gen:random(3,1)}", None).is_err());
        assert!(CompiledTemplate::compile("${payload:x | bogus}", None).is_err());
        assert!(CompiledTemplate::compile("${message:nope}", None).is_err());
    }

    #[test]
    fn source_side_no_message_resolves_gen_only() {
        // Only gen/env populate when there is no input message.
        let out = render_str("id=${message:id} n=${gen:counter}", None, None);
        assert_eq!(out, "id= n=0");
    }
}

/// Template properties. `compile` runs on operator-supplied config, so the invariants that matter
/// are that literal bodies survive untouched and that no input reaches a panic instead of an error.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// A body with no `$` or `%` has no tokens, so it must render back byte-identical.
        #[test]
        fn a_literal_body_renders_back_unchanged(body in "[^$%]{0,128}") {
            let template = CompiledTemplate::compile(&body, None).unwrap();
            prop_assert!(!template.is_dynamic());
            prop_assert_eq!(template.render(None), body.into_bytes());
        }

        /// `$${…}` is the escape for a body that wants a literal `${…}`.
        #[test]
        fn the_escape_sequence_yields_a_literal_token(inner in "[a-z]{1,8}") {
            let body = ["$${", &inner, "}"].concat();
            let template = CompiledTemplate::compile(&body, None).unwrap();
            prop_assert!(!template.is_dynamic());
            prop_assert_eq!(template.render(None), ["${", &inner, "}"].concat().into_bytes());
        }

        /// Malformed tokens must come back as `Err` at startup, never as a panic.
        #[test]
        fn compiling_arbitrary_input_never_panics(body in ".{0,128}") {
            for content_type in [None, Some("application/json"), Some("text/plain")] {
                if let Ok(template) = CompiledTemplate::compile(&body, content_type) {
                    let _ = template.render(None);
                }
            }
        }
    }
}
