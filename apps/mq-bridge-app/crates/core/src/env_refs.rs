//! Environment references in config text, URIs and plugin paths.
//!
//! Expanded: `${NAME}`, `${NAME:-default}`, `${env:NAME}` and `${env:NAME:-default}`, where `NAME` is
//! letters, digits and `_`. The default is used when the variable is unset or empty, as in a shell.
//! `${env:NAME | raw}`, `| base64` and `| json_array` apply the filter the engine's templates know.
//! Left as they are: a bare `$NAME`, `$$`, `$${…}`, and every other `${…}`, such as the engine's
//! message templates (`${payload:id}`). The engine itself reads no environment variables.
//! A variable that is unset and has no default is an error that names it.

use anyhow::{anyhow, bail};
use base64::Engine as _;

/// Expands the references in `text`; `lookup` returns a variable's value.
pub fn expand(text: &str, lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut missing: Vec<&str> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with("$$") {
            out.push_str("$$");
            rest = &rest[2..];
            continue;
        }
        let Some((name, default, filter, len)) = reference(rest) else {
            out.push('$');
            rest = &rest[1..];
            continue;
        };
        rest = &rest[len..];
        let value = match (lookup(name), default) {
            (Some(value), Some(default)) if value.is_empty() => default.to_owned(),
            (Some(value), _) => value,
            (None, Some(default)) => default.to_owned(),
            (None, None) => {
                if !missing.contains(&name) {
                    missing.push(name);
                }
                continue;
            }
        };
        out.push_str(&apply_filter(filter, name, value)?);
    }
    out.push_str(rest);
    if !missing.is_empty() {
        bail!(
            "environment variable `{}` is not set and has no default (write `${{NAME:-default}}` for one)",
            missing.join("`, `")
        );
    }
    Ok(out)
}

fn apply_filter(filter: Option<&str>, name: &str, value: String) -> anyhow::Result<String> {
    match filter {
        None | Some("raw") => Ok(value),
        Some("base64") => Ok(base64::engine::general_purpose::STANDARD.encode(value)),
        Some("json_array") => serde_json::from_str::<serde_json::Value>(&value)
            .ok()
            .filter(serde_json::Value::is_array)
            .map(|_| value)
            .ok_or_else(|| anyhow!("environment variable `{name}` is not a JSON array")),
        Some(other) => bail!(
            "unknown filter `{other}` on environment variable `{name}` (only `raw`, `base64` and `json_array`)"
        ),
    }
}

/// Parses an env reference at the start of `text`: its name, its default, its filter and its length.
fn reference(text: &str) -> Option<(&str, Option<&str>, Option<&str>, usize)> {
    let body = text.strip_prefix("${")?;
    let prefixed = body.strip_prefix("env:");
    let body_start = prefixed.unwrap_or(body);
    let name_len = body_start
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    let name = &body_start[..name_len];
    if name.is_empty() || name.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let after = &body_start[name_len..];
    let prefix_len = text.len() - after.len();
    if after.starts_with('}') {
        return Some((name, None, None, prefix_len + 1));
    }
    if prefixed.is_some()
        && let Some(filter) = after.trim_start().strip_prefix('|')
    {
        let close = filter.find('}')?;
        let len = text.len() - filter.len() + close + 1;
        return Some((name, None, Some(filter[..close].trim()), len));
    }
    let default = after.strip_prefix(":-")?;
    let mut depth = 0usize;
    for (i, c) in default.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => {
                return Some((name, Some(&default[..i]), None, prefix_len + 2 + i + 1));
            }
            '}' => depth -= 1,
            '\n' => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "HOST" => Some("db".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    #[test]
    fn expands_both_forms_with_and_without_defaults() {
        let text =
            "${HOST} ${env:HOST} ${UNSET:-a} ${env:UNSET:-b} ${EMPTY:-c} ${HOST:-x} [${EMPTY}]";
        assert_eq!(expand(text, env).unwrap(), "db db a b c db []");
    }

    #[test]
    fn leaves_everything_else_alone() {
        let text = "$HOST $user $$ $${HOST} ${payload:id} ${HOST | base64} ${1X} $ ${ x} ${HOST";
        assert_eq!(expand(text, env).unwrap(), text);
    }

    #[test]
    fn env_filters_match_the_engine_templates() {
        assert_eq!(
            expand(
                "${env:HOST | raw} ${env:HOST|base64} ${env:LIST | json_array}",
                |name| { (name == "LIST").then(|| "[1]".into()).or_else(|| env(name)) }
            )
            .unwrap(),
            "db ZGI= [1]"
        );
        assert!(expand("${env:HOST | json_array}", env).is_err());
        assert!(expand("${env:HOST | hex}", env).is_err());
    }

    #[test]
    fn a_default_may_hold_braces_and_double_dollars() {
        assert_eq!(expand("${UNSET:-{\"a\":1}$$}", env).unwrap(), "{\"a\":1}$$");
    }

    #[test]
    fn an_unset_variable_without_a_default_names_each_one_once() {
        let err = expand("${NOPE} ${env:ALSO} ${NOPE}", env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`NOPE`, `ALSO`"), "{err}");
    }
}
