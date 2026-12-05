//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

mod metadata;

use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use uuid::Uuid;

use crate::type_handler::KIND_KEY;
pub use metadata::Metadata;

/// Metadata key that links a reply to its request.
pub const CORRELATION_ID_KEY: &str = "correlation_id";
/// Metadata key for the id of the message that this one was made from.
pub const ORIGINAL_ID_KEY: &str = "mq_bridge.original_id";
/// Metadata key on a packed message: how many rows it holds.
pub const PACK_COUNT_KEY: &str = "mqb.pack.count";

/// Rows the messages hold: a block counts its records, any other message one. The count may
/// come from outside, so it is capped at one row per payload byte.
pub(crate) fn packed_rows<'a>(messages: impl IntoIterator<Item = &'a CanonicalMessage>) -> usize {
    messages
        .into_iter()
        .map(|message| {
            message
                .get_metadata(PACK_COUNT_KEY)
                .and_then(|count| count.parse::<usize>().ok())
                .map_or(1, |count| count.min(message.payload.len()).max(1))
        })
        .sum()
}

/// The unified message format.
///
/// `Serialize`/`Deserialize` are hand-written (see below) because the derived JSON
/// form wrote the payload as a per-byte array (`[123,34,…]`) — ~3.9x the payload
/// size and an `itoa` call per byte. Text payloads now cost ~1.0x, binary 1.33x.
#[derive(Debug, Clone)]
pub struct CanonicalMessage {
    pub message_id: u128,
    pub payload: Bytes,
    /// String key/value pairs next to the payload. See also [`Self::get_metadata`],
    /// [`Self::set_metadata`], [`Self::remove_metadata`] and [`Self::metadata_iter`].
    pub metadata: Metadata,
}

/// JSON field holding a base64-encoded binary payload, mutually exclusive with
/// `payload`. Mirrors the CloudEvents JSON `data` / `data_base64` split.
pub const PAYLOAD_BASE64_KEY: &str = "payload_base64";

const FIELDS_COMPACT: &[&str] = &["message_id", "payload", "metadata"];
const FIELDS_HUMAN: &[&str] = &["message_id", "payload", PAYLOAD_BASE64_KEY, "metadata"];

/// Text-based formats (JSON) get a UTF-8 payload as a plain string under `payload`
/// and a binary payload as base64 under `payload_base64`. Binary formats (msgpack)
/// already encode bytes compactly, so they keep the native representation.
impl Serialize for CanonicalMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let human_readable = serializer.is_human_readable();
        let with_metadata = !self.metadata.is_empty();
        let len = 2 + usize::from(with_metadata);
        let mut state = serializer.serialize_struct("CanonicalMessage", len)?;
        state.serialize_field("message_id", &MessageId(self.message_id))?;

        if human_readable {
            // from_utf8 bails at the first invalid byte, so binary payloads cost O(1) here.
            match std::str::from_utf8(&self.payload) {
                Ok(text) => state.serialize_field("payload", text)?,
                Err(_) => state.serialize_field(
                    PAYLOAD_BASE64_KEY,
                    &crate::support::base64_engine::encode(&self.payload),
                )?,
            }
        } else {
            state.serialize_field("payload", &self.payload)?;
        }

        if with_metadata {
            state.serialize_field("metadata", &self.metadata)?;
        }
        state.end()
    }
}

/// Wrapper so `print_uuidv7` stays the single source of truth for id formatting.
struct MessageId(u128);

impl Serialize for MessageId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        print_uuidv7(&self.0, serializer)
    }
}

/// Accepts every historical shape: `payload` as a string, as a byte array, or as
/// native bytes, plus the new `payload_base64`.
impl<'de> Deserialize<'de> for CanonicalMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let fields = if deserializer.is_human_readable() {
            FIELDS_HUMAN
        } else {
            FIELDS_COMPACT
        };
        deserializer.deserialize_struct("CanonicalMessage", fields, CanonicalMessageVisitor)
    }
}

struct CanonicalMessageVisitor;

enum Field {
    MessageId,
    Payload,
    PayloadBase64,
    Metadata,
    Ignore,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FieldVisitor;

        impl serde::de::Visitor<'_> for FieldVisitor {
            type Value = Field;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a CanonicalMessage field name")
            }

            fn visit_str<E>(self, value: &str) -> Result<Field, E>
            where
                E: serde::de::Error,
            {
                Ok(match value {
                    "message_id" => Field::MessageId,
                    "payload" => Field::Payload,
                    PAYLOAD_BASE64_KEY => Field::PayloadBase64,
                    "metadata" => Field::Metadata,
                    _ => Field::Ignore,
                })
            }
        }

        deserializer.deserialize_identifier(FieldVisitor)
    }
}

/// `u128` id newtype reusing [`deserialize_u128`].
struct MessageIdRepr(u128);

impl<'de> Deserialize<'de> for MessageIdRepr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserialize_u128(deserializer).map(MessageIdRepr)
    }
}

impl<'de> serde::de::Visitor<'de> for CanonicalMessageVisitor {
    type Value = CanonicalMessage;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("struct CanonicalMessage")
    }

    // Compact/positional encodings (msgpack writes structs as arrays).
    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        use serde::de::Error;
        let message_id: MessageIdRepr = seq
            .next_element()?
            .ok_or_else(|| A::Error::invalid_length(0, &self))?;
        let payload: Bytes = seq
            .next_element()?
            .ok_or_else(|| A::Error::invalid_length(1, &self))?;
        let metadata = seq.next_element()?.unwrap_or_default();
        Ok(CanonicalMessage {
            message_id: message_id.0,
            payload,
            metadata,
        })
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        use serde::de::Error;
        let mut message_id: Option<u128> = None;
        let mut payload: Option<Bytes> = None;
        let mut payload_base64: Option<String> = None;
        let mut metadata: Option<Metadata> = None;

        while let Some(key) = map.next_key::<Field>()? {
            match key {
                Field::MessageId => {
                    if message_id.is_some() {
                        return Err(A::Error::duplicate_field("message_id"));
                    }
                    message_id = Some(map.next_value::<MessageIdRepr>()?.0);
                }
                // `Bytes`' own visitor already accepts a string, a byte array and
                // native bytes, which covers all legacy JSON forms.
                Field::Payload => {
                    if payload.is_some() {
                        return Err(A::Error::duplicate_field("payload"));
                    }
                    payload = Some(map.next_value()?);
                }
                Field::PayloadBase64 => {
                    if payload_base64.is_some() {
                        return Err(A::Error::duplicate_field(PAYLOAD_BASE64_KEY));
                    }
                    payload_base64 = Some(map.next_value()?);
                }
                Field::Metadata => {
                    if metadata.is_some() {
                        return Err(A::Error::duplicate_field("metadata"));
                    }
                    metadata = Some(map.next_value()?);
                }
                Field::Ignore => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }

        let payload = match (payload, payload_base64) {
            (Some(_), Some(_)) => {
                return Err(A::Error::custom(
                    "payload and payload_base64 are mutually exclusive",
                ));
            }
            (Some(p), None) => p,
            (None, Some(b64)) => Bytes::from(
                crate::support::base64_engine::decode(&b64)
                    .map_err(|err| A::Error::custom(format!("invalid payload_base64: {err}")))?,
            ),
            (None, None) => return Err(A::Error::missing_field("payload")),
        };

        Ok(CanonicalMessage {
            message_id: message_id.ok_or_else(|| A::Error::missing_field("message_id"))?,
            payload,
            metadata: metadata.unwrap_or_default(),
        })
    }
}

/// Reserved prefix for framework-injected **source/provenance** metadata — the
/// per-message position a consumer read from (e.g. `mqb.src.kafka_offset`,
/// `mqb.src.nats_subject`). These keys describe where a message came from on the
/// *current* hop and are deliberately **not** forwarded: every publisher strips
/// keys with this prefix when serializing metadata to the wire/store (via
/// [`CanonicalMessage::strip_source_metadata`] or [`is_source_metadata_key`]), so
/// they do not accumulate across chained endpoints (http → nats → kafka → mongodb).
/// **Any new metadata-serializing publisher must do the same.**
/// Application metadata (user headers, `reply_to`, `correlation_id`, …) is not
/// prefixed and propagates as before.
pub const SOURCE_METADATA_PREFIX: &str = "mqb.src.";

/// Whether `key` is framework-injected source metadata that must not be forwarded.
/// See [`SOURCE_METADATA_PREFIX`].
#[inline]
pub fn is_source_metadata_key(key: &str) -> bool {
    key.starts_with(SOURCE_METADATA_PREFIX)
}

/// Metadata key holding a message's business identity, set by the `id` middleware.
///
/// Deliberately outside [`SOURCE_METADATA_PREFIX`]: an identity describes the *record*, not the
/// hop it was read on, so it propagates downstream instead of being stripped. Unlike
/// `message_id` (a `u128`) it keeps the key in its original string form, so a sink can use it
/// verbatim.
pub const MESSAGE_IDENTITY_KEY: &str = "mqb.id";

/// Whether the deprecated `MQB_SOURCE_METADATA` compatibility fallback is enabled.
///
/// Off by default — the per-message origin (topic/subject/queue, offset, …) is only
/// needed when consuming a wildcard/pattern subscription and you must recover where
/// each message actually came from (e.g. dead-letter routing). New configurations should use
/// `source_metadata: true` on the relevant source configuration. The environment variable remains
/// for one compatibility release; its value is read once and cached. Stripping/anti-spoofing of
/// `mqb.src.*` stays active regardless, so these keys never propagate downstream.
/// See [`SOURCE_METADATA_PREFIX`].
pub fn source_metadata_enabled() -> bool {
    #[cfg(test)]
    {
        if let Some(forced) = TEST_FORCE_SOURCE_METADATA.with(|c| c.get()) {
            return forced;
        }
    }
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MQB_SOURCE_METADATA")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    })
}

/// Resolve endpoint-local provenance with the legacy environment fallback once at consumer
/// construction time, never in a message-processing loop.
#[inline]
pub fn source_metadata_enabled_for_endpoint(explicit: bool) -> bool {
    explicit || source_metadata_enabled()
}

#[cfg(test)]
thread_local! {
    /// Per-thread override for [`source_metadata_enabled`] in unit tests, so tests can
    /// exercise the enabled/disabled paths deterministically without touching the
    /// process-global env var. `None` falls back to the env-derived default.
    static TEST_FORCE_SOURCE_METADATA: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Guard that restores the test-only per-thread source metadata override.
// Only referenced by endpoint test modules (nats/mqtt), so it looks unused under
// feature sets that exclude them.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) struct SourceMetadataTestOverride {
    previous: Option<bool>,
}

#[cfg(test)]
impl Drop for SourceMetadataTestOverride {
    fn drop(&mut self) {
        TEST_FORCE_SOURCE_METADATA.with(|c| c.set(self.previous));
    }
}

/// Force [`source_metadata_enabled`] to a value on the current thread (test-only).
#[cfg(test)]
#[must_use]
#[allow(dead_code)]
pub(crate) fn force_source_metadata_for_test(value: Option<bool>) -> SourceMetadataTestOverride {
    let previous = TEST_FORCE_SOURCE_METADATA.with(|c| {
        let prev = c.get();
        c.set(value);
        prev
    });
    SourceMetadataTestOverride { previous }
}

pub fn print_uuidv7<S>(value: &u128, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(fast_uuid_v7::format_uuid(*value).as_ref())
}

/// Custom deserializer for u128 that handles UUID strings, hex, and numeric formats.
pub fn deserialize_u128<'de, D>(deserializer: D) -> Result<u128, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    u128_from_json(&val).map_err(serde::de::Error::custom)
}

/// Reads a message id written as a UUID, as `0x`-prefixed hex or as a decimal number.
pub(crate) fn parse_message_id(s: &str) -> Option<u128> {
    if let Ok(uuid) = Uuid::parse_str(s) {
        Some(uuid.as_u128())
    } else if s.starts_with("0x") || s.starts_with("0X") {
        u128::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
    } else {
        s.parse().ok()
    }
}

pub(crate) fn u128_from_json(val: &serde_json::Value) -> Result<u128, String> {
    if let Some(s) = val.as_str() {
        if let Some(n) = parse_message_id(s) {
            return Ok(n);
        }
    } else if let Some(n) = val.as_u64() {
        return Ok(n as u128);
    } else if let Some(n) = val.as_i64() {
        if n < 0 {
            return Err("message_id cannot be negative".to_string());
        }
        return Ok(n as u128);
    } else if val.is_number() {
        // Fallback for large numeric literals that don't fit in u64/i64
        if let Ok(n) = serde_json::from_value::<u128>(val.clone()) {
            return Ok(n);
        }
    } else if let Some(oid) = val.get("$oid").and_then(|v| v.as_str()) {
        if let Ok(n) = u128::from_str_radix(oid, 16) {
            return Ok(n);
        }
    }
    if let Some(s) = val.as_str() {
        // Any other string id (`"j1"`, an application key, a foreign system's id) is
        // folded into a stable u128 instead of failing. Rejecting it used to make a
        // whole JSON line unparseable, and a `file`/`json` source then silently kept
        // the line as an opaque raw payload, discarding its own `metadata`.
        return Ok(hashed_id(string_id_hash(), &[s.as_bytes()]));
    }
    Err("Invalid u128 format".to_string())
}

/// Read access to a message, owned or lent, for evaluating a filter expression.
pub trait MessageView {
    fn payload(&self) -> &[u8];
    fn get_metadata(&self, key: &str) -> Option<&str>;
    fn metadata_iter(&self) -> impl Iterator<Item = (&str, &str)>;
}

impl MessageView for CanonicalMessage {
    fn payload(&self) -> &[u8] {
        &self.payload
    }

    fn get_metadata(&self, key: &str) -> Option<&str> {
        CanonicalMessage::get_metadata(self, key)
    }

    fn metadata_iter(&self) -> impl Iterator<Item = (&str, &str)> {
        CanonicalMessage::metadata_iter(self)
    }
}

/// Hash that folds a key into a deterministic 128-bit `message_id`.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum IdHash {
    /// FNV-1a, 128-bit. Default: the ids earlier releases produced, so existing dedup state keeps matching.
    #[default]
    Fnv1a,
    /// First 128 bits of SHA-256. Collision-resistant, but every id changes, so dedup state from `fnv1a` no longer matches.
    Sha256,
}

const ID_HASH_UNSET: u8 = 0;
const ID_HASH_FNV1A: u8 = 1;
const ID_HASH_SHA256: u8 = 2;
static STRING_ID_HASH: AtomicU8 = AtomicU8::new(ID_HASH_UNSET);

/// Choose the hash that folds a non-numeric, non-UUID string `message_id` into a `u128`,
/// for the whole process. Call once at startup, before any message is parsed.
///
/// Defaults to [`IdHash::Fnv1a`], or to the `MQB_ID_HASH` environment variable
/// (`fnv1a` / `sha256`) when it is set. Switching changes every such id, so a dedup store
/// or unique-keyed sink filled under the other hash no longer recognises replays.
pub fn set_string_id_hash(hash: IdHash) {
    STRING_ID_HASH.store(id_hash_code(hash), Ordering::Relaxed);
}

/// The hash in effect for string `message_id`s; see [`set_string_id_hash`].
pub fn string_id_hash() -> IdHash {
    let code = match STRING_ID_HASH.load(Ordering::Relaxed) {
        ID_HASH_UNSET => {
            let from_env = match std::env::var("MQB_ID_HASH") {
                Ok(v) if v.trim().eq_ignore_ascii_case("sha256") => IdHash::Sha256,
                Ok(v) if !v.trim().eq_ignore_ascii_case("fnv1a") && !v.trim().is_empty() => {
                    tracing::warn!("MQB_ID_HASH={v} is not `fnv1a` or `sha256`; using fnv1a");
                    IdHash::Fnv1a
                }
                _ => IdHash::Fnv1a,
            };
            // Lose to a concurrent `set_string_id_hash` rather than overwrite it.
            let _ = STRING_ID_HASH.compare_exchange(
                ID_HASH_UNSET,
                id_hash_code(from_env),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            STRING_ID_HASH.load(Ordering::Relaxed)
        }
        code => code,
    };
    if code == ID_HASH_SHA256 {
        IdHash::Sha256
    } else {
        IdHash::Fnv1a
    }
}

fn id_hash_code(hash: IdHash) -> u8 {
    match hash {
        IdHash::Fnv1a => ID_HASH_FNV1A,
        IdHash::Sha256 => ID_HASH_SHA256,
    }
}

/// A deterministic 128-bit id for `parts`, stable across processes and releases.
///
/// [`IdHash::Fnv1a`] matches the ids earlier releases produced; [`IdHash::Sha256`] (its
/// first 128 bits) is as collision-resistant as a random UUID.
pub(crate) fn hashed_id(hash: IdHash, parts: &[&[u8]]) -> u128 {
    match hash {
        IdHash::Fnv1a => {
            const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
            const PRIME: u128 = 0x0000000001000000000000000000013b;
            let mut h = OFFSET;
            for b in parts.iter().flat_map(|part| part.iter()) {
                h ^= *b as u128;
                h = h.wrapping_mul(PRIME);
            }
            h
        }
        IdHash::Sha256 => {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            for part in parts {
                hasher.update(part);
            }
            let digest = hasher.finalize();
            u128::from_be_bytes(digest[..16].try_into().expect("SHA-256 is 32 bytes"))
        }
    }
}

/// Parse a message id from a string, accepting the same formats as the JSON
/// deserializer: a UUID string, a `0x`-prefixed hex literal, or a decimal
/// integer. Any other string is hashed into a stable id. Used by the language
/// bindings so id parsing stays identical across Rust, Python, and Node.
pub fn message_id_from_str(id: &str) -> Result<u128, String> {
    u128_from_json(&serde_json::Value::String(id.to_string()))
        .map_err(|err| format!("invalid message id '{id}': {err}"))
}

/// Format a u128 message id as a canonical UUID string (the inverse of
/// [`message_id_from_str`] for UUID-shaped ids).
pub fn format_message_id(id: u128) -> String {
    fast_uuid_v7::format_uuid(id).to_string()
}

impl CanonicalMessage {
    pub fn new(payload: Vec<u8>, message_id: Option<u128>) -> Self {
        Self {
            message_id: message_id.unwrap_or_else(fast_uuid_v7::gen_id_with_sub_ms_4),
            payload: Bytes::from(payload),
            metadata: Metadata::new(),
        }
    }

    pub fn new_bytes(payload: Bytes, message_id: Option<u128>) -> Self {
        Self {
            message_id: message_id.unwrap_or_else(fast_uuid_v7::gen_id_with_sub_ms_4),
            payload,
            metadata: Metadata::new(),
        }
    }

    pub fn from_type<T: Serialize>(data: &T) -> Result<Self, serde_json::Error> {
        let bytes = serde_json::to_vec(data)?;
        Ok(Self::new(bytes, None))
    }

    pub fn from_vec(payload: impl Into<Vec<u8>>) -> Self {
        Self::new(payload.into(), None)
    }

    pub fn set_id(&mut self, id: u128) {
        self.message_id = id;
    }

    /// Remove framework-injected source/provenance metadata (`mqb.src.*`) in place.
    /// Call before serializing an outbound message to the wire/store so per-hop
    /// cursor keys don't accumulate across endpoints. See [`SOURCE_METADATA_PREFIX`].
    #[inline]
    pub fn strip_source_metadata(&mut self) {
        self.metadata.retain(|key, _| !is_source_metadata_key(key));
    }

    pub fn from_json(payload: serde_json::Value) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct IdExtractor {
            #[serde(deserialize_with = "deserialize_u128")]
            id: u128,
        }

        let mut message_id = None;
        for key in ["message_id", "id", "_id"] {
            if let Some(v) = payload.get(key) {
                // Use from_value with a helper struct to leverage deserialize_u128
                // and produce a proper serde_json::Error on failure.
                let mut map = serde_json::Map::new();
                map.insert("id".to_string(), v.clone());
                let extractor: IdExtractor =
                    serde_json::from_value(serde_json::Value::Object(map))?;
                message_id = Some(extractor.id);
                break;
            }
        }

        let bytes = serde_json::to_vec(&payload)?;
        Ok(Self::new(bytes, message_id))
    }

    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.payload)
    }

    /// Returns the payload as a UTF-8 lossy string.
    pub fn get_payload_str(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.payload)
    }

    /// Sets the payload of this message to the given string.
    pub fn set_payload_str(&mut self, payload: impl Into<String>) {
        self.payload = Bytes::from(payload.into());
    }

    pub fn with_metadata(mut self, metadata: HashMap<String, String>) -> Self {
        self.metadata = metadata.into();
        self
    }

    /// The metadata value of `key`.
    pub fn get_metadata(&self, key: &str) -> Option<&str> {
        self.metadata.get(key)
    }

    /// Sets the metadata value of `key`, returning the value it had.
    pub fn set_metadata(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Option<String> {
        self.metadata.insert(key, value)
    }

    /// Removes `key` from the metadata, returning its value.
    pub fn remove_metadata(&mut self, key: &str) -> Option<String> {
        self.metadata.remove(key)
    }

    /// The metadata pairs, in no particular order.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.metadata.iter()
    }

    /// True if the metadata holds `key`.
    pub fn has_metadata(&self, key: &str) -> bool {
        self.metadata.contains_key(key)
    }

    /// Number of metadata pairs.
    pub fn metadata_len(&self) -> usize {
        self.metadata.len()
    }

    /// Builds a message from its parts without generating an id.
    #[cfg_attr(not(any(feature = "file", feature = "mongodb")), allow(dead_code))]
    pub(crate) fn from_parts(message_id: u128, payload: Bytes, metadata: Metadata) -> Self {
        Self {
            message_id,
            payload,
            metadata,
        }
    }

    /// Reserves room for `additional` more metadata pairs.
    pub fn reserve_metadata(&mut self, additional: usize) {
        self.metadata.reserve(additional);
    }

    /// True if there is no metadata.
    pub fn metadata_is_empty(&self) -> bool {
        self.metadata.is_empty()
    }

    /// Sets every pair, replacing existing keys.
    pub fn extend_metadata<K, V>(&mut self, pairs: impl IntoIterator<Item = (K, V)>)
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        self.metadata.extend(pairs);
    }

    /// Like [`extend_metadata`](Self::extend_metadata), for pairs from outside. Senders must not
    /// set the reserved `mqb.src.*` keys, so those are left out.
    #[allow(dead_code)] // Every caller is behind an endpoint feature.
    pub(crate) fn extend_received_metadata<K, V>(&mut self, pairs: impl IntoIterator<Item = (K, V)>)
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let pairs = pairs.into_iter();
        self.extend_metadata(pairs.filter(|(key, _)| !is_source_metadata_key(key.as_ref())));
    }

    /// The metadata to send on. The reserved `mqb.src.*` keys only describe this hop.
    #[allow(dead_code)] // Every caller is behind an endpoint feature.
    pub(crate) fn forwarded_metadata(&self) -> impl Iterator<Item = (&str, &str)> {
        self.metadata_iter()
            .filter(|(key, _)| !is_source_metadata_key(key))
    }

    /// Where a reply goes, and the correlation id it needs.
    #[allow(dead_code)] // Every caller is behind an endpoint feature.
    pub(crate) fn reply_address(&self) -> (Option<String>, Option<String>) {
        (
            self.get_metadata("reply_to").map(str::to_owned),
            self.get_correlation_id().map(str::to_owned),
        )
    }

    /// Returns the correlation id, and sets a new one first if there is none.
    pub(crate) fn ensure_correlation_id(&mut self) -> String {
        if let Some(id) = self.get_correlation_id() {
            return id.to_owned();
        }
        let id = fast_uuid_v7::gen_id_string();
        self.set_correlation_id(&id);
        id
    }

    /// Keeps only the pairs for which `keep` returns true.
    pub fn retain_metadata(&mut self, keep: impl FnMut(&str, &str) -> bool) {
        self.metadata.retain(keep);
    }

    pub fn get_correlation_id(&self) -> Option<&str> {
        self.get_metadata(CORRELATION_ID_KEY)
    }

    pub fn set_correlation_id(&mut self, id: impl AsRef<str>) {
        self.set_metadata(CORRELATION_ID_KEY, id);
    }

    /// The id of the message that this one was made from, if it was set. This isn't
    /// [`Self::message_id`], and setting it doesn't change that id.
    pub fn get_original_id(&self) -> Option<&str> {
        self.get_metadata(ORIGINAL_ID_KEY)
    }

    pub fn set_original_id(&mut self, id: impl AsRef<str>) {
        self.set_metadata(ORIGINAL_ID_KEY, id);
    }

    /// Removes all metadata.
    pub fn clear_metadata(&mut self) {
        self.metadata.clear();
    }

    pub fn with_metadata_kv(mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        self.metadata.insert(key, value);
        self
    }

    pub fn with_type_key(mut self, kind: impl AsRef<str>) -> Self {
        self.metadata.insert(KIND_KEY, kind);
        self
    }

    pub fn with_raw_format(mut self) -> Self {
        self.metadata.insert("mq_bridge.original_format", "raw");
        self
    }
}

impl From<&str> for CanonicalMessage {
    fn from(s: &str) -> Self {
        Self::new(s.as_bytes().into(), None)
    }
}

impl From<String> for CanonicalMessage {
    fn from(s: String) -> Self {
        Self::new(s.into_bytes(), None)
    }
}

impl From<Vec<u8>> for CanonicalMessage {
    fn from(v: Vec<u8>) -> Self {
        Self::new(v, None)
    }
}

impl From<serde_json::Value> for CanonicalMessage {
    fn from(v: serde_json::Value) -> Self {
        // `from_json` only fails on an `id` field it cannot read as a message id
        // (`{"id": -1}`); the payload is still valid, so it gets a generated id.
        match serde_json::to_vec(&v) {
            Ok(bytes) => Self::from_json(v).unwrap_or_else(|_| Self::new(bytes, None)),
            Err(_) => Self::new(v.to_string().into_bytes(), None),
        }
    }
}

/// A context object that holds metadata and identification for a message,
/// separated from the payload. Useful for typed handlers.
#[derive(Debug, Clone)]
pub struct MessageContext {
    pub message_id: u128,
    /// See also [`Self::get_metadata`] and [`Self::metadata_iter`].
    pub metadata: Metadata,
}

impl MessageContext {
    /// The metadata value of `key`.
    pub fn get_metadata(&self, key: &str) -> Option<&str> {
        self.metadata.get(key)
    }

    /// Sets the metadata value of `key`, returning the value it had.
    pub fn set_metadata(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Option<String> {
        self.metadata.insert(key, value)
    }

    /// Removes `key` from the metadata, returning its value.
    pub fn remove_metadata(&mut self, key: &str) -> Option<String> {
        self.metadata.remove(key)
    }

    /// The metadata pairs, in no particular order.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.metadata.iter()
    }
}

impl From<CanonicalMessage> for MessageContext {
    fn from(msg: CanonicalMessage) -> Self {
        Self {
            message_id: msg.message_id,
            metadata: msg.metadata,
        }
    }
}

#[doc(hidden)]
pub mod tracing_support {
    use super::CanonicalMessage;

    /// A helper struct to lazily format a slice of message IDs for tracing.
    /// The collection and formatting only occurs if the trace is enabled.
    pub struct LazyMessageIds<'a>(pub &'a [CanonicalMessage]);

    impl<'a> std::fmt::Debug for LazyMessageIds<'a> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let ids: Vec<String> = self
                .0
                .iter()
                .map(|m| format!("{:032x}", m.message_id))
                .collect();
            f.debug_list().entries(ids).finish()
        }
    }
}

#[doc(hidden)]
pub mod macro_support {
    use super::CanonicalMessage;
    use serde::Serialize;

    pub trait Fallback {
        fn convert(&self) -> CanonicalMessage;
    }

    impl<T: Serialize> Fallback for Wrap<T> {
        fn convert(&self) -> CanonicalMessage {
            CanonicalMessage::from_type(&self.0).expect("Serialization failed in msg! macro")
        }
    }

    pub struct Wrap<T>(pub T);

    impl<T> Wrap<T>
    where
        T: Into<CanonicalMessage> + Clone,
    {
        pub fn convert(&self) -> CanonicalMessage {
            self.0.clone().into()
        }
    }
}

/// A macro to create a `CanonicalMessage` easily.
///
/// Examples:
/// ```rust
/// use mq_bridge::msg;
///
/// let m1 = msg!("hello");
/// let m2 = msg!("hello", "greeting");
/// let m3 = msg!("hello", "kind" => "greeting");
///
/// #[derive(serde::Serialize, Clone)]
/// struct MyData { val: i32 }
/// let m4 = msg!(MyData { val: 42 }, "my_type");
/// ```
#[macro_export]
macro_rules! msg {
    ($payload:expr $(, $key:expr => $val:expr)* $(,)?) => {
        {
            #[allow(unused_imports)]
            use $crate::canonical_message::macro_support::{Wrap, Fallback};
            #[allow(unused_mut)]
            let mut message = Wrap($payload).convert();
            $(
                message = message.with_metadata_kv($key, $val);
            )*
            message
        }
    };
    ($payload:expr, $kind:expr $(,)?) => {
        {
            #[allow(unused_imports)]
            use $crate::canonical_message::macro_support::{Wrap, Fallback};
            let mut message = Wrap($payload).convert();
            message = message.with_type_key($kind);
            message
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_accessors_read_and_write_the_map() {
        let mut msg = CanonicalMessage::from("x");
        assert_eq!(msg.set_metadata("kind", "order"), None);
        assert_eq!(msg.get_metadata("kind"), Some("order"));
        assert_eq!(msg.metadata_iter().collect::<Vec<_>>(), [("kind", "order")]);
        assert_eq!(msg.remove_metadata("kind").as_deref(), Some("order"));
        assert!(msg.metadata.is_empty());
    }

    /// An ordinary string id must not make the whole envelope unparseable — a
    /// `file`/`json` source used to keep such a line as an opaque raw payload and throw
    /// away its `metadata`.
    #[test]
    fn arbitrary_string_message_id_is_hashed_not_rejected() {
        let line = r#"{"message_id":"j1","payload":"hello","metadata":{"k":"v"}}"#;
        let msg: CanonicalMessage = serde_json::from_str(line).unwrap();
        assert_eq!(msg.payload, Bytes::from_static(b"hello"));
        assert_eq!(msg.metadata.get("k").unwrap(), "v");

        // Stable: the same string always maps to the same id, and different ones differ.
        let again: CanonicalMessage = serde_json::from_str(line).unwrap();
        assert_eq!(msg.message_id, again.message_id);
        assert_ne!(msg.message_id, message_id_from_str("j2").unwrap());

        // The documented forms keep their exact value.
        assert_eq!(message_id_from_str("42").unwrap(), 42);
        assert_eq!(
            message_id_from_str("019fd574-0000-7000-8000-000000000001").unwrap(),
            Uuid::parse_str("019fd574-0000-7000-8000-000000000001")
                .unwrap()
                .as_u128()
        );
    }

    /// A UTF-8 payload becomes a plain JSON string, not a byte array.
    #[test]
    fn json_utf8_payload_is_a_string() {
        let msg = CanonicalMessage::new(b"{\"a\":1}".to_vec(), Some(42));
        let json = String::from_utf8(serde_json::to_vec(&msg).unwrap()).unwrap();
        assert!(json.contains(r#""payload":"{\"a\":1}""#), "{json}");
        assert!(!json.contains('['), "{json}");
        assert!(!json.contains(PAYLOAD_BASE64_KEY), "{json}");

        let back: CanonicalMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload, msg.payload);
        assert_eq!(back.message_id, 42);
    }

    #[test]
    fn json_binary_payload_is_base64() {
        let msg = CanonicalMessage::new(vec![0xFF, 0x00, 0xFE], Some(7));
        let json = String::from_utf8(serde_json::to_vec(&msg).unwrap()).unwrap();
        assert!(json.contains(r#""payload_base64":"/wD+""#), "{json}");
        assert!(!json.contains(r#""payload""#), "{json}");

        let back: CanonicalMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload.as_ref(), &[0xFF, 0x00, 0xFE]);
        assert_eq!(back.message_id, 7);
    }

    /// Metadata still round-trips and is still omitted when empty.
    #[test]
    fn json_metadata_round_trip() {
        let mut msg = CanonicalMessage::new(b"hi".to_vec(), Some(1));
        assert!(
            !String::from_utf8(serde_json::to_vec(&msg).unwrap())
                .unwrap()
                .contains("metadata")
        );

        msg.metadata.insert("kind", "Order");
        let back: CanonicalMessage =
            serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap();
        assert_eq!(back.metadata.get("kind"), Some("Order"));
    }

    /// The legacy verbose byte-array form is still read.
    #[test]
    fn json_reads_legacy_byte_array() {
        let msg: CanonicalMessage =
            serde_json::from_str(r#"{"message_id":"1","payload":[104,105]}"#).unwrap();
        assert_eq!(msg.payload.as_ref(), b"hi");
        assert_eq!(msg.message_id, 1);
    }

    /// A string payload already deserialized to its raw UTF-8 bytes before this
    /// change; that must not shift to base64 decoding.
    #[test]
    fn json_reads_string_payload_verbatim() {
        let msg: CanonicalMessage =
            serde_json::from_str(r#"{"message_id":"1","payload":"hi"}"#).unwrap();
        assert_eq!(msg.payload.as_ref(), b"hi");
    }

    #[test]
    fn json_rejects_both_payload_fields() {
        let err = serde_json::from_str::<CanonicalMessage>(
            r#"{"message_id":"1","payload":"hi","payload_base64":"aGk="}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn json_rejects_invalid_base64() {
        let err = serde_json::from_str::<CanonicalMessage>(
            r#"{"message_id":"1","payload_base64":"!!!!"}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid payload_base64"), "{err}");
    }

    /// The msgpack IPC transport must keep native bytes — no base64, no array.
    #[test]
    fn msgpack_keeps_native_bytes() {
        let payload: Vec<u8> = (0..=255u8).collect();
        let msg = CanonicalMessage::new(payload.clone(), Some(9));
        let encoded = rmp_serde::to_vec(&msg).unwrap();
        assert!(
            encoded.len() < payload.len() + 64,
            "msgpack payload was not native bytes: {} bytes",
            encoded.len()
        );

        let back: CanonicalMessage = rmp_serde::from_slice(&encoded).unwrap();
        assert_eq!(back.payload.as_ref(), payload.as_slice());
        assert_eq!(back.message_id, 9);
    }

    #[test]
    fn source_metadata_key_detection() {
        assert!(is_source_metadata_key("mqb.src.kafka_offset"));
        assert!(is_source_metadata_key("mqb.src.nats_subject"));
        assert!(!is_source_metadata_key("kind"));
        assert!(!is_source_metadata_key("reply_to"));
        assert!(!is_source_metadata_key("correlation_id"));
        // The reserved prefix itself is the boundary.
        assert_eq!(SOURCE_METADATA_PREFIX, "mqb.src.");
    }

    #[test]
    fn explicit_source_metadata_does_not_depend_on_the_legacy_environment() {
        let _legacy_disabled = force_source_metadata_for_test(Some(false));
        assert!(source_metadata_enabled_for_endpoint(true));
        assert!(!source_metadata_enabled_for_endpoint(false));
    }

    #[test]
    fn test_message_id_parsing() {
        // String UUID
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let msg = CanonicalMessage::from_json(json!({ "id": uuid })).unwrap();
        assert_eq!(msg.message_id, 113059749145936325402354257176981405696);

        // Hex string
        let msg = CanonicalMessage::from_json(json!({ "id": "0xFF" })).unwrap();
        assert_eq!(msg.message_id, 255);

        // Numeric
        let msg = CanonicalMessage::from_json(json!({ "id": 100 })).unwrap();
        assert_eq!(msg.message_id, 100);

        // Negative numeric
        let msg_err = CanonicalMessage::from_json(json!({ "id": -1 }));
        assert!(msg_err.is_err());

        // Mongo OID
        let oid = "507f1f77bcf86cd799439011";
        let msg = CanonicalMessage::from_json(json!({ "_id": { "$oid": oid } })).unwrap();
        let expected = u128::from_str_radix(oid, 16).unwrap();
        assert_eq!(msg.message_id, expected);
    }

    #[test]
    fn test_message_id_from_str_helper() {
        // The string helper the bindings call accepts the same formats as the
        // JSON path: UUID, 0x-hex, and decimal.
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(
            message_id_from_str(uuid).unwrap(),
            113059749145936325402354257176981405696
        );
        assert_eq!(message_id_from_str("0xFF").unwrap(), 255);
        assert_eq!(message_id_from_str("100").unwrap(), 100);
        // Anything else is hashed rather than rejected, and stably so.
        assert_eq!(
            message_id_from_str("not-an-id").unwrap(),
            message_id_from_str("not-an-id").unwrap()
        );
        assert_ne!(
            message_id_from_str("not-an-id").unwrap(),
            message_id_from_str("also-not-an-id").unwrap()
        );
        // Pinned: dedup stores hold these ids across releases. The default must stay the
        // FNV-1a id 0.4.15 produced, so an update never invalidates existing dedup state.
        assert_eq!(
            message_id_from_str("not-an-id").unwrap(),
            0x3c3017d95205dfc16efe5d0be8368354
        );
        assert_eq!(
            hashed_id(IdHash::Sha256, &[b"not-an-id"]),
            0x4e60bf522c63daf90c048a963f1114ab
        );

        // A UUID id round-trips through format_message_id unchanged.
        let id = message_id_from_str(uuid).unwrap();
        assert_eq!(format_message_id(id), uuid);
    }

    #[test]
    fn test_metadata_builder() {
        let msg = CanonicalMessage::new(b"payload".to_vec(), None)
            .with_metadata_kv("key1", "val1")
            .with_type_key("my_type");

        assert_eq!(msg.metadata.get("key1"), Some("val1"));
        assert_eq!(msg.metadata.get("kind"), Some("my_type"));
    }
}
