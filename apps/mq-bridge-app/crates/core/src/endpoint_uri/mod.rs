//! Endpoint URIs (`kafka://host?topic=t|retry`) to endpoint configs, the form
//! `mqb --from/--to` takes. [`crate::endpoint_catalog`] holds the scheme table.

use crate::copy_pipeline;
use crate::endpoint_catalog;
use anyhow::Context;

mod fields;
mod middleware;
mod structural;
#[cfg(test)]
mod tests;

pub(crate) use fields::*;
pub(crate) use middleware::*;
pub(crate) use structural::*;

/// Parses a `--from`/`--to` value: an endpoint URI, then `|`-separated
/// middlewares in order (`postgres://host/db?table=src|retry?max_attempts=5`).
/// A literal `|` in the URI is written `%7C`.
///
/// Structural endpoints take nested endpoint URIs as params, e.g.
/// `fanout:?mirror=<uri>&to=<uri>` or `switch:?when=<expr>&to=<uri>`. A nested URI is
/// query-decoded, so its own `&`, `#`, `|`, `+` and `%` must be percent-encoded.
pub fn endpoint_from_uri(uri: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    let mut parts = uri.split('|');
    let base = parts.next().unwrap_or(uri);
    let mut endpoint = base_endpoint_from_uri(base)?;
    for spec in parts {
        endpoint
            .middlewares
            .push(middleware_from_spec(spec).with_context(|| {
                format!(
                    "invalid middleware '{}' in '{shown}'",
                    copy_pipeline::redact_uri(spec)
                )
            })?);
    }
    Ok(endpoint)
}

/// Turns the `url` of an `http`/`websocket` source into a listen address: the
/// scheme comes off, and `https`/`wss` require TLS (`tls.cert_file`, `tls.key_file`).
pub fn make_listen_address(endpoint: &mut mq_bridge::models::Endpoint) -> anyhow::Result<()> {
    use mq_bridge::models::EndpointType;

    let (url, tls) = match &mut endpoint.endpoint_type {
        EndpointType::Http(config) => (&mut config.url, &mut config.tls),
        EndpointType::WebSocket(config) => (&mut config.url, &mut config.tls),
        _ => return Ok(()),
    };
    for (prefix, secure) in [
        ("https://", true),
        ("wss://", true),
        ("http://", false),
        ("ws://", false),
    ] {
        if let Some(rest) = url.strip_prefix(prefix) {
            *url = rest.trim_end_matches('/').to_string();
            if secure {
                tls.required = true;
            }
            break;
        }
    }
    Ok(())
}

/// The extension endpoints compiled into this build, for the unsupported-scheme error.
fn extension_schemes() -> String {
    #[cfg_attr(not(feature = "http-bulk"), allow(unused_mut))]
    let mut names: Vec<String> = Vec::new();
    #[cfg(feature = "http-bulk")]
    for name in mq_bridge::endpoints::http_bulk::preset_names() {
        // As a scheme, which cannot hold `_`.
        let name = name.replace('_', "-");
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return String::new();
    }
    format!(" ({})", names.join(", "))
}

/// The endpoint of a registered factory, mapped by the JSON Schema it declares
/// (address field, path field, param types). Without a schema, `url` is the URI up
/// to the query and every param stays a string, so an id like `0123` stays text.
fn custom_endpoint_from_uri(name: &str, uri: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    let config = mq_bridge::plugin::endpoint_uri_schema(name)
        .config_from_uri(uri)
        .with_context(|| format!("endpoint '{name}' in URI '{shown}'"))?;

    // A name that is no built-in type parses as `custom`.
    serde_json::from_value(serde_json::json!({ name: config }))
        .with_context(|| format!("endpoint '{name}' in URI '{shown}'"))
}

/// The factory a scheme names: `openai-chat` is `openai_chat` (a scheme cannot
/// hold `_`), and `openai` is its short form.
fn scheme_factory(scheme: &str) -> String {
    match plugin_of(scheme) {
        "openai" => "openai_chat".to_string(),
        plugin => plugin.replace('-', "_"),
    }
}

/// The plugin of a `plugin+component` scheme; the full URI still goes to its factory.
fn plugin_of(scheme: &str) -> &str {
    scheme.split_once('+').map_or(scheme, |(plugin, _)| plugin)
}

/// The endpoint for a scheme no built-in claims: one registered by an extension,
/// loaded with `--plugin`, or installed on the plugin search path.
fn extension_endpoint_from_uri(
    scheme: &str,
    uri: &str,
) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    let plugin = plugin_of(scheme);
    let names = [plugin.to_string(), scheme_factory(scheme)];
    let registered = || {
        names
            .iter()
            .find(|name| mq_bridge::extensions::get_endpoint_factory(name).is_some())
    };
    if let Some(name) = registered() {
        return custom_endpoint_from_uri(name, uri);
    }
    if mq_bridge::plugin::discover_endpoint_plugin(plugin)
        .with_context(|| format!("endpoint scheme '{scheme}' in URI '{shown}'"))?
        .is_some()
    {
        return custom_endpoint_from_uri(plugin, uri);
    }
    // One library may provide several names, so its file need not be named for this one.
    crate::plugins::discover_installed_plugins();
    if let Some(name) = registered() {
        return custom_endpoint_from_uri(name, uri);
    }
    let (schemes, structural) = endpoint_catalog::scheme_names();
    anyhow::bail!(
        "unsupported endpoint scheme '{scheme}' in URI '{shown}'. Supported schemes: {}, and the structural {}. A scheme may also name an endpoint registered by an extension{}, loaded with --plugin, or installed on the plugin search path ({}). Run `mqb list` to see each one",
        schemes.join(", "),
        structural.join(", "),
        extension_schemes(),
        mq_bridge::plugin::search_path_hint(plugin),
    )
}

/// Maps a built-in scheme's URI to its endpoint.
///
/// A query param naming a config field sets it (an object field such as `tls`
/// takes a JSON literal); any other stays on the connection URL as a driver
/// option (`sslmode`, `replicaSet`), where the endpoint has one. `?url=<encoded>`
/// gives the connection string verbatim, for driver options that collide with a
/// field name. A MongoDB source without `consume` reads non-destructively
/// (`capture_all`).
fn base_endpoint_from_uri(uri: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    use mq_bridge::models::{Endpoint, EndpointType};

    let shown = copy_pipeline::redact_uri(uri);
    let parsed = url::Url::parse(uri).with_context(|| format!("not a valid URI: {shown}"))?;
    let Some(entry) = endpoint_catalog::find_scheme(parsed.scheme()) else {
        return extension_endpoint_from_uri(parsed.scheme(), uri);
    };
    let (schema, form) = match entry.target {
        endpoint_catalog::Target::Parser(parse, _) => return parse(&parsed, uri),
        endpoint_catalog::Target::Path(schema) => (schema, None),
        endpoint_catalog::Target::Url(schema, form) => (schema, Some(form)),
    };
    let tag = entry.endpoint;
    let QueryParams {
        mut config,
        driver,
        escaped_url,
    } = split_query(&parsed, &schema_fields(schema()), form, tag, &shown)?;

    // Pinned, so a library change can never make a CLI or UI source destructive.
    if tag == "mongodb" && !config.contains_key("consume") && !config.contains_key("change_stream")
    {
        config.insert("consume".into(), "capture_all".into());
    }

    if form.is_none() {
        insert_path(&parsed, uri, tag, &shown, &mut config)?;
    } else if let Some(url) = escaped_url {
        if let Some((k, _)) = driver.first() {
            anyhow::bail!(
                "in escaped mode (url=...), put driver options inside the encoded connection string; unexpected query param '{k}' in URI '{shown}'"
            );
        }
        config.insert("url".into(), serde_json::Value::String(url));
    } else if let Some(url) = connection_url(&parsed, uri, form, &driver, &mut config) {
        config.insert("url".into(), serde_json::Value::String(url));
    }

    let mut tagged = serde_json::Map::new();
    tagged.insert(tag.to_string(), serde_json::Value::Object(config));
    let endpoint_type: EndpointType = serde_json::from_value(serde_json::Value::Object(tagged))
        .with_context(|| format!("could not build a '{tag}' endpoint from URI '{shown}'"))?;
    Ok(Endpoint::new(endpoint_type))
}

/// A URI's query params, sorted by where they go.
struct QueryParams {
    config: serde_json::Map<String, serde_json::Value>,
    /// Kept on the connection URL.
    driver: Vec<(String, String)>,
    /// `?url=<encoded>`: the connection string, verbatim.
    escaped_url: Option<String>,
}

/// Sorts the query params into config fields and driver options. `form` is `None`
/// for a path target, whose URI already carries the path.
fn split_query(
    parsed: &url::Url,
    fields: &std::collections::HashMap<String, FieldType>,
    form: Option<endpoint_catalog::UrlForm>,
    tag: &str,
    shown: &str,
) -> anyhow::Result<QueryParams> {
    let driver_options = form.is_some_and(|form| form.driver_options);
    let path_target = form.is_none();
    let mut params = QueryParams {
        config: serde_json::Map::new(),
        driver: Vec::new(),
        escaped_url: None,
    };
    for (k, v) in parsed.query_pairs() {
        let (k, v) = (k.into_owned(), v.into_owned());
        match (k.as_str(), path_target) {
            ("path", true) => continue,
            ("url", false) => {
                params.escaped_url = Some(v);
                continue;
            }
            _ => {}
        }
        match fields.get(&k).copied() {
            // Where driver options exist, `?tls=true` is one, so only a `{`/`[`
            // literal sets the object field.
            Some(FieldType::Object) if !driver_options || is_json_literal(&v) => {
                let value = serde_json::from_str(&v).with_context(|| {
                    format!(
                        "query param '{k}' in URI '{shown}' expects a JSON literal, got '{}'",
                        copy_pipeline::redact_param(&k, &v, None)
                    )
                })?;
                params.config.insert(k, value);
            }
            Some(FieldType::Object) | None if driver_options => params.driver.push((k, v)),
            None => anyhow::bail!(
                "unrecognised query param '{k}' in URI '{shown}': a '{tag}' endpoint has no connection-URL driver options, so '{k}' would have no effect. Run `mqb describe {}` for its params",
                parsed.scheme()
            ),
            Some(ty) => {
                params.config.insert(k, coerce_scalar(v, ty));
            }
        }
    }
    Ok(params)
}

/// Sets `path` from a path-target URI (`file:///x`, `file:x`), and for `file` the
/// compression its extension names.
fn insert_path(
    parsed: &url::Url,
    uri: &str,
    tag: &str,
    shown: &str,
    config: &mut serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<()> {
    let path = uri.split('?').next().unwrap_or(uri);
    // Both `scheme://x` and `scheme:/x` name a path.
    let prefix = format!("{}:", parsed.scheme());
    let path = path.strip_prefix(prefix.as_str()).unwrap_or(path);
    let path = path.strip_prefix("//").unwrap_or(path);
    if path.is_empty() {
        anyhow::bail!("{tag} URI '{shown}' must include a path");
    }
    // `x.jsonl.gz` says how it is compressed; `compression=none` overrides.
    if tag == "file" && !config.contains_key("compression") {
        if let Some(codec) = compression_named_by_path(path) {
            config.insert("compression".into(), codec.into());
        }
    }
    config.insert("path".into(), serde_json::Value::String(path.to_string()));
    Ok(())
}

/// The `compression` a file path asks for by its extension: `x.jsonl.gz` is `gzip`.
pub(crate) fn compression_named_by_path(path: &str) -> Option<&'static str> {
    [(".gz", "gzip"), (".zst", "zstd"), (".lz4", "lz4")]
        .into_iter()
        .find(|(extension, _)| path.ends_with(extension))
        .map(|(_, codec)| codec)
}

/// The connection URL: the URI without its config params, plus the driver params,
/// rewritten for the driver. Moves the URL path into `form.path_field` if it has one.
fn connection_url(
    parsed: &url::Url,
    uri: &str,
    form: Option<endpoint_catalog::UrlForm>,
    driver_params: &[(String, String)],
    config: &mut serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let mut base = parsed.clone();
    if let Some(field) = form.and_then(|form| form.path_field) {
        let path = base.path().trim_matches('/');
        if !path.is_empty() && !config.contains_key(field) {
            config.insert(field.into(), serde_json::Value::String(path.to_string()));
        }
        base.set_path("");
    }
    base.set_fragment(None);
    base.set_query(None);
    if !driver_params.is_empty() {
        let mut qs = base.query_pairs_mut();
        for (k, v) in driver_params {
            qs.append_pair(k, v);
        }
    }
    let mut url = base.to_string();
    let rewrites = form.map_or(&[][..], |form| form.rewrites);
    if let Some((prefix, replacement)) = rewrites.iter().find(|(prefix, _)| url.starts_with(prefix))
    {
        url = format!("{replacement}{}", &url[prefix.len()..]);
    }
    match form.and_then(|form| form.fixup) {
        Some(fixup) => fixup(uri, url),
        None => Some(url),
    }
}

/// rdkafka's bootstrap.servers is a bare `host:port` list, without a trailing `/`.
pub(crate) fn kafka_url(_: &str, url: String) -> Option<String> {
    Some(url.trim_end_matches('/').to_string())
}

/// `zeromq://tcp://host:port` names the transport itself; it is taken as written.
pub(crate) fn zeromq_url(uri: &str, url: String) -> Option<String> {
    let address = uri.split(['?', '#']).next().unwrap_or(uri);
    let transport = ["zeromq://", "zmq://"]
        .iter()
        .find_map(|prefix| address.strip_prefix(prefix))
        .filter(|t| t.contains("://"));
    Some(transport.map_or(url, str::to_string))
}

/// IBM MQ's driver expects `host(port)` (with comma-separated hosts for
/// failover), not a URI authority.
pub(crate) fn ibmmq_url(_: &str, url: String) -> Option<String> {
    let Some(rest) = url.strip_prefix("ibmmq://") else {
        return Some(url);
    };
    let rest = rest.trim_end_matches('/');
    Some(match rest.rsplit_once(':') {
        Some((host, port)) => format!("{host}({port})"),
        None => rest.to_string(),
    })
}

/// AwsConfig has no `url` field (`queue_url`/`topic_arn` carry the connection
/// info), so the placeholder authority is dropped.
pub(crate) fn no_url(_: &str, _: String) -> Option<String> {
    None
}
