//! Reading a config: sources, `${VAR}` expansion and the single-route shorthand.

use super::*;
use config::builder::{ConfigBuilder, DefaultState};

pub(super) fn extract_inline_env_vars(
    content: &str,
    format: config::FileFormat,
) -> HashMap<String, String> {
    let parsed = match format {
        config::FileFormat::Json => serde_json::from_str::<serde_json::Value>(content).ok(),
        _ => serde_yaml_ng::from_str::<serde_json::Value>(content).ok(),
    };

    let Some(root) = parsed else {
        return HashMap::new();
    };

    root.get("env_vars")
        .or_else(|| root.get("envVars"))
        .and_then(serde_json::Value::as_object)
        .map(|env_vars| {
            env_vars
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn expand_variables(
    content: &str,
    format: config::FileFormat,
) -> Result<String, anyhow::Error> {
    let inline_env_vars = resolve_inline_env_vars(&extract_inline_env_vars(content, format));
    crate::env_refs::expand(content, |key| {
        env_or_process_secret(key).or_else(|| inline_env_vars.get(key).cloned())
    })
}

/// `env_vars` values with their own references expanded, against the environment
/// and each other. Inside a cycle the other keys of the cycle count as unset, so a
/// value gets its `:-` default or stays as written, whichever key is read first.
fn resolve_inline_env_vars(raw: &HashMap<String, String>) -> HashMap<String, String> {
    // The inline keys each value names where the environment doesn't answer first.
    let names = |value: &str| {
        let found = std::cell::RefCell::new(Vec::new());
        let _ = crate::env_refs::expand(value, |name| {
            if env_or_process_secret(name).is_none() && raw.contains_key(name) {
                found.borrow_mut().push(name.to_string());
            }
            None
        });
        found.into_inner()
    };
    let refs: HashMap<&str, Vec<String>> = (raw.iter())
        .map(|(key, value)| (key.as_str(), names(value)))
        .collect();
    let reaches = |from: &str, to: &str| {
        let (mut stack, mut seen) = (vec![from], HashSet::new());
        while let Some(key) = stack.pop() {
            for next in refs.get(key).into_iter().flatten() {
                if next == to {
                    return true;
                }
                if seen.insert(next.as_str()) {
                    stack.push(next);
                }
            }
        }
        false
    };
    fn resolve(
        key: &str,
        raw: &HashMap<String, String>,
        in_cycle: &dyn Fn(&str, &str) -> bool,
        done: &std::cell::RefCell<HashMap<String, Option<String>>>,
    ) -> Option<String> {
        let value = raw.get(key)?;
        if let Some(done) = done.borrow().get(key) {
            return done.clone();
        }
        let expanded = crate::env_refs::expand(value, |name| {
            env_or_process_secret(name)
                .or_else(|| (!in_cycle(key, name)).then(|| resolve(name, raw, in_cycle, done))?)
        })
        .ok();
        done.borrow_mut().insert(key.to_string(), expanded.clone());
        expanded
    }
    let in_cycle = |key: &str, name: &str| reaches(key, name) && reaches(name, key);
    let done = std::cell::RefCell::default();
    raw.iter()
        .map(|(key, value)| {
            let resolved = resolve(key, raw, &in_cycle, &done).unwrap_or_else(|| value.clone());
            (key.clone(), resolved)
        })
        .collect()
}

// New helper function to create a config source from a string.
// It expands environment variables and assumes a given format.
pub(super) fn source_from_str(
    content: &str,
    format: config::FileFormat,
) -> Result<config::File<config::FileSourceString, config::FileFormat>, anyhow::Error> {
    let expanded = expand_variables(content, format)?;
    // Using `required(false)` means an empty or whitespace-only string won't cause an error.
    Ok(config::File::from_str(&expanded, format).required(false))
}

/// Top-level keys that belong to the application rather than to a route.
/// Everything else in a single-route config is the route.
pub(super) fn app_level_fields() -> &'static HashSet<String> {
    static FIELDS: OnceLock<HashSet<String>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let mut fields: HashSet<String> = serde_json::to_value(AppConfig::default())
            .expect("AppConfig default should serialize")
            .as_object()
            .expect("AppConfig should serialize as an object")
            .keys()
            .cloned()
            .collect();
        // Fields that `AppConfig::default()` skips when serializing, so they are
        // absent from the set above and would otherwise be lifted into the route.
        for field in [
            "envVars",
            "routes",
            "plugins",
            "history",
            "config_security",
            "extract_secrets",
        ] {
            fields.insert(field.to_string());
        }
        fields
    })
}

/// The name a bare single-route config runs under.
pub const SINGLE_ROUTE_NAME: &str = "route";

/// Lifts routes written at the top level into the `routes:` map, so a config
/// that is just a route needs neither the wrapper nor a name.
///
/// A bare `input:` becomes one route named [`SINGLE_ROUTE_NAME`] that takes every
/// key which is not an application setting — so route options belong to it, and a
/// misspelled one is rejected by name rather than ignored. Otherwise each
/// top-level map holding an `input` is a route under its own key, the shape the
/// engine's configuration guide uses. `None` when there is nothing to lift.
pub(super) fn lift_bare_routes(mut raw: serde_json::Value) -> Option<serde_json::Value> {
    let map = raw.as_object_mut()?;
    if map.contains_key("routes") {
        return None;
    }

    let is_app_field = |key: &str| app_level_fields().contains(key);

    let routes = if map.contains_key("input") {
        let keys = map
            .keys()
            .filter(|key| !is_app_field(key))
            .cloned()
            .collect();
        serde_json::json!({ SINGLE_ROUTE_NAME: take_keys(map, keys) })
    } else {
        // A named route is recognised by what it holds, not by its key, so an
        // unrelated top-level key stays where it is.
        let keys: Vec<String> = map
            .iter()
            .filter(|(key, value)| {
                !is_app_field(key)
                    && value
                        .as_object()
                        .is_some_and(|route| route.contains_key("input"))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if keys.is_empty() {
            return None;
        }
        serde_json::Value::Object(take_keys(map, keys))
    };

    map.insert("routes".to_string(), routes);
    Some(raw)
}

/// Top-level keys that are neither an application setting nor a route, sorted.
pub(super) fn unknown_top_level_keys(raw: &serde_json::Value) -> Vec<String> {
    let Some(map) = raw.as_object() else {
        return Vec::new();
    };
    // In a bare single-route config every other key is a route option.
    let has_routes = map.contains_key("routes");
    if !has_routes && map.contains_key("input") {
        return Vec::new();
    }
    // With a `routes:` map nothing is lifted, so a route beside it is ignored too.
    let mut keys: Vec<String> = map
        .iter()
        .filter(|(key, value)| {
            !app_level_fields().contains(key.as_str())
                && (has_routes
                    || !value
                        .as_object()
                        .is_some_and(|route| route.contains_key("input")))
        })
        .map(|(key, _)| key.clone())
        .collect();
    keys.sort_unstable();
    keys
}

/// Gives each `file` endpoint whose path ends in `.gz`, `.zst` or `.lz4` and that sets no
/// `compression` that codec, as the endpoint's URI form does. True when it changed one.
pub(super) fn compress_by_file_extension(value: &mut serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| {
            compress_by_file_extension(item) | changed
        }),
        Value::Object(map) => {
            let mut changed = false;
            if let Some(Value::Object(file)) = map.get_mut("file")
                && !file.contains_key("compression")
                && let Some(codec) = file
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(crate::endpoint_uri::compression_named_by_path)
            {
                file.insert("compression".into(), codec.into());
                changed = true;
            }
            map.values_mut().fold(changed, |changed, item| {
                compress_by_file_extension(item) | changed
            })
        }
        _ => false,
    }
}

pub(super) fn take_keys(
    map: &mut serde_json::Map<String, serde_json::Value>,
    keys: Vec<String>,
) -> serde_json::Map<String, serde_json::Value> {
    keys.into_iter()
        .filter_map(|key| map.remove(&key).map(|value| (key, value)))
        .collect()
}

/// The saved config file, or when there is none yet, the template that initializes it.
fn add_main_source(
    builder: ConfigBuilder<DefaultState>,
    persistent_file: &str,
    init_config_path: Option<&str>,
    init_config_str: Option<&str>,
) -> Result<ConfigBuilder<DefaultState>, anyhow::Error> {
    if Path::new(persistent_file).exists() {
        eprintln!("INFO: Loading configuration from '{}'.", persistent_file);
        let content = std::fs::read_to_string(persistent_file)?;
        let format = config_file_format_from_path(persistent_file);
        let effective_content = maybe_decrypt_config_source(&content, format)?.unwrap_or(content);
        if init_config_path.is_some() || init_config_str.is_some() {
            eprintln!(
                "INFO: Main config '{}' found. Ignoring initialization options.",
                persistent_file
            );
        }
        return Ok(builder.add_source(source_from_str(&effective_content, format)?));
    }

    // Precedence: init_config_path > init_config_str
    if let Some(template_path) = init_config_path {
        if !Path::new(template_path).exists() {
            eprintln!(
                "WARN: Template file '{}' not found. It will be ignored.",
                template_path
            );
            return Ok(builder);
        }
        eprintln!(
            "INFO: Main config '{}' not found. Initializing from template file '{}'.",
            persistent_file, template_path
        );
        let content = std::fs::read_to_string(template_path)?;
        let format = config_file_format_from_path(template_path);
        return Ok(builder.add_source(source_from_str(&content, format)?));
    }
    if let Some(init_str) = init_config_str {
        eprintln!(
            "INFO: Main config '{}' not found. Initializing from string (assuming YAML format).",
            persistent_file
        );
        return Ok(builder.add_source(source_from_str(init_str, config::FileFormat::Yaml)?));
    }
    eprintln!(
        "INFO: Main config '{}' not found. Starting with default settings.",
        persistent_file
    );
    Ok(builder)
}

pub(super) fn load_config_internal(
    config_path: Option<String>,
    init_config_path: Option<String>,
    init_config_str: Option<String>,
    config_str: Option<String>,
    load_dotenv: bool,
    use_env_overrides: bool,
) -> Result<(AppConfig, String), anyhow::Error> {
    if load_dotenv {
        // Diagnostics go to stderr: `mqb mcp --transport stdio` uses
        // stdout as the MCP protocol channel, so anything printed there corrupts
        // the stream.
        match dotenvy::dotenv() {
            Ok(path) => eprintln!("INFO: Loaded .env file from {:?}", path),
            Err(e) => eprintln!("DEBUG: No .env file loaded: {}", e),
        }
    }

    let persistent_file = if use_env_overrides {
        config_file_path(config_path)
    } else {
        config_path.unwrap_or_else(|| "config.yml".to_string())
    };

    let env_or = |value: Option<String>, var: &str| match value {
        None if use_env_overrides => std::env::var(var).ok(),
        value => value,
    };
    let init_config_path = env_or(init_config_path, "INIT_CONFIG_FILE");
    let init_config_str = env_or(init_config_str, "INIT_CONFIG_STRING");
    let config_str = env_or(config_str, "CONFIG_STRING");

    let mut builder = Config::builder().set_default("log_level", "info")?;

    // --- Configuration Loading Hierarchy ---
    // The `config` crate merges sources, with later sources overriding earlier ones.
    // 1. Initialization sources (if main config file doesn't exist)
    // 2. Main config file
    // 3. Override config string
    // 4. Environment variables

    builder = add_main_source(
        builder,
        &persistent_file,
        init_config_path.as_deref(),
        init_config_str.as_deref(),
    )?;

    // Add override string if present. This will override file/init sources.
    if let Some(override_str) = &config_str {
        eprintln!("INFO: Applying configuration override from string (assuming YAML format).");
        builder = builder.add_source(source_from_str(override_str, config::FileFormat::Yaml)?);
    }

    // Checked before the environment is merged in, so only what the user wrote is reported.
    if let Ok(written) = builder
        .clone()
        .build()
        .and_then(|settings| settings.try_deserialize::<serde_json::Value>())
    {
        for key in unknown_top_level_keys(&written) {
            eprintln!("WARN: Unknown top-level config key '{key}' is ignored.");
        }
    }

    let env_vars = env_and_process_secrets();
    let builder = if use_env_overrides {
        // Consumers/publishers are lists, so the env source can't index into them.
        let env_source = env_vars
            .iter()
            .filter(|(key, _)| !is_entity_secret_key(key, false))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        builder.add_source(
            config::Environment::default()
                .prefix("MQB")
                .separator("__")
                .ignore_empty(true)
                .try_parsing(true)
                .source(Some(env_source)),
        )
    } else {
        builder
    };

    let settings = builder.build()?;

    let raw = settings.clone().try_deserialize::<serde_json::Value>()?;

    let mut lifted = lift_bare_routes(raw.clone());
    let mut with_codecs = lifted.clone().unwrap_or_else(|| raw.clone());
    if compress_by_file_extension(&mut with_codecs) {
        lifted = Some(with_codecs);
    }
    let mut config: AppConfig = match &lifted {
        Some(lifted) => Config::builder()
            .add_source(config::File::from_str(
                &serde_json::to_string(lifted)?,
                config::FileFormat::Json,
            ))
            .build()?
            .try_deserialize()?,
        None => settings.try_deserialize()?,
    };
    config.apply_app_route_defaults(lifted.as_ref().unwrap_or(&raw));
    // Without env overrides (desktop) route secrets need re-applying as well.
    let stored_secrets: HashMap<String, String> = env_vars
        .into_iter()
        .filter(|(key, _)| is_entity_secret_key(key, !use_env_overrides))
        .collect();
    config.apply_stored_secrets(&stored_secrets, !use_env_overrides);
    config.migrate_legacy_routes();
    config.check_unique_consumer_names()?;
    Ok((config, persistent_file))
}

pub fn load_config(
    config_path: Option<String>,
    init_config_path: Option<String>,
    init_config_str: Option<String>,
    config_str: Option<String>,
) -> Result<(AppConfig, String), anyhow::Error> {
    load_config_internal(
        config_path,
        init_config_path,
        init_config_str,
        config_str,
        true,
        true,
    )
}

pub fn config_file_path(config_path: Option<String>) -> String {
    config_path.unwrap_or_else(|| {
        std::env::var("CONFIG_FILE").unwrap_or_else(|_| "config.yml".to_string())
    })
}

pub fn load_config_at_path(
    config_path: impl Into<String>,
) -> Result<(AppConfig, String), anyhow::Error> {
    load_config_internal(Some(config_path.into()), None, None, None, false, false)
}
