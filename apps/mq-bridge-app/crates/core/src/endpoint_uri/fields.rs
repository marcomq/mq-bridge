//! Which query params are config fields, and the JSON type each one is coerced to.

/// The fields of `node` that hold an `Endpoint` (possibly optional or boxed),
/// which a spec writes as an endpoint URI.
pub(super) fn endpoint_fields(
    root: &serde_json::Value,
    node: &serde_json::Value,
) -> std::collections::HashSet<String> {
    let is_endpoint = |schema: &serde_json::Value| {
        let names = |s: &serde_json::Value| {
            s.get("$ref").and_then(serde_json::Value::as_str) == Some("#/$defs/Endpoint")
        };
        names(schema)
            || ["anyOf", "oneOf"].iter().any(|key| {
                schema
                    .get(key)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|members| members.iter().any(names))
            })
    };
    let node = node
        .get("$ref")
        .and_then(serde_json::Value::as_str)
        .and_then(|reference| resolve_ref(root, reference))
        .unwrap_or(node);
    node.get("properties")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, schema)| is_endpoint(schema))
        .map(|(name, _)| name.clone())
        .collect()
}

/// The JSON scalar type a config field expects, used to coerce string query
/// params into the right type without guessing from the value's shape.
#[derive(Clone, Copy)]
pub(crate) enum FieldType {
    Bool,
    Integer,
    Number,
    /// An object or array field (e.g. a nested config struct): it cannot be set
    /// from a scalar query param, so such params are routed to driver options.
    Object,
    /// Strings, enums, and anything else scalar — kept as a JSON string.
    StringLike,
}

/// Maps a config struct's serde field names to their expected scalar type, so
/// query params can be routed (recognised field vs driver param) and coerced
/// correctly. Walks the JSON schema following `$ref`, `allOf`, `anyOf` and
/// `oneOf`, so fields introduced via `#[serde(flatten)]` (e.g. an internally
/// tagged enum) are recognised too, not just top-level `properties`.
pub(super) fn schema_fields(
    schema: schemars::Schema,
) -> std::collections::HashMap<String, FieldType> {
    let mut out = std::collections::HashMap::new();
    if let Ok(root) = serde_json::to_value(&schema) {
        let mut visited = std::collections::HashSet::new();
        collect_props(&root, &root, &mut out, &mut visited);
    }
    out
}

/// Recursively collects `(field name, type)` pairs from `node` into `out`,
/// resolving local `$ref`s against `root` and descending schema combinators.
pub(super) fn collect_props(
    root: &serde_json::Value,
    node: &serde_json::Value,
    out: &mut std::collections::HashMap<String, FieldType>,
    visited: &mut std::collections::HashSet<String>,
) {
    let Some(obj) = node.as_object() else { return };

    if let Some(reference) = obj.get("$ref").and_then(|r| r.as_str()) {
        if visited.insert(reference.to_string())
            && let Some(target) = resolve_ref(root, reference)
        {
            collect_props(root, target, out, visited);
        }
        return;
    }

    if let Some(props) = obj.get("properties").and_then(|p| p.as_object()) {
        for (name, sub) in props {
            out.entry(name.clone())
                .or_insert_with(|| field_type(root, sub));
        }
    }

    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(arr) = obj.get(key).and_then(|a| a.as_array()) {
            for sub in arr {
                collect_props(root, sub, out, visited);
            }
        }
    }
}

/// Resolves a local JSON-schema `$ref` (`#/$defs/Name` or `#/definitions/Name`)
/// to its target subschema within `root`.
pub(crate) fn resolve_ref<'a>(
    root: &'a serde_json::Value,
    reference: &str,
) -> Option<&'a serde_json::Value> {
    let name = reference.rsplit('/').next()?;
    ["$defs", "definitions"]
        .iter()
        .find_map(|defs| root.get(defs).and_then(|d| d.get(name)))
}

/// Determines the scalar [`FieldType`] of a property subschema. Handles a direct
/// `type`, an `Option<T>` (`{"type":["integer","null"]}` or an `anyOf`/`oneOf`
/// with a null member), and a `$ref` to a scalar def; anything else is treated
/// as string-like (enums deserialize from a string, so no coercion is needed).
pub(crate) fn field_type(root: &serde_json::Value, sub: &serde_json::Value) -> FieldType {
    if let Some(reference) = sub.get("$ref").and_then(|r| r.as_str())
        && let Some(target) = resolve_ref(root, reference)
    {
        return field_type(root, target);
    }
    // A `serde_json::Value` field (e.g. `transform`'s `schema`) constrains
    // nothing, so schemars renders it as the always-true schema. It takes whole
    // JSON rather than a scalar, which is exactly the `Object` handling.
    if is_unconstrained_schema(sub) {
        return FieldType::Object;
    }
    let has = |t: &str| match sub.get("type") {
        Some(serde_json::Value::String(s)) => s == t,
        Some(serde_json::Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(t)),
        _ => false,
    };
    if has("boolean") {
        return FieldType::Bool;
    }
    if has("integer") {
        return FieldType::Integer;
    }
    if has("number") {
        return FieldType::Number;
    }
    // A string-or-list field (kafka's `topic`) also takes the list comma-separated.
    if has("array") && has("string") && !has("object") {
        return FieldType::StringLike;
    }
    if has("object") || has("array") {
        return FieldType::Object;
    }
    // Option<scalar> is often modelled as anyOf/oneOf of the scalar and null.
    for key in ["anyOf", "oneOf"] {
        if let Some(arr) = sub.get(key).and_then(|a| a.as_array()) {
            for member in arr {
                match field_type(root, member) {
                    FieldType::StringLike => {}
                    ty => return ty,
                }
            }
        }
    }
    FieldType::StringLike
}

/// Whether a subschema accepts any JSON at all, i.e. states no `type`, `$ref`,
/// combinator or enumeration. Only annotations such as `description`/`default`
/// may remain.
pub(super) fn is_unconstrained_schema(sub: &serde_json::Value) -> bool {
    match sub {
        serde_json::Value::Bool(accepts_anything) => *accepts_anything,
        serde_json::Value::Object(obj) => !obj.keys().any(|key| {
            matches!(
                key.as_str(),
                "type"
                    | "$ref"
                    | "allOf"
                    | "anyOf"
                    | "oneOf"
                    | "enum"
                    | "const"
                    | "properties"
                    | "items"
            )
        }),
        _ => false,
    }
}

/// Whether a query-param value is written as a JSON object or array literal.
/// Used to tell a nested-config value (`?tls={"ca_file":"/x"}`) from a driver
/// option that happens to share the field's name (`?tls=true`) on endpoints
/// whose connection URL carries both.
pub(super) fn is_json_literal(v: &str) -> bool {
    let v = v.trim_start();
    v.starts_with('{') || v.starts_with('[')
}

/// Coerces a query-param string into the JSON scalar its target field expects.
/// Only bool/number *fields* trigger bool/number coercion, so a string field
/// keeps values like `2024` or `true` verbatim; a value that fails to parse for
/// a numeric field falls back to a string so serde reports a clear type error.
pub(super) fn coerce_scalar(s: String, ty: FieldType) -> serde_json::Value {
    match ty {
        FieldType::Bool => match s.as_str() {
            "true" => serde_json::Value::Bool(true),
            "false" => serde_json::Value::Bool(false),
            _ => serde_json::Value::String(s),
        },
        FieldType::Integer => match s.parse::<i64>() {
            Ok(i) => serde_json::Value::from(i),
            Err(_) => serde_json::Value::String(s),
        },
        FieldType::Number => match s.parse::<f64>() {
            Ok(f) => serde_json::Value::from(f),
            Err(_) => serde_json::Value::String(s),
        },
        // Object/array fields are routed to driver params before reaching here;
        // keep the raw string as a defensive fallback.
        FieldType::StringLike | FieldType::Object => serde_json::Value::String(s),
    }
}
