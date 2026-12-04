//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

/// Common keys, stored as a number instead of text: their position here plus one.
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
/// Marks a pair whose key isn't in `KNOWN`. Any number of pairs can have this marker,
/// each is followed by its own key as text.
const CUSTOM_KEY: u8 = 0;

/// String key/value pairs of a message, stored one after another in one buffer.
// Known key:  number of the key | value length | value
// Custom key: CUSTOM_KEY | key length | key | value length | value
#[derive(Clone, Default)]
pub struct Metadata(Vec<u8>);

fn key_id(key: &str) -> u8 {
    KNOWN
        .iter()
        .position(|known| *known == key)
        .map_or(CUSTOM_KEY, |index| index as u8 + 1)
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("only whole strings are stored")
}

fn take<'a>(rest: &mut &'a [u8]) -> &'a [u8] {
    let (len, tail) = rest.split_first_chunk().expect("a length");
    let (data, tail) = tail.split_at(usize::from_ne_bytes(*len));
    *rest = tail;
    data
}

type Pair<'a> = (u8, &'a [u8], &'a [u8]);

/// Yields the number, the text and the value of each key.
pub struct Pairs<'a>(&'a [u8]);

impl<'a> Iterator for Pairs<'a> {
    type Item = Pair<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (&id, rest) = self.0.split_first()?;
        self.0 = rest;
        let key = match id {
            CUSTOM_KEY => take(&mut self.0), // the text after the marker
            known => KNOWN[usize::from(known) - 1].as_bytes(),
        };
        Some((id, key, take(&mut self.0)))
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
        let id = key_id(key);
        // The number is enough to find a known key. All custom keys share one, so compare their text.
        Pairs(&self.0)
            .find(|&(other, name, _)| other == id && (id != CUSTOM_KEY || name == key.as_bytes()))
            .map(|(_, _, value)| text(value))
    }

    fn push_text(&mut self, text: &str) {
        self.0.extend_from_slice(&text.len().to_ne_bytes());
        self.0.extend_from_slice(text.as_bytes());
    }

    /// Sets the value of `key`, returning the value it had.
    pub fn insert(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Option<String> {
        let previous = self.remove(key.as_ref());
        self.push(key.as_ref(), value.as_ref());
        previous
    }

    /// Adds a pair whose key isn't there yet.
    fn push(&mut self, key: &str, value: &str) {
        if self.0.is_empty() {
            self.reserve(1);
        }
        let id = key_id(key);
        self.0.push(id);
        if id == CUSTOM_KEY {
            self.push_text(key);
        }
        self.push_text(value);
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
        Pairs(&self.0).count()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        Pairs(&self.0).map(|(_, key, value)| (text(key), text(value)))
    }

    /// Makes room for this many pairs of average size, and at least for a typical message.
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional.saturating_mul(48).max(256));
    }

    /// Keeps only the pairs for which `keep` returns true.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        // Taken out, so that a panic in `keep` can't leave half-moved pairs behind.
        let mut buffer = std::mem::take(&mut self.0);
        let (mut start, mut kept) = (0, 0);
        while start < buffer.len() {
            let mut pairs = Pairs(&buffer[start..]);
            let keep = (pairs.next()).is_some_and(|(_, k, v)| keep(text(k), text(v)));
            let end = buffer.len() - pairs.0.len();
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
    type IntoIter = std::iter::Map<Pairs<'a>, fn(Pair<'a>) -> Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        Pairs(&self.0).map(|(_, key, value)| (text(key), text(value)))
    }
}

impl<K: AsRef<str>, V: AsRef<str>> Extend<(K, V)> for Metadata {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        let mut iter = iter.into_iter();
        for (key, value) in iter.by_ref().take(64) {
            self.insert(key, value);
        }
        // `insert` searches all pairs, which takes too long for thousands of them.
        let rest: HashMap<String, String> = iter
            .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect();
        if !rest.is_empty() {
            self.retain(|key, _| !rest.contains_key(key));
            rest.iter().for_each(|(key, value)| self.push(key, value));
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
        let [mut left, mut right] = [self, other].map(|m| Pairs(&m.0).collect::<Vec<_>>());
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
