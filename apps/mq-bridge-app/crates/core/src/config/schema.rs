//! The JSON Schema of the app config, with every registered endpoint and middleware.

use super::*;

/// Generates the application schema with the app's route defaults rather than
/// the library's.
pub fn app_config_schema() -> serde_json::Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(AppConfig))
        .expect("AppConfig schema should serialize");
    for definition in ["RouteConfig", "ConsumerConfig"] {
        for (field, default) in [
            ("concurrency", DEFAULT_CONCURRENCY),
            ("batch_size", DEFAULT_BATCH_SIZE),
        ] {
            schema
                .pointer_mut(&format!("/$defs/{definition}/properties/{field}"))
                .and_then(serde_json::Value::as_object_mut)
                .unwrap_or_else(|| panic!("AppConfig schema should contain {definition}.{field}"))
                .insert("default".to_string(), default.into());
        }
    }

    let known = schema["$defs"].as_object().cloned().unwrap_or_default();
    for (name, declared) in registered_endpoint_schemas() {
        let prefix = pascal_case(&name);
        let definition = format!("{prefix}Config");
        add_variant_definition(
            &mut schema,
            &known,
            "Endpoint",
            &name,
            &prefix,
            &definition,
            declared,
        );
    }
    // A middleware that declares nothing is still offered, with a free-form config.
    for (name, declared) in mq_bridge::extensions::middleware_config_schemas() {
        let declared = declared.unwrap_or_else(|| serde_json::json!({ "type": "object" }));
        let prefix = format!("{}Middleware", pascal_case(&name));
        add_variant_definition(
            &mut schema,
            &known,
            "Middleware",
            &name,
            &prefix,
            &prefix,
            declared,
        );
    }
    schema
}

/// What every registered endpoint says about its own configuration.
///
/// `mq-bridge-pulsar` is an external crate that predates
/// `CustomEndpointFactory::config_schema`, so its shape is described here —
/// `or_insert_with`, so a later version declaring its own takes over.
pub(super) fn registered_endpoint_schemas() -> std::collections::BTreeMap<String, serde_json::Value>
{
    #[cfg_attr(not(feature = "pulsar"), allow(unused_mut))]
    let mut schemas = mq_bridge::extensions::endpoint_config_schemas();
    #[cfg(feature = "pulsar")]
    schemas.entry("pulsar".to_string()).or_insert_with(|| {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "url": { "type": "string" },
                "topic": { "type": "string" },
                "subscription": { "type": "string" }
            },
            "required": ["url"]
        })
    });
    schemas
}

/// Puts one endpoint's or middleware's declared schema into the document and
/// lists it as a variant of `union`, which is what makes the UI offer it.
pub(super) fn add_variant_definition(
    schema: &mut serde_json::Value,
    known: &serde_json::Map<String, serde_json::Value>,
    union: &str,
    name: &str,
    prefix: &str,
    definition: &str,
    declared: serde_json::Value,
) {
    // Claimed before lifting, so a nested definition cannot take the same key.
    let definition = reserve_definition(schema, definition);
    schema["$defs"][&definition] = lift_definitions(schema, known, prefix, declared);
    schema["$defs"][union]["oneOf"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("AppConfig schema should contain {union} variants"))
        .push(serde_json::json!({
            "type": "object",
            "properties": { name: { "$ref": format!("#/$defs/{definition}") } },
            "required": [name]
        }));
}

/// Claims a free `$defs` key for `wanted`, suffixing it until it is unused.
///
/// An endpoint named after something the document already defines would
/// otherwise redefine it; the placeholder holds the key until the real
/// definition replaces it.
pub(super) fn reserve_definition(schema: &mut serde_json::Value, wanted: &str) -> String {
    let mut key = wanted.to_string();
    let mut next = 2;
    while schema["$defs"].get(&key).is_some() {
        key = format!("{wanted}{next}");
        next += 1;
    }
    schema["$defs"][&key] = serde_json::Value::Null;
    key
}

/// Moves a declared schema's own `$defs` into the document's, under names
/// prefixed with the endpoint's, and rewrites the `$ref`s that pointed at them.
///
/// A derived schema carries definitions for its nested types, and two endpoints
/// may well both have a `Tls` or an `Auth`. Prefixing is what keeps one from
/// silently redefining the other's. A definition the app schema already has
/// verbatim, e.g. `Endpoint` under `stream_to`, is shared rather than copied.
pub(super) fn lift_definitions(
    schema: &mut serde_json::Value,
    known: &serde_json::Map<String, serde_json::Value>,
    prefix: &str,
    mut declared: serde_json::Value,
) -> serde_json::Value {
    // `$schema`/`$id` belong to a document, not to a subschema of one.
    if let Some(object) = declared.as_object_mut() {
        object.remove("$schema");
        object.remove("$id");
    }
    let Some(own) = declared
        .as_object_mut()
        .and_then(|object| object.remove("$defs"))
        .and_then(|defs| defs.as_object().cloned())
    else {
        return declared;
    };

    let own: serde_json::Map<_, _> = own
        .into_iter()
        .filter(|(key, definition)| known.get(key) != Some(definition))
        .collect();
    let renames: std::collections::BTreeMap<String, String> = own
        .keys()
        .map(|key| {
            (
                key.clone(),
                reserve_definition(schema, &format!("{prefix}{key}")),
            )
        })
        .collect();

    for (key, definition) in &own {
        schema["$defs"][&renames[key]] = rewrite_refs(definition, &renames);
    }
    rewrite_refs(&declared, &renames)
}

/// Repoints every `$ref` that named a lifted definition at its new key, leaving
/// every other value — including a string that merely looks like one — alone.
pub(super) fn rewrite_refs(
    value: &serde_json::Value,
    renames: &std::collections::BTreeMap<String, String>,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(members) => members
            .iter()
            .map(|(key, child)| {
                let repointed = match (key.as_str(), child.as_str()) {
                    ("$ref", Some(target)) => target
                        .strip_prefix("#/$defs/")
                        .and_then(|name| renames.get(name))
                        .map(|renamed| serde_json::json!(format!("#/$defs/{renamed}"))),
                    _ => None,
                };
                (
                    key.clone(),
                    repointed.unwrap_or_else(|| rewrite_refs(child, renames)),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| rewrite_refs(item, renames))
            .collect::<Vec<_>>()
            .into(),
        other => other.clone(),
    }
}

/// `connect` -> `Connect`, `my-thing` -> `MyThing`: an endpoint name is
/// lowercase and hyphenated, a `$defs` key is neither.
pub(super) fn pascal_case(name: &str) -> String {
    name.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}
