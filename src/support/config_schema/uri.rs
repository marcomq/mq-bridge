//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Turns a URI into a configuration object.

use super::{FieldType, UriSchema};
use anyhow::{Context, anyhow, bail};
use serde_json::{Map, Value};

impl FieldType {
    fn coerce(self, field: &str, raw: &str, item: Self) -> anyhow::Result<Value> {
        let expected = match self {
            Self::Text => return Ok(Value::String(raw.to_string())),
            Self::Array => {
                // A list of objects cannot be spelled comma-separated; it comes as JSON.
                if let Ok(Value::Array(list)) = serde_json::from_str(raw) {
                    let items = list.into_iter().map(|entry| item.check(field, entry));
                    return Ok(Value::Array(items.collect::<anyhow::Result<_>>()?));
                }
                let items = raw
                    .split(',')
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| item.coerce(field, entry, Self::Text));
                return Ok(Value::Array(items.collect::<anyhow::Result<_>>()?));
            }
            Self::Integer => {
                if let Ok(number) = raw.parse::<i64>() {
                    return Ok(Value::from(number));
                }
                "an integer"
            }
            Self::Number => {
                if let Ok(number) = raw.parse::<f64>() {
                    return serde_json::Number::from_f64(number)
                        .map(Value::Number)
                        .ok_or_else(|| anyhow!("`{field}={raw}` is not a finite number"));
                }
                "a number"
            }
            Self::Boolean => match raw {
                "true" | "1" | "yes" => return Ok(Value::Bool(true)),
                "false" | "0" | "no" => return Ok(Value::Bool(false)),
                _ => "true or false",
            },
        };
        bail!("`{field}={raw}` is not {expected}, which is what this endpoint expects")
    }

    /// An element of a JSON list: kept if it has this type, coerced if it is text.
    fn check(self, field: &str, entry: Value) -> anyhow::Result<Value> {
        let fits = match self {
            Self::Text => true,
            Self::Integer => entry.is_i64() || entry.is_u64(),
            Self::Number => entry.is_number(),
            Self::Boolean => entry.is_boolean(),
            Self::Array => entry.is_array(),
        };
        match entry {
            entry if fits => Ok(entry),
            Value::String(text) => self.coerce(field, &text, Self::Text),
            entry => self.coerce(field, &entry.to_string(), Self::Text),
        }
    }
}

impl UriSchema {
    /// Turns a URI into a configuration object.
    ///
    /// Query parameters are applied last, so `?url=...` still overrides whatever
    /// the URI's own shape produced — the escape hatch for a transport whose
    /// address a URI cannot spell.
    pub fn config_from_uri(&self, uri: &str) -> anyhow::Result<Map<String, Value>> {
        let parsed = url::Url::parse(uri).with_context(|| {
            let shown = crate::support::redact::url_password(uri);
            format!("`{shown}` is not a URI")
        })?;
        let before_query = uri.split('?').next().unwrap_or(uri);
        // Everything after the `+` describes the inner protocol, so that is the
        // scheme the address is handed over with.
        let inner = subscheme_of(parsed.scheme());

        let mut config = Map::new();
        if self.positions_a_field() {
            if let (Some(field), Some(inner)) = (&self.subscheme, inner) {
                config.insert(field.clone(), self.coerce(field, inner)?);
            }
            if let Some(field) = self
                .origin
                .as_ref()
                .filter(|_| !parsed.authority().is_empty())
            {
                let scheme = inner.unwrap_or_else(|| parsed.scheme());
                let origin = format!("{scheme}://{}", parsed.authority());
                config.insert(field.clone(), Value::String(origin));
            }
            if let Some(field) = &self.url {
                let url = match inner {
                    Some(inner) => format!("{inner}{}", &before_query[parsed.scheme().len()..]),
                    None => before_query.to_string(),
                };
                config.insert(field.clone(), Value::String(url));
            }
            if let Some(field) = &self.path {
                let path = match self.keep_root {
                    true => percent_encoding::percent_decode_str(parsed.path()).decode_utf8_lossy(),
                    false => parsed.path().trim_start_matches('/').into(),
                };
                if !path.is_empty() {
                    config.insert(field.clone(), self.coerce(field, &path)?);
                }
            }
        } else if self.takes_legacy_url() {
            config.insert("url".into(), Value::String(before_query.to_string()));
        }

        for (key, value) in parsed.query_pairs() {
            let coerced = self.coerce(&key, &value)?;
            config.insert(key.into_owned(), coerced);
        }
        Ok(config)
    }

    /// Reads one value as the field's declared type. Undeclared fields stay
    /// text unless the schema opted in to [`INFER_SCALARS_ANNOTATION`].
    fn coerce(&self, field: &str, raw: &str) -> anyhow::Result<Value> {
        let Some(declared) = self.types.get(field).copied() else {
            return Ok(if self.infer_scalars {
                infer_scalar(raw)
            } else {
                Value::String(raw.to_string())
            });
        };
        let item = self.items.get(field).copied().unwrap_or(FieldType::Text);
        declared.coerce(field, raw, item)
    }
}

/// Guesses a scalar from text. Leading zeros and non-decimal spellings stay
/// text, so an id like `007` or a version like `1.0.0` survives unchanged.
fn infer_scalar(raw: &str) -> Value {
    match raw {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    let leading_zero = digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.");
    let decimal = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.matches('.').count() <= 1
        && !digits.starts_with('.')
        && !digits.ends_with('.');
    if !decimal || leading_zero {
        return Value::String(raw.to_string());
    }
    if let Ok(number) = raw.parse::<i64>() {
        return Value::from(number);
    }
    raw.parse::<f64>()
        .ok()
        .filter(|_| raw.contains('.'))
        .and_then(serde_json::Number::from_f64)
        .map_or_else(|| Value::String(raw.to_string()), Value::Number)
}

/// The protocol a `plugin+protocol` scheme names, if it names one.
fn subscheme_of(scheme: &str) -> Option<&str> {
    scheme
        .split_once('+')
        .map(|(_, inner)| inner)
        .filter(|inner| !inner.is_empty())
}
