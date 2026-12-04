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

/// Parses a `--from`/`--to` value into an endpoint, including any middlewares.
///
/// The value is the endpoint URI optionally followed by `|`-separated middleware
/// specs, applied in the order written:
/// `postgres://host/db?table=src|retry?max_attempts=5|metrics`.
/// A literal `|` inside the URI itself (e.g. in a password) must be written
/// percent-encoded as `%7C`.
///
/// Structural endpoints take their nested endpoints as query params that are
/// themselves endpoint URIs — `fanout:?mirror=<uri>&to=<uri>`,
/// `request:?to=<uri>&forward_to=<uri>`, `switch:?metadata_key=k&case.v=<uri>`
/// or `switch:?when=<expr>&to=<uri>`,
/// plus the argument-free `response:` and `null:`. A nested URI only needs
/// percent-encoding when it carries `&`, `#` or `|` of its own.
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

/// An `http`/`websocket` **source** is a server, so its `url` is a listen
/// address — but a URI needs a scheme to select the endpoint at all, and the
/// driver rejects one as part of an address. `https` and `wss` ask for a TLS
/// listener; the certificate comes from `tls.cert_file` and `tls.key_file`.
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

/// The extension endpoints this build compiled in, for the unsupported-scheme
/// message, so it never names one this binary does not have.
fn extension_schemes() -> String {
    let mut names = Vec::new();
    if cfg!(feature = "pulsar") {
        names.push("pulsar".to_string());
    }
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

/// Builds the endpoint for a scheme that names a registered factory: a named one such as
/// `qdrant` as its own type, any other as `custom`.
///
/// The factory owns its config shape, so the mapping comes from the JSON Schema
/// it declares: which field takes the address, which takes the path, and what
/// type each query param is read as. A factory that declares no schema keeps the
/// mapping that predates schemas: `url` is the URI up to the query, as for a schema
/// that positions nothing but declares `url` itself. Without a schema every
/// query param is a string, since guessing a type there would silently turn an
/// id like `0123` into a number.
fn custom_endpoint_from_uri(name: &str, uri: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    let config = mq_bridge::plugin::endpoint_uri_schema(name)
        .config_from_uri(uri)
        .with_context(|| format!("endpoint '{name}' in URI '{shown}'"))?;

    // The endpoint's own key; one that is no built-in type parses as `custom`.
    serde_json::from_value(serde_json::json!({ name: config }))
        .with_context(|| format!("endpoint '{name}' in URI '{shown}'"))
}

/// The plugin a `plugin+component` scheme names. Built-in schemes are matched
/// before this is consulted, so none of them can be shadowed by it.
/// The factory a scheme names when none is registered under the scheme itself.
fn scheme_factory(scheme: &str) -> String {
    match plugin_of(scheme) {
        "openai" => "openai_chat".to_string(),
        plugin => plugin.replace('-', "_"),
    }
}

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
    // In `plugin+component://` the plugin is the part before the `+`; the full
    // URI still goes to the factory, whose schema reads the component.
    if mq_bridge::extensions::get_endpoint_factory(plugin_of(scheme)).is_some() {
        return custom_endpoint_from_uri(plugin_of(scheme), uri);
    }
    // A scheme cannot hold `_`, so `openai-chat://` names `openai_chat`; `openai://` is its
    // short form.
    if mq_bridge::extensions::get_endpoint_factory(&scheme_factory(scheme)).is_some() {
        return custom_endpoint_from_uri(&scheme_factory(scheme), uri);
    }
    // A URI names the endpoint before any route is built, so an
    // installed plugin is searched for here as well as in the engine.
    let plugin = plugin_of(scheme);
    if mq_bridge::plugin::discover_endpoint_plugin(plugin)
        .with_context(|| format!("endpoint scheme '{scheme}' in URI '{shown}'"))?
        .is_some()
    {
        return custom_endpoint_from_uri(plugin, uri);
    }
    // One library may provide several names, so its file need not be named for this one.
    crate::plugins::discover_installed_plugins();
    for name in [plugin_of(scheme).to_string(), scheme_factory(scheme)] {
        if mq_bridge::extensions::get_endpoint_factory(&name).is_some() {
            return custom_endpoint_from_uri(&name, uri);
        }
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

/// Maps an endpoint URI to an mq-bridge [`Endpoint`](mq_bridge::models::Endpoint): the scheme
/// selects the endpoint, and `?param=a&next=b` query parameters set its config.
///
/// Query keys that match a *scalar* field of the target endpoint's config struct
/// become endpoint config (e.g. `table`, `insert_query`, `subject`,
/// `delete_after_read`), and an object-typed field like `tls` takes a JSON
/// literal (`?tls={"required":true,...}`); any other query param stays on the
/// connection URL, so driver options such as `sslmode`, `replicaSet` or
/// `tls=true` pass through unchanged. `file` URIs map the path to the `path` field. For `nats`, the
/// dominant target field `subject` may also be given as the URL path
/// (`nats://host:4222/orders`) as an alternative to `?subject=orders` (the query
/// form wins if both are present); redis is excluded because a redis URL path is
/// the database number, not the stream.
///
/// MongoDB is pinned to a non-destructive source here: when neither `consume` nor
/// the deprecated `change_stream` is given, `consume` is set to `capture_all`
/// (read existing documents, then watch), which needs a replica set. Pass
/// `?consume=snapshot` for a one-shot read of a standalone mongod, or
/// `?consume=delete` for the destructive queue-drain mode.
///
/// Escaped mode: pass the full connection string percent-encoded as `?url=...`
/// to use it verbatim (e.g. `mongodb://_/?url=<encoded>&collection=orders`); its
/// own `?a=b` options are then never re-interpreted as config, which is the
/// escape hatch for any driver option that collides with a config field name.
fn base_endpoint_from_uri(uri: &str) -> anyhow::Result<mq_bridge::models::Endpoint> {
    let shown = copy_pipeline::redact_uri(uri);
    use anyhow::bail;
    use mq_bridge::models::{Endpoint, EndpointType};
    use url::Url;

    let parsed = Url::parse(uri).with_context(|| format!("not a valid URI: {shown}"))?;

    let Some(entry) = endpoint_catalog::find_scheme(parsed.scheme()) else {
        return extension_endpoint_from_uri(parsed.scheme(), uri);
    };
    let (schema, form) = match entry.target {
        endpoint_catalog::Target::Parser(parse, _) => return parse(&parsed, uri),
        endpoint_catalog::Target::Path(schema) => (schema, None),
        endpoint_catalog::Target::Url(schema, form) => (schema, Some(form)),
    };
    let tag = entry.endpoint;
    let fields = schema_fields(schema());

    // Split query params: recognised scalar config fields become endpoint config,
    // everything else is kept on the connection URL (driver params) — but only
    // where such a param can actually take effect, see `driver_options`.
    let mut config = serde_json::Map::new();
    let mut driver_params: Vec<(String, String)> = Vec::new();
    // Escaped mode: `?url=<percent-encoded connection string>` supplies the exact
    // connection URL verbatim, so its own `?a=b` options are never re-interpreted
    // as config fields. Use it when a driver option would otherwise collide.
    let mut escaped_url: Option<String> = None;
    let driver_options = form.is_some_and(|form| form.driver_options);
    // Target is a filesystem path carried by the URI itself, so `?path=`/`?url=`
    // would be a second source for the same field.
    let path_target = form.is_none();
    for (k, v) in parsed.query_pairs() {
        let (k, v) = (k.into_owned(), v.into_owned());
        if k == "path" && path_target {
            continue;
        }
        if k == "url" && !path_target {
            escaped_url = Some(v);
            continue;
        }
        match fields.get(&k).copied() {
            // An object/array field (e.g. `encryption`, `tls`, kafka's
            // `producer_options`) can't be populated from a scalar, so its value is
            // read as a JSON literal, as the middleware spec syntax already does.
            // Where driver options exist the same name is also a plausible option
            // (`?tls=true`), so only an actual `{`/`[` literal is taken as config.
            Some(FieldType::Object) if !driver_options || is_json_literal(&v) => {
                let value: serde_json::Value = serde_json::from_str(&v).with_context(|| {
                    format!(
                        "query param '{k}' in URI '{shown}' expects a JSON literal, got '{}'",
                        copy_pipeline::redact_param(&k, &v, None)
                    )
                })?;
                config.insert(k, value);
            }
            Some(FieldType::Object) | None if driver_options => driver_params.push((k, v)),
            None => bail!(
                "unrecognised query param '{k}' in URI '{shown}': a '{tag}' endpoint has no connection-URL driver options, so '{k}' would have no effect. Run `mqb describe {}` for its params",
                parsed.scheme()
            ),
            Some(ty) => {
                config.insert(k, coerce_scalar(v, ty));
            }
        }
    }

    // Non-destructive default for MongoDB sources: `capture_all` (read existing
    // docs, then watch) so pointing at an existing collection never mutates it.
    // This matches the library default since 0.4.0 and is pinned here so a future
    // library change cannot make a CLI/UI source destructive. Only applied when the
    // user gave neither `consume` nor the deprecated `change_stream`, so any
    // explicit choice still wins.
    if tag == "mongodb" && !config.contains_key("consume") && !config.contains_key("change_stream")
    {
        config.insert(
            "consume".into(),
            serde_json::Value::String("capture_all".into()),
        );
    }

    if path_target {
        insert_path(&parsed, uri, tag, &shown, &mut config)?;
    } else if let Some(url) = escaped_url {
        // Escaped mode: the connection string is authoritative and complete, so
        // any leftover non-config param is ambiguous — it belongs inside `url=`.
        if let Some((k, _)) = driver_params.first() {
            bail!(
                "in escaped mode (url=...), put driver options inside the encoded connection string; unexpected query param '{k}' in URI '{shown}'"
            );
        }
        config.insert("url".into(), serde_json::Value::String(url));
    } else if let Some(url) = connection_url(&parsed, uri, form, &driver_params, &mut config) {
        config.insert("url".into(), serde_json::Value::String(url));
    }

    let mut tagged = serde_json::Map::new();
    tagged.insert(tag.to_string(), serde_json::Value::Object(config));
    let endpoint_type: EndpointType = serde_json::from_value(serde_json::Value::Object(tagged))
        .with_context(|| format!("could not build a '{tag}' endpoint from URI '{shown}'"))?;
    Ok(Endpoint::new(endpoint_type))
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
    // `scheme://x` and the authority-less `scheme:/x` both name a path, so the
    // slashes come off separately from the scheme.
    let prefix = format!("{}:", parsed.scheme());
    let path = path.strip_prefix(prefix.as_str()).unwrap_or(path);
    let path = path.strip_prefix("//").unwrap_or(path);
    if path.is_empty() {
        anyhow::bail!("{tag} URI '{shown}' must include a path");
    }
    // `x.jsonl.gz` says how it is compressed; `compression=none` overrides.
    if tag == "file" && !config.contains_key("compression") {
        let codec = [(".gz", "gzip"), (".zst", "zstd"), (".lz4", "lz4")]
            .into_iter()
            .find(|(extension, _)| path.ends_with(extension));
        if let Some((_, codec)) = codec {
            config.insert("compression".into(), codec.into());
        }
    }
    config.insert("path".into(), serde_json::Value::String(path.to_string()));
    Ok(())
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
