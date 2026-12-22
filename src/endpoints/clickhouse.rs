//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! ClickHouse endpoint over the ClickHouse **HTTP interface**.
//!
//! ClickHouse is an OLAP columnar store, not a message queue, so the two roles are asymmetric:
//! - **Publisher (sink):** batch-inserts messages with `FORMAT JSONEachRow`. This is where ClickHouse
//!   shines and matches the bridge's `send_batch`.
//! - **Consumer (source):** reads an existing table **non-destructively** by paging over a monotonic
//!   `cursor_column` (there is no native pub/sub), serializing each row to a JSON payload. Mirrors the
//!   SQLx cursor reader and reuses the shared [`crate::checkpoint`] store for durable resume.
//!
//! We talk raw HTTP (via `reqwest`) rather than the typed `clickhouse` crate because that crate is
//! RowBinary/`Row`-derive only and cannot round-trip arbitrary dynamic JSON. Raw HTTP also avoids the
//! crate's `?`-as-bind-placeholder quirk that would corrupt JSON payloads containing `?`.

use super::poll::PollBackoff;
use crate::CanonicalMessage;
use crate::checkpoint::{self, CheckpointBackend, CheckpointStore, VersionedCheckpoint};
use crate::models::{ClickHouseConfig, Compression, LookupResult};
use crate::support::cursor_batch::{CursorPosition, Unsettled};
use crate::support::interpolation::{Piece, pick_fields, pieces};
use crate::support::lookup_batch::{self, ListQuery};
use crate::traits::{
    BoxFuture, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, Sent, SentBatch,
};
use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, trace, warn};

/// Validate a ClickHouse identifier. Table names may be schema-qualified (`db.table`); column names
/// may not. Only ASCII alphanumerics and `_` are allowed, keeping interpolation into SQL injection-safe.
fn is_valid_ident(name: &str, allow_dot: bool) -> bool {
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_dot && c == '.'))
}

/// Resolve a publisher column-mapping token for one message into a JSON value.
/// `%{payload:<field>}` → top-level payload field (JSON type preserved); `%{metadata:<key>}` →
/// metadata string; anything else is a literal string. Unresolvable tokens yield JSON null.
fn resolve_token(
    token: &str,
    msg: &CanonicalMessage,
    payload_json: &Option<serde_json::Value>,
) -> serde_json::Value {
    use serde_json::Value;
    match token_parts(token) {
        Some(("payload", name)) => payload_json
            .as_ref()
            .and_then(|v| v.get(name))
            .cloned()
            .unwrap_or(Value::Null),
        Some(("metadata", name)) => msg
            .get_metadata(name)
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
        _ => Value::String(token.to_string()),
    }
}

/// `%{prefix:name}` as its trimmed `(prefix, name)`.
fn token_parts(token: &str) -> Option<(&str, &str)> {
    let mut pieces = pieces(token);
    let (Some(Piece::Token { inner, .. }), None) = (pieces.next(), pieces.next()) else {
        return None;
    };
    let (prefix, name) = inner.split_once(':')?;
    Some((prefix.trim(), name.trim()))
}

/// The payload fields `tokens` read, parsed alone; `None` when none reads the payload.
fn payload_fields<'t>(
    msg: &CanonicalMessage,
    tokens: impl Iterator<Item = &'t String> + Clone,
) -> Option<serde_json::Value> {
    let fields = tokens.filter_map(|t| match token_parts(t) {
        Some(("payload", name)) => Some(name),
        _ => None,
    });
    fields.clone().next()?;
    pick_fields(&msg.payload, |key| fields.clone().any(|name| name == key))
}

/// Build the JSON object (one JSONEachRow row) for a single message.
/// With a `columns` mapping, each column is resolved from its token; otherwise the whole payload is
/// used and must itself be a JSON object.
fn build_row(
    msg: &CanonicalMessage,
    columns: &Option<std::collections::BTreeMap<String, String>>,
) -> anyhow::Result<serde_json::Value> {
    let payload_json = match columns {
        Some(map) => payload_fields(msg, map.values()),
        None => serde_json::from_slice(&msg.payload).ok(),
    };
    match columns {
        Some(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (col, token) in map {
                obj.insert(col.clone(), resolve_token(token, msg, &payload_json));
            }
            Ok(serde_json::Value::Object(obj))
        }
        None => match payload_json {
            Some(v @ serde_json::Value::Object(_)) => Ok(v),
            _ => Err(anyhow!(
                "ClickHouse default insert requires a JSON object payload; set `columns` to map fields for non-object payloads"
            )),
        },
    }
}

/// A `lookup_query` split around its `%{payload:…}` / `%{metadata:…}` tokens. Each token is
/// sent as a typed query parameter `{pN:Type}`, so values never enter the SQL text.
struct LookupQuery {
    parts: Vec<String>,
    tokens: Vec<String>,
    /// Set when the token sits in `key IN (…)`: one query answers a whole batch.
    list: Option<ListQuery>,
}

impl LookupQuery {
    fn parse(sql: &str) -> anyhow::Result<Self> {
        let list = lookup_batch::parse_sql(sql, true)?;
        let mut parts = Vec::new();
        let mut tokens = Vec::new();
        let mut part = String::new();
        for piece in pieces(sql) {
            match piece {
                Piece::Text(text) => part.push_str(text),
                Piece::Unclosed(rest) => bail!("lookup_query: unterminated token at '{rest}'"),
                Piece::Token { span, .. } => {
                    let token = &sql[span];
                    if !matches!(token_parts(token), Some(("payload" | "metadata", _))) {
                        bail!(
                            "lookup_query: unsupported token '{token}'; use %{{payload:…}} or %{{metadata:…}}"
                        );
                    }
                    parts.push(std::mem::take(&mut part));
                    tokens.push(token.to_string());
                }
            }
        }
        parts.push(part);
        Ok(Self {
            parts,
            tokens,
            list,
        })
    }

    /// The SQL with `{pN:Type}` slots, and the matching `param_pN` values, for one message.
    fn render(&self, msg: &CanonicalMessage) -> (String, Vec<(String, String)>) {
        let payload_json = payload_fields(msg, self.tokens.iter());
        let mut sql = self.parts[0].clone();
        let mut params = Vec::with_capacity(self.tokens.len());
        for (i, (token, part)) in self.tokens.iter().zip(&self.parts[1..]).enumerate() {
            let (ty, value) = query_param(&resolve_token(token, msg, &payload_json));
            sql.push_str(&format!("{{p{i}:{ty}}}"));
            sql.push_str(part);
            params.push((format!("param_p{i}"), value));
        }
        (sql, params)
    }
}

/// ClickHouse type and escaped value for a typed query parameter.
fn query_param(value: &serde_json::Value) -> (&'static str, String) {
    use serde_json::Value;
    let escape = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    match value {
        Value::Null => ("Nullable(String)", "\\N".into()),
        Value::Bool(b) => ("Bool", b.to_string()),
        Value::Number(n) if n.is_i64() => ("Int64", n.to_string()),
        Value::Number(n) if n.is_u64() => ("UInt64", n.to_string()),
        Value::Number(n) => ("Float64", n.to_string()),
        Value::String(s) => ("String", escape(s)),
        other => ("String", escape(&other.to_string())),
    }
}

/// A non-2xx answer from ClickHouse, kept typed so callers can tell client errors apart.
#[derive(Debug)]
struct ChHttpError {
    status: reqwest::StatusCode,
    body: String,
}

impl std::fmt::Display for ChHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClickHouse returned {}: {}", self.status, self.body)
    }
}

impl std::error::Error for ChHttpError {}

/// A 400 is ClickHouse refusing the data it was sent: the same rows fail again.
fn refused_data(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ChHttpError>()
        .is_some_and(|e| e.status == reqwest::StatusCode::BAD_REQUEST)
}

/// Whether the URL names this machine, where a clear-text password never leaves it.
fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// A minimal ClickHouse HTTP client: every statement is a POST whose body is the SQL (plus inline
/// data for inserts). Auth and target database travel as headers/params so payload `?` chars are never
/// treated as bind placeholders.
struct ChClient {
    http: reqwest::Client,
    url: String,
    database: String,
    user: String,
    password: String,
    compression: Compression,
}

impl ChClient {
    fn from_config(config: &ClickHouseConfig) -> anyhow::Result<Self> {
        let mut url = url::Url::parse(&config.url).context("Invalid ClickHouse URL")?;
        if !url.has_host() || !matches!(url.scheme(), "http" | "https") {
            return Err(anyhow!(
                "ClickHouse URL must be an absolute http(s) URL with a host, e.g. 'http://localhost:8123'"
            ));
        }
        let url_username = if url.username().is_empty() {
            None
        } else {
            Some(
                percent_decode_str(url.username())
                    .decode_utf8()
                    .context("ClickHouse URL username is not valid UTF-8")?
                    .into_owned(),
            )
        };
        let url_password = url
            .password()
            .map(|password| {
                percent_decode_str(password)
                    .decode_utf8()
                    .context("ClickHouse URL password is not valid UTF-8")
                    .map(|password| password.into_owned())
            })
            .transpose()?;
        url.set_password(None)
            .map_err(|_| anyhow!("ClickHouse URL cannot contain password userinfo"))?;
        url.set_username("")
            .map_err(|_| anyhow!("ClickHouse URL cannot contain username userinfo"))?;

        if config.tls.required && url.scheme() != "https" {
            return Err(anyhow!("ClickHouse tls.required needs an https URL"));
        }
        // No redirect following: credentials travel as plain `X-ClickHouse-*` headers, which
        // reqwest does not strip on a cross-host hop, and the HTTP interface never redirects.
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // Without a request timeout, this is what ends a request to a peer that is gone.
            .tcp_keepalive(Duration::from_secs(60))
            .connect_timeout(Duration::from_millis(
                config.connect_timeout_ms.unwrap_or(10_000),
            ));
        if let Some(ms) = config.request_timeout_ms {
            builder = builder.timeout(Duration::from_millis(ms));
        }
        crate::support::tls_check::warn_unverified("clickhouse", config.tls.accept_invalid_certs);
        builder = crate::support::tls::reqwest_tls(builder, &config.tls, "ClickHouse")?;
        let http = builder
            .build()
            .context("Failed to build ClickHouse HTTP client")?;
        let password = config.password.clone().or(url_password).unwrap_or_default();
        if !password.is_empty() && url.scheme() == "http" && !is_loopback(&url) {
            warn!(
                host = url.host_str().unwrap_or_default(),
                "ClickHouse password is sent in clear text over http; use an https URL"
            );
        }
        Ok(Self {
            http,
            url: url.as_str().trim_end_matches('/').to_string(),
            database: config.database.clone().unwrap_or_else(|| "default".into()),
            user: config
                .username
                .clone()
                .or(url_username)
                .unwrap_or_else(|| "default".into()),
            password,
            compression: config.compression,
        })
    }

    /// Compresses a request body with the configured method, returning the encoded bytes and the
    /// `Content-Encoding` token. `None` compression returns the bytes unchanged with no token.
    fn encode_body(&self, data: Vec<u8>) -> anyhow::Result<(Vec<u8>, Option<&'static str>)> {
        use std::io::Write;
        match self.compression {
            Compression::None => Ok((data, None)),
            Compression::Gzip => {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(&data)
                    .context("Failed to gzip ClickHouse request body")?;
                Ok((
                    enc.finish().context("Failed to finish gzip encoding")?,
                    Some("gzip"),
                ))
            }
            Compression::Lz4 => {
                let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
                enc.write_all(&data)
                    .context("Failed to lz4 ClickHouse request body")?;
                Ok((
                    enc.finish().context("Failed to finish lz4 encoding")?,
                    Some("lz4"),
                ))
            }
            Compression::Zstd => Ok((
                zstd::stream::encode_all(&data[..], zstd::DEFAULT_COMPRESSION_LEVEL)
                    .context("Failed to zstd ClickHouse request body")?,
                Some("zstd"),
            )),
        }
    }

    /// POST `sql` (which may include trailing JSONEachRow data) and return the response body.
    /// `extra` adds request query params (e.g. `async_insert`, `param_*` typed query parameters).
    /// When `compress_body` is set the request body is compressed with the configured method
    /// (`Content-Encoding: gzip`/`lz4`), worth it for large insert bodies. For responses we let the
    /// server compress (via `enable_http_compression`): `gzip` is gunzipped transparently by reqwest's
    /// `gzip` feature, and `lz4` (which reqwest does not know) is decoded here.
    async fn run(
        &self,
        sql: &str,
        extra: &[(&str, &str)],
        compress_body: bool,
    ) -> anyhow::Result<String> {
        self.post(sql.as_bytes().to_vec(), extra, compress_body)
            .await
    }

    /// [`Self::run`] with any body, such as an Arrow stream after a `query` parameter.
    async fn post(
        &self,
        body: Vec<u8>,
        extra: &[(&str, &str)],
        compress_body: bool,
    ) -> anyhow::Result<String> {
        let mut params: Vec<(&str, &str)> = vec![("database", self.database.as_str())];
        params.extend_from_slice(extra);
        let mut req = self
            .http
            .post(&self.url)
            .query(&params)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password);
        // reqwest advertises gzip on its own; for lz4/zstd we must ask explicitly (and doing so also
        // stops reqwest adding its gzip default, so the server won't send a body reqwest would
        // silently gunzip out from under our own decoder).
        match self.compression {
            Compression::Lz4 => req = req.header("Accept-Encoding", "lz4"),
            Compression::Zstd => req = req.header("Accept-Encoding", "zstd"),
            _ => {}
        }
        if compress_body {
            let (encoded, encoding) = self.encode_body(body)?;
            match encoding {
                Some(token) => req = req.header("Content-Encoding", token).body(encoded),
                None => req = req.body(encoded),
            }
        } else {
            req = req.body(body);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("ClickHouse request to '{}' failed", self.url))?;
        let status = resp.status();
        // reqwest strips `Content-Encoding` after auto-gunzipping, so a surviving encoding here
        // means the raw body still needs decoding: `gzip` (only reachable when we asked for
        // lz4/zstd and the server ignored it), `lz4`, and `zstd` are decoded below; anything
        // else is treated as plain.
        let resp_encoding = resp
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_ascii_lowercase());
        let bytes = resp.bytes().await.with_context(|| {
            format!(
                "Failed to read ClickHouse response body from '{}'",
                self.url
            )
        })?;
        let text = match resp_encoding.as_deref() {
            Some("gzip") => {
                // When we asked for lz4/zstd, reqwest's auto-gunzip is disabled, so a server
                // that still answers with gzip leaves a live `Content-Encoding: gzip` we must
                // decode ourselves (using the clickhouse feature's flate2 dependency).
                use std::io::Read;
                let mut decoder = flate2::read::GzDecoder::new(&bytes[..]);
                let mut decoded = Vec::new();
                decoder.read_to_end(&mut decoded).with_context(|| {
                    format!(
                        "Failed to gzip-decode ClickHouse response from '{}'",
                        self.url
                    )
                })?;
                String::from_utf8_lossy(&decoded).into_owned()
            }
            Some("lz4") => {
                let decoded = lz4_decode_all(&bytes).with_context(|| {
                    format!(
                        "Failed to lz4-decode ClickHouse response from '{}'",
                        self.url
                    )
                })?;
                String::from_utf8_lossy(&decoded).into_owned()
            }
            Some("zstd") => {
                let decoded = zstd::stream::decode_all(&bytes[..]).with_context(|| {
                    format!(
                        "Failed to zstd-decode ClickHouse response from '{}'",
                        self.url
                    )
                })?;
                String::from_utf8_lossy(&decoded).into_owned()
            }
            _ => String::from_utf8_lossy(&bytes).into_owned(),
        };
        if !status.is_success() {
            return Err(ChHttpError {
                status,
                body: text.trim().to_string(),
            }
            .into());
        }
        Ok(text)
    }
}

/// Decodes one or more concatenated lz4 frames (ClickHouse may flush the response as several frames).
fn lz4_decode_all(data: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::{BufRead, Read};
    let mut reader = std::io::Cursor::new(data);
    let mut out = Vec::new();
    while !reader.fill_buf()?.is_empty() {
        let mut dec = lz4_flex::frame::FrameDecoder::new(&mut reader);
        dec.read_to_end(&mut out)?;
    }
    Ok(out)
}

// --- Publisher (sink) ---

pub struct ClickHousePublisher {
    client: ChClient,
    table: String,
    columns: Option<std::collections::BTreeMap<String, String>>,
    async_insert: bool,
    wait_for_async_insert: bool,
    /// Set by `lookup_query`: a read-only lookup publisher.
    lookup: Option<LookupQuery>,
    lookup_result: LookupResult,
}

/// The rows of a `JSONEachRow` answer.
fn json_rows(body: &str) -> impl Iterator<Item = Result<serde_json::Value, PublisherError>> + '_ {
    body.lines().filter(|l| !l.trim().is_empty()).map(|line| {
        serde_json::from_str(line).map_err(|e| {
            PublisherError::NonRetryable(anyhow!("ClickHouse returned a non-JSON row: {e}"))
        })
    })
}

/// Metadata key telling whether a `lookup_query` returned a row.
const FOUND_KEY: &str = "clickhouse.found";

impl ClickHousePublisher {
    pub async fn new(config: &ClickHouseConfig) -> anyhow::Result<Self> {
        if !is_valid_ident(&config.table, true) {
            return Err(anyhow!(
                "Invalid ClickHouse table name: '{}'.",
                config.table
            ));
        }
        if let Some(map) = &config.columns {
            for col in map.keys() {
                if !is_valid_ident(col, false) {
                    return Err(anyhow!("Invalid ClickHouse column name: '{}'.", col));
                }
            }
        }
        if config.lookup_result != LookupResult::First && config.lookup_query.is_none() {
            bail!("`lookup_result` needs a `lookup_query`");
        }
        let client = ChClient::from_config(config)?;
        client
            .run("SELECT 1", &[], false)
            .await
            .context("ClickHouse publisher connection check failed")?;
        info!(table = %config.table, "ClickHouse publisher connected");
        Ok(Self {
            client,
            table: config.table.clone(),
            columns: config.columns.clone(),
            async_insert: config.async_insert,
            wait_for_async_insert: config.wait_for_async_insert.unwrap_or(true),
            lookup: config
                .lookup_query
                .as_deref()
                .map(LookupQuery::parse)
                .transpose()?,
            lookup_result: config.lookup_result,
        })
    }

    /// Runs `lookup_query` and answers with its first row (an empty payload without one), or
    /// with all of them.
    async fn lookup_one(&self, message: &CanonicalMessage) -> Result<Sent, PublisherError> {
        let Some(query) = &self.lookup else {
            return Err(PublisherError::NonRetryable(anyhow!(
                "ClickHouse publisher has no lookup_query"
            )));
        };
        let row = match &query.list {
            Some(list) => {
                let answer = self
                    .lookup_list(list, std::slice::from_ref(message))
                    .await?
                    .pop()
                    .flatten();
                return lookup_batch::response(answer.as_ref(), message.message_id, FOUND_KEY)
                    .map(Sent::Response);
            }
            None => {
                let (sql, params) = query.render(message);
                let body = self.select(&sql, &params).await?;
                if self.lookup_result == LookupResult::All {
                    let rows = json_rows(&body).collect::<Result<Vec<_>, _>>()?.into();
                    return lookup_batch::response(Some(&rows), message.message_id, FOUND_KEY)
                        .map(Sent::Response);
                }
                body.lines()
                    .find(|l| !l.trim().is_empty())
                    .map(|r| r.as_bytes().to_vec())
            }
        };
        let found = row.is_some();
        let mut response = CanonicalMessage::new(row.unwrap_or_default(), Some(message.message_id));
        response.set_metadata(FOUND_KEY, found.to_string());
        Ok(Sent::Response(response))
    }

    /// Answers every message with one `IN (…)` query per chunk of distinct keys.
    async fn lookup_list(
        &self,
        list: &ListQuery,
        messages: &[CanonicalMessage],
    ) -> Result<Vec<Option<serde_json::Value>>, PublisherError> {
        let values: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                resolve_token(
                    &list.token,
                    m,
                    &payload_fields(m, std::iter::once(&list.token)),
                )
            })
            .collect();
        let keys: Vec<Option<String>> = values.iter().map(lookup_batch::key_of).collect();
        let mut records = Vec::new();
        for chunk in lookup_batch::distinct(&keys).chunks(lookup_batch::MAX_KEYS_PER_QUERY) {
            let mut params = Vec::with_capacity(chunk.len());
            let sql = list.expand(chunk.len(), |i| {
                let (ty, value) = query_param(&values[chunk[i]]);
                params.push((format!("param_p{i}"), value));
                format!("{{p{i}:{ty}}}")
            });
            let body = self.select(&sql, &params).await?;
            let from = records.len();
            for row in json_rows(&body) {
                records.push(row?);
            }
            lookup_batch::keep_chunk(&mut records, from, &keys, chunk, &list.key);
        }
        lookup_batch::answer(&keys, records, &list.key, self.lookup_result)
            .map_err(PublisherError::NonRetryable)
    }

    fn insert_settings(&self) -> &'static [(&'static str, &'static str)] {
        match (self.async_insert, self.wait_for_async_insert) {
            (false, _) => &[],
            (true, true) => &[("async_insert", "1"), ("wait_for_async_insert", "1")],
            (true, false) => &[("async_insert", "1"), ("wait_for_async_insert", "0")],
        }
    }

    /// Inserts a batch's Arrow blocks as one `ArrowStream` per run of blocks with the same
    /// schema (a stream has one), so ClickHouse makes one part per run. ClickHouse casts each Arrow column to the table's column type. If it
    /// refuses the data, the rows are halved until the refused ones stand alone, as with rows;
    /// a refused row fails as a one-row Arrow block.
    #[cfg(feature = "arrow")]
    async fn send_arrow_blocks(
        &self,
        blocks: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let batches = crate::support::pack::read_arrow_blocks(blocks)
            .map_err(PublisherError::NonRetryable)?;
        let query = format!("INSERT INTO {} FORMAT ArrowStream", self.table);
        let mut extra = vec![("query", query.as_str())];
        extra.extend_from_slice(self.insert_settings());
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut count = 0;
        for (at, (_, batch)) in batches.iter().enumerate() {
            match runs.last_mut() {
                Some(run) if batches[at - 1].1.schema() == batch.schema() => {
                    run.1 += batch.num_rows()
                }
                _ => runs.push((count, count + batch.num_rows())),
            }
            count += batch.num_rows();
        }
        runs.retain(|(from, to)| from < to);
        let mut failed = Vec::new();
        let mut parts: Vec<(usize, usize)> = runs.iter().rev().copied().collect();
        while let Some((from, to)) = parts.pop() {
            let body = arrow_rows(&batches, from, to).map_err(PublisherError::NonRetryable)?;
            let (retryable, text) = match self.client.post(body, &extra, true).await {
                Ok(_) => continue,
                Err(e) if refused_data(&e) && to - from > 1 => {
                    if runs.contains(&(from, to)) {
                        warn!(table = %self.table, error = %e, "ClickHouse refused a batch; looking for the rows it does not take");
                    }
                    let middle = from + (to - from) / 2;
                    parts.extend([(middle, to), (from, middle)]);
                    continue;
                }
                Err(e) if refused_data(&e) => (false, format!("{e:#}")),
                Err(e) if (from, to) == (0, count) => return Err(PublisherError::Retryable(e)),
                Err(e) => (true, format!("{e:#}")),
            };
            for at in from..to {
                let message = crate::support::pack::arrow_row_block(&batches, at)
                    .map_err(PublisherError::NonRetryable)?;
                let error = anyhow!("{text}");
                failed.push((
                    message,
                    if retryable {
                        PublisherError::Retryable(error)
                    } else {
                        PublisherError::NonRetryable(error)
                    },
                ));
            }
        }
        trace!(count, table = %self.table, "Published Arrow blocks to ClickHouse");
        Ok(SentBatch::from_failures(failed))
    }

    /// Runs a read query with typed `param_pN` values and returns its JSONEachRow body.
    async fn select(
        &self,
        sql: &str,
        params: &[(String, String)],
    ) -> Result<String, PublisherError> {
        let mut extra: Vec<(&str, &str)> = vec![
            ("default_format", "JSONEachRow"),
            ("output_format_json_quote_64bit_integers", "0"),
        ];
        // Otherwise an error after the first rows arrives as another row, under HTTP 200.
        if self.lookup_result == LookupResult::All {
            extra.push(("wait_end_of_query", "1"));
        }
        extra.extend(params.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        self.client.run(sql, &extra, false).await.map_err(|e| {
            match e.downcast_ref::<ChHttpError>() {
                Some(h)
                    if h.status.is_client_error() && !matches!(h.status.as_u16(), 408 | 429) =>
                {
                    PublisherError::NonRetryable(e)
                }
                _ => PublisherError::Retryable(e),
            }
        })
    }
}

#[async_trait]
impl MessagePublisher for ClickHousePublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if messages.is_empty() {
            return Ok(SentBatch::Ack);
        }
        if let Some(list) = self.lookup.as_ref().and_then(|q| q.list.as_ref()) {
            let answers = self.lookup_list(list, &messages).await;
            if let Some(sent) = lookup_batch::sent_batch(&messages, answers, FOUND_KEY) {
                return sent;
            }
        }
        if self.lookup.is_some() {
            return crate::traits::send_batch_helper(self, messages, |p, m| {
                Box::pin(async move { p.lookup_one(&m).await })
            })
            .await;
        }
        #[cfg(feature = "arrow")]
        if (messages.iter())
            .all(|m| crate::support::pack::is_block(m, crate::support::pack::ARROW_STREAM))
        {
            return self.send_arrow_blocks(messages).await;
        }
        let mut body = format!("INSERT INTO {} FORMAT JSONEachRow\n", self.table);
        let prefix = body.len();
        let mut failed = Vec::new();
        let mut rows = Vec::with_capacity(messages.len());
        // Where each row ends in `body`, so a part of the batch can be sent again on its own.
        let mut ends = Vec::with_capacity(messages.len());
        for msg in messages {
            let line = build_row(&msg, &self.columns)
                .and_then(|row| serde_json::to_string(&row).context("Failed to serialize row"));
            match line {
                Ok(line) => {
                    body.push_str(&line);
                    body.push('\n');
                    ends.push(body.len());
                    rows.push(Some(msg));
                }
                Err(e) => failed.push((msg, PublisherError::NonRetryable(e))),
            }
        }
        if rows.is_empty() {
            return Ok(SentBatch::from_failures(failed));
        }
        let extra = self.insert_settings();
        let count = rows.len();
        match self.client.run(&body, extra, true).await {
            Ok(_) => {}
            Err(e) if refused_data(&e) => {
                warn!(table = %self.table, error = %e, "ClickHouse refused a batch; looking for the rows it does not take");
                // Halve what was refused until the refused rows stand alone.
                let mut refused = vec![(0, count, e)];
                while let Some((from, to, error)) = refused.pop() {
                    if to - from == 1 {
                        let msg = rows[from].take().expect("each row is settled once");
                        failed.push((msg, PublisherError::NonRetryable(error)));
                        continue;
                    }
                    let middle = from + (to - from) / 2;
                    for (from, to) in [(middle, to), (from, middle)] {
                        let start = if from == 0 { prefix } else { ends[from - 1] };
                        let part = format!("{}{}", &body[..prefix], &body[start..ends[to - 1]]);
                        match self.client.run(&part, extra, true).await {
                            Ok(_) => {}
                            Err(e) if refused_data(&e) => refused.push((from, to, e)),
                            Err(e) => {
                                let text = format!("{e:#}");
                                failed.extend(rows[from..to].iter_mut().map(|row| {
                                    let msg = row.take().expect("each row is settled once");
                                    (msg, PublisherError::Retryable(anyhow!("{text}")))
                                }));
                            }
                        }
                    }
                }
            }
            Err(e) if failed.is_empty() => return Err(PublisherError::Retryable(e)),
            Err(e) => {
                let text = format!("{e:#}");
                failed.extend(
                    rows.into_iter()
                        .flatten()
                        .map(|msg| (msg, PublisherError::Retryable(anyhow!("{text}")))),
                );
                return Ok(SentBatch::from_failures(failed));
            }
        }
        trace!(count, table = %self.table, "Published batch to ClickHouse");
        Ok(SentBatch::from_failures(failed))
    }

    /// Arrow blocks go in as `FORMAT ArrowStream`, without a JSON step.
    #[cfg(feature = "arrow")]
    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        use crate::traits::PackSupport::{Accept, Disabled, Unsupported};
        if format != crate::support::pack::ARROW_STREAM {
            return Unsupported("the ClickHouse sink takes Arrow blocks only".into());
        }
        if self.lookup.is_some() {
            return Unsupported("a ClickHouse lookup answers each message".into());
        }
        if self.columns.is_some() {
            return Disabled("the ClickHouse sink maps each message's fields (`columns`)".into());
        }
        Accept
    }

    async fn status(&self) -> EndpointStatus {
        let (healthy, error) = match self.client.run("SELECT 1", &[], false).await {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        };
        EndpointStatus {
            healthy,
            target: self.table.clone(),
            error,
            ..Default::default()
        }
    }

    async fn lookup_batch(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Result<Vec<Option<serde_json::Value>>, PublisherError>> {
        let list = self.lookup.as_ref()?.list.as_ref()?;
        Some(self.lookup_list(list, requests).await)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Rows `from..to` of a batch's record batches, which share one schema, as one Arrow IPC stream.
#[cfg(feature = "arrow")]
fn arrow_rows(
    batches: &[(u128, arrow_array::RecordBatch)],
    from: usize,
    to: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut slices = crate::support::pack::arrow_slices(batches, from, to);
    let first = slices.next().context("no rows to insert")?;
    let mut writer = arrow_ipc::writer::StreamWriter::try_new(Vec::new(), &first.schema())?;
    writer.write(&first)?;
    for slice in slices {
        writer.write(&slice)?;
    }
    writer.finish()?;
    Ok(writer.into_inner()?)
}

// --- Consumer (cursor source) ---

/// Commits come in order here, so settled batches need no order: they are matched exactly.
impl crate::support::cursor_batch::CursorOrder for ChCursor {
    fn before(&self, _other: &Self) -> Option<bool> {
        None
    }
}

/// A resume cursor value; encodes losslessly to/from the checkpoint store's opaque string.
#[derive(Debug, Clone, PartialEq)]
enum ChCursor {
    Int(i64),
    Uint(u64),
    Text(String),
}

impl ChCursor {
    fn encode(&self) -> String {
        match self {
            ChCursor::Int(n) => format!("int:{}", n),
            ChCursor::Uint(n) => format!("uint:{}", n),
            ChCursor::Text(s) => format!("str:{}", s),
        }
    }

    fn decode(s: &str) -> Option<ChCursor> {
        let (tag, val) = s.split_once(':')?;
        match tag {
            "int" => val.parse::<i64>().ok().map(ChCursor::Int),
            "uint" => val.parse::<u64>().ok().map(ChCursor::Uint),
            "str" => Some(ChCursor::Text(val.to_string())),
            _ => None,
        }
    }

    /// ClickHouse typed-parameter type and value for `{last:<ty>}` substitution.
    fn param(&self) -> (&'static str, String) {
        match self {
            ChCursor::Int(n) => ("Int64", n.to_string()),
            ChCursor::Uint(n) => ("UInt64", n.to_string()),
            ChCursor::Text(s) => ("String", s.clone()),
        }
    }
}

/// Extract the cursor value from a JSONEachRow row object. Numbers prefer `Int64`, falling back to
/// `UInt64` for values above `i64::MAX` (ClickHouse's common full-range UInt64 ids).
fn extract_cursor(row: &serde_json::Value, column: &str) -> Option<ChCursor> {
    match row.get(column) {
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .map(ChCursor::Int)
            .or_else(|| n.as_u64().map(ChCursor::Uint)),
        Some(serde_json::Value::String(s)) => Some(ChCursor::Text(s.clone())),
        _ => None,
    }
}

/// Opens a cursor reader's external checkpoint, identified by table and cursor column.
async fn open_checkpoint(
    backend: CheckpointBackend,
    config: &ClickHouseConfig,
    cursor_id: &str,
    cursor_column: &str,
) -> anyhow::Result<Arc<VersionedCheckpoint>> {
    let store = checkpoint::build_external_store(backend, &config.table, cursor_id).await?;
    Ok(Arc::new(VersionedCheckpoint::new(
        store,
        format!("clickhouse:{}:{cursor_column}", config.table),
    )))
}

/// The checkpoint of a cursor source, or `None` without both `cursor_id` and `checkpoint_store`.
pub(crate) async fn cursor_checkpoint(
    config: &ClickHouseConfig,
) -> anyhow::Result<Option<Arc<VersionedCheckpoint>>> {
    let (Some(cursor_id), Some(spec), Some(cursor_column)) = (
        &config.cursor_id,
        &config.checkpoint_store,
        &config.cursor_column,
    ) else {
        return Ok(None);
    };
    match checkpoint::parse_checkpoint_store(spec)? {
        CheckpointBackend::Source { .. } => Err(anyhow!(
            "ClickHouse needs an external checkpoint_store (file://, postgres://, or mongodb://)"
        )),
        external => open_checkpoint(external, config, cursor_id, cursor_column)
            .await
            .map(Some),
    }
}

pub struct ClickHouseCursorReader {
    client: ChClient,
    table: String,
    cursor_column: String,
    select_columns: String,
    backoff: PollBackoff,
    checkpoint: Option<Arc<dyn CheckpointStore>>,
    position: Arc<Mutex<CursorPosition<ChCursor>>>,
}

impl ClickHouseCursorReader {
    pub async fn new(config: &ClickHouseConfig) -> anyhow::Result<Self> {
        Self::new_with_no_resume(config, false).await
    }

    pub(crate) async fn new_with_no_resume(
        config: &ClickHouseConfig,
        no_resume: bool,
    ) -> anyhow::Result<Self> {
        if !is_valid_ident(&config.table, true) {
            return Err(anyhow!(
                "Invalid ClickHouse table name: '{}'.",
                config.table
            ));
        }
        let cursor_column = config
            .cursor_column
            .clone()
            .ok_or_else(|| anyhow!("cursor_column is required for the ClickHouse cursor reader"))?;
        if !is_valid_ident(&cursor_column, false) {
            return Err(anyhow!("Invalid cursor_column name: '{}'.", cursor_column));
        }
        let client = ChClient::from_config(config)?;
        client
            .run("SELECT 1", &[], false)
            .await
            .context("ClickHouse cursor reader connection check failed")?;

        // Durable resume needs an external checkpoint store: ClickHouse is unsuited to per-row cursor
        // upserts, so the source-datastore backend is rejected here.
        let checkpoint: Option<Arc<dyn CheckpointStore>> = if no_resume {
            None
        } else if let Some(cid) = &config.cursor_id {
            match &config.checkpoint_store {
                None => {
                    warn!(
                        table = %config.table,
                        "ClickHouse cursor reader has cursor_id but no checkpoint_store; resume is disabled. Set an external checkpoint_store (file://, postgres://, mongodb://) to persist progress."
                    );
                    None
                }
                Some(spec) => match checkpoint::parse_checkpoint_store(spec)? {
                    CheckpointBackend::Source { .. } => {
                        return Err(anyhow!(
                            "ClickHouse cursor reader requires an external checkpoint_store (file://, postgres://, or mongodb://); a source-datastore checkpoint is not supported because ClickHouse cannot cheaply upsert cursor rows."
                        ));
                    }
                    external => Some(open_checkpoint(external, config, cid, &cursor_column).await?),
                },
            }
        } else {
            warn!(
                table = %config.table,
                "ClickHouse cursor reader has no cursor_id; resume is disabled and every restart re-copies from the beginning."
            );
            None
        };

        let last_value = match &checkpoint {
            Some(cp) => cp.load().await?.and_then(|s| {
                let decoded = ChCursor::decode(&s);
                if decoded.is_none() {
                    warn!(value = %s, "Ignoring unparseable ClickHouse cursor; starting from beginning");
                }
                decoded
            }),
            None => None,
        };
        // Validate select_columns for the same injection-safe invariant as table/cursor_column, and
        // require the cursor_column to be present so `extract_cursor` can page (a `*` covers it).
        let select_columns = config
            .select_columns
            .clone()
            .unwrap_or_else(|| "*".to_string());
        if select_columns.trim() != "*" {
            let cols: Vec<String> = select_columns
                .split(',')
                .map(|c| c.trim().to_string())
                .collect();
            for c in &cols {
                if !is_valid_ident(c, false) {
                    return Err(anyhow!(
                        "Invalid column '{}' in select_columns: only simple identifiers or '*' are allowed.",
                        c
                    ));
                }
            }
            if !cols.iter().any(|c| c == &cursor_column) {
                return Err(anyhow!(
                    "select_columns must include the cursor_column '{}' so the reader can page by it.",
                    cursor_column
                ));
            }
        }

        info!(table = %config.table, column = %cursor_column, has_checkpoint = %last_value.is_some(), "ClickHouse cursor reader connected");

        Ok(Self {
            client,
            table: config.table.clone(),
            cursor_column,
            select_columns,
            backoff: PollBackoff::new(
                Duration::from_millis(config.polling_interval_ms.unwrap_or(100)),
                config.max_polling_interval_ms.map(Duration::from_millis),
            ),
            checkpoint,
            position: Arc::new(Mutex::new(CursorPosition::new(last_value, Vec::new()))),
        })
    }
}

#[async_trait]
impl MessageConsumer for ClickHouseCursorReader {
    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        if max_messages == 0 {
            return Ok(ReceivedBatch {
                messages: Vec::new(),
                commit: Box::new(|_| Box::pin(async { Ok(()) })),
            });
        }

        let (messages, cursors, last, batch) = loop {
            let (last, epoch) = {
                let position = self.position.lock().unwrap();
                (position.last.clone(), position.epoch)
            };
            // Peek one extra row so a run of equal cursor values split across the LIMIT boundary is
            // detected (a `> last` bound would otherwise silently skip the remainder of that run).
            let fetch_limit = max_messages.saturating_add(1);

            let (sql, extra): (String, Vec<(&str, String)>) = match &last {
                Some(cur) => {
                    let (ty, val) = cur.param();
                    let sql = format!(
                        "SELECT {cols} FROM {table} WHERE {col} > {{last:{ty}}} ORDER BY {col} ASC LIMIT {lim} FORMAT JSONEachRow",
                        cols = self.select_columns,
                        table = self.table,
                        col = self.cursor_column,
                        ty = ty,
                        lim = fetch_limit,
                    );
                    (sql, vec![("param_last", val)])
                }
                None => {
                    let sql = format!(
                        "SELECT {cols} FROM {table} ORDER BY {col} ASC LIMIT {lim} FORMAT JSONEachRow",
                        cols = self.select_columns,
                        table = self.table,
                        col = self.cursor_column,
                        lim = fetch_limit,
                    );
                    (sql, Vec::new())
                }
            };
            // Ask the server to gzip the (potentially large) result set; reqwest gunzips it transparently.
            // `output_format_json_quote_64bit_integers=0` keeps Int64/UInt64 as JSON numbers (ClickHouse
            // quotes them as strings by default), so numeric cursor values and payload ids stay numeric —
            // otherwise a UInt64 cursor would page by lexicographic string order.
            let mut extra_refs: Vec<(&str, &str)> = vec![
                ("enable_http_compression", "1"),
                ("output_format_json_quote_64bit_integers", "0"),
            ];
            extra_refs.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));

            let body = self
                .client
                .run(&sql, &extra_refs, false)
                .await
                .map_err(ConsumerError::Connection)?;

            // Parse JSONEachRow: one JSON object per non-empty line.
            let mut fetched: Vec<(ChCursor, CanonicalMessage)> = Vec::new();
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                let row: serde_json::Value = serde_json::from_str(line).map_err(|e| {
                    ConsumerError::Connection(anyhow!("Invalid JSONEachRow row: {}", e))
                })?;
                let cursor = extract_cursor(&row, &self.cursor_column).ok_or_else(|| {
                    // Schema-level, so re-polling fails identically: permanent, not a reconnect.
                    ConsumerError::Permanent(anyhow!(
                        "cursor_column '{}' missing or of unsupported type in result row",
                        self.cursor_column
                    ))
                })?;
                let payload = serde_json::to_vec(&row).unwrap_or_default();
                fetched.push((cursor, CanonicalMessage::new(payload, None)));
            }

            if fetched.is_empty() {
                // Drained: keep polling cadence (backing off if configured), then surface an empty batch.
                tokio::time::sleep(self.backoff.idle_delay()).await;
                return Ok(ReceivedBatch {
                    messages: Vec::new(),
                    commit: Box::new(|_| Box::pin(async { Ok(()) })),
                });
            }
            // Rows arrived: return to the base polling interval.
            self.backoff.reset();

            // Drop the trailing run equal to the peek row's value so a group of equal cursor values is
            // never split across pages; trimmed rows are re-read next poll via `col > last`.
            let had_more = fetched.len() > max_messages;
            let mut emit_len = fetched.len().min(max_messages);
            if had_more {
                let peek_val = fetched[max_messages].0.clone();
                while emit_len > 0 && fetched[emit_len - 1].0 == peek_val {
                    emit_len -= 1;
                }
                if emit_len == 0 {
                    // The whole page shares one cursor value and more rows with that value exist beyond
                    // it. Advancing past the value would silently skip the remainder, so fail loudly
                    // instead of losing rows. Permanent: re-polling returns the same page forever.
                    return Err(ConsumerError::Permanent(anyhow!(
                        "cursor_column '{}' has a group of equal values larger than batch_size ({}); \
                     cannot page without skipping rows. Increase batch_size above the size of the \
                     largest equal-value group.",
                        self.cursor_column,
                        max_messages
                    )));
                }
            }
            fetched.truncate(emit_len);

            let mut messages = Vec::with_capacity(fetched.len());
            let mut cursors: Vec<ChCursor> = Vec::with_capacity(fetched.len());
            for (cursor, msg) in fetched {
                cursors.push(cursor);
                messages.push(msg);
            }
            let mut position = self.position.lock().unwrap();
            // A nack rewound the cursor while this page was read: read from there instead.
            if position.epoch != epoch {
                continue;
            }
            // Advance optimistically; rolled back in commit if a row is not acked.
            position.last = cursors.last().cloned();
            break (messages, cursors, last, position.hand_out());
        };
        trace!(
            count = messages.len(),
            "Received batch of ClickHouse cursor rows"
        );

        let checkpoint = self.checkpoint.clone();
        let mut unsettled = Unsettled {
            position: self.position.clone(),
            resume_from: last,
            batch,
            settled: false,
        };
        let commit = Box::new(move |dispositions: Vec<MessageDisposition>| {
            Box::pin(async move {
                let boundary = unsettled.settle(&cursors, &dispositions);
                if let (Some(cur), Some(cp)) = (boundary, checkpoint) {
                    if let Err(e) = cp.save(&cur.encode()).await {
                        warn!(error = %e, "Failed to persist ClickHouse cursor. Rows may be reprocessed on restart.");
                    }
                }
                Ok(())
            }) as BoxFuture<'static, anyhow::Result<()>>
        });

        Ok(ReceivedBatch { messages, commit })
    }

    async fn status(&self) -> EndpointStatus {
        let (healthy, error) = match self.client.run("SELECT 1", &[], false).await {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        };
        EndpointStatus {
            healthy,
            target: self.table.clone(),
            error,
            details: serde_json::json!({ "mode": "cursor_column", "cursor_column": self.cursor_column }),
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn config(url: &str) -> ClickHouseConfig {
        serde_json::from_value(serde_json::json!({
            "url": url,
            "table": "orders",
            "compression": "none"
        }))
        .unwrap()
    }

    fn msg(payload: &serde_json::Value, meta: &[(&str, &str)]) -> CanonicalMessage {
        let mut m = CanonicalMessage::new(serde_json::to_vec(payload).unwrap(), None);
        for (k, v) in meta {
            m.set_metadata(k, v);
        }
        m
    }

    /// Answers the cursor reader's queries from a table with ids 1 to 6.
    async fn serve_six_rows() -> String {
        serve(|request| {
            let number_after = |key: &str| -> Option<i64> {
                let rest = &request[request.find(key)? + key.len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            };
            let body = match number_after("LIMIT ") {
                None => "1\n".to_string(),
                Some(limit) => {
                    let last = number_after("param_last=").unwrap_or(0);
                    (last + 1..=6)
                        .take(limit as usize)
                        .map(|id| format!("{{\"id\":{id}}}\n"))
                        .collect()
                }
            };
            (200, body)
        })
        .await
    }

    /// Refuses an insert holding a row with `"n":"bad"` and keeps the rows of every other one.
    async fn serve_inserts() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let stored = Arc::new(std::sync::Mutex::new(Vec::new()));
        let rows = stored.clone();
        let url = serve(move |request| {
            let body = request.split_once("\r\n\r\n").unwrap().1;
            if body.contains(r#""n":"bad""#) {
                return (
                    400,
                    "Code: 27. DB::Exception: Cannot parse input".to_string(),
                );
            }
            rows.lock()
                .unwrap()
                .extend(body.lines().skip(1).map(str::to_string));
            (200, String::new())
        })
        .await;
        (url, stored)
    }

    /// A one-table HTTP server: `respond` gets each request as text.
    async fn serve(respond: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let respond = Arc::new(respond);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let respond = respond.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    loop {
                        let mut chunk = [0u8; 4096];
                        let request = loop {
                            let text = String::from_utf8_lossy(&buf).into_owned();
                            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                                let length = head
                                    .lines()
                                    .find_map(|l| {
                                        let l = l.to_ascii_lowercase();
                                        l.strip_prefix("content-length:")
                                            .map(|v| v.trim().parse::<usize>().unwrap())
                                    })
                                    .unwrap_or(0);
                                if body.len() >= length {
                                    buf.clear();
                                    break text;
                                }
                            }
                            match socket.read(&mut chunk).await {
                                Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                                _ => return,
                            }
                        };
                        let (status, body) = respond(&request);
                        let response = format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if socket.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    fn failed_payloads(sent: SentBatch) -> Vec<(String, bool)> {
        let SentBatch::Partial { failed, .. } = sent else {
            panic!("expected a partial result");
        };
        failed
            .into_iter()
            .map(|(m, e)| {
                let retryable = matches!(e, PublisherError::Retryable(_));
                (String::from_utf8_lossy(&m.payload).into_owned(), retryable)
            })
            .collect()
    }

    /// The server matches loosely: each of the two chunk queries returns both rows of `a`.
    #[tokio::test]
    async fn a_row_returned_for_two_lookup_chunks_is_collected_once() {
        let row = r#"{"id":"a","n":1}"#;
        let url = serve(move |_| (200, format!("{row}\n{row}\n"))).await;
        let mut config = config(&url);
        config.lookup_query = Some("SELECT id, n FROM t WHERE id IN (%{payload:id})".into());
        config.lookup_result = LookupResult::All;
        let publisher = ClickHousePublisher::new(&config).await.unwrap();
        let ask = |id: &str| msg(&serde_json::json!({ "id": id }), &[]);
        let mut requests = vec![ask("A")];
        requests.extend((1..lookup_batch::MAX_KEYS_PER_QUERY).map(|i| ask(&format!("k{i}"))));
        requests.push(ask("a"));
        let answers = publisher.lookup_batch(&requests).await.unwrap().unwrap();
        assert_eq!(answers[0], Some(serde_json::json!([])));
        let row = serde_json::json!({"id": "a", "n": 1});
        assert_eq!(answers.last(), Some(&Some(serde_json::json!([row, row]))));
    }

    #[tokio::test]
    async fn a_payload_that_is_no_row_fails_alone() {
        let (url, stored) = serve_inserts().await;
        let publisher = ClickHousePublisher::new(&config(&url)).await.unwrap();
        let batch = vec![
            msg(&serde_json::json!({"n": 1}), &[]),
            msg(&serde_json::json!("no object"), &[]),
            msg(&serde_json::json!({"n": 3}), &[]),
        ];
        let sent = publisher
            .send_batch(batch)
            .await
            .expect("the batch is sent");
        assert_eq!(
            failed_payloads(sent),
            vec![(r#""no object""#.to_string(), false)]
        );
        assert_eq!(*stored.lock().unwrap(), vec![r#"{"n":1}"#, r#"{"n":3}"#]);
    }

    #[tokio::test]
    async fn a_row_clickhouse_refuses_fails_alone_and_is_not_retried() {
        let (url, stored) = serve_inserts().await;
        let publisher = ClickHousePublisher::new(&config(&url)).await.unwrap();
        let batch = (1..=9)
            .map(|n| match n {
                4 | 9 => msg(&serde_json::json!({"n": "bad", "at": n}), &[]),
                _ => msg(&serde_json::json!({"n": n}), &[]),
            })
            .collect();
        let sent = publisher
            .send_batch(batch)
            .await
            .expect("the batch is sent");
        assert_eq!(
            failed_payloads(sent),
            vec![
                (r#"{"n":"bad","at":4}"#.to_string(), false),
                (r#"{"n":"bad","at":9}"#.to_string(), false)
            ]
        );
        let mut rows = stored.lock().unwrap().clone();
        rows.sort();
        let expected: Vec<String> = [1, 2, 3, 5, 6, 7, 8]
            .iter()
            .map(|n| format!(r#"{{"n":{n}}}"#))
            .collect();
        assert_eq!(rows, expected);
    }

    #[tokio::test]
    async fn a_server_error_keeps_the_batch_retryable() {
        let url = serve(|request| match request.contains("INSERT") {
            true => (503, "busy".to_string()),
            false => (200, "1\n".to_string()),
        })
        .await;
        let publisher = ClickHousePublisher::new(&config(&url)).await.unwrap();
        let batch = vec![msg(&serde_json::json!({"n": 1}), &[])];
        let error = publisher.send_batch(batch).await.expect_err("refused");
        assert!(matches!(error, PublisherError::Retryable(_)), "{error}");
    }

    #[tokio::test]
    async fn a_batch_dropped_without_a_commit_is_read_again() {
        let config: ClickHouseConfig = serde_json::from_value(serde_json::json!({
            "url": serve_six_rows().await,
            "table": "orders",
            "cursor_column": "id",
        }))
        .unwrap();
        let mut reader = ClickHouseCursorReader::new(&config).await.unwrap();
        drop(reader.receive_batch(2).await.unwrap());
        let again = reader.receive_batch(2).await.unwrap();
        let row: serde_json::Value = serde_json::from_slice(&again.messages[0].payload).unwrap();
        assert_eq!(row["id"], 1, "its rows were never settled");
    }

    #[test]
    fn tls_options_that_cannot_be_honoured_are_refused() {
        let with_tls = |url: &str, tls: serde_json::Value| {
            let config: ClickHouseConfig = serde_json::from_value(serde_json::json!({
                "url": url, "table": "orders", "tls": tls
            }))
            .unwrap();
            ChClient::from_config(&config).err().map(|e| e.to_string())
        };
        let required = with_tls("http://ch:8123", serde_json::json!({"required": true}));
        assert!(required.unwrap().contains("https"));
        let key_only = with_tls("https://ch:8443", serde_json::json!({"key_file": "k.pem"}));
        assert!(key_only.unwrap().contains("cert_file"));
        let missing = with_tls(
            "https://ch:8443",
            serde_json::json!({"cert_file": "/no/c.pem"}),
        );
        assert!(missing.unwrap().contains("/no/c.pem"));
    }

    #[tokio::test]
    async fn a_client_certificate_is_presented_to_the_server() {
        let server = crate::support::tls::MutualTlsServer::start().await;
        let get = |tls: crate::models::TlsConfig| {
            let url = server.url.clone();
            async move {
                let mut config: ClickHouseConfig =
                    serde_json::from_value(serde_json::json!({ "url": url, "table": "orders" }))?;
                config.tls = tls;
                let client = ChClient::from_config(&config)?;
                anyhow::Ok(client.http.get(url).send().await?.text().await?)
            }
        };
        assert!(get(server.anonymous()).await.is_err());
        assert!(get(server.presenting("stranger")).await.is_err());
        assert_eq!(get(server.presenting("client")).await.unwrap(), "ok");
    }

    /// Same class as SQLX-02: a later commit must not confirm or overwrite an earlier nack.
    #[tokio::test]
    async fn a_later_commit_does_not_move_the_cursor_past_a_nacked_row() {
        let dir = tempfile::tempdir().unwrap();
        let config: ClickHouseConfig = serde_json::from_value(serde_json::json!({
            "url": serve_six_rows().await,
            "table": "orders",
            "cursor_column": "id",
            "cursor_id": "copy-1",
            "checkpoint_store": format!("file://{}", dir.path().join("cp").display()),
        }))
        .unwrap();
        let first_id = |batch: &ReceivedBatch| {
            serde_json::from_slice::<serde_json::Value>(&batch.messages[0].payload).unwrap()["id"]
                .as_i64()
                .unwrap()
        };

        let mut reader = ClickHouseCursorReader::new(&config).await.unwrap();
        let first = reader.receive_batch(2).await.unwrap();
        let second = reader.receive_batch(2).await.unwrap();
        let third = reader.receive_batch(2).await.unwrap();
        (first.commit)(vec![MessageDisposition::Ack, MessageDisposition::Nack])
            .await
            .unwrap();
        (second.commit)(vec![MessageDisposition::Nack; 2])
            .await
            .unwrap();
        (third.commit)(vec![MessageDisposition::Ack; 2])
            .await
            .unwrap();

        let again = reader.receive_batch(2).await.unwrap();
        assert_eq!(first_id(&again), 2, "the nacked row is read again");

        let mut restarted = ClickHouseCursorReader::new(&config).await.unwrap();
        let resumed = restarted.receive_batch(2).await.unwrap();
        assert_eq!(first_id(&resumed), 2, "the checkpoint stops before it");
    }

    #[test]
    fn ident_validation() {
        assert!(is_valid_ident("orders", false));
        assert!(is_valid_ident("db.orders", true));
        assert!(!is_valid_ident("db.orders", false));
        assert!(!is_valid_ident("drop table", false));
        assert!(!is_valid_ident("", false));
        assert!(!is_valid_ident(".x", true));
        assert!(!is_valid_ident("a..b", true));
    }

    #[test]
    fn url_userinfo_supplies_credentials_and_is_removed_from_request_url() {
        let client = ChClient::from_config(&config("http://demo:p%40ss@localhost:8123")).unwrap();

        assert_eq!(client.user, "demo");
        assert_eq!(client.password, "p@ss");
        assert_eq!(client.url, "http://localhost:8123");
    }

    #[test]
    fn explicit_credentials_override_url_userinfo() {
        let mut config = config("http://embedded:secret@localhost:8123");
        config.username = Some("explicit".into());
        config.password = Some("override".into());

        let client = ChClient::from_config(&config).unwrap();

        assert_eq!(client.user, "explicit");
        assert_eq!(client.password, "override");
        assert_eq!(client.url, "http://localhost:8123");
    }

    #[test]
    fn scheme_less_url_reports_the_missing_absolute_url() {
        let error = ChClient::from_config(&config("localhost:8123"))
            .err()
            .expect("scheme-less URL must fail")
            .to_string();

        assert!(
            error.contains("absolute http(s) URL with a host"),
            "{error}"
        );
    }

    #[test]
    fn default_row_requires_object_payload() {
        let m = msg(&serde_json::json!({"id": 1, "sku": "a"}), &[]);
        let row = build_row(&m, &None).unwrap();
        assert_eq!(row, serde_json::json!({"id": 1, "sku": "a"}));

        // Non-object payloads are rejected in default mode.
        let scalar =
            CanonicalMessage::new(serde_json::to_vec(&serde_json::json!(42)).unwrap(), None);
        assert!(build_row(&scalar, &None).is_err());
    }

    #[test]
    fn mapped_row_resolves_tokens() {
        let m = msg(
            &serde_json::json!({"sku": "widget", "qty": 3}),
            &[("customer_id", "c-99")],
        );
        let mut cols = BTreeMap::new();
        cols.insert(
            "customer".to_string(),
            "${metadata:customer_id}".to_string(),
        );
        cols.insert("sku".to_string(), "${payload:sku}".to_string());
        cols.insert("qty".to_string(), "${payload:qty}".to_string());
        cols.insert("source".to_string(), "clickhouse".to_string()); // literal
        cols.insert("missing".to_string(), "${payload:nope}".to_string());

        let row = build_row(&m, &Some(cols)).unwrap();
        assert_eq!(
            row,
            serde_json::json!({
                "customer": "c-99",
                "sku": "widget",
                "qty": 3,            // numeric type preserved
                "source": "clickhouse",
                "missing": null,
            })
        );
    }

    #[test]
    fn lookup_query_binds_tokens_as_typed_params() {
        let q = LookupQuery::parse(
            "SELECT * FROM c WHERE id = ${payload:id} AND name = ${payload:name} \
             AND region = ${metadata:region} AND x = ${payload:missing} LIMIT 1",
        )
        .unwrap();
        let m = msg(
            &serde_json::json!({"id": 7, "name": "a\tb\\c"}),
            &[("region", "eu")],
        );
        let (sql, params) = q.render(&m);
        assert_eq!(
            sql,
            "SELECT * FROM c WHERE id = {p0:Int64} AND name = {p1:String} \
             AND region = {p2:String} AND x = {p3:Nullable(String)} LIMIT 1"
        );
        let values: Vec<&str> = params.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(values, ["7", "a\\tb\\\\c", "eu", "\\N"]);
        assert_eq!(params[0].0, "param_p0");
    }

    #[test]
    fn lookup_query_rejects_bad_tokens() {
        assert!(LookupQuery::parse("SELECT ${payload:id").is_err());
        assert!(LookupQuery::parse("SELECT ${env:HOME}").is_err());
        let plain = LookupQuery::parse("SELECT 1").unwrap();
        assert_eq!(
            plain.render(&msg(&serde_json::json!({}), &[])).0,
            "SELECT 1"
        );
    }

    #[test]
    fn cursor_encode_decode_roundtrip() {
        assert_eq!(
            ChCursor::decode(&ChCursor::Int(42).encode()),
            Some(ChCursor::Int(42))
        );
        assert_eq!(
            ChCursor::decode(&ChCursor::Text("2026-01-01".into()).encode()),
            Some(ChCursor::Text("2026-01-01".into()))
        );
        assert_eq!(ChCursor::decode("garbage"), None);
        assert_eq!(ChCursor::Int(7).param(), ("Int64", "7".to_string()));
    }

    #[test]
    fn extract_cursor_from_row() {
        let row = serde_json::json!({"id": 5, "name": "x"});
        assert_eq!(extract_cursor(&row, "id"), Some(ChCursor::Int(5)));
        assert_eq!(
            extract_cursor(&row, "name"),
            Some(ChCursor::Text("x".into()))
        );
        assert_eq!(extract_cursor(&row, "absent"), None);
    }
}
