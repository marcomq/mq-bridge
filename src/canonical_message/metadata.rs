//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! [`Metadata`]: the string pairs of a message, in one buffer.
//!
//! What each operation costs, for a message with `n` pairs:
//!
//! | Operation | Allocates | Work |
//! |---|---|---|
//! | `get`, `contains_key`, `iter`, `len` | never | walks up to `n` entries |
//! | `insert` of a new key | the buffer on the first pair (at least 256 bytes), later only when it grows | walks `n` entries |
//! | `insert` of an existing key, `remove` | the old value as a `String`, which they return | walks and rewrites the buffer |
//! | `extend` with more than 64 pairs | a `HashMap` of the pairs after the 64th | linear instead of `n²` |
//!
//! A message without metadata allocates nothing.

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

/// Keys most routes set. Stored as a one-byte [`Tag`], such an entry has no key text and no key
/// length, and a lookup compares one byte instead of the text.
const KNOWN: [&str; 9] = [
    super::CORRELATION_ID_KEY,
    super::ORIGINAL_ID_KEY,
    "reply_to",
    "kind",
    "mq_bridge.message_id",
    "mq_bridge.original_format",
    "http_method",
    "http_path",
    "http_query",
];

/// String key/value pairs of a message, stored one after another in one buffer, so a message
/// with a few entries needs one allocation.
///
/// Each entry is laid out as follows (lengths are `u32` in native byte order):
///
/// | Part | Size | Present |
/// |---|---|---|
/// | `Tag` | 1 byte | always |
/// | key length, key | 4 + n bytes | only for `Tag::CUSTOM` |
/// | value length, value | 4 + n bytes | always |
///
/// `write_entry` is the only writer and `read_entry` the only reader of this layout.
#[derive(Clone, Default)]
pub struct Metadata(Vec<u8>);

/// The first byte of an entry: which known key it is, or that its key follows as text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Tag(u8);

impl Tag {
    /// The key isn't in [`KNOWN`] and follows as text. Any number of entries can have it.
    const CUSTOM: Tag = Tag(0);

    fn of(key: &str) -> Tag {
        let index = KNOWN.iter().position(|known| *known == key);
        index.map_or(Tag::CUSTOM, |index| Tag(index as u8 + 1))
    }

    fn known_key(self) -> &'static str {
        KNOWN[usize::from(self.0) - 1]
    }
}

/// One decoded entry. Key and value stay bytes until they are needed as text.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Entry<'a> {
    tag: Tag,
    key: &'a [u8],
    value: &'a [u8],
}

impl<'a> Entry<'a> {
    fn is(&self, tag: Tag, key: &str) -> bool {
        // The tag is enough for a known key; custom keys share one, so compare their text.
        self.tag == tag && (tag != Tag::CUSTOM || self.key == key.as_bytes())
    }

    fn texts(&self) -> (&'a str, &'a str) {
        (text(self.key), text(self.value))
    }
}

fn text(bytes: &[u8]) -> &str {
    debug_assert!(std::str::from_utf8(bytes).is_ok());
    // SAFETY: `write_entry` is the only writer and stores whole `&str`s; `read_entry` slices
    // the buffer at the lengths it wrote, so every key and value it yields is valid UTF-8.
    unsafe { std::str::from_utf8_unchecked(bytes) }
}

fn write_entry(buffer: &mut Vec<u8>, tag: Tag, key: &str, value: &str) {
    fn sized(buffer: &mut Vec<u8>, text: &str) {
        let len = u32::try_from(text.len()).expect("a metadata text under 4 GiB");
        buffer.extend_from_slice(&len.to_ne_bytes());
        buffer.extend_from_slice(text.as_bytes());
    }
    buffer.push(tag.0);
    if tag == Tag::CUSTOM {
        sized(buffer, key);
    }
    sized(buffer, value);
}

/// Reads the entry at the start of `rest` and moves `rest` past it.
fn read_entry<'a>(rest: &mut &'a [u8]) -> Option<Entry<'a>> {
    fn sized<'a>(rest: &mut &'a [u8]) -> &'a [u8] {
        let (len, tail) = rest.split_first_chunk().expect("a length");
        let (data, tail) = tail.split_at(u32::from_ne_bytes(*len) as usize);
        *rest = tail;
        data
    }
    let (&tag, tail) = rest.split_first()?;
    *rest = tail;
    let tag = Tag(tag);
    let key = match tag {
        Tag::CUSTOM => sized(rest),
        known => known.known_key().as_bytes(),
    };
    Some(Entry {
        tag,
        key,
        value: sized(rest),
    })
}

/// The entries of a buffer, in the order they were written.
pub struct Entries<'a>(&'a [u8]);

impl<'a> Iterator for Entries<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        read_entry(&mut self.0).map(|entry| entry.texts())
    }
}

impl Metadata {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let tag = Tag::of(key);
        let mut entries = self.entries();
        entries
            .find(|entry| entry.is(tag, key))
            .map(|entry| text(entry.value))
    }

    fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        let mut rest = self.0.as_slice();
        std::iter::from_fn(move || read_entry(&mut rest))
    }

    /// Sets the value of `key`, returning the value it had.
    pub fn insert(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Option<String> {
        let previous = self.remove(key.as_ref());
        self.push(key.as_ref(), value.as_ref());
        previous
    }

    /// Adds a pair whose key isn't there yet. The first pair allocates the buffer.
    fn push(&mut self, key: &str, value: &str) {
        if self.0.is_empty() {
            self.reserve(1);
        }
        write_entry(&mut self.0, Tag::of(key), key, value);
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let value = self.get(key)?.to_owned();
        self.retain(|other, _| other != key);
        Some(value)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.entries().count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Bytes the pairs take, about what they take written out as JSON.
    #[cfg_attr(not(any(feature = "file", feature = "object-store")), allow(dead_code))]
    pub(crate) fn byte_len(&self) -> usize {
        self.0.len()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn iter(&self) -> Entries<'_> {
        Entries(&self.0)
    }

    /// Makes room for this many pairs of average size (40 bytes: tag, two lengths, 31 bytes of
    /// text), and at least for a typical message.
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional.saturating_mul(40).max(256));
    }

    /// Keeps only the pairs for which `keep` returns true.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        // Taken out, so that a panic in `keep` can't leave half-moved pairs behind.
        let mut buffer = std::mem::take(&mut self.0);
        let (mut start, mut kept) = (0, 0);
        while start < buffer.len() {
            let mut rest = &buffer[start..];
            let entry = read_entry(&mut rest).map(|entry| entry.texts());
            let keep = entry.is_some_and(|(key, value)| keep(key, value));
            let end = buffer.len() - rest.len();
            if keep {
                buffer.copy_within(start..end, kept);
                kept += end - start;
            }
            start = end;
        }
        buffer.truncate(kept);
        self.0 = buffer;
    }
}

impl<'a> IntoIterator for &'a Metadata {
    type Item = (&'a str, &'a str);
    type IntoIter = Entries<'a>;

    fn into_iter(self) -> Self::IntoIter {
        Entries(&self.0)
    }
}

impl<K: AsRef<str>, V: AsRef<str>> Extend<(K, V)> for Metadata {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        let mut iter = iter.into_iter();
        for (key, value) in iter.by_ref().take(64) {
            self.insert(key, value);
        }
        // `insert` searches all pairs, which takes too long for thousands of them.
        let rest: Vec<(String, String)> = iter
            .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect();
        if !rest.is_empty() {
            // Each key keeps its last value, written in the order the pairs came.
            let last: HashMap<&str, usize> = (rest.iter().enumerate())
                .map(|(index, (key, _))| (key.as_str(), index))
                .collect();
            self.retain(|key, _| !last.contains_key(key));
            for (index, (key, value)) in rest.iter().enumerate() {
                if last[key.as_str()] == index {
                    self.push(key, value);
                }
            }
        }
    }
}

impl<K: AsRef<str>, V: AsRef<str>> FromIterator<(K, V)> for Metadata {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut metadata = Self::new();
        metadata.extend(iter);
        metadata
    }
}

impl From<HashMap<String, String>> for Metadata {
    fn from(map: HashMap<String, String>) -> Self {
        map.into_iter().collect()
    }
}

impl From<Metadata> for HashMap<String, String> {
    fn from(metadata: Metadata) -> Self {
        metadata
            .iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }
}

/// The order of the pairs doesn't matter.
impl PartialEq for Metadata {
    fn eq(&self, other: &Self) -> bool {
        let [mut left, mut right] = [self, other].map(|m| m.entries().collect::<Vec<_>>());
        left.sort_unstable();
        right.sort_unstable();
        left == right
    }
}

impl Eq for Metadata {}

impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl Serialize for Metadata {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Some formats need the length up front.
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (key, value) in self {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

/// Borrows from the input where it can.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

impl<'de> Deserialize<'de> for Metadata {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = Metadata;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of strings")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Metadata, A::Error> {
                std::iter::from_fn(|| map.next_entry::<Text, Text>().transpose())
                    .map(|entry| entry.map(|(key, value)| (key.0, value.0)))
                    .collect()
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn thousands_of_pairs_keep_the_last_value_of_each_key() {
        let pairs = (0..40_000).map(|n| (format!("key {}", n % 20_000), n.to_string()));
        let metadata: Metadata = pairs.clone().collect();
        assert_eq!(HashMap::from(metadata.clone()), pairs.collect());
        let json = serde_json::to_string(&metadata).unwrap();
        assert_eq!(serde_json::from_str::<Metadata>(&json).unwrap(), metadata);
    }

    #[test]
    fn many_pairs_keep_the_order_they_came_in() {
        let mut pairs: Vec<_> = (0..200).map(|n| (format!("k{n}"), n.to_string())).collect();
        pairs.push(("k100".into(), "last".into()));
        let metadata: Metadata = pairs.iter().cloned().collect();
        let mut expected: Vec<_> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        expected.remove(100);
        assert_eq!(metadata.iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn the_last_duplicate_wins_and_values_must_be_strings() {
        let parse = serde_json::from_str::<Metadata>;
        let parsed = parse(r#"{"kind":"1","a":"\u00e9","kind":"2"}"#).unwrap();
        assert_eq!(parsed, [("a", "é"), ("kind", "2")].into_iter().collect());
        assert!(parse(r#"{"a":1}"#).is_err());
    }

    proptest! {
        /// Same results as the `HashMap` of 1.x, also after a round trip.
        #[test]
        fn it_behaves_like_a_hash_map(
            changes in proptest::collection::vec(
                (0..8, "kind|reply_to|http_path|[a-cé]{0,2}", ".{0,6}"),
                0..40,
            )
        ) {
            let (mut metadata, mut map) = (Metadata::new(), HashMap::new());
            for (change, key, value) in changes {
                match change {
                    0 => prop_assert_eq!(metadata.remove(&key), map.remove(&key)),
                    1 => {
                        metadata.retain(|k, _| k < key.as_str());
                        map.retain(|k, _| *k < key);
                    }
                    2 => {
                        metadata.extend([(&key, &value), (&key, &key)]);
                        map.insert(key.clone(), key);
                    }
                    _ => prop_assert_eq!(metadata.insert(&key, &value), map.insert(key, value)),
                }
                prop_assert_eq!(metadata.len(), map.len());
                prop_assert_eq!(&HashMap::from(metadata.clone()), &map);
                prop_assert!(map.iter().all(|(k, v)| metadata.get(k) == Some(v)));
            }
            let json = serde_json::to_string(&metadata).unwrap();
            prop_assert_eq!(&serde_json::from_str::<Metadata>(&json).unwrap(), &metadata);
            prop_assert_eq!(serde_json::from_reader::<_, Metadata>(json.as_bytes()).unwrap(), metadata);
            prop_assert_eq!(serde_json::from_str::<HashMap<String, String>>(&json).unwrap(), map);
        }
    }
}
