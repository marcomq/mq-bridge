//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use super::error::{ErrorKind, TransformError};
use serde_json::{Number, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ty {
    String,
    Integer,
    Number,
    Boolean,
    Object,
    Array,
    Null,
}

impl Ty {
    pub(crate) fn parse(s: &str) -> Option<Ty> {
        Some(match s {
            "string" => Ty::String,
            "integer" => Ty::Integer,
            "number" => Ty::Number,
            "boolean" => Ty::Boolean,
            "object" => Ty::Object,
            "array" => Ty::Array,
            "null" => Ty::Null,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Ty::String => "string",
            Ty::Integer => "integer",
            Ty::Number => "number",
            Ty::Boolean => "boolean",
            Ty::Object => "object",
            Ty::Array => "array",
            Ty::Null => "null",
        }
    }

    pub(crate) fn matches(self, v: &Value) -> bool {
        match (self, v) {
            (Ty::String, Value::String(_)) => true,
            (Ty::Integer, Value::Number(n)) => n.is_i64() || n.is_u64(),
            (Ty::Number, Value::Number(_)) => true,
            (Ty::Boolean, Value::Bool(_)) => true,
            (Ty::Object, Value::Object(_)) => true,
            (Ty::Array, Value::Array(_)) => true,
            (Ty::Null, Value::Null) => true,
            _ => false,
        }
    }
}

pub(crate) fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn parse_integer(text: &str) -> Option<Number> {
    let signed = text.parse::<i64>().map(Number::from);
    signed
        .or_else(|_| text.parse::<u64>().map(Number::from))
        .ok()
}

/// Integral text becomes an exact integer, which f64 would round past 2^53; `-0` goes
/// through f64 to keep its sign.
fn parse_number(text: &str) -> Option<Number> {
    let negative_zero = text
        .strip_prefix('-')
        .is_some_and(|digits| digits.bytes().all(|b| b == b'0'));
    let integer = if negative_zero {
        None
    } else {
        parse_integer(text)
    };
    integer.or_else(|| text.parse().ok().and_then(Number::from_f64))
}

fn parse_boolean(text: &str) -> Option<bool> {
    match text {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// `transform`'s only rules for text to integer, number or boolean. Surrounding
/// whitespace is ignored.
pub(crate) fn parse_text(text: &str, ty: Ty) -> Option<Value> {
    let text = text.trim();
    match ty {
        Ty::Integer => parse_integer(text).map(Value::Number),
        Ty::Number => parse_number(text).map(Value::Number),
        Ty::Boolean => parse_boolean(text).map(Value::Bool),
        _ => None,
    }
}

/// Applies the one safe coercion for `ty`, or fails. Never best-effort: a value that
/// cannot be converted losslessly is an error, not a silent substitution.
pub(crate) fn coerce(
    value: &mut Value,
    ty: Ty,
    crumbs: &[Crumb<'_>],
) -> Result<(), TransformError> {
    let coerced = match (ty, &*value) {
        (_, Value::String(s)) => parse_text(s, ty),
        (Ty::String, Value::Number(n)) => Some(Value::String(n.to_string())),
        _ => None,
    };

    match coerced {
        Some(new_value) => {
            *value = new_value;
            Ok(())
        }
        None => Err(TransformError::new(
            render_path(crumbs),
            ErrorKind::Coercion,
            // Report only the source and target types, never the offending value itself:
            // the value may hold sensitive data and this error can surface in logs and in
            // pass-through error metadata. The rendered path already locates the field.
            format!("cannot coerce {} to {}", type_name(value), ty.name()),
        )),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Crumb<'a> {
    Key(&'a str),
    Index(usize),
}

/// Renders a location as `$.a[0].b`. A key that would read ambiguously there is written
/// `['…']`, with `'` and `\` backslash-escaped.
pub(crate) fn render_path(crumbs: &[Crumb<'_>]) -> String {
    let mut out = String::from("$");
    for crumb in crumbs {
        match crumb {
            Crumb::Key(k) if k.is_empty() || k.contains(['.', '[', ']', '\'', '"']) => {
                out.push_str("['");
                for c in k.chars() {
                    if matches!(c, '\'' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push_str("']");
            }
            Crumb::Key(k) => {
                out.push('.');
                out.push_str(k);
            }
            Crumb::Index(i) => {
                out.push('[');
                out.push_str(&i.to_string());
                out.push(']');
            }
        }
    }
    out
}
