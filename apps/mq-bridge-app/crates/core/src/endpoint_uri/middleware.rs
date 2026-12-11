//! `|retry?max_attempts=5` middleware specs.

use super::*;

/// Builds a middleware from a `name` / `name?param=value&...` spec.
///
/// Built-ins are read off the `Middleware` enum's own schema, so a new variant
/// needs no change here. Params are the variant's config fields, coerced to
/// their type; an endpoint-typed field (`dlq`'s `endpoint`, `lookup`'s `from`)
/// takes an endpoint URI, and an object/array field a JSON literal. A string
/// variant (`id`, `filter`) takes the whole percent-decoded query as its value.
/// Any other name is a registered or installed custom middleware.
pub(super) fn middleware_from_spec(spec: &str) -> anyhow::Result<mq_bridge::models::Middleware> {
    let (name, query) = match spec.split_once('?') {
        Some((name, query)) => (name.trim(), query),
        None => (spec.trim(), ""),
    };
    // An underscore is awkward to type in a shell-quoted URI, so `-` is accepted
    // as well (`weak-join` == `weak_join`).
    let tag = name.replace('-', "_");
    let root = serde_json::to_value(schemars::schema_for!(mq_bridge::models::Middleware))?;

    if let Some(variant) = middleware_variant(&root, &tag) {
        let value =
            if accepts_bare_string(&root, variant) && !query_sets_fields(&root, variant, query) {
                let raw = percent_encoding::percent_decode_str(query)
                    .decode_utf8()
                    .with_context(|| {
                        format!(
                            "middleware spec '{}' is not valid UTF-8",
                            copy_pipeline::redact_uri(spec)
                        )
                    })?;
                serde_json::Value::String(raw.into_owned())
            } else {
                serde_json::Value::Object(middleware_params(spec, query, Some((&root, variant)))?)
            };
        return serde_json::from_value(serde_json::json!({ tag.as_str(): value })).with_context(
            || {
                format!(
                    "could not build a '{tag}' middleware from '{}'",
                    copy_pipeline::redact_uri(spec)
                )
            },
        );
    }

    let Some((name, declared)) = custom_middleware(name, &tag)? else {
        crate::plugins::discover_installed_plugins();
        let mut known = middleware_tags(&root);
        known.extend(mq_bridge::extensions::middleware_config_schemas().into_keys());
        anyhow::bail!(
            "unsupported middleware '{tag}'. Supported middlewares: {}. A name may also be a \
             middleware loaded with --plugin or installed on the plugin search path ({}). \
             Run `mqb list` to see each one",
            known.join(", "),
            mq_bridge::plugin::search_path_hint(name),
        );
    };
    let config = match declared {
        Some(schema) => middleware_params(spec, query, Some((&schema, &schema)))?,
        None => middleware_params(spec, query, None)?,
    };
    Ok(mq_bridge::models::Middleware::Custom {
        name,
        config: serde_json::Value::Object(config),
    })
}

/// Whether a variant can be written as a bare string: a string variant (`id`)
/// or a string-or-map one (`filter`).
pub(crate) fn accepts_bare_string(root: &serde_json::Value, variant: &serde_json::Value) -> bool {
    let variant = variant
        .get("$ref")
        .and_then(|r| r.as_str())
        .and_then(|r| resolve_ref(root, r))
        .unwrap_or(variant);
    if matches!(field_type(root, variant), FieldType::StringLike) {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        variant
            .get(key)
            .and_then(|a| a.as_array())
            .is_some_and(|members| {
                members
                    .iter()
                    .any(|m| m.get("type").and_then(|t| t.as_str()) == Some("string"))
            })
    })
}

/// Whether every `&`-separated part of `query` sets a config field of `variant`,
/// which selects the map form of a string-or-map variant.
pub(super) fn query_sets_fields(
    root: &serde_json::Value,
    variant: &serde_json::Value,
    query: &str,
) -> bool {
    let mut fields = std::collections::HashMap::new();
    collect_props(
        root,
        variant,
        &mut fields,
        &mut std::collections::HashSet::new(),
    );
    !query.is_empty()
        && query.split('&').all(|part| {
            part.split_once('=')
                .is_some_and(|(key, _)| fields.contains_key(key))
        })
}

/// The schema of the `Middleware` variant tagged `tag`, if the enum has one.
pub(crate) fn middleware_variant<'a>(
    root: &'a serde_json::Value,
    tag: &str,
) -> Option<&'a serde_json::Value> {
    root["oneOf"]
        .as_array()?
        .iter()
        .find_map(|variant| variant.get("properties")?.get(tag))
}

/// Every tag the `Middleware` enum accepts, for the unsupported-middleware error.
pub(crate) fn middleware_tags(root: &serde_json::Value) -> Vec<String> {
    root["oneOf"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|variant| variant.get("properties")?.as_object())
        .flat_map(|properties| properties.keys().cloned())
        .collect()
}

/// A middleware registered under `name` or its `_` spelling, loading an
/// installed plugin when none is. Yields the name it answers to and its schema.
pub(super) fn custom_middleware(
    name: &str,
    tag: &str,
) -> anyhow::Result<Option<(String, Option<serde_json::Value>)>> {
    let registered = |candidate: &str| {
        mq_bridge::extensions::get_middleware_factory(candidate).map(|factory| {
            let schema = factory.config_schema();
            let flat = schema
                .as_ref()
                .map(mq_bridge::support::config_schema::flatten);
            (candidate.to_string(), flat)
        })
    };
    if let Some(found) = registered(name).or_else(|| registered(tag)) {
        return Ok(Some(found));
    }
    for candidate in [name, tag] {
        if mq_bridge::plugin::discover_middleware_plugin(candidate)
            .with_context(|| format!("middleware '{candidate}'"))?
            .is_some()
        {
            return Ok(registered(candidate));
        }
    }
    // One library may provide several names, so its file need not be named for this one.
    crate::plugins::discover_installed_plugins();
    Ok(registered(name).or_else(|| registered(tag)))
}

/// Reads a middleware spec's query params into its config object, typed by
/// `schema` (`(root, node)`). Without one, nothing says a param is a number,
/// so each stays a string rather than turning an id like `0123` into one.
pub(super) fn middleware_params(
    spec: &str,
    query: &str,
    schema: Option<(&serde_json::Value, &serde_json::Value)>,
) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let mut fields = std::collections::HashMap::new();
    let mut endpoints = std::collections::HashSet::new();
    if let Some((root, node)) = schema {
        collect_props(
            root,
            node,
            &mut fields,
            &mut std::collections::HashSet::new(),
        );
        endpoints = endpoint_fields(root, node);
    }

    let mut config = serde_json::Map::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let (k, v) = (k.into_owned(), v.into_owned());
        let value = if endpoints.contains(&k) {
            let endpoint = endpoint_from_uri(&v).with_context(|| {
                format!(
                    "invalid '{k}' endpoint '{}' in '{}'",
                    copy_pipeline::redact_uri(&v),
                    copy_pipeline::redact_uri(spec)
                )
            })?;
            serde_json::to_value(endpoint)?
        } else {
            match fields.get(&k).copied() {
                // A known object/array field must be a JSON literal; a value that
                // doesn't parse is a user error worth naming, the same way
                // `base_endpoint_from_uri` handles its object fields, rather than
                // a silent fallback to a string that serde rejects later.
                Some(FieldType::Object) => serde_json::from_str(&v).with_context(|| {
                    format!(
                        "query param '{k}' in middleware spec '{}' expects a JSON literal, got '{}'",
                        copy_pipeline::redact_uri(spec),
                        copy_pipeline::redact_param(&k, &v, None)
                    )
                })?,
                None if schema.is_none() => serde_json::Value::String(v),
                // An unknown field (`None`) is passed through for serde to reject
                // by name.
                None => serde_json::from_str(&v).unwrap_or(serde_json::Value::String(v)),
                Some(ty) => coerce_scalar(v, ty),
            }
        };
        config.insert(k, value);
    }
    Ok(config)
}
