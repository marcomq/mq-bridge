//! Structural and in-process endpoints, whose query params are nested endpoint URIs or literal values.

use super::*;

pub(super) fn nested_endpoint(
    key: &str,
    value: &str,
    outer: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    endpoint_from_uri(value).with_context(|| {
        format!(
            "invalid '{key}' endpoint '{}' in '{}'",
            copy_pipeline::redact_uri(value),
            copy_pipeline::redact_uri(outer)
        )
    })
}

/// Wraps a branch so it can neither answer the caller nor fail the message for
/// the other branches: `request` discards the response, and forwards the
/// original rather than erroring when the branch is down.
pub(super) fn discarding_request(
    branch: mq_bridge::models::Endpoint,
) -> mq_bridge::models::Endpoint {
    use mq_bridge::models::{Endpoint, EndpointType, RequestForwardConfig};

    Endpoint::new(EndpointType::Request(RequestForwardConfig {
        to: Box::new(branch),
        forward_to: Box::new(Endpoint::new(EndpointType::Null)),
    }))
}

pub(crate) fn http_bulk_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use serde_json::Value;

    let mut text = None;
    let mut url = None;
    for (key, value) in parsed.query_pairs() {
        let slot = match key.as_ref() {
            "config" | "config_file" => &mut text,
            "url" => &mut url,
            other => anyhow::bail!(
                "unsupported query param '{other}' in http-bulk URI '{shown}'. Supported: config_file, config, url"
            ),
        };
        if slot.is_some() {
            anyhow::bail!("http-bulk URI '{shown}' gives '{key}' or its alternative twice");
        }
        *slot = Some(match key.as_ref() {
            "config_file" => std::fs::read_to_string(value.as_ref())
                .with_context(|| format!("failed to read http-bulk config_file '{value}'"))?,
            _ => value.into_owned(),
        });
    }
    let Some(text) = text else {
        anyhow::bail!(
            "http-bulk URI '{shown}' needs 'config_file=<path>' or 'config=<YAML or JSON>' holding the http_bulk fields"
        );
    };
    let mut config: Value = serde_yaml_ng::from_str(&text)
        .with_context(|| format!("http-bulk config in URI '{shown}' is not valid YAML or JSON"))?;
    // A recipe copied with its `http_bulk:` key is taken as well.
    if let Some(inner) = config.as_object_mut().filter(|map| map.len() == 1)
        && let Some(inner) = inner
            .remove("http_bulk")
            .or_else(|| inner.remove("http-bulk"))
    {
        config = inner;
    }
    if let (Some(url), Some(fields)) = (url, config.as_object_mut()) {
        fields.insert("url".into(), Value::String(url));
    }
    let endpoint_type = serde_json::from_value(serde_json::json!({ "http_bulk": config }))
        .with_context(|| format!("could not build an 'http_bulk' endpoint from URI '{shown}'"))?;
    Ok(mq_bridge::models::Endpoint::new(endpoint_type))
}

/// `null:`, a sink that discards everything (any trailing content ignored).
pub(crate) fn null_endpoint(_: &url::Url, _: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    use mq_bridge::models::{Endpoint, EndpointType};
    Ok(Endpoint::new(EndpointType::Null))
}

/// A source that endlessly produces a fixed message (config-only load
/// generator) or a sink. Body from `?body=`, or read a file with
/// `?body_file=`. `raw=true` sends the body verbatim (no JSON re-encode) —
/// use it so a generated JSON row is the payload as-is. Any other query
/// param becomes message metadata.
pub(crate) fn static_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    use std::collections::HashMap;
    let mut body: Option<String> = None;
    let mut raw = false;
    let mut metadata: HashMap<String, String> = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "body" => body = Some(v.into_owned()),
            "body_file" => {
                body = Some(
                    std::fs::read_to_string(v.as_ref())
                        .with_context(|| format!("failed to read static body_file '{}'", v))?,
                );
            }
            "raw" => raw = v == "true",
            _ => {
                metadata.insert(k.into_owned(), v.into_owned());
            }
        }
    }
    let mut cfg = serde_json::Map::new();
    cfg.insert(
        "body".into(),
        serde_json::Value::String(body.unwrap_or_default()),
    );
    cfg.insert("raw".into(), serde_json::Value::Bool(raw));
    cfg.insert("metadata".into(), serde_json::to_value(metadata)?);
    let mut tagged = serde_json::Map::new();
    tagged.insert("static".into(), serde_json::Value::Object(cfg));
    let endpoint_type: EndpointType = serde_json::from_value(serde_json::Value::Object(tagged))
        .with_context(|| format!("could not build a 'static' endpoint from URI '{shown}'"))?;
    Ok(Endpoint::new(endpoint_type))
}

/// `response:` — replies to the caller; needs an input with a reply channel.
pub(crate) fn response_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    if let Some((key, _)) = parsed.query_pairs().next() {
        anyhow::bail!(
            "unsupported query param '{key}' in response URI '{shown}'. Response takes no query parameters"
        );
    }
    Ok(Endpoint::new(EndpointType::Response(Default::default())))
}

/// `fanout:?mirror=<uri>&to=<uri>`, in the order written. Only a `to`
/// branch can answer the caller.
pub(crate) fn fanout_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    let mut branches = Vec::new();
    for (key, value) in parsed.query_pairs() {
        let mirrored = match key.as_ref() {
            "to" => false,
            "mirror" => true,
            other => anyhow::bail!(
                "unsupported query param '{other}' in fanout URI '{shown}'. Use 'to=<uri>' for a branch that may answer, 'mirror=<uri>' for one whose response and failures are discarded"
            ),
        };
        let branch = nested_endpoint(&key, &value, uri)?;
        branches.push(if mirrored {
            discarding_request(branch)
        } else {
            branch
        });
    }
    if branches.is_empty() {
        anyhow::bail!(
            "fanout URI '{shown}' has no branches. Add at least one 'to=<uri>' or 'mirror=<uri>'"
        );
    }
    Ok(Endpoint::new(EndpointType::Fanout(branches)))
}

/// `request:?to=<uri>&forward_to=<uri>`; without a `forward_to` the
/// response is discarded.
pub(crate) fn request_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    let mut to = None;
    let mut forward_to = None;
    for (key, value) in parsed.query_pairs() {
        let slot = match key.as_ref() {
            "to" => &mut to,
            "forward_to" => &mut forward_to,
            other => anyhow::bail!(
                "unsupported query param '{other}' in request URI '{shown}'. Supported: to, forward_to"
            ),
        };
        if slot.is_some() {
            anyhow::bail!("duplicate query param '{key}' in request URI '{shown}'");
        }
        *slot = Some(Box::new(nested_endpoint(&key, &value, uri)?));
    }
    let Some(to) = to else {
        anyhow::bail!("request URI '{shown}' needs a 'to=<uri>' endpoint to send to");
    };
    Ok(Endpoint::new(EndpointType::Request(
        mq_bridge::models::RequestForwardConfig {
            to,
            forward_to: forward_to.unwrap_or_else(|| Box::new(Endpoint::new(EndpointType::Null))),
        },
    )))
}

/// Value lookup: `switch:?metadata_key=<key>&case.<value>=<uri>&default=<uri>`.
/// Predicates:   `switch:?when=<expression>&to=<uri>&…&default=<uri>`, first
/// match wins, so `when`/`to` pairs keep the order they were written in. An
/// expression goes in the *value*, where an `=` needs no escaping — but a
/// literal `&` still splits the query, so write `and`/`or` rather than
/// `&&`/`||` (the engine accepts both spellings anyway).
pub(crate) fn switch_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    let mut metadata_key = None;
    let mut cases = std::collections::BTreeMap::new();
    let mut when: Vec<mq_bridge::models::SwitchCase> = Vec::new();
    let mut condition: Option<String> = None;
    let mut default = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "metadata_key" => metadata_key = Some(value.into_owned()),
            "when" => {
                if let Some(previous) = condition.replace(value.into_owned()) {
                    anyhow::bail!(
                        "switch URI '{shown}' has 'when={previous}' with no 'to=<uri>' after it"
                    );
                }
            }
            "to" => {
                let Some(condition) = condition.take() else {
                    anyhow::bail!(
                        "switch URI '{shown}' has a 'to={}' that no 'when=<expression>' precedes",
                        copy_pipeline::redact_uri(&value)
                    );
                };
                when.push(mq_bridge::models::SwitchCase {
                    condition,
                    to: nested_endpoint(&key, &value, uri)?,
                });
            }
            "default" => default = Some(nested_endpoint(&key, &value, uri)?),
            case if case.starts_with("case.") => {
                cases.insert(
                    case["case.".len()..].to_string(),
                    nested_endpoint(&key, &value, uri)?,
                );
            }
            other => anyhow::bail!(
                "unsupported query param '{other}' in switch URI '{shown}'. Supported: metadata_key, case.<value>=<uri>, when=<expression> with to=<uri>, default=<uri>"
            ),
        }
    }
    if let Some(dangling) = condition {
        anyhow::bail!("switch URI '{shown}' has 'when={dangling}' with no 'to=<uri>' after it");
    }
    // The two modes differ in cost, not just spelling, so mixing them
    // would hide which one a message actually took.
    if !when.is_empty() && (metadata_key.is_some() || !cases.is_empty()) {
        anyhow::bail!(
            "switch URI '{shown}' mixes both modes. Use either 'metadata_key=<key>' with 'case.<value>=<uri>', or 'when=<expression>' with 'to=<uri>'"
        );
    }
    if when.is_empty() {
        if metadata_key.is_none() {
            anyhow::bail!(
                "switch URI '{shown}' needs a 'metadata_key=<key>' to branch on, or 'when=<expression>&to=<uri>' predicates"
            );
        }
        if cases.is_empty() {
            anyhow::bail!("switch URI '{shown}' has no cases. Add 'case.<value>=<uri>'");
        }
    }
    Ok(Endpoint::new(EndpointType::Switch(
        mq_bridge::models::SwitchConfig {
            metadata_key: metadata_key.unwrap_or_default(),
            cases: cases.into_iter().collect(),
            when,
            default: default.map(Box::new),
        },
    )))
}

/// In-process channel. Topic is the host (+path): `memory://my-topic`.
/// `?capacity=`, `?subscribe_mode=` are recognised; other params ignored.
pub(crate) fn memory_endpoint(
    parsed: &url::Url,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use mq_bridge::models::{Endpoint, EndpointType};
    let host = parsed.host_str().unwrap_or("");
    let path = parsed.path().trim_matches('/');
    let topic = if path.is_empty() {
        host.to_string()
    } else if host.is_empty() {
        path.to_string()
    } else {
        format!("{host}/{path}")
    };
    if topic.is_empty() {
        anyhow::bail!("memory URI '{shown}' must include a topic, e.g. memory://my-topic");
    }
    let mut cfg = serde_json::Map::new();
    cfg.insert("topic".into(), serde_json::Value::String(topic));
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "capacity" => {
                if let Ok(n) = v.parse::<u64>() {
                    cfg.insert("capacity".into(), serde_json::Value::from(n));
                }
            }
            "subscribe_mode" => {
                cfg.insert(
                    "subscribe_mode".into(),
                    serde_json::Value::Bool(v == "true"),
                );
            }
            // An in-process channel has no connection URL to carry driver
            // options, so anything else would just be discarded.
            other => anyhow::bail!(
                "unrecognised query param '{other}' in memory URI '{shown}': only 'capacity' and 'subscribe_mode' are supported"
            ),
        }
    }
    let mut tagged = serde_json::Map::new();
    tagged.insert("memory".into(), serde_json::Value::Object(cfg));
    let endpoint_type: EndpointType = serde_json::from_value(serde_json::Value::Object(tagged))
        .with_context(|| format!("could not build a 'memory' endpoint from URI '{shown}'"))?;
    Ok(Endpoint::new(endpoint_type))
}
