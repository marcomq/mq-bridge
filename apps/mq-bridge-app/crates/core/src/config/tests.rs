use super::*;
use std::sync::Mutex;

/// Serializes tests that write the process-wide `MQB__` environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Restores the given environment variables to their prior values when dropped, even on panic.
struct EnvVarsGuard(Vec<(String, Option<std::ffi::OsString>)>);

impl EnvVarsGuard {
    fn capture(keys: impl IntoIterator<Item = String>) -> Self {
        Self(
            keys.into_iter()
                .map(|key| {
                    let prior = std::env::var_os(&key);
                    (key, prior)
                })
                .collect(),
        )
    }
}

impl Drop for EnvVarsGuard {
    fn drop(&mut self) {
        for (key, prior) in &self.0 {
            match prior {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}

#[derive(Default)]
struct RecordingSecretStore {
    stored: Mutex<Vec<HashMap<String, String>>>,
}

impl SecretStore for RecordingSecretStore {
    fn store(&self, secrets: &HashMap<String, String>) -> Result<()> {
        self.stored.lock().unwrap().push(secrets.clone());
        Ok(())
    }
}

fn sample_security_config(mode: &str) -> AppConfig {
    serde_yaml_ng::from_str(&format!(
        r#"
config_security:
  mode: {mode}
publishers:
  - name: "orders_http"
    endpoint:
      http:
        url: "https://example.test/orders"
        custom_headers:
          authorization: "Bearer token"
"#
    ))
    .unwrap()
}

#[test]
fn test_config_deserialization() {
    let yaml_config = r#"
log_level: debug
logger: plain
routes:
  kafka_to_nats:
    input:
      kafka:
        brokers: "kafka:9092"
        group_id: "bridge_group"
        topic: "in_topic"
    output:
      nats:
        url: "nats://nats:4222"
        subject: "out_subject"
"#;

    let config: Result<AppConfig, _> = serde_yaml_ng::from_str(yaml_config);
    dbg!(&config);
    assert!(config.is_ok());
    let mut config = config.unwrap();
    config.migrate_legacy_routes();

    assert_eq!(config.log_level, "debug");
    assert!(config.routes.is_empty());
    assert_eq!(config.publishers.len(), 1);
    assert_eq!(config.consumers.len(), 1);

    let consumer = &config.consumers[0];
    if let mq_bridge::models::EndpointType::Kafka(k) = &consumer.endpoint.endpoint_type {
        assert_eq!(k.url, "kafka:9092");
        assert_eq!(k.topic.as_deref(), Some("in_topic"));
    }
    match &consumer.output {
        ConsumerOutputConfig::Publisher {
            publisher,
            publisher_id,
        } => {
            assert_eq!(publisher, "kafka_to_nats_publisher");
            assert_eq!(
                publisher_id.as_deref(),
                Some(config.publishers[0].id.as_str())
            );
        }
        other => panic!("expected publisher output, got {other:?}"),
    }
}
#[test]
fn test_config_from_env_vars() {
    let _env = env_lock();
    // Set environment variables
    // Clear the var first to avoid interference from other tests
    unsafe {
        std::env::remove_var("MQB__LOG_LEVEL");
        std::env::set_var("MQB__LOG_LEVEL", "trace");
        std::env::set_var("MQB__LOGGER", "json");

        // Route 0: Kafka to NATS
        std::env::set_var(
            "MQB__ROUTES__KAFKA_TO_NATS_FROM_ENV__INPUT__KAFKA__BROKERS",
            "env-kafka:9092",
        );
        // Source
        std::env::set_var(
            "MQB__ROUTES__KAFKA_TO_NATS_FROM_ENV__INPUT__KAFKA__GROUP_ID",
            "env-group",
        );
        std::env::set_var(
            "MQB__ROUTES__KAFKA_TO_NATS_FROM_ENV__INPUT__KAFKA__TOPIC",
            "env-in-topic",
        );
        // Sink
        std::env::set_var(
            "MQB__ROUTES__KAFKA_TO_NATS_FROM_ENV__OUTPUT__NATS__URL",
            "nats://env-nats:4222",
        );
        std::env::set_var(
            "MQB__ROUTES__KAFKA_TO_NATS_FROM_ENV__OUTPUT__NATS__SUBJECT",
            "env-out-subject",
        );

        std::env::set_var("CONFIG_FILE", "_"); // ignore existing config.yaml
    }
    // Load config
    let (config, _) = load_config(None, None, None, None).unwrap();

    // Assertions
    assert_eq!(config.log_level, "trace");
    assert_eq!(config.logger, "json");
    assert!(config.routes.is_empty());
    assert_eq!(config.publishers.len(), 1);
    assert_eq!(config.consumers.len(), 1);

    let consumer = &config.consumers[0];
    assert_eq!(consumer.name, "kafka_to_nats_from_env");
    if let mq_bridge::models::EndpointType::Kafka(k) = &consumer.endpoint.endpoint_type {
        assert_eq!(k.url, "env-kafka:9092"); // group_id is now optional
        assert_eq!(k.topic.as_deref(), Some("env-in-topic"));
    } else {
        panic!("Expected Kafka source endpoint");
    }
}

#[test]
fn variable_expansion_keeps_double_dollars_and_templates() {
    let content = r#"
env_vars:
  dbUrl: "postgres://db/app"
url: "${dbUrl}"
fallback: "${dbUrl:-pass$$word}"
query: "IN (${payload:path})"
pipeline: '{"startDate": "$$NOW", "root": "$$ROOT"}'
literal: "$${payload:x}"
sql: "AS $$ BEGIN END $$"
"#;
    let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
    assert!(expanded.contains(r#"url: "postgres://db/app""#));
    assert!(
        expanded.contains(r#"fallback: "postgres://db/app""#),
        "{expanded}"
    );
    assert!(expanded.contains("IN (${payload:path})"));
    assert!(expanded.contains(r#""$$NOW""#) && expanded.contains(r#""$$ROOT""#));
    assert!(expanded.contains("$${payload:x}"));
    assert!(expanded.contains("AS $$ BEGIN END $$"));
}

#[test]
fn process_secrets_fill_references_the_environment_leaves_open() {
    let _lock = env_lock();
    let _env = EnvVarsGuard::capture(["MQB__TEST_PROCESS_SECRET".to_string()]);
    unsafe { std::env::remove_var("MQB__TEST_PROCESS_SECRET") };
    set_process_secret("MQB__TEST_PROCESS_SECRET".into(), "from-store".into());
    let content = "password: \"${MQB__TEST_PROCESS_SECRET}\"\n";
    let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
    assert!(expanded.contains("\"from-store\""), "{expanded}");

    unsafe { std::env::set_var("MQB__TEST_PROCESS_SECRET", "from-env") };
    let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
    assert!(expanded.contains("\"from-env\""), "{expanded}");

    unsafe { std::env::remove_var("MQB__TEST_PROCESS_SECRET") };
    remove_process_secret("MQB__TEST_PROCESS_SECRET");
    assert!(expand_variables(content, config::FileFormat::Yaml).is_err());
}

#[test]
fn two_consumers_may_not_share_a_name() {
    let consumer = |name: &str| serde_json::json!({ "name": name, "endpoint": { "null": null } });
    let config: AppConfig = serde_json::from_value(serde_json::json!({
        "consumers": [consumer("orders"), consumer(" orders "), consumer("")]
    }))
    .unwrap();
    let err = config
        .check_unique_consumer_names()
        .unwrap_err()
        .to_string();
    assert!(err.contains("'orders'"), "{err}");

    let config: AppConfig = serde_json::from_value(serde_json::json!({
        "consumers": [consumer("orders"), consumer(""), consumer("")]
    }))
    .unwrap();
    config.check_unique_consumer_names().unwrap();

    // A migrated route gets a free name even next to a consumer named with spaces.
    let mut config: AppConfig = serde_json::from_value(serde_json::json!({
        "consumers": [consumer(" orders ")],
        "routes": { "orders": { "input": { "null": null }, "output": { "null": null } } }
    }))
    .unwrap();
    config.migrate_legacy_routes();
    config.check_unique_consumer_names().unwrap();
}

#[test]
fn inline_env_vars_may_name_each_other() {
    let content = r#"
env_vars:
  host: "db"
  dbUrl: "postgres://${host}/app"
  ping: "${pong}"
  pong: "${ping}"
url: "${dbUrl}"
loop: "${ping}"
"#;
    let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
    assert!(
        expanded.contains(r#"url: "postgres://db/app""#),
        "{expanded}"
    );
    assert!(expanded.contains(r#"loop: "${pong}""#), "{expanded}");
}

#[test]
fn an_env_vars_cycle_with_defaults_resolves_the_same_from_either_key() {
    let content = r#"
env_vars:
  ping: "${pong:-d}"
  pong: "${ping:-e}"
a: "${ping}"
b: "${pong}"
"#;
    for _ in 0..20 {
        let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
        assert!(expanded.contains(r#"a: "d""#), "{expanded}");
        assert!(expanded.contains(r#"b: "e""#), "{expanded}");
    }
}

#[test]
fn variable_expansion_keeps_bare_names_and_refuses_an_unset_variable() {
    let content =
        "query: \"SELECT * FROM t WHERE owner = $user\"\nkey: \"${env:MQB_TEST_UNSET_KEY}\"\n";
    let err = expand_variables(content, config::FileFormat::Yaml)
        .unwrap_err()
        .to_string();
    assert!(err.contains("`MQB_TEST_UNSET_KEY`"), "{err}");

    let content =
        "query: \"SELECT * FROM t WHERE owner = $user\"\nkey: \"${env:MQB_TEST_UNSET_KEY:-k}\"\n";
    let expanded = expand_variables(content, config::FileFormat::Yaml).unwrap();
    assert!(expanded.contains("owner = $user") && expanded.contains("key: \"k\""));
}

#[test]
fn test_config_expands_placeholders_from_inline_env_vars() {
    let yaml_config = r#"
env_vars:
  baseUrl: "https://api.example.test"
publishers:
  - name: "orders list"
    endpoint:
      http:
        url: "${baseUrl}/orders"
"#;

    let (config, _) = load_config_internal(
        Some("_".to_string()),
        None,
        None,
        Some(yaml_config.to_string()),
        false,
        false,
    )
    .unwrap();

    match &config.publishers[0].endpoint.endpoint_type {
        mq_bridge::models::EndpointType::Http(http) => {
            assert_eq!(http.url, "https://api.example.test/orders");
        }
        other => panic!("expected http publisher, got {other:?}"),
    }
    assert_eq!(
        config.env_vars.get("baseUrl").map(String::as_str),
        Some("https://api.example.test")
    );
}

#[test]
fn app_schema_uses_the_app_route_defaults() {
    let schema = app_config_schema();
    for definition in ["RouteConfig", "ConsumerConfig"] {
        let property = |field: &str| {
            schema
                .pointer(&format!("/$defs/{definition}/properties/{field}"))
                .unwrap()
                .clone()
        };
        assert_eq!(property("batch_size")["default"], DEFAULT_BATCH_SIZE);
        assert_eq!(property("batch_size")["minimum"], 1);
        assert_eq!(property("concurrency")["default"], default_concurrency());
    }
}

#[test]
fn a_config_file_gets_the_app_route_defaults_but_keeps_written_values() {
    let path = std::env::temp_dir().join(format!("mqb-defaults-{}.yml", Uuid::new_v4()));
    std::fs::write(
            &path,
            "routes:\n  bare:\n    input: { memory: { topic: a } }\n    output: { memory: { topic: b } }\n  \
             pinned:\n    concurrency: 1\n    batch_size: 512\n    input: { memory: { topic: c } }\n    \
             output: { memory: { topic: d } }\nconsumers:\n  - name: plain\n    endpoint: { memory: { topic: e } }\n  \
             - name: padded\n    endpoint: { memory: { topic: f } }\n    \
             output: { mode: publisher, publisher: \" Sink \" }\npublishers:\n  - name: Sink\n    \
             endpoint: { file: { path: out.jsonl } }\n",
        )
        .unwrap();
    let (config, _) = load_config_at_path(path.to_string_lossy()).unwrap();
    std::fs::remove_file(&path).ok();

    let options = |name: &str| {
        &config
            .consumers
            .iter()
            .find(|consumer| consumer.name == name)
            .unwrap()
            .options
    };
    for name in ["bare", "plain"] {
        assert_eq!(options(name).concurrency, default_concurrency(), "{name}");
        assert_eq!(options(name).batch_size, DEFAULT_BATCH_SIZE, "{name}");
    }
    assert_eq!(options("pinned").concurrency, 1);
    assert_eq!(options("pinned").batch_size, 512);
    // Resolved like the runtime resolves it, so the padded reference gets the file sink's size.
    assert_eq!(options("padded").batch_size, 8192);
}

/// A preset registered under a built-in name (`elasticsearch`) must not add a second variant.
#[test]
#[cfg(feature = "http-bulk")]
fn app_schema_lists_each_endpoint_name_once() {
    crate::plugins::register_builtin_endpoints().unwrap();
    let schema = app_config_schema();
    let mut names: Vec<_> = schema["$defs"]["Endpoint"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|variant| variant["required"].get(0).and_then(|n| n.as_str()))
        .collect();
    let all = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), all);
    assert!(names.contains(&"elasticsearch"));
}

/// A plugin's schema has to reach the UI the same way Pulsar's does, or the
/// endpoint stays a blank text box however well it describes itself.
#[test]
fn app_schema_lists_an_endpoint_that_declares_its_own_schema() {
    #[derive(Debug)]
    struct Declaring;

    impl mq_bridge::traits::CustomEndpointFactory for Declaring {
        fn config_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({
                "type": "object",
                "$defs": { "Tls": { "type": "object" } },
                "properties": {
                    "topic": { "type": "string", "x-mqb-uri": "path" },
                    "tls": { "$ref": "#/$defs/Tls" }
                },
                "required": ["topic"]
            }))
        }
    }

    let name = "config-schema-test-endpoint";
    mq_bridge::extensions::register_endpoint_factory(name, std::sync::Arc::new(Declaring)).unwrap();
    let schema = app_config_schema();
    mq_bridge::extensions::unregister_endpoint_factory(name);

    let definition = "ConfigSchemaTestEndpointConfig";
    assert_eq!(
        schema.pointer(&format!("/$defs/{definition}/required/0")),
        Some(&serde_json::json!("topic"))
    );
    assert!(
        schema["$defs"]["Endpoint"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|variant| variant["required"] == serde_json::json!([name])),
        "the endpoint must be offered as a variant"
    );
    // The engine hands the schema over flat: its own `$defs` are inlined.
    assert_eq!(
        schema.pointer(&format!("/$defs/{definition}/properties/tls")),
        Some(&serde_json::json!({ "type": "object" }))
    );
}

/// A registered middleware is offered in "Add Middleware", declared schema
/// or not.
#[test]
fn app_schema_lists_registered_middlewares() {
    #[derive(Debug)]
    struct Declaring;

    impl mq_bridge::traits::CustomMiddlewareFactory for Declaring {
        fn config_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({
                "type": "object",
                "properties": { "header": { "type": "string" } },
                "required": ["header"]
            }))
        }
    }

    #[derive(Debug)]
    struct Silent;

    impl mq_bridge::traits::CustomMiddlewareFactory for Silent {}

    let declaring = "config-schema-test-middleware";
    let silent = "config-schema-test-silent-middleware";
    mq_bridge::extensions::register_middleware_factory(declaring, std::sync::Arc::new(Declaring))
        .unwrap();
    mq_bridge::extensions::register_middleware_factory(silent, std::sync::Arc::new(Silent))
        .unwrap();
    let schema = app_config_schema();
    mq_bridge::extensions::unregister_middleware_factory(declaring);
    mq_bridge::extensions::unregister_middleware_factory(silent);

    let variants = schema["$defs"]["Middleware"]["oneOf"].as_array().unwrap();
    for name in [declaring, silent] {
        assert!(
            variants
                .iter()
                .any(|variant| variant["required"] == serde_json::json!([name])),
            "middleware '{name}' must be offered as a variant"
        );
    }
    assert_eq!(
        schema.pointer("/$defs/ConfigSchemaTestMiddlewareMiddleware/required/0"),
        Some(&serde_json::json!("header"))
    );
    assert_eq!(
        schema.pointer("/$defs/ConfigSchemaTestSilentMiddlewareMiddleware/type"),
        Some(&serde_json::json!("object"))
    );
}

/// An endpoint named after something the document already defines must not
/// redefine it, and its nested types must not bind to a stranger's.
#[test]
fn app_schema_keeps_a_colliding_endpoint_off_an_existing_definition() {
    #[derive(Debug)]
    struct Colliding;

    impl mq_bridge::traits::CustomEndpointFactory for Colliding {
        fn config_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({
                "type": "object",
                // Recursive, so the definition survives the engine's flattening.
                "$defs": { "Config": {
                    "type": "object",
                    "properties": { "child": { "$ref": "#/$defs/Config" } }
                } },
                "properties": { "nested": { "$ref": "#/$defs/Config" } },
                "required": ["nested"]
            }))
        }
    }

    // `RouteConfig` is asserted to exist by `app_config_schema` itself.
    let name = "route";
    mq_bridge::extensions::register_endpoint_factory(name, std::sync::Arc::new(Colliding)).unwrap();
    let schema = app_config_schema();
    mq_bridge::extensions::unregister_endpoint_factory(name);

    assert!(
        schema
            .pointer("/$defs/RouteConfig/properties/batch_size")
            .is_some(),
        "the built-in RouteConfig must survive"
    );
    let variant = schema["$defs"]["Endpoint"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|variant| variant["required"] == serde_json::json!([name]))
        .expect("the endpoint must be offered as a variant");
    let target = variant["properties"][name]["$ref"]
        .as_str()
        .unwrap()
        .strip_prefix("#/$defs/")
        .unwrap()
        .to_string();
    assert_ne!(target, "RouteConfig");
    assert_eq!(
        schema.pointer(&format!("/$defs/{target}/required/0")),
        Some(&serde_json::json!("nested"))
    );
    // Its own `Config` collides with the root name it was just given, so it
    // gets a key of its own rather than aliasing it.
    let nested = schema
        .pointer(&format!("/$defs/{target}/properties/nested/$ref"))
        .and_then(serde_json::Value::as_str)
        .unwrap()
        .to_string();
    assert_ne!(nested, format!("#/$defs/{target}"));
    assert!(
        schema
            .pointer(&nested.replace("#/$defs/", "/$defs/"))
            .is_some(),
        "the lifted definition must exist at {nested}"
    );
}

#[test]
fn mongodb_legacy_consume_modes_load_from_yaml() {
    fn mongo_config(extra: &str) -> std::result::Result<AppConfig, serde_yaml_ng::Error> {
        serde_yaml_ng::from_str(&format!(
            r#"
consumers:
  - name: mongo
    endpoint:
      mongodb:
        url: mongodb://localhost:27017
        database: app
        collection: orders
{extra}
"#
        ))
    }

    let error = mongo_config("        consume: subscriber").unwrap_err();
    assert!(error.to_string().contains("subscriber"), "{error}");

    let config = mongo_config("        change_stream: true").unwrap();
    let EndpointType::MongoDb(mongo) = &config.consumers[0].endpoint.endpoint_type else {
        panic!("expected MongoDB endpoint");
    };
    assert_eq!(
        mongo.resolved_consume(),
        mq_bridge::models::MongoConsume::CaptureNew
    );

    let config = mongo_config("        consume: snapshot\n        change_stream: true").unwrap();
    let EndpointType::MongoDb(mongo) = &config.consumers[0].endpoint.endpoint_type else {
        panic!("expected MongoDB endpoint");
    };
    assert_eq!(
        mongo.resolved_consume(),
        mq_bridge::models::MongoConsume::Snapshot
    );
}

// A config file that is nothing but one route: the `routes:` map and the
// route's name are what a single-route file should not have to invent.
#[test]
fn a_bare_input_output_config_becomes_one_named_route() {
    let raw: serde_json::Value = serde_yaml_ng::from_str(
        r#"
log_level: debug
input:
  http: { url: "0.0.0.0:8443" }
output:
  http: { url: "https://upstream.internal/" }
batch_size: 8
"#,
    )
    .unwrap();

    let lifted = lift_bare_routes(raw).expect("a top-level input is a single-route config");
    let mut config: AppConfig = serde_json::from_value(lifted).unwrap();

    assert_eq!(config.log_level, "debug");
    let route = config
        .routes
        .get(SINGLE_ROUTE_NAME)
        .expect("the route is named");
    assert!(route.enabled);
    // Route options belong to the route, not to the application.
    assert_eq!(route.route.options.batch_size, 8);

    config.migrate_legacy_routes();
    assert_eq!(config.consumers.len(), 1);
    assert_eq!(config.consumers[0].name, SINGLE_ROUTE_NAME);
}

// `extract_secrets` is skipped when false, so it is absent from the serialized
// default that seeds `app_level_fields` — it has to be named explicitly or a
// bare route swallows it and route deserialization rejects the unknown key.
#[test]
fn a_bare_route_keeps_extract_secrets_at_application_level() {
    let raw: serde_json::Value = serde_yaml_ng::from_str(
        r#"
extract_secrets: true
input:
  memory: { topic: "in" }
output:
  memory: { topic: "out" }
"#,
    )
    .unwrap();

    let lifted = lift_bare_routes(raw).expect("a top-level input is a single-route config");
    let route = &lifted["routes"][SINGLE_ROUTE_NAME];
    assert!(route.get("extract_secrets").is_none());
    assert!(route.get("input").is_some());

    let mut config: AppConfig = serde_json::from_value(lifted).unwrap();
    assert!(config.extract_secrets);

    // And the legacy flag still migrates rather than being lost in the route.
    config.migrate_legacy_routes();
    assert_eq!(config.security_mode(), ConfigSecurityMode::Balanced);
}

#[test]
fn a_null_output_keeps_its_middlewares() {
    let mut config: AppConfig = serde_yaml_ng::from_str(
        r#"
routes:
  plain:
    input:
      memory: { topic: "a" }
    output: "null"
  limited:
    input:
      memory: { topic: "b" }
    output:
      "null": null
      middlewares:
        - limiter: { messages_per_second: 5 }
"#,
    )
    .unwrap();
    config.migrate_legacy_routes();

    let output = |name: &str| {
        let consumer = config.consumers.iter().find(|c| c.name == name).unwrap();
        consumer.output.clone()
    };
    assert!(matches!(output("plain"), ConsumerOutputConfig::None));
    assert!(matches!(
        output("limited"),
        ConsumerOutputConfig::Publisher { .. }
    ));
    assert_eq!(config.publishers.len(), 1);
    assert_eq!(config.publishers[0].endpoint.middlewares.len(), 1);
}

#[test]
fn entities_without_an_id_get_the_same_one_on_every_load() {
    let load = || {
        let mut config: AppConfig = serde_yaml_ng::from_str(
            r#"
routes:
  orders:
    input: { memory: { topic: "in" } }
    output: { memory: { topic: "out" } }
consumers:
  - name: audit
    endpoint: { memory: { topic: "audit" } }
  - id: fixed
    name: fixed
    endpoint: { memory: { topic: "fixed" } }
"#,
        )
        .unwrap();
        config.migrate_legacy_routes();
        let mut ids: Vec<(String, String)> = config
            .consumers
            .iter()
            .map(|c| (c.name.clone(), c.id.clone()))
            .chain(
                config
                    .publishers
                    .iter()
                    .map(|p| (p.name.clone(), p.id.clone())),
            )
            .collect();
        ids.sort();
        ids
    };

    let ids = load();
    assert_eq!(ids, load());
    assert_eq!(ids.len(), 4);
    assert!(ids.contains(&("fixed".to_string(), "fixed".to_string())));
    let distinct: HashSet<&String> = ids.iter().map(|(_, id)| id).collect();
    assert_eq!(distinct.len(), 4);
    assert!(ids.iter().all(|(_, id)| !id.is_empty()));
}

#[test]
fn a_derived_id_never_takes_a_later_explicit_one() {
    let derived = stable_config_id("publisher", "audit");
    let mut config: AppConfig = serde_yaml_ng::from_str(&format!(
        r#"
publishers:
  - name: audit
    endpoint: {{ memory: {{ topic: "a" }} }}
  - id: {derived}
    name: explicit
    endpoint: {{ memory: {{ topic: "b" }} }}
  - id: {derived}
    name: duplicate
    endpoint: {{ memory: {{ topic: "c" }} }}
"#
    ))
    .unwrap();
    config.ensure_entity_ids();

    let ids: Vec<&String> = config.publishers.iter().map(|p| &p.id).collect();
    assert_eq!(ids[1], &derived);
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);
    assert!(ids.iter().all(|id| !id.is_empty()));
}

#[test]
fn a_config_with_a_routes_map_is_left_alone() {
    let raw: serde_json::Value = serde_yaml_ng::from_str(
        r#"
routes:
  named:
    input: { memory: { topic: "in" } }
"#,
    )
    .unwrap();
    assert!(lift_bare_routes(raw).is_none());

    let raw: serde_json::Value = serde_yaml_ng::from_str("consumers: []").unwrap();
    assert!(lift_bare_routes(raw).is_none());
}

// The shape the engine's own configuration guide is written in: route names
// at the top level, no `routes:` wrapper.
#[test]
fn top_level_named_routes_are_lifted_and_others_left_alone() {
    let raw: serde_json::Value = serde_yaml_ng::from_str(
        r#"
ui_addr: "127.0.0.1:9091"
kafka_to_nats:
  input: { memory: { topic: "in" } }
  output: { memory: { topic: "out" } }
not_a_route:
  something: else
"#,
    )
    .unwrap();

    let lifted = lift_bare_routes(raw).expect("a top-level route map is liftable");
    assert!(
        lifted.get("not_a_route").is_some(),
        "a key that is not a route must stay where it is"
    );

    let config: AppConfig = serde_json::from_value(lifted).unwrap();
    assert_eq!(config.ui_addr, "127.0.0.1:9091");
    assert_eq!(config.routes.len(), 1);
    assert!(config.routes.contains_key("kafka_to_nats"));
}

// A key that is neither an app setting nor a route field must be named, not
// silently dropped the way an unknown top-level key otherwise would be.
#[test]
fn a_misspelled_key_in_a_single_route_config_is_rejected() {
    let raw: serde_json::Value = serde_yaml_ng::from_str(
        r#"
input: { memory: { topic: "in" } }
batchsize: 8
"#,
    )
    .unwrap();
    let lifted = lift_bare_routes(raw).expect("a top-level input is a single-route config");
    let error = serde_json::from_value::<AppConfig>(lifted).unwrap_err();
    assert!(
        error.to_string().contains("batchsize"),
        "the error should name the key, got: {error}"
    );
}

#[test]
fn test_config_deserializes_disabled_route() {
    let yaml_config = r#"
routes:
  paused_route:
    enabled: false
    input:
      memory:
        topic: "in_topic"
    output:
      memory:
        topic: "out_topic"
"#;

    let mut config: AppConfig = serde_yaml_ng::from_str(yaml_config).unwrap();
    config.migrate_legacy_routes();
    assert!(config.routes.is_empty());
    let consumer = &config.consumers[0];
    assert_eq!(consumer.name, "paused_route");
    // The flag has to survive the migration: without it the route would be
    // started at boot like any other consumer.
    assert!(!consumer.enabled);
    assert!(!consumer.message_capture.enabled);
    assert!(matches!(
        consumer.endpoint.endpoint_type,
        mq_bridge::models::EndpointType::Memory(_)
    ));
}

#[test]
fn test_route_migration_reuses_matching_publishers() {
    let yaml_config = r#"
publishers:
  - name: "existing_pub"
    endpoint:
      memory:
        topic: "shared"
routes:
  route_alpha:
    input:
      memory:
        topic: "in"
    output:
      memory:
        topic: "shared"
"#;

    let mut config: AppConfig = serde_yaml_ng::from_str(yaml_config).unwrap();
    config.migrate_legacy_routes();
    assert!(config.routes.is_empty());
    assert_eq!(config.publishers.len(), 1);
    assert_eq!(config.consumers.len(), 1);
    match &config.consumers[0].output {
        ConsumerOutputConfig::Publisher { publisher, .. } => {
            assert_eq!(publisher, "existing_pub");
        }
        other => panic!("expected publisher output, got {other:?}"),
    }
}

#[test]
fn test_consumer_output_deserializes_response_and_publisher_modes() {
    let yaml_config = r#"
consumers:
  - name: "reply_consumer"
    endpoint:
      http:
        url: "0.0.0.0:8080"
    message_capture:
      enabled: false
      keep_last: 25
    output:
      mode: response
      response:
        headers:
          content-type: "application/json"
        payload: "{\"ok\":true}"
  - name: "forward_consumer"
    endpoint:
      memory:
        topic: "orders"
    output:
      mode: publisher
      publisher: "orders_pub"
"#;

    let mut config: AppConfig = serde_yaml_ng::from_str(yaml_config).unwrap();
    config.migrate_legacy_routes();
    assert_eq!(config.consumers.len(), 2);

    match &config.consumers[0].output {
        ConsumerOutputConfig::Response { response } => {
            let response = response.clone().expect("response payload");
            assert_eq!(response.payload, "{\"ok\":true}");
            assert_eq!(
                response.headers.get("content-type").map(String::as_str),
                Some("application/json")
            );
        }
        other => panic!("expected response output, got {other:?}"),
    }
    assert!(!config.consumers[0].message_capture.enabled);
    assert_eq!(config.consumers[0].message_capture.keep_last, 25);

    match &config.consumers[1].output {
        ConsumerOutputConfig::Publisher { publisher, .. } => {
            assert_eq!(publisher, "orders_pub");
        }
        other => panic!("expected publisher output, got {other:?}"),
    }
    assert!(config.consumers[1].message_capture.enabled);
    assert_eq!(config.consumers[1].message_capture.keep_last, 100);
}

#[test]
fn test_legacy_consumer_response_migrates_to_output() {
    let yaml_config = r#"
consumers:
  - name: "reply_consumer"
    endpoint:
      http:
        url: "0.0.0.0:8080"
    response:
      headers:
        content-type: "application/json"
      payload: "{\"ok\":true}"
"#;

    let mut config: AppConfig = serde_yaml_ng::from_str(yaml_config).unwrap();
    config.migrate_legacy_routes();

    assert_eq!(config.consumers.len(), 1);
    assert!(config.consumers[0].response.is_none());
    match &config.consumers[0].output {
        ConsumerOutputConfig::Response { response } => {
            let response = response.clone().expect("response payload");
            assert_eq!(response.payload, "{\"ok\":true}");
            assert_eq!(
                response.headers.get("content-type").map(String::as_str),
                Some("application/json")
            );
        }
        other => panic!("expected response output, got {other:?}"),
    }
}

#[test]
fn test_legacy_extract_secrets_migrates_to_security_mode() {
    let yaml_config = r#"
extract_secrets: true
publishers: []
consumers: []
"#;

    let mut config: AppConfig = serde_yaml_ng::from_str(yaml_config).unwrap();
    config.migrate_legacy_routes();

    assert_eq!(config.security_mode(), ConfigSecurityMode::Balanced);
    assert_eq!(
        config
            .config_security
            .as_ref()
            .map(|security| security.mode),
        Some(ConfigSecurityMode::Balanced)
    );
    assert!(!config.extract_secrets);
}

#[test]
fn test_save_unencrypted_keeps_inline_secrets() {
    let config = sample_security_config("unencrypted");
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-unencrypted.yml");

    config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("mode: unencrypted"));
    assert!(saved.contains("Bearer token"));
    assert!(secret_store.stored.lock().unwrap().is_empty());

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_unknown_top_level_keys_are_reported() {
    let route = serde_json::json!({"input": {"memory": {"topic": "a"}}, "output": {"null": null}});
    let raw = serde_json::json!({
        "log_level": "info",
        "config": {"foo": "bar"},
        "route": [],
        "routes": {"r1": route.clone()},
        "stray": route.clone(),
    });
    assert_eq!(unknown_top_level_keys(&raw), ["config", "route", "stray"]);

    let named = serde_json::json!({"orders": route.clone(), "ui_addr": ""});
    assert!(unknown_top_level_keys(&named).is_empty());

    let mut bare = route;
    bare["exit_on_empty"] = true.into();
    assert!(unknown_top_level_keys(&bare).is_empty());
}

#[test]
fn test_save_refuses_names_that_share_a_secret_key() {
    let mut config = sample_security_config("balanced");
    let mut twin = config.publishers[0].clone();
    twin.name = "orders-http".to_string();
    config.publishers.push(twin);
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-secret-key-collision.yml");

    let error = config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap_err();

    assert!(error.to_string().contains("same secret key"), "{error}");
    assert!(secret_store.stored.lock().unwrap().is_empty());
    assert!(!path.exists());
}

#[test]
fn test_save_balanced_extracts_and_stores_secrets() {
    let config = sample_security_config("balanced");
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-balanced.yml");

    config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("mode: balanced"));
    assert!(!saved.contains("Bearer token"));
    assert!(!saved.contains("extract_secrets"));
    assert_eq!(secret_store.stored.lock().unwrap().len(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_balanced_secrets_survive_reload() {
    let config: AppConfig = serde_yaml_ng::from_str(
        r#"
config_security:
  mode: balanced
consumers:
  - name: "rt_auth_srv"
    endpoint:
      http:
        url: "127.0.0.1:0"
        basic_auth: ["rt_user", "rt_pass"]
publishers:
  - name: "rt_auth_cli"
    endpoint:
      http:
        url: "http://127.0.0.1:0"
        basic_auth: ["rt_user", "rt_pass"]
    headers:
      - key: "Authorization"
        value: "Bearer rt_token"
"#,
    )
    .unwrap();
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-balanced-reload.yml");
    let path_str = path.to_str().unwrap().to_string();
    config
        .save_with_secret_store(&path_str, &secret_store)
        .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("rt_pass") && !saved.contains("rt_token"));

    let stored = secret_store.stored.lock().unwrap()[0].clone();
    let _env = env_lock();
    let _vars = EnvVarsGuard::capture(stored.keys().cloned());
    unsafe {
        for (key, value) in &stored {
            std::env::set_var(key, value);
        }
    }
    let cli = load_config_internal(Some(path_str.clone()), None, None, None, false, true);
    let desktop = load_config_at_path(path_str);
    let _ = std::fs::remove_file(path);

    for (loaded, _) in [cli.unwrap(), desktop.unwrap()] {
        let expected = Some(("rt_user".to_string(), "rt_pass".to_string()));
        for endpoint in [
            &loaded.consumers[0].endpoint,
            &loaded.publishers[0].endpoint,
        ] {
            match &endpoint.endpoint_type {
                mq_bridge::models::EndpointType::Http(http) => {
                    assert_eq!(http.basic_auth, expected)
                }
                other => panic!("expected http endpoint, got {other:?}"),
            }
        }
        assert_eq!(loaded.publishers[0].headers[0].value, "Bearer rt_token");
    }
}

#[test]
fn test_balanced_custom_endpoint_secrets_survive_reload() {
    let yaml = r#"
config_security:
  mode: balanced
routes:
  rt_custom_route:
    input:
      memory: { topic: "rt_custom_in" }
    output:
      custom:
        name: "rt_custom"
        config:
          connector: "amqp_0_9"
          urls: ["amqp://rt_user:rt_url_pass@localhost:5672/"]
          sasl: { user: "rt_user", password: "rt_sasl_pass" }
publishers:
  - name: "rt_custom_pub"
    endpoint:
      custom:
        name: "rt_custom"
        config:
          connector: "elasticsearch_v8"
          api_key: "rt_api_key"
"#;
    let config: AppConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-balanced-custom-reload.yml");
    let path_str = path.to_str().unwrap().to_string();
    config
        .save_with_secret_store(&path_str, &secret_store)
        .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    for secret in ["rt_url_pass", "rt_sasl_pass", "rt_api_key"] {
        assert!(!saved.contains(secret), "{secret} left in {saved}");
    }

    let stored = secret_store.stored.lock().unwrap()[0].clone();
    let _env = env_lock();
    let _vars = EnvVarsGuard::capture(stored.keys().cloned());
    unsafe {
        for (key, value) in &stored {
            std::env::set_var(key, value);
        }
    }
    let cli = load_config_internal(Some(path_str.clone()), None, None, None, false, true);
    let desktop = load_config_at_path(path_str);
    let _ = std::fs::remove_file(path);

    let custom_config = |endpoint: &Endpoint| match &endpoint.endpoint_type {
        EndpointType::Custom { config, .. } => Some(config.clone()),
        _ => None,
    };
    // Loading migrates the route's output into a publisher.
    for (loaded, _) in [cli.unwrap(), desktop.unwrap()] {
        let reloaded: Vec<_> = loaded
            .publishers
            .iter()
            .filter_map(|publisher| custom_config(&publisher.endpoint))
            .collect();
        for original in [
            &config.routes["rt_custom_route"].route.output,
            &config.publishers[0].endpoint,
        ] {
            let original = custom_config(original).unwrap();
            assert!(
                reloaded.contains(&original),
                "{original} not in {reloaded:?}"
            );
        }
    }
}

#[test]
fn test_save_env_temporary_messages_extracts_and_stores_secrets() {
    let config = sample_security_config("env_temporary_messages");
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-env-temporary-messages.yml");

    config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("mode: env_temporary_messages"));
    assert!(!saved.contains("Bearer token"));
    assert_eq!(secret_store.stored.lock().unwrap().len(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_save_temporary_messages_keeps_inline_secrets() {
    let config = sample_security_config("temporary_messages");
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-temporary-messages.yml");

    config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("mode: temporary_messages"));
    assert!(saved.contains("Bearer token"));
    assert!(secret_store.stored.lock().unwrap().is_empty());

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_save_durable_encrypts_without_storing_secrets() {
    let config = sample_security_config("durable");
    let secret_store = RecordingSecretStore::default();
    let path = std::env::temp_dir().join("mqb-config-durable.yml");
    let _guard = crate::encrypted_config::test_config_master_key_lock().blocking_lock();
    unsafe {
        std::env::set_var(
            crate::encrypted_config::CONFIG_MASTER_KEY_ENV,
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        );
    }

    config
        .save_with_secret_store(path.to_str().unwrap(), &secret_store)
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("mode: durable"));
    assert!(saved.contains("encrypted_config"));
    assert!(!saved.contains("Bearer token"));
    assert!(secret_store.stored.lock().unwrap().is_empty());

    let _ = std::fs::remove_file(path);
    unsafe {
        std::env::remove_var(crate::encrypted_config::CONFIG_MASTER_KEY_ENV);
    }
}

fn masking_sample() -> AppConfig {
    serde_yaml_ng::from_str(
        r#"
config_security:
  mode: balanced
consumers:
  - name: "in"
    endpoint:
      amqp:
        url: "amqp://app:hunter1@broker:5672/%2f"
        queue: "q"
publishers:
  - name: "orders_http"
    headers:
      - key: "X-Api-Key"
        value: "hunter5"
    endpoint:
      http:
        url: "https://example.test/orders"
        basic_auth: ["app", "hunter2"]
        custom_headers:
          authorization: "Bearer hunter3"
routes:
  r1:
    input:
      memory: { topic: "t" }
    output:
      http:
        url: "http://app:hunter4@example.test/x"
"#,
    )
    .unwrap()
}

#[test]
fn a_masked_config_holds_no_secret_and_restores_to_the_original() {
    let mut original = masking_sample();
    original.migrate_legacy_routes();
    let masked = original.masked();
    let shown = serde_json::to_string(&masked).unwrap();
    assert!(!shown.contains("hunter"), "{shown}");
    // What is not a secret stays readable.
    assert!(shown.contains("amqp://app:${MQB__CONSUMERS__"), "{shown}");
    assert!(shown.contains("}@broker:5672/%2f"), "{shown}");
    assert!(shown.contains("}@example.test/x"), "{shown}");
    assert!(shown.contains("https://example.test/orders"), "{shown}");

    let mut submitted: AppConfig = serde_json::from_str(&shown).unwrap();
    submitted.restore_masked(&original).unwrap();
    assert_eq!(
        serde_json::to_value(&submitted).unwrap(),
        serde_json::to_value(&original).unwrap()
    );
}

#[test]
fn restoring_keeps_edits_and_follows_a_rename() {
    let mut original = masking_sample();
    original.migrate_legacy_routes();
    let mut submitted = original.masked();
    submitted.publishers[0].name = "renamed".to_string();
    let EndpointType::Amqp(amqp) = &mut submitted.consumers[0].endpoint.endpoint_type else {
        panic!("amqp consumer expected")
    };
    amqp.url = amqp.url.replace("@broker:", "@other-broker:");

    submitted.restore_masked(&original).unwrap();
    let shown = serde_json::to_string(&submitted).unwrap();
    assert!(
        shown.contains("amqp://app:hunter1@other-broker:5672/%2f"),
        "{shown}"
    );
    assert!(
        shown.contains("hunter2") && shown.contains("Bearer hunter3"),
        "{shown}"
    );
    assert!(!shown.contains(SECRET_REFERENCE_START), "{shown}");
}

#[test]
fn a_copied_endpoint_gets_the_secrets_its_references_name() {
    let mut original = masking_sample();
    original.migrate_legacy_routes();
    let mut submitted = original.masked();
    let mut copy = submitted.publishers[0].clone();
    copy.name = "copied".to_string();
    copy.id = Uuid::new_v4().to_string();
    submitted.publishers.push(copy);
    // The original may go in the same save.
    submitted.publishers.remove(0);

    submitted.restore_masked(&original).unwrap();
    assert_eq!(
        serde_json::to_value(&submitted.publishers.last().unwrap().endpoint).unwrap(),
        serde_json::to_value(&original.publishers[0].endpoint).unwrap()
    );
    assert_eq!(
        submitted.publishers.last().unwrap().headers[0].value,
        "hunter5"
    );
}

#[test]
fn an_export_replaces_every_secret_by_a_named_reference() {
    let mut config = masking_sample();
    config.migrate_legacy_routes();
    config
        .env_vars
        .insert("API_TOKEN".into(), "hunter-env".into());
    let (exported, names) = config.without_secrets();

    let text = serde_json::to_string(&exported).unwrap();
    // Every secret of the sample is a `hunterN`.
    assert!(!text.contains("hunter"), "{text}");
    assert_eq!(names.len(), 7, "{names:?}");
    assert_eq!(exported.env_vars["API_TOKEN"], "${API_TOKEN}");
    for name in &names {
        assert!(
            text.contains(&format!("${{{name}}}")),
            "{name} is not referenced"
        );
    }
}

#[test]
fn a_reference_to_a_secret_that_is_not_stored_is_refused() {
    let mut original = masking_sample();
    original.migrate_legacy_routes();
    let mut submitted = original.masked();
    let EndpointType::Amqp(amqp) = &mut submitted.consumers[0].endpoint.endpoint_type else {
        panic!("amqp consumer expected")
    };
    amqp.url = "amqp://app:${MQB__CONSUMERS__ELSEWHERE__ENDPOINT__AMQP__URL}@broker".into();

    let error = submitted.restore_masked(&original).unwrap_err();
    assert!(
        error.contains("MQB__CONSUMERS__ELSEWHERE__ENDPOINT__AMQP__URL"),
        "{error}"
    );
}

#[test]
fn saving_encrypted_removes_the_secrets_left_in_the_env_file() {
    let dir = std::env::temp_dir().join(format!("mqb-stale-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.yml");
    let env_path = dir.join(".env");
    let store = EnvFileSecretStore::new(&env_path);

    sample_security_config("balanced")
        .save_with_secret_store(path.to_str().unwrap(), &store)
        .unwrap();
    let mut env = std::fs::read_to_string(&env_path).unwrap();
    assert!(env.contains("Bearer token"));
    env.push_str("MY_OWN=kept\n");
    std::fs::write(&env_path, env).unwrap();

    let _guard = crate::encrypted_config::test_config_master_key_lock().blocking_lock();
    unsafe {
        std::env::set_var(
            crate::encrypted_config::CONFIG_MASTER_KEY_ENV,
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        );
    }
    sample_security_config("durable")
        .save_with_secret_store(path.to_str().unwrap(), &store)
        .unwrap();
    unsafe {
        std::env::remove_var(crate::encrypted_config::CONFIG_MASTER_KEY_ENV);
    }

    assert_eq!(std::fs::read_to_string(&env_path).unwrap(), "MY_OWN=kept\n");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn env_secret_store_round_trips_awkward_values() {
    let path = std::env::temp_dir().join(format!("mqb-env-{}.env", Uuid::new_v4()));
    let store = EnvFileSecretStore::new(&path);

    let mut secrets = HashMap::new();
    secrets.insert("MQB_PLAIN".to_string(), "simple".to_string());
    secrets.insert("MQB_HASH".to_string(), "pa#ss word".to_string());
    secrets.insert(
        "MQB_DOLLAR".to_string(),
        "$HOME/${NOT_EXPANDED}".to_string(),
    );
    secrets.insert("MQB_QUOTES".to_string(), "a\"b\\c".to_string());
    secrets.insert(
        "MQB_NEWLINE".to_string(),
        "-----BEGIN-----\nkey\n".to_string(),
    );
    store.store(&secrets).unwrap();

    let loaded: HashMap<String, String> = dotenvy::from_path_iter(&path)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    for (key, value) in &secrets {
        assert_eq!(loaded.get(key), Some(value), "{key} did not round-trip");
    }

    // Rewriting an existing key must not corrupt the others.
    let mut update = HashMap::new();
    update.insert("MQB_HASH".to_string(), "new # value".to_string());
    store.store(&update).unwrap();
    let reloaded: HashMap<String, String> = dotenvy::from_path_iter(&path)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    assert_eq!(reloaded.get("MQB_HASH"), Some(&"new # value".to_string()));
    assert_eq!(reloaded.get("MQB_NEWLINE"), secrets.get("MQB_NEWLINE"),);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "secret file must be owner-only");
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_typed_sink_gets_the_batch_size_its_schema_asks_for() {
    let endpoint = |value: serde_json::Value| serde_json::from_value::<Endpoint>(value).unwrap();
    let file = endpoint(serde_json::json!({ "file": { "path": "out.jsonl" } }));
    let objects = endpoint(serde_json::json!({ "object_store": { "url": "file:///tmp/out" } }));
    let memory = endpoint(serde_json::json!({ "memory": { "topic": "a" } }));
    let kafka = endpoint(serde_json::json!({ "kafka": { "url": "localhost:9092" } }));
    assert_eq!(default_batch_size(&file), 8192);
    assert_eq!(default_batch_size(&kafka), 16384);
    assert_eq!(default_batch_size(&objects), 8192);
    assert_eq!(default_batch_size(&memory), DEFAULT_BATCH_SIZE);
}

#[test]
fn a_file_path_ending_in_a_codec_sets_compression_unless_it_is_written() {
    let mut raw = serde_json::json!({"routes": {"r": {
        "input": {"file": {"path": "in.jsonl.zst"}},
        "output": {"fanout": [
            {"file": {"path": "a.jsonl.gz"}},
            {"file": {"path": "b.jsonl.gz", "compression": "none"}},
            {"file": {"path": "c.jsonl"}}
        ]}
    }}});
    assert!(compress_by_file_extension(&mut raw));
    let route = &raw["routes"]["r"];
    assert_eq!(route["input"]["file"]["compression"], "zstd");
    let branches = &route["output"]["fanout"];
    assert_eq!(branches[0]["file"]["compression"], "gzip");
    assert_eq!(branches[1]["file"]["compression"], "none");
    assert!(branches[2]["file"].get("compression").is_none());
    assert!(!compress_by_file_extension(&mut raw));
}
