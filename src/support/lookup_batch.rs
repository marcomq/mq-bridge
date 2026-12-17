//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Batched lookups. A lookup query whose single token sits inside a list — SQL `key IN (…)`,
//! MongoDB `"key": {"$in": [ … ]}` — answers a whole batch in one round trip: the list element
//! is repeated once per distinct key, and each returned record goes back to the requests whose
//! key it carries.

use crate::CanonicalMessage;
use crate::models::LookupResult;
use crate::outcomes::SentBatch;
use crate::support::interpolation::{Piece, pieces, unescaped};
use crate::support::lookup_answer::duplicate;
use crate::traits::PublisherError;
use anyhow::{anyhow, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

/// Most distinct keys sent in one query; larger batches are split.
pub(crate) const MAX_KEYS_PER_QUERY: usize = 1000;

/// A lookup query in list form, split around the element that holds its only token.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListQuery {
    /// Up to and including the list's opening bracket.
    pub before: String,
    /// The element's text before its token, e.g. `toUInt64(`.
    pub prefix: String,
    /// The token itself, e.g. `%{payload:id}`.
    pub token: String,
    /// The element's text after its token, e.g. `::bigint`.
    pub suffix: String,
    /// From the list's closing bracket on.
    pub after: String,
    /// The field or column the returned records are matched on.
    pub key: String,
}

impl ListQuery {
    /// The query with the element repeated for `n` keys; `slot(i)` renders the i-th value.
    #[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
    pub fn expand(&self, n: usize, mut slot: impl FnMut(usize) -> String) -> String {
        let mut out = self.before.clone();
        for i in 0..n {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&self.prefix);
            out.push_str(&slot(i));
            out.push_str(&self.suffix);
        }
        out.push_str(&self.after);
        out
    }

    /// The query as `column = ANY($1::type[])` (Postgres): one statement for any number of
    /// keys. The element's cast names the type, else `default_type`; `None` when the element
    /// is more than the token and a cast.
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    pub fn pg_any(&self, default_type: &str) -> Option<String> {
        if !self.prefix.trim().is_empty() {
            return None;
        }
        let cast = self.suffix.trim();
        let element = if cast.is_empty() {
            default_type
        } else {
            cast.strip_prefix("::")?.trim()
        };
        let plain = |c: char| c.is_ascii_alphanumeric() || " _(),.\"".contains(c);
        let collates = element
            .split_whitespace()
            .any(|word| word.eq_ignore_ascii_case("collate"));
        if element.is_empty() || !element.chars().all(plain) || collates {
            return None;
        }
        let column = self.before[..self.before.len() - 1].trim_end();
        let column = &column[..column.len() - 2];
        Some(format!(
            "{column}= ANY($1::{element}[]){}",
            &self.after[1..]
        ))
    }
}

/// `{"a","b"}`: a Postgres array literal of `keys`, bound as one text value.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) fn pg_array_literal<'a>(keys: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::from("{");
    for (i, key) in keys.enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        for c in key.chars() {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
    }
    out.push('}');
    out
}

/// Byte ranges of every `%{…}` / `${…}` token in `text`.
fn tokens(text: &str) -> anyhow::Result<Vec<(usize, usize)>> {
    pieces(text)
        .filter_map(|piece| match piece {
            Piece::Text(_) => None,
            Piece::Token { span, .. } => Some(Ok((span.start, span.end))),
            Piece::Unclosed(rest) => Some(Err(anyhow!("unterminated token at '{rest}'"))),
        })
        .collect()
}

/// The innermost `open` bracket enclosing `pos` whose preceding text satisfies `accept`, and its
/// matching `close`. Brackets inside quoted literals are not special-cased.
fn enclosing_list(
    text: &str,
    pos: usize,
    open: u8,
    close: u8,
    accept: impl Fn(&str) -> bool,
) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for i in (0..pos).rev() {
        if bytes[i] == close {
            depth += 1;
        } else if bytes[i] == open {
            if depth > 0 {
                depth -= 1;
                continue;
            }
            if accept(&text[..i]) {
                let mut depth = 0usize;
                for (j, &b) in bytes.iter().enumerate().skip(i + 1) {
                    if b == open {
                        depth += 1;
                    } else if b == close {
                        if depth == 0 {
                            return Some((i, j));
                        }
                        depth -= 1;
                    }
                }
                return None;
            }
        }
    }
    None
}

/// True when `element` has a comma outside any bracket, i.e. the list has several elements.
fn has_top_level_comma(element: &str) -> bool {
    let mut depth = 0i32;
    element.bytes().any(|b| {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => return true,
            _ => {}
        }
        false
    })
}

#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn ends_with_in_keyword(text: &str) -> bool {
    let t = text.trim_end();
    t.len() >= 2
        && t[t.len() - 2..].eq_ignore_ascii_case("in")
        && !t[..t.len() - 2]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The column named left of `IN`: `c.id` and `"Id"` give `id` and `Id`.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn column_before_in(text: &str) -> anyhow::Result<String> {
    let t = text.trim_end();
    let t = t[..t.len() - 2].trim_end();
    let start = t
        .rfind(|c: char| !(c.is_alphanumeric() || "_.$\"`[]".contains(c)))
        .map_or(0, |i| i + 1);
    let qualified = &t[start..];
    let column = qualified
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .trim_matches(|c| "\"`[]".contains(c));
    if column.is_empty() || column.eq_ignore_ascii_case("not") {
        bail!(
            "the list form needs a plain column left of `IN (…)`, e.g. `WHERE id IN (%{{payload:id}})`"
        );
    }
    Ok(column.to_string())
}

/// `sql` with a space for each quoted text and comment. One that is never closed stays, so a
/// misread quote cannot hide the SQL behind it. With `backslash`, `\'` doesn't end a quote.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn without_quotes_and_comments(sql: &str, backslash: bool) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find(['\'', '"', '`', '-', '/']) {
        let (code, tail) = rest.split_at(at);
        out.push_str(code);
        let end = match tail.as_bytes() {
            [quote @ (b'\'' | b'"' | b'`'), ..] => {
                let mut escaped = false;
                let close = tail.bytes().skip(1).position(|b| {
                    let closes = b == *quote && !escaped;
                    escaped = backslash && b == b'\\' && !escaped;
                    closes
                });
                close.map(|i| i + 2)
            }
            [b'-', b'-', ..] => Some(tail.find('\n').unwrap_or(tail.len())),
            [b'/', b'*', ..] => tail[2..].find("*/").map(|i| i + 4),
            _ => None,
        };
        out.push_str(if end.is_some() { " " } else { &tail[..1] });
        rest = &tail[end.unwrap_or(1)..];
    }
    out + rest
}

/// A plain `LIMIT n`, also written `LIMIT(n)`, would cap the whole batch, not each key;
/// `LIMIT n BY …` is per key.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn has_plain_limit(sql: &str, backslash: bool) -> bool {
    let space_or = |bracket: char| move |c: char| c.is_whitespace() || c == bracket;
    let sql = without_quotes_and_comments(sql, backslash).to_ascii_lowercase();
    sql.match_indices("limit").any(|(at, word)| {
        let after = &sql[at + word.len()..];
        let count = after.trim_start_matches(space_or('('));
        let rest = count
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start_matches(space_or(')'));
        (at == 0 || sql[..at].ends_with(space_or(')')))
            && count.len() < after.len()
            && count.starts_with(|c: char| c.is_ascii_digit())
            && rest.split(|c: char| !c.is_alphanumeric()).next() != Some("by")
    })
}

/// The plain columns of each `LIMIT n BY …` in `sql`, without table or quotes. An expression
/// ends its list, so it never counts as a column.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn limit_by_columns(sql: &str, backslash: bool) -> Vec<Vec<String>> {
    #[derive(PartialEq)]
    enum Tok {
        Word(String),
        Ident(String),
        Punct(char),
    }
    let mut toks = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let mut escaped = false;
                for c in chars.by_ref() {
                    if c == '\'' && !escaped {
                        break;
                    }
                    escaped = backslash && c == '\\' && !escaped;
                }
            }
            '"' | '`' => toks.push(Tok::Ident(chars.by_ref().take_while(|&q| q != c).collect())),
            '-' if chars.peek() == Some(&'-') => {
                chars.by_ref().take_while(|&c| c != '\n').for_each(drop);
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut star = false;
                for c in chars.by_ref() {
                    if star && c == '/' {
                        break;
                    }
                    star = c == '*';
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                let mut word = c.to_string();
                while let Some(&c) = chars.peek().filter(|c| c.is_alphanumeric() || **c == '_') {
                    word.push(c);
                    chars.next();
                }
                toks.push(Tok::Word(word));
            }
            c if c.is_whitespace() => {}
            c => toks.push(Tok::Punct(c)),
        }
    }
    let word =
        |t: Option<&Tok>, w: &str| matches!(t, Some(Tok::Word(x)) if x.eq_ignore_ascii_case(w));
    let number =
        |t: Option<&Tok>| matches!(t, Some(Tok::Word(x)) if x.bytes().all(|b| b.is_ascii_digit()));
    let mut lists = Vec::new();
    for at in (0..toks.len()).filter(|&i| word(toks.get(i), "limit")) {
        let mut i = at + 1;
        let bracket = toks.get(i) == Some(&Tok::Punct('('));
        i += usize::from(bracket);
        if !number(toks.get(i)) {
            continue;
        }
        i += 1;
        if bracket {
            if toks.get(i) != Some(&Tok::Punct(')')) {
                continue;
            }
            i += 1;
        }
        if !word(toks.get(i), "by") {
            continue;
        }
        let mut columns = Vec::new();
        loop {
            let mut column = None;
            while let Some(Tok::Word(name) | Tok::Ident(name)) = toks.get(i + 1) {
                column = Some(name.clone());
                i += 1;
                if toks.get(i + 1) != Some(&Tok::Punct('.')) {
                    break;
                }
                i += 1;
            }
            let Some(column) = column else { break };
            if toks.get(i + 1) == Some(&Tok::Punct('(')) {
                break;
            }
            columns.push(column);
            if toks.get(i + 1) != Some(&Tok::Punct(',')) {
                break;
            }
            i += 1;
        }
        lists.push(columns);
    }
    lists
}

/// True when `element` is a subquery (`SELECT …` / `WITH …`), not a value list.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
fn starts_subquery(element: &str) -> bool {
    let t = element.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    ["select", "with"].iter().any(|kw| {
        t.get(..kw.len())
            .is_some_and(|w| w.eq_ignore_ascii_case(kw))
            && !t[kw.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Parses a SQL lookup query. `Ok(None)` when it runs per message (the token is compared
/// directly); `Ok(Some(_))` when the only token sits inside `column IN (…)`. `backslash` tells
/// whether the dialect escapes quotes with `\`.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
pub(crate) fn parse_sql(sql: &str, backslash: bool) -> anyhow::Result<Option<ListQuery>> {
    let found = tokens(sql)?;
    let list = found.iter().find_map(|&(start, end)| {
        enclosing_list(sql, start, b'(', b')', ends_with_in_keyword).map(|l| (start, end, l))
    });
    let Some((start, end, (open, close))) = list else {
        return Ok(None);
    };
    let element = &sql[open + 1..close];
    if starts_subquery(element) {
        return Ok(None);
    }
    if found.len() > 1 {
        bail!("a lookup query with `IN (%{{…}})` must contain no other token");
    }
    if has_top_level_comma(element) {
        bail!(
            "`IN (…)` must hold just the one element with the token, e.g. `IN (%{{payload:id}})`"
        );
    }
    if has_plain_limit(sql, backslash) {
        bail!(
            "drop `LIMIT` from a lookup query with `IN (%{{…}})`: it would cap the whole batch, not each key"
        );
    }
    let key = column_before_in(&sql[..open])?;
    // `LIMIT n BY` without the key would cap rows across the keys of a batch.
    let groups = limit_by_columns(sql, backslash);
    if groups
        .iter()
        .any(|columns| !columns.iter().any(|c| c.eq_ignore_ascii_case(&key)))
    {
        return Ok(None);
    }
    Ok(Some(ListQuery {
        key,
        before: unescaped(&sql[..=open]),
        prefix: unescaped(&sql[open + 1..start]),
        token: sql[start..end].to_string(),
        suffix: unescaped(&sql[end..close]),
        after: unescaped(&sql[close..]),
    }))
}

/// The field of `"field": {"$in": [`, given the text up to that `[`.
#[cfg_attr(not(feature = "mongodb"), allow(dead_code))]
fn in_field(before: &str) -> Option<String> {
    before
        .trim_end()
        .strip_suffix(':')
        .and_then(|b| b.trim_end().strip_suffix("\"$in\""))
        .and_then(|b| b.trim_end().strip_suffix('{'))
        .and_then(|b| b.trim_end().strip_suffix(':'))
        .and_then(|b| b.trim_end().strip_suffix('"'))
        .and_then(|b| b.rfind('"').map(|i| b[i + 1..].to_string()))
        .filter(|f| !f.is_empty())
}

/// Parses a MongoDB `find` template. `Ok(None)` when it runs per message; `Ok(Some(_))` when
/// the only token sits inside `"field": {"$in": [ … ]}`.
#[cfg_attr(not(feature = "mongodb"), allow(dead_code))]
pub(crate) fn parse_mongodb(filter: &str) -> anyhow::Result<Option<ListQuery>> {
    let found = tokens(filter)?;
    let is_in = |before: &str| {
        before
            .trim_end()
            .strip_suffix(':')
            .is_some_and(|b| b.trim_end().ends_with("\"$in\""))
    };
    // The expression `{"$in": [value, array]}` (two elements, or under an operator such as
    // `$expr`) tests one value; it is not a key list and runs per message.
    let key_list = |(open, close): (usize, usize)| {
        !has_top_level_comma(&filter[open + 1..close])
            && !in_field(&filter[..open]).is_some_and(|f| f.starts_with('$'))
    };
    let list = found.iter().find_map(|&(start, end)| {
        enclosing_list(filter, start, b'[', b']', is_in)
            .filter(|&l| key_list(l))
            .map(|l| (start, end, l))
    });
    let Some((start, end, (open, close))) = list else {
        return Ok(None);
    };
    if found.len() > 1 {
        bail!("a `find` or `aggregate_query` with `$in: [%{{…}}]` must contain no other token");
    }
    let field = in_field(&filter[..open])
        .ok_or_else(|| anyhow!("`$in: [%{{…}}]` must be the whole condition of one field, e.g. {{\"_id\": {{\"$in\": [%{{payload:id}}]}}}}"))?;
    Ok(Some(ListQuery {
        key: field,
        before: unescaped(&filter[..=open]),
        prefix: unescaped(&filter[open + 1..start]),
        token: filter[start..end].to_string(),
        suffix: unescaped(&filter[end..close]),
        after: unescaped(&filter[close..]),
    }))
}

/// The comparable form of a key: strings as-is, other scalars and objects as compact JSON, so
/// `"7" ` and `7` match. `None` for null.
pub(crate) fn key_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// The value at the dotted `path` of a record.
pub(crate) fn field<'a>(record: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(record, |v, k| v.get(k))
}

/// Indices of the first request for each distinct, non-null key.
pub(crate) fn distinct(keys: &[Option<String>]) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    keys.iter()
        .enumerate()
        .filter_map(|(i, k)| k.as_ref().filter(|k| seen.insert(*k)).map(|_| i))
        .collect()
}

/// Drops the records added since `from` whose key is not in `chunk`. A loose match, e.g. under
/// a case-insensitive collation, also returns another chunk's records, which would count twice.
#[cfg_attr(not(any(feature = "sqlite", feature = "clickhouse")), allow(dead_code))]
pub(crate) fn keep_chunk(
    records: &mut Vec<Value>,
    from: usize,
    keys: &[Option<String>],
    chunk: &[usize],
    key: &str,
) {
    if keys.len() <= MAX_KEYS_PER_QUERY {
        return;
    }
    let wanted: std::collections::HashSet<&str> =
        chunk.iter().filter_map(|&i| keys[i].as_deref()).collect();
    let added = records.split_off(from);
    records.extend(added.into_iter().filter(|record| {
        // `answer` reports a record without the key field.
        field(record, key).is_none_or(|k| key_of(k).is_some_and(|k| wanted.contains(k.as_str())))
    }));
}

/// The answers of one batched query, by key.
pub(crate) struct Answers {
    result: LookupResult,
    /// `first`: the key's record. `all`: an array of its records. With the number of requests
    /// still to answer, counted by `for_keys`.
    by_key: HashMap<String, (Value, usize)>,
}

impl Answers {
    pub fn new(result: LookupResult) -> Self {
        Self {
            result,
            by_key: HashMap::new(),
        }
    }

    /// Keeps `record` for `key`; with `first`, only when it is the key's first one. Returns
    /// whether the key is new.
    pub fn insert(&mut self, key: String, record: Value) -> bool {
        match (self.by_key.entry(key), self.result) {
            (Entry::Vacant(slot), LookupResult::First) => {
                slot.insert((record, 0));
                true
            }
            (Entry::Vacant(slot), LookupResult::All) => {
                slot.insert((Value::Array(vec![record]), 0));
                true
            }
            (Entry::Occupied(mut slot), LookupResult::All) => {
                if let (Value::Array(records), _) = slot.get_mut() {
                    records.push(record);
                }
                false
            }
            (Entry::Occupied(_), LookupResult::First) => false,
        }
    }

    /// One answer per request, in order. Only requests that share a key copy its answer.
    pub fn for_keys(mut self, keys: &[Option<String>]) -> Vec<Option<Value>> {
        for key in keys.iter().flatten() {
            if let Some((_, uses)) = self.by_key.get_mut(key) {
                *uses += 1;
            }
        }
        keys.iter()
            .map(|k| {
                let found = k.as_ref().and_then(|k| self.by_key.get_mut(k));
                let found = found.map(|(value, uses)| {
                    *uses -= 1;
                    match *uses {
                        0 => value.take(),
                        _ => value.clone(),
                    }
                });
                found.or_else(|| nothing(self.result))
            })
            .collect()
    }
}

/// The answer to a request that matched no record.
pub(crate) fn nothing(result: LookupResult) -> Option<Value> {
    (result == LookupResult::All).then(|| Value::Array(Vec::new()))
}

/// One answer per request, from the records whose `key` field equals the request's key: the
/// first one, or all of them. Keys match as exact strings (see [`key_of`]): the selected column
/// must render like the payload key, or its row counts as not found (e.g. `7.0` or a `::text`
/// cast of a padded value never matches `7`).
pub(crate) fn answer(
    keys: &[Option<String>],
    records: Vec<Value>,
    key: &str,
    result: LookupResult,
) -> anyhow::Result<Vec<Option<Value>>> {
    let mut answers = Answers::new(result);
    for record in records {
        let k = field(&record, key)
            .ok_or_else(|| anyhow!("lookup: a returned record has no `{key}`; select it, it is how records are matched to messages"))?;
        if let Some(k) = key_of(k) {
            answers.insert(k, record);
        }
    }
    Ok(answers.for_keys(keys))
}

/// The response that carries `answer`; the metadata `found_key` tells whether it holds a record.
pub(crate) fn response(
    answer: Option<&Value>,
    message_id: u128,
    found_key: &str,
) -> Result<CanonicalMessage, PublisherError> {
    let payload = answer
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|e| PublisherError::NonRetryable(e.into()))?;
    let found = answer.is_some_and(|a| a.as_array().is_none_or(|records| !records.is_empty()));
    let mut response = CanonicalMessage::new(payload.unwrap_or_default(), Some(message_id));
    response.set_metadata(found_key, found.to_string());
    Ok(response)
}

/// A `send_batch` answered by one batched query. `None` when a message may be at fault: the
/// caller then asks for each one alone, so only the bad one fails.
pub(crate) fn sent_batch(
    messages: &[CanonicalMessage],
    answers: Result<Vec<Option<Value>>, PublisherError>,
    found_key: &str,
) -> Option<Result<SentBatch, PublisherError>> {
    let answers = match answers {
        Ok(answers) => answers,
        Err(PublisherError::NonRetryable(_)) if messages.len() > 1 => return None,
        Err(e) => {
            let failed = messages.iter().map(|m| (m.clone(), duplicate(&e)));
            return Some(Ok(SentBatch::from_failures(failed.collect())));
        }
    };
    let responses = messages
        .iter()
        .zip(&answers)
        .map(|(m, answer)| response(answer.as_ref(), m.message_id, found_key))
        .collect::<Result<Vec<_>, _>>();
    Some(responses.map(|responses| SentBatch::Partial {
        responses: Some(responses),
        failed: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_compared_token_runs_per_message() {
        let q = "SELECT avg(amount) FROM p WHERE card = ${payload:card} ORDER BY ts DESC LIMIT 20";
        assert_eq!(parse_sql(q, false).unwrap(), None);
        assert_eq!(
            parse_sql("SELECT * FROM c WHERE id = lower(${payload:id})", false).unwrap(),
            None
        );
        assert_eq!(
            parse_sql(
                "SELECT * FROM c WHERE id IN (SELECT cid FROM o WHERE ref = ${payload:ref})",
                false
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn escapes_around_the_list_are_decoded_as_a_rendering_would() {
        let q = parse_sql(
            "SELECT * FROM t WHERE id IN (%{payload:id}) AND tag = '%%{payload:tag}'",
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.after, ") AND tag = '%{payload:tag}'");
        let q = parse_mongodb(r#"{"_id": {"$in": [%{payload:id}]}, "tag": "$${x}"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(q.after, r#"]}, "tag": "${x}"}"#);
    }

    #[test]
    fn a_token_inside_in_is_a_list_query() {
        let q = parse_sql(
            "SELECT c.id, name FROM customers c WHERE c.id in (${payload:id}::bigint) ORDER BY id",
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.key, "id");
        assert_eq!(q.token, "${payload:id}");
        assert_eq!(
            q.expand(2, |i| format!("${}", i + 1)),
            "SELECT c.id, name FROM customers c WHERE c.id in ($1::bigint, $2::bigint) ORDER BY id"
        );
        assert_eq!(
            q.pg_any("text").unwrap(),
            "SELECT c.id, name FROM customers c WHERE c.id = ANY($1::bigint[]) ORDER BY id"
        );
        let uncast = parse_sql("SELECT * FROM t WHERE k IN(${payload:k})", false)
            .unwrap()
            .unwrap();
        assert_eq!(
            uncast.pg_any("text").unwrap(),
            "SELECT * FROM t WHERE k = ANY($1::text[])"
        );
        assert_eq!(
            pg_array_literal([r#"a"b"#, r"c\d", "e,f"].into_iter()),
            r#"{"a\"b","c\\d","e,f"}"#
        );
    }

    #[test]
    fn a_wrapped_element_and_a_quoted_column_are_kept() {
        let q = parse_sql(
            r#"SELECT * FROM t WHERE "Id" IN (toUInt64(${payload:id})) LIMIT 1 BY "Id""#,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(q.key, "Id");
        assert_eq!((q.prefix.as_str(), q.suffix.as_str()), ("toUInt64(", ")"));
        assert_eq!(q.pg_any("text"), None);
        for per_key in [
            "SELECT * FROM t WHERE id IN (${payload:id}) LIMIT 1 BY id, ts",
            "SELECT * FROM t WHERE t.id IN (${payload:id}) LIMIT (2) BY t.`id`",
        ] {
            assert!(parse_sql(per_key, true).unwrap().is_some(), "{per_key}");
        }
        for across_keys in [
            "SELECT * FROM t WHERE id IN (${payload:id}) LIMIT 1 BY region",
            "SELECT * FROM t WHERE id IN (${payload:id}) LIMIT 1 BY toString(id)",
            "SELECT * FROM t WHERE id IN (${payload:id}) LIMIT 1 BY id LIMIT 1 BY ts",
        ] {
            assert_eq!(parse_sql(across_keys, true).unwrap(), None, "{across_keys}");
        }
        let collated = parse_sql(
            r#"SELECT * FROM t WHERE k IN (${payload:k}::text COLLATE "C")"#,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(collated.pg_any("text"), None);
    }

    #[test]
    fn list_queries_that_cannot_batch_are_rejected() {
        for q in [
            "SELECT * FROM c WHERE id IN (${payload:id}) AND t = ${payload:t}",
            "SELECT * FROM c WHERE id IN (${payload:id}, 3)",
            "SELECT * FROM c WHERE id IN (${payload:id}) LIMIT 1",
            "SELECT * FROM c WHERE id IN (${payload:id}) LIMIT(1)",
            "SELECT * FROM c WHERE id IN (${payload:id}) limit ( 1 );",
            "SELECT * FROM c WHERE id IN (${payload:id})LIMIT 1",
            "SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'it''s' LIMIT 1 -- all",
            "SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'it\\'s' LIMIT 1",
            "SELECT * FROM c WHERE (a, b) IN (${payload:id})",
            "SELECT * FROM c WHERE id NOT IN (${payload:id})",
        ] {
            assert!(parse_sql(q, false).is_err(), "{q}");
        }
        for q in [
            "SELECT * FROM c WHERE id IN (${payload:id})",
            "SELECT * FROM c WHERE id IN (${payload:id}) LIMIT(1) BY id",
            "SELECT limit1, rate_limit FROM c WHERE id IN (${payload:id}) AND rate_limit > 5",
            "SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'no limit 1' -- limit 2",
            "SELECT * /* limit 3 */ FROM c WHERE id IN (${payload:id}) AND \" limit 4\" = 1",
        ] {
            assert!(parse_sql(q, false).unwrap().is_some(), "{q}");
        }
        // Where `\'` is an escaped quote, the literal goes on behind it.
        let capped =
            r"SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'it\'s' LIMIT 1 -- don't";
        let quoted = r"SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'it\'s limit 1'";
        let masked =
            r"SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'it\'s' LIMIT 1 SETTINGS a = 'b'";
        assert!(parse_sql(capped, true).is_err());
        assert!(parse_sql(masked, true).is_err());
        assert!(parse_sql(quoted, true).unwrap().is_some());
        // Elsewhere a backslash is an ordinary character.
        let path = r"SELECT * FROM c WHERE id IN (${payload:id}) AND t = 'C:\' LIMIT 1 -- 'a'";
        assert!(parse_sql(path, false).is_err());
    }

    #[test]
    fn a_mongodb_in_filter_is_a_list_query() {
        let q = parse_mongodb(r#"{"customer.id": {"$in": [${payload:id}]}, "active": true}"#)
            .unwrap()
            .unwrap();
        assert_eq!(q.key, "customer.id");
        assert_eq!(
            q.expand(2, |i| i.to_string()),
            r#"{"customer.id": {"$in": [0, 1]}, "active": true}"#
        );
        assert_eq!(parse_mongodb(r#"{"_id": "${payload:id}"}"#).unwrap(), None);
        assert!(parse_mongodb(r#"{"$in": [${payload:id}]}"#).is_err());

        let pipeline =
            r#"[{"$match": {"k": {"$in": ["${payload:k}"]}}}, {"$group": {"_id": "$k"}}]"#;
        assert_eq!(parse_mongodb(pipeline).unwrap().unwrap().key, "k");

        // The `$in` expression tests one value and runs per message, tokens anywhere.
        for per_message in [
            r#"[{"$set": {"hit": {"$cond": [{"$in": ["${payload:tag}", "$tags"]}, 1, 0]}}}]"#,
            r#"{"$expr": {"$in": ["${payload:tag}", "$tags"]}, "k": "${payload:k}"}"#,
            r#"{"$expr": {"$in": ["${payload:tag}"]}}"#,
        ] {
            assert_eq!(parse_mongodb(per_message).unwrap(), None, "{per_message}");
        }
    }

    #[test]
    fn records_are_matched_by_key_across_types() {
        let keys = vec![
            Some("7".to_string()),
            None,
            Some("x".to_string()),
            Some("7".to_string()),
        ];
        let records = vec![
            json!({"id": 7, "n": "a"}),
            json!({"id": 7, "n": "b"}),
            json!({"id": "y"}),
        ];
        let all = answer(&keys, records.clone(), "id", LookupResult::All).unwrap();
        let both = json!([{"id": 7, "n": "a"}, {"id": 7, "n": "b"}]);
        assert_eq!(
            all,
            vec![
                Some(both.clone()),
                Some(json!([])),
                Some(json!([])),
                Some(both)
            ]
        );
        let answers = answer(&keys, records, "id", LookupResult::First).unwrap();
        assert_eq!(
            answers,
            vec![
                Some(json!({"id": 7, "n": "a"})),
                None,
                None,
                Some(json!({"id": 7, "n": "a"}))
            ]
        );
        assert_eq!(distinct(&keys), vec![0, 2]);
        assert!(answer(&keys, vec![json!({"n": 1})], "id", LookupResult::First).is_err());
    }
}
