//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

/// The publisher opens before the consumer, and a `source_position` file sink creates its
/// part directory as it opens. A route rejected for its input must not leave that behind
/// where the operator asked for a file.
#[tokio::test]
async fn a_rejected_source_position_file_sink_leaves_no_directory_behind() {
    let dir = tempfile::tempdir().unwrap();
    let sink = dir.path().join("out.jsonl");
    let route = Route {
        input: Endpoint::new(EndpointType::Memory(MemoryConfig::new("probe-in", Some(1)))),
        output: Endpoint::new(EndpointType::File(
            FileConfig::new(sink.to_str().unwrap()).with_name_by(NameBy::SourcePosition),
        )),
        options: RouteOptions::default(),
    };
    let (_tx, rx) = async_channel::bounded(1);
    let error = route
        .run_until_err("probe", Some(rx), None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("replay position"),
        "unexpected error: {error}"
    );
    assert!(
        !sink.is_dir(),
        "the failing route left {sink:?} behind as a directory"
    );
}
use super::checks::endpoint_tree_has_buffer;
use super::*;
use crate::endpoints::backends::is_authentication_failure;
use crate::endpoints::create_consumer_from_route;
use crate::traits::HandlerError;

#[test]
fn authentication_failures_are_told_apart_from_unreachable_hosts() {
    let auth = anyhow::anyhow!("connect")
        .context("error returned from database: password authentication failed for user \"app\"");
    assert!(is_authentication_failure(&auth));
    assert!(is_authentication_failure(&anyhow::anyhow!(
        "ACCESS_REFUSED - Login was refused"
    )));
    assert!(!is_authentication_failure(&anyhow::anyhow!(
        "Connection refused (os error 61)"
    )));
}

#[cfg(feature = "grpc")]
#[test]
fn a_grpc_status_is_an_authentication_failure_only_when_unauthenticated() {
    use crate::endpoints::grpc::GrpcStatusError;
    let status = |status: tonic::Status| anyhow::Error::new(GrpcStatusError::from(status));
    assert!(is_authentication_failure(&status(
        tonic::Status::unauthenticated("authentication failed")
    )));
    assert!(is_authentication_failure(
        &status(tonic::Status::unauthenticated("")).context("send")
    ));
    assert!(!is_authentication_failure(
        &status(tonic::Status::unavailable("upstream authentication failed")).context("send")
    ));
    assert!(is_authentication_failure(&status(
        tonic::Status::unavailable("ACCESS_REFUSED - Login was refused")
    )));
}
use crate::CanonicalMessage;
use crate::models::{
    Endpoint, EndpointType, FaultMode, FileConfig, MemoryConfig, Middleware, MongoDbConfig, NameBy,
    RandomPanicMiddleware, RouteOptions, SqlxConfig,
};
use crate::traits::{CustomMiddlewareFactory, MessageConsumer, MessagePublisher, ReceivedBatch};
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[test]
fn completed_route_clears_stale_connection_status() {
    for error in ["connecting", "temporary disconnect"] {
        let outcome = Arc::new(RwLock::new(None));
        let status = Arc::new(RwLock::new(EndpointStatus {
            healthy: false,
            error: Some(error.to_string()),
            ..Default::default()
        }));

        {
            let mut guard = OutcomeGuard {
                outcome: Arc::clone(&outcome),
                status: Arc::clone(&status),
                drops: Arc::new(RwLock::new(DropReport::default())),
                resolved: None,
            };
            guard.set(RouteOutcome::Completed);
        }

        let status = recover_read_lock(&status, "test_route_handle_status");
        assert!(status.healthy);
        assert_eq!(status.error, None);
        assert_eq!(
            *recover_read_lock(&outcome, "test_route_handle_outcome"),
            Some(RouteOutcome::Completed)
        );
    }
}

#[test]
fn infers_idempotent_sink_mechanisms() {
    let mongo = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new(EndpointType::MongoDb(MongoDbConfig {
            id_field: Some("${metadata:mqb.id}".to_string()),
            ..Default::default()
        })),
    );
    assert_eq!(
        mongo.inferred_idempotency_mechanism(&mongo.output),
        Some("MongoDB unique _id")
    );

    let sql = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new(EndpointType::Sqlx(SqlxConfig {
            insert_query: Some(
                "INSERT INTO orders (id) VALUES (?) ON CONFLICT (id) DO NOTHING".to_string(),
            ),
            ..Default::default()
        })),
    );
    assert_eq!(
        sql.inferred_idempotency_mechanism(&sql.output),
        Some("SQL unique-key conflict handling")
    );

    for query in [
        "INSERT INTO orders (id) VALUES (?) ON CONFLICT (id) DO UPDATE SET id = excluded.id",
        "INSERT INTO orders (id) VALUES (?) ON DUPLICATE KEY UPDATE id = VALUES(id)",
    ] {
        let updating_sql = Route::new(
            Endpoint::new_memory("delivery_in", 1),
            Endpoint::new(EndpointType::Sqlx(SqlxConfig {
                insert_query: Some(query.to_string()),
                ..Default::default()
            })),
        );
        assert_eq!(
            updating_sql.inferred_idempotency_mechanism(&updating_sql.output),
            None
        );
    }

    let ordinary = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new_memory("delivery_out", 1),
    );
    assert_eq!(
        ordinary.inferred_idempotency_mechanism(&ordinary.output),
        None
    );

    let id = fast_uuid_v7::gen_id();
    let [target, handled, looped] = ["target", "handled", "looped"].map(|n| format!("{n}_{id}"));
    let by_ref = |name: &str| Endpoint::new(EndpointType::Ref(name.to_string()));
    let with_handler = Route::new(mongo.input.clone(), by_ref(&target)).with_handler(
        |_: crate::CanonicalMessage| async { Err(HandlerError::Retryable(anyhow::anyhow!("x"))) },
    );
    register_endpoint(&target, mongo.output.clone());
    register_endpoint(&handled, with_handler.output);
    register_endpoint(&looped, by_ref(&looped));
    for (name, expected) in [
        (target, Some("MongoDB unique _id")),
        // A handler on a `ref` in the middle counts too.
        (handled, None),
        (looped, None),
    ] {
        let route = Route::new(mongo.input.clone(), by_ref(&name));
        assert_eq!(
            route.inferred_idempotency_mechanism(&route.output),
            expected,
            "{name}"
        );
    }
}

/// A key built from source-position metadata only counts when the input stamps that family.
#[test]
fn a_position_key_is_idempotent_only_over_a_positional_input() {
    let keyed_on = |family: &str| {
        Endpoint::new(EndpointType::Sqlx(SqlxConfig {
            insert_query: Some(format!(
                "INSERT INTO t (p, o) VALUES (${{metadata:mqb.src.{family}_partition}}, \
                     ${{metadata:mqb.src.{family}_offset}}) ON CONFLICT (p, o) DO NOTHING"
            )),
            ..Default::default()
        }))
    };
    let file_input = || {
        Endpoint::new(EndpointType::File(crate::models::FileConfig::new(
            "/tmp/orders.jsonl",
        )))
    };
    let positionless = Route::new(Endpoint::new_memory("delivery_in", 1), keyed_on("kafka"));
    assert_eq!(
        positionless.delivery_guarantee(),
        DeliveryGuarantee::AtLeastOnce
    );

    let foreign_family = Route::new(file_input(), keyed_on("kafka"));
    assert_eq!(
        foreign_family.delivery_guarantee(),
        DeliveryGuarantee::AtLeastOnce
    );

    let own_family = Route::new(file_input(), keyed_on("file"));
    assert_eq!(
        own_family.delivery_guarantee(),
        DeliveryGuarantee::EffectivelyOnce
    );
}

#[test]
fn a_ref_input_is_classified_by_what_it_resolves_to() {
    register_endpoint(
        "dg_ref_zeromq",
        Endpoint::new(EndpointType::ZeroMq(Default::default())),
    );
    let route = Route::new(
        Endpoint::new(EndpointType::Ref("dg_ref_zeromq".to_string())),
        Endpoint::new_memory("delivery_out", 1),
    );
    assert_eq!(route.delivery_guarantee(), DeliveryGuarantee::AtMostOnce);
}

#[test]
fn inputs_without_acknowledgement_are_at_most_once() {
    let zeromq = Route::new(
        Endpoint::new(EndpointType::ZeroMq(Default::default())),
        Endpoint::new_memory("delivery_out", 1),
    );
    assert_eq!(zeromq.delivery_guarantee(), DeliveryGuarantee::AtMostOnce);

    let core_nats = Route::new(
        Endpoint::new(EndpointType::Nats(crate::models::NatsConfig {
            no_jetstream: true,
            ..Default::default()
        })),
        Endpoint::new_memory("delivery_out", 1),
    );
    assert_eq!(
        core_nats.delivery_guarantee(),
        DeliveryGuarantee::AtMostOnce
    );

    let memory = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new_memory("delivery_out", 1),
    );
    assert_eq!(memory.delivery_guarantee(), DeliveryGuarantee::AtLeastOnce);
}

#[test]
fn a_required_guarantee_the_route_cannot_meet_fails_the_check() {
    let options =
        RouteOptions::default().with_required_delivery(DeliveryGuarantee::EffectivelyOnce);
    let plain = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new_memory("delivery_out", 1),
    )
    .with_options(options.clone());
    let err = plain.check("plain", None).unwrap_err().to_string();
    assert!(err.contains("requires effectively-once"), "{err}");

    let idempotent = Route::new(
        Endpoint::new_memory("delivery_in", 1),
        Endpoint::new(EndpointType::MongoDb(MongoDbConfig {
            id_field: Some("order_id".to_string()),
            ..Default::default()
        })),
    )
    .with_options(options);
    assert_eq!(
        idempotent.delivery_guarantee(),
        DeliveryGuarantee::EffectivelyOnce
    );
}

/// A custom endpoint takes part through its factory, by override or by schema annotation.
#[test]
fn custom_endpoints_declare_their_delivery() {
    #[derive(Debug)]
    struct KeyedSink;
    impl crate::traits::CustomEndpointFactory for KeyedSink {
        fn idempotent_sink(&self, config: &serde_json::Value) -> bool {
            config.get("key").is_some()
        }
    }
    #[derive(Debug)]
    struct FireAndForget;
    impl crate::traits::CustomEndpointFactory for FireAndForget {
        fn config_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({ "type": "object", "x-mqb-acknowledges": false }))
        }
    }
    let _ = crate::extensions::register_endpoint_factory("dg_keyed_sink", Arc::new(KeyedSink));
    let _ =
        crate::extensions::register_endpoint_factory("dg_fire_and_forget", Arc::new(FireAndForget));
    let custom = |name: &str, config| {
        Endpoint::new(EndpointType::Custom {
            name: name.to_string(),
            config,
        })
    };
    let memory = || Endpoint::new_memory("delivery_x", 1);

    let keyed = Route::new(
        memory(),
        custom("dg_keyed_sink", serde_json::json!({"key": "id"})),
    );
    assert_eq!(
        keyed.delivery_guarantee(),
        DeliveryGuarantee::EffectivelyOnce
    );
    let unkeyed = Route::new(memory(), custom("dg_keyed_sink", serde_json::json!({})));
    assert_eq!(unkeyed.delivery_guarantee(), DeliveryGuarantee::AtLeastOnce);
    let lossy = Route::new(
        custom("dg_fire_and_forget", serde_json::json!({})),
        memory(),
    );
    assert_eq!(lossy.delivery_guarantee(), DeliveryGuarantee::AtMostOnce);
    let unknown = Route::new(memory(), custom("dg_not_registered", serde_json::json!({})));
    assert_eq!(unknown.delivery_guarantee(), DeliveryGuarantee::AtLeastOnce);
}

/// A sink that replaces its target each run only starts behind an input that reads everything.
#[test]
fn a_full_replay_sink_needs_an_input_that_reads_everything() {
    #[derive(Debug)]
    struct Overwrite;
    impl crate::traits::CustomEndpointFactory for Overwrite {
        fn requires_full_replay(&self, config: &serde_json::Value) -> bool {
            config.get("overwrite").is_some()
        }
    }
    #[derive(Debug)]
    struct FullSource;
    impl crate::traits::CustomEndpointFactory for FullSource {
        fn replays_from_start(&self, _config: &serde_json::Value) -> bool {
            true
        }
    }
    let _ = crate::extensions::register_endpoint_factory("fr_overwrite", Arc::new(Overwrite));
    let _ = crate::extensions::register_endpoint_factory("fr_full", Arc::new(FullSource));
    let custom = |name: &str, config| {
        Endpoint::new(EndpointType::Custom {
            name: name.to_string(),
            config,
        })
    };
    let overwrite = || custom("fr_overwrite", serde_json::json!({"overwrite": true}));
    let file = |mode| {
        Endpoint::new(EndpointType::File(crate::models::FileConfig {
            path: "/tmp/mqb-full-replay-input.jsonl".to_string(),
            mode,
            ..Default::default()
        }))
    };
    let check = |input: Endpoint, output: Endpoint| Route::new(input, output).check("fr", None);

    check(file(None), overwrite()).expect("a plain file read covers everything");
    check(custom("fr_full", serde_json::json!({})), overwrite()).expect("declared full");
    check(
        Endpoint::new_memory("fr_in", 1),
        custom("fr_overwrite", serde_json::json!({})),
    )
    .expect("an appending sink takes any input");

    let resumed = file(Some(crate::models::FileConsumerMode::GroupSubscribe {
        group_id: "g".to_string(),
        read_from_tail: false,
    }));
    for (input, output) in [
        (resumed, overwrite()),
        (Endpoint::new_memory("fr_in", 1), overwrite()),
        (
            Endpoint::new_memory("fr_in", 1),
            Endpoint::new(EndpointType::Fanout(vec![
                Endpoint::new_memory("fr_leg", 1),
                overwrite(),
            ])),
        ),
    ] {
        let err = check(input, output).unwrap_err().to_string();
        assert!(
            err.contains("'fr_overwrite' output replaces its target"),
            "{err}"
        );
    }
}

#[test]
fn a_saved_or_configured_position_is_not_a_full_replay_unless_no_resume() {
    let bulk = |read: serde_json::Value| -> Endpoint {
        serde_json::from_value(serde_json::json!({
            "http_bulk": {"url": "http://localhost:1", "read": read}
        }))
        .unwrap()
    };
    let plain = bulk(serde_json::json!({"path": "/docs"}));
    let saved = bulk(serde_json::json!({
        "path": "/docs", "cursor_id": "c", "checkpoint_store": "file:///tmp/mqb-c.json"
    }));
    let id_only = bulk(serde_json::json!({"path": "/docs", "cursor_id": "c"}));
    let started =
        bulk(serde_json::json!({"path": "/docs", "cursor": {"response": "/n", "start": 5}}));
    assert!(source_replays_from_start(&plain, false, 0));
    assert!(!source_replays_from_start(&saved, false, 0));
    assert!(
        source_replays_from_start(&id_only, false, 0),
        "no store, no checkpoint"
    );
    assert_eq!(
        source_replays_from_start(&saved, true, 0),
        cfg!(feature = "http-bulk"),
        "a plugin-served input ignores no_resume"
    );
    assert!(!source_replays_from_start(&started, true, 0));
    let meili: Endpoint = serde_json::from_value(serde_json::json!({"meilisearch": {
        "url": "meilisearch://localhost:7700", "index": "docs"
    }}))
    .unwrap();
    assert!(source_replays_from_start(&meili, false, 0));
    let sqlx: Endpoint = serde_json::from_value(serde_json::json!({"sqlx": {
        "url": "sqlite::memory:", "table": "t", "cursor_column": "id", "cursor_id": "c"
    }}))
    .unwrap();
    assert!(!source_replays_from_start(&sqlx, false, 0));
    assert_eq!(
        source_replays_from_start(&sqlx, true, 0),
        cfg!(any(feature = "sqlite", feature = "sqlx"))
    );
}

#[test]
fn a_file_sink_behind_a_saved_position_is_synced() {
    let endpoint =
        |value: serde_json::Value| -> Endpoint { serde_json::from_value(value).unwrap() };
    let cursor = endpoint(serde_json::json!({"sqlx": {
        "url": "sqlite::memory:", "table": "t", "cursor_column": "id", "cursor_id": "c"
    }}));
    let file = |fsync: &str| {
        endpoint(serde_json::json!({"file": {"path": "/tmp/mqb-synced-out.jsonl", "fsync": fsync}}))
    };
    let fsync_of = |output: &Endpoint| match &output.endpoint_type {
        EndpointType::File(config) => config.fsync,
        _ => panic!("not a file sink"),
    };
    let sync = |input: &Endpoint, output: &Endpoint, no_resume: bool| {
        sync_file_sinks_behind_saved_position("synced", input, output, false, no_resume)
    };

    let synced = sync(&cursor, &file("off"), false).expect("upgraded");
    assert_eq!(fsync_of(&synced), crate::models::FileFsync::Periodic);
    let fanout = Endpoint::new(EndpointType::Fanout(vec![
        Endpoint::new_memory("synced_leg", 1),
        file("off"),
    ]));
    match sync(&cursor, &fanout, false).map(|o| o.endpoint_type) {
        Some(EndpointType::Fanout(legs)) => {
            assert_eq!(fsync_of(&legs[1]), crate::models::FileFsync::Periodic)
        }
        other => panic!("{other:?}"),
    }
    let with_dlq = endpoint(serde_json::json!({"memory": {"topic": "synced_main"},
        "middlewares": [{"dlq": {"endpoint": {"file": {"path": "/tmp/mqb-synced-dlq.jsonl"}}}}]
    }));
    match sync(&cursor, &with_dlq, false).map(|o| o.middlewares) {
        Some(middlewares) => match &middlewares[0] {
            Middleware::Dlq(config) => {
                assert_eq!(
                    fsync_of(&config.endpoint),
                    crate::models::FileFsync::Periodic
                )
            }
            other => panic!("{other:?}"),
        },
        None => panic!("the dlq file was not upgraded"),
    }

    assert!(
        sync(&cursor, &file("batch"), false).is_none(),
        "an explicit sync stays"
    );
    #[cfg(unix)]
    {
        let device = endpoint(serde_json::json!({"file": {"path": "/dev/null"}}));
        assert!(
            sync(&cursor, &device, false).is_none(),
            "a device cannot be synced"
        );
    }
    assert_eq!(
        sync(&cursor, &file("off"), true).is_none(),
        cfg!(any(feature = "sqlite", feature = "sqlx")),
        "no_resume saves nothing where the input applies it"
    );
    assert!(sync(&Endpoint::new_memory("synced_in", 1), &file("off"), false).is_none());
    let temporary = endpoint(serde_json::json!({"postgres_cdc": {
        "url": "postgres://localhost/db", "publication": "p", "slot_name": "s",
        "temporary_slot": true
    }}));
    assert!(!input_saves_position(&temporary, false, 0));
}

#[test]
fn guarantees_order_and_parse_as_documented() {
    assert!(DeliveryGuarantee::AtMostOnce < DeliveryGuarantee::AtLeastOnce);
    assert!(DeliveryGuarantee::AtLeastOnce < DeliveryGuarantee::EffectivelyOnce);
    let parsed: RouteOptions =
        serde_json::from_str(r#"{"required_delivery": "effectively_once"}"#).unwrap();
    assert_eq!(
        parsed.required_delivery,
        Some(DeliveryGuarantee::EffectivelyOnce)
    );
    assert_eq!(DeliveryGuarantee::AtLeastOnce.to_string(), "at-least-once");

    let route: Route = serde_json::from_str(
        r#"{"required_delivery": "effectively_once",
                "input": {"memory": {"topic": "a"}}, "output": {"memory": {"topic": "b"}}}"#,
    )
    .unwrap();
    assert_eq!(
        route.options.required_delivery,
        Some(DeliveryGuarantee::EffectivelyOnce)
    );
}

#[cfg(feature = "dedup")]
#[test]
fn deduplicating_a_minted_message_id_is_warned_about() {
    let dedup = |key: Option<&str>| {
        Middleware::Deduplication(crate::models::DeduplicationMiddleware {
            store: Some("sled:///tmp/unused".to_string()),
            sled_path: None,
            ttl_seconds: 60,
            key: key.map(str::to_string),
            replay_response: false,
        })
    };
    let file_with = |key| Endpoint {
        middlewares: vec![dedup(key)],
        ..Endpoint::new(EndpointType::File(crate::models::FileConfig::new(
            "/tmp/orders.jsonl",
        )))
    };
    let warns = |input: Endpoint| {
        Route::new(input, Endpoint::new_memory("delivery_out", 1))
            .check("dedup", None)
            .unwrap()
            .iter()
            .any(|w| w.contains("mints fresh"))
    };
    assert!(warns(file_with(None)));
    assert!(!warns(file_with(Some("${payload:id}"))));

    // `consume` unset is `capture_all`, which mints an id like the explicit modes.
    #[cfg(feature = "mongodb")]
    {
        use crate::models::{MongoConsume, MongoDbConfig};
        let mongo = |consume| Endpoint {
            middlewares: vec![dedup(None)],
            ..Endpoint::new(EndpointType::MongoDb(MongoDbConfig {
                collection: Some("orders".to_string()),
                consume,
                ..MongoDbConfig::new("mongodb://localhost:27017", "shop")
            }))
        };
        assert!(warns(mongo(None)));
        assert!(warns(mongo(Some(MongoConsume::Snapshot))));
        assert!(!warns(mongo(Some(MongoConsume::Consumer))));
    }
}

/// The object-store sink reports the mechanism it derived, so `name_by: auto` has to be
/// resolved against the route's input rather than read off the config.
#[cfg(feature = "object-store")]
#[test]
fn only_write_time_object_stores_behind_a_replaying_input_skip_fsync() {
    let endpoint =
        |value: serde_json::Value| -> Endpoint { serde_json::from_value(value).unwrap() };
    let replaying = endpoint(serde_json::json!({"file": {"path": "/tmp/mqb-in.jsonl"}}));
    let broker = Endpoint::new_memory("fsync_broker", 1);
    let bucket = |extra: serde_json::Value| {
        let mut config = serde_json::json!({"url": "file:///tmp/mqb-fsync/"});
        config
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        endpoint(serde_json::json!({ "object_store": config }))
    };
    let fsync_of = |output: &Endpoint| match &output.endpoint_type {
        EndpointType::ObjectStore(config) => config.fsync,
        other => panic!("not an object-store sink: {other:?}"),
    };
    let relax = |input: &Endpoint, output: &Endpoint| {
        relax_object_store_fsync("fsync", input, output, false, false)
    };
    let off = Some(crate::models::ObjectStoreFsync::Off);

    let write_time = bucket(serde_json::json!({"name_by": "write_time"}));
    assert_eq!(fsync_of(&relax(&replaying, &write_time).unwrap()), off);
    assert_eq!(
        fsync_of(&relax(&replaying, &bucket(serde_json::json!({}))).unwrap()),
        off
    );
    assert!(
        relax(&broker, &write_time).is_none(),
        "a broker input keeps fsync"
    );
    let remote = endpoint(
        serde_json::json!({"object_store": {"url": "s3://b/p/", "name_by": "write_time"}}),
    );
    assert!(
        relax(&replaying, &remote).is_none(),
        "only the local store syncs"
    );
    let source_position = bucket(serde_json::json!({"name_by": "source_position"}));
    assert!(relax(&replaying, &source_position).is_none());
    let batch = bucket(serde_json::json!({"name_by": "write_time", "fsync": "batch"}));
    assert!(
        relax(&replaying, &batch).is_none(),
        "an explicit choice is kept"
    );
    let fanout = Endpoint::new(EndpointType::Fanout(vec![broker.clone(), write_time]));
    match relax(&replaying, &fanout).map(|o| o.endpoint_type) {
        Some(EndpointType::Fanout(legs)) => assert_eq!(fsync_of(&legs[1]), off),
        other => panic!("{other:?}"),
    }
}

#[cfg(feature = "object-store")]
#[test]
fn auto_named_object_store_reports_the_mechanism_its_input_earns() {
    fn route_from(input: Endpoint) -> Route {
        Route::new(
            input,
            Endpoint::new(EndpointType::ObjectStore(
                crate::models::ObjectStoreConfig {
                    url: "s3://bucket/data".to_string(),
                    ..Default::default()
                },
            )),
        )
    }

    let replayable = route_from(Endpoint::new(EndpointType::File(
        crate::models::FileConfig::new("/tmp/orders.csv"),
    )));
    assert_eq!(
        replayable.inferred_idempotency_mechanism(&replayable.output),
        Some("object names carrying the source range")
    );

    // Memory carries no replay position, so `auto` falls back and claims nothing.
    let positionless = route_from(Endpoint::new_memory("delivery_in", 1));
    assert_eq!(
        positionless.inferred_idempotency_mechanism(&positionless.output),
        None
    );

    let filtered = route_from(Endpoint {
        middlewares: vec![Middleware::Filter("amount > 100".into())],
        ..Endpoint::new(EndpointType::File(crate::models::FileConfig::new(
            "/tmp/orders.csv",
        )))
    });
    let (relaxed, _) = relax_object_naming(
        "delivery",
        filtered.source_has_position(),
        &filtered.input,
        &filtered.output,
    )
    .unwrap()
    .expect("filter relaxes object naming");
    assert_eq!(filtered.inferred_idempotency_mechanism(&relaxed), None);
}

/// A `ref` may name another `ref`. Resolving only the first hop made a chained input look
/// positionless, which silently demoted `name_by: auto` to `write_time` — the sink stopped
/// recognising a replay rather than failing where anyone would notice.
#[test]
fn a_chained_ref_input_resolves_to_the_endpoint_at_the_end_of_it() {
    fn route_with_input(name: &str) -> Route {
        Route::new(
            Endpoint::new(EndpointType::Ref(name.to_string())),
            Endpoint::new_memory("chain_out", 1),
        )
    }

    register_endpoint(
        "chain-file",
        Endpoint::new(EndpointType::File(crate::models::FileConfig::new(
            "/tmp/chain.csv",
        ))),
    );
    register_endpoint(
        "chain-middle",
        Endpoint::new(EndpointType::Ref("chain-file".to_string())),
    );
    register_endpoint(
        "chain-outer",
        Endpoint::new(EndpointType::Ref("chain-middle".to_string())),
    );
    assert!(route_with_input("chain-outer").source_has_position());

    // Unresolvable chains keep the old answer: no position, so `auto` falls back.
    assert!(!route_with_input("chain-missing").source_has_position());
    register_endpoint(
        "chain-loop",
        Endpoint::new(EndpointType::Ref("chain-loop".to_string())),
    );
    assert!(!route_with_input("chain-loop").source_has_position());

    // A chain ending somewhere positionless still reports none.
    register_endpoint("chain-memory", Endpoint::new_memory("chain_in", 1));
    register_endpoint(
        "chain-to-memory",
        Endpoint::new(EndpointType::Ref("chain-memory".to_string())),
    );
    assert!(!route_with_input("chain-to-memory").source_has_position());
}

#[test]
fn test_route_check_rejects_zero_execution_options() {
    let route = Route::new(
        Endpoint::new_memory("zero_in", 10),
        Endpoint::new_memory("zero_out", 10),
    )
    .with_options(RouteOptions {
        concurrency: 0,
        batch_size: 1,
        commit_concurrency_limit: 1,
        ..Default::default()
    });

    let err = route.check("zero_options", None).unwrap_err().to_string();
    assert!(err.contains("concurrency must be at least 1"));
}

#[test]
fn test_route_check_warns_when_buffered_writes_are_concurrent() {
    let suffix = fast_uuid_v7::gen_id_str();
    let buffered_name = format!("buffer_warning_leaf_{suffix}");
    register_endpoint(
        &buffered_name,
        Endpoint::new_memory("buffer_warning_out", 10).add_middleware(Middleware::Buffer(
            crate::models::BufferMiddleware {
                max_messages: 100,
                max_delay_ms: 10,
            },
        )),
    );
    let output = Endpoint::new(EndpointType::Fanout(vec![Endpoint::new(
        EndpointType::Ref(buffered_name),
    )]));
    let route =
        Route::new(Endpoint::new_memory("buffer_warning_in", 10), output).with_concurrency(4);

    let warnings = route.check("buffer_warning", None).unwrap();
    assert!(warnings.iter().any(|warning| {
        warning.contains("concurrent destination writes") && warning.contains("concurrency: 1")
    }));
}

#[test]
fn buffer_detection_stops_at_reference_cycles() {
    let suffix = fast_uuid_v7::gen_id_str();
    let first = format!("buffer_cycle_first_{suffix}");
    let second = format!("buffer_cycle_second_{suffix}");
    register_endpoint(&first, Endpoint::new(EndpointType::Ref(second.clone())));
    register_endpoint(&second, Endpoint::new(EndpointType::Ref(first.clone())));

    assert!(!endpoint_tree_has_buffer(
        &Endpoint::new(EndpointType::Ref(first)),
        &mut HashSet::new(),
    ));
}

#[test]
fn test_random_panic_requires_fault_injection_opt_in() {
    let fault_config = RandomPanicMiddleware {
        mode: FaultMode::Timeout,
        enabled: true,
        ..Default::default()
    };
    let input = Endpoint::new_memory("fault_policy_in", 10)
        .add_middleware(Middleware::RandomPanic(fault_config));
    let output = Endpoint::new_memory("fault_policy_out", 10);
    let route = Route::new(input, output);

    let err = route.check("fault_policy", None).unwrap_err().to_string();
    assert!(err.contains("allow_fault_injection"));
    assert!(
        route
            .with_fault_injection(true)
            .check("fault_policy", None)
            .is_ok()
    );

    let agent = serde_json::from_value(serde_json::json!({ "llm_agent": {
        "model": "m",
        "tools": [{ "name": "t", "endpoint": {
            "middlewares": [{ "random_panic": { "mode": "timeout", "enabled": true } }],
            "memory": { "topic": "fault_policy_tool" }
        } }]
    } }));
    let route = Route::new(Endpoint::new_memory("fault_policy_in", 10), agent.unwrap());
    let err = route.check("fault_policy", None).unwrap_err().to_string();
    assert!(err.contains("allow_fault_injection"), "{err}");
}

/// `retry` doesn't wait for a failed handler and `memory` redelivers at once, so without a
/// pause the route would spin.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_handler_behind_retry_is_redelivered_with_growing_pauses() {
    for concurrency in [1, 4] {
        let (attempt, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let name = format!("nack_pause_{concurrency}");
        let output = Endpoint::new_memory(&format!("{name}_out"), 10)
            .add_middleware(Middleware::Retry(Default::default()));
        let route = Route::new(Endpoint::new_memory(&format!("{name}_in"), 10), output)
            .with_concurrency(concurrency)
            .with_handler(move |_: crate::CanonicalMessage| {
                let _ = attempt.send(std::time::Instant::now());
                async { Err(HandlerError::Retryable(anyhow::anyhow!("not yet"))) }
            });
        let input = route.input.channel().unwrap();
        let handle = route.run(&name).await.unwrap();
        input.send_message("x".into()).await.unwrap();
        let mut times = Vec::new();
        for _ in 0..concurrency + 6 {
            let next = tokio::time::timeout(Duration::from_secs(10), attempts.recv()).await;
            times.push(next.expect("no further attempt").unwrap());
        }
        handle.stop().await;
        handle.join().await.unwrap();
        // At most `concurrency` pauses overlap, so the one doubled five times is over by now.
        let elapsed = times[concurrency + 5] - times[0];
        assert!(
            elapsed >= Duration::from_millis(10 << 5),
            "{elapsed:?} at concurrency {concurrency}"
        );
    }
}

#[tokio::test]
async fn a_route_runs_parts_made_in_code_and_connects_again_after_a_failure() {
    use crate::endpoints::memory::{MemoryConsumer, MemoryPublisher};
    for concurrency in [1, 4] {
        let topic = |end| format!("finished_parts_{concurrency}_{end}");
        let (input, output) = (topic("in"), topic("out"));
        let (from, to) = (input.clone(), output.clone());
        let connects = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connects);
        let options = RouteOptions::default()
            .with_concurrency(concurrency)
            .with_reconnect_interval_ms(10);
        let handle = crate::route::run_with_connect("finished_parts", &options, move || {
            let attempt = counted.fetch_add(1, Ordering::SeqCst);
            assert_ne!(attempt, 1, "a panic before the future exists");
            let (from, to) = (from.clone(), to.clone());
            async move {
                anyhow::ensure!(attempt != 0, "connection refused");
                let consumer: Box<dyn MessageConsumer> =
                    Box::new(MemoryConsumer::new_local(&from, 10));
                let publisher: Arc<dyn MessagePublisher> =
                    Arc::new(MemoryPublisher::new_local(&to, 10));
                Ok((consumer, publisher))
            }
        })
        .await
        .unwrap();
        crate::get_or_create_channel(&MemoryConfig::new(input, Some(10)))
            .send_message("x".into())
            .await
            .unwrap();
        let mut sink = MemoryConsumer::new_local(&output, 10);
        let received = tokio::time::timeout(Duration::from_secs(5), sink.receive_batch(1));
        let received = received.await.expect("nothing arrived").unwrap();
        assert_eq!(received.messages[0].get_payload_str(), "x");
        assert_eq!(connects.load(Ordering::SeqCst), 3);
        handle.stop().await;
        handle.join().await.unwrap();
    }
}

type Parts = (Box<dyn MessageConsumer>, Arc<dyn MessagePublisher>);

#[tokio::test(start_paused = true)]
async fn a_hanging_connection_ends_with_a_failed_start() {
    let (running, mut stopped) = tokio::sync::mpsc::channel::<()>(1);
    let connect = move || {
        let running = running.clone();
        async move {
            let _running = running;
            std::future::pending::<anyhow::Result<Parts>>().await
        }
    };
    let options = RouteOptions::default();
    assert!(
        crate::route::run_with_connect("hanging_start", &options, connect)
            .await
            .is_err()
    );
    let stopped = tokio::time::timeout(Duration::from_secs(1), stopped.recv()).await;
    assert_eq!(stopped, Ok(None), "the connection is still running");
}

#[tokio::test(start_paused = true)]
async fn a_route_is_not_healthy_while_its_reconnect_hangs() {
    struct Broken;
    #[async_trait::async_trait]
    impl MessageConsumer for Broken {
        async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
            Err(ConsumerError::Connection(anyhow::anyhow!("lost")))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
    let connects = AtomicUsize::new(0);
    let connect = move || {
        let first = connects.fetch_add(1, Ordering::SeqCst) == 0;
        async move {
            if !first {
                std::future::pending::<()>().await;
            }
            let publisher = crate::endpoints::memory::MemoryPublisher::new_local("unused", 1);
            let parts: Parts = (Box::new(Broken), Arc::new(publisher));
            Ok(parts)
        }
    };
    let options = RouteOptions::default();
    let handle = crate::route::run_with_connect("hanging_reconnect", &options, connect)
        .await
        .unwrap();
    tokio::time::sleep(STABLE_RUN * 2).await;
    let status = handle.status();
    assert!(!status.healthy, "{status:?}");
    assert!(status.error.unwrap().contains("lost"));
    let stopped = tokio::time::timeout(Duration::from_secs(5), async move {
        handle.stop().await;
        handle.join().await
    })
    .await;
    assert!(stopped.is_ok(), "stop waits for the hanging reconnect");
}

#[tokio::test]
async fn run_until_err_checks_the_options() {
    let mut route = Route::new(
        Endpoint::new_memory("unchecked_in", 1),
        Endpoint::new_memory("unchecked_out", 1),
    );
    route.options.concurrency = 0;
    let error = route.run_until_err("unchecked", None, None).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("concurrency must be at least 1"), "{error}");
}

#[tokio::test]
async fn options_without_a_configuration_refuse_a_required_delivery() {
    let options = RouteOptions::default().with_required_delivery(DeliveryGuarantee::AtLeastOnce);
    let connect = || async { Err(anyhow::anyhow!("must not connect")) };
    let error = crate::route::run_with_connect("finished_parts", &options, connect)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("required_delivery"), "{error}");
}

#[test]
fn random_panic_in_a_lookup_or_response_stream_needs_the_opt_in() {
    let faulty = serde_json::json!({
        "middlewares": [{ "random_panic": { "mode": "timeout", "enabled": true } }],
        "memory": { "topic": "fault_policy_nested" }
    });
    for output in [
        serde_json::json!({ "null": null, "middlewares": [{ "lookup": { "from": faulty } }] }),
        serde_json::json!({ "null": null, "middlewares": [
            { "lookup": { "entries": [{ "from": faulty, "into": "x" }] } }
        ] }),
        serde_json::json!({ "http": { "url": "http://localhost", "stream_response_to": faulty } }),
        serde_json::json!({ "llm_agent": { "model": "m",
            "tools": [{ "name": "t", "endpoint": faulty }] } }),
    ] {
        let endpoint: Endpoint = serde_json::from_value(output.clone()).unwrap();
        let mut visited = HashSet::new();
        let checked = super::checks::check_fault_middleware_allowed(
            &endpoint,
            "r",
            "output",
            0,
            &mut visited,
        );
        let err = checked.expect_err(&output.to_string()).to_string();
        assert!(err.contains("allow_fault_injection"), "{err}");
    }
}

#[derive(Debug, Default)]
struct CommitObservation {
    completed: Mutex<Vec<u64>>,
    active: std::sync::atomic::AtomicUsize,
    max_active: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
struct CommitTrackingMiddlewareFactory {
    observation: Arc<CommitObservation>,
    // Drives the wrapped consumer's `commit_requires_order()`, letting one
    // factory exercise both the ordered (sequencer) and unordered (semaphore)
    // commit paths.
    requires_order: bool,
}

#[derive(Debug)]
struct ReorderingPublisherMiddlewareFactory;

struct CommitTrackingConsumer {
    inner: Box<dyn MessageConsumer>,
    observation: Arc<CommitObservation>,
    requires_order: bool,
}

struct ReorderingPublisher {
    inner: Box<dyn MessagePublisher>,
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for CommitTrackingMiddlewareFactory {
    async fn apply_consumer(
        &self,
        consumer: Box<dyn MessageConsumer>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        Ok(Box::new(CommitTrackingConsumer {
            inner: consumer,
            observation: Arc::clone(&self.observation),
            requires_order: self.requires_order,
        }))
    }
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for ReorderingPublisherMiddlewareFactory {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(ReorderingPublisher { inner: publisher }))
    }
}

#[async_trait::async_trait]
impl MessageConsumer for CommitTrackingConsumer {
    fn commit_requires_order(&self) -> bool {
        self.requires_order
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut batch = self.inner.receive_batch(max_messages).await?;
        let seq = batch
            .messages
            .first()
            .and_then(|message| message.get_payload_str().parse::<u64>().ok())
            .expect("tracking test expects numeric payloads");
        let original_commit = batch.commit;
        let observation = Arc::clone(&self.observation);
        batch.commit = Box::new(move |dispositions| {
            let observation = Arc::clone(&observation);
            Box::pin(async move {
                let active_now = observation.active.fetch_add(1, Ordering::SeqCst) + 1;
                observation
                    .max_active
                    .fetch_max(active_now, Ordering::SeqCst);

                tokio::time::sleep(Duration::from_millis(20)).await;
                let result = original_commit(dispositions).await;
                observation.completed.lock().unwrap().push(seq);
                observation.active.fetch_sub(1, Ordering::SeqCst);
                result
            })
        });
        Ok(batch)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl MessagePublisher for ReorderingPublisher {
    async fn send_batch(
        &self,
        messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let seq = messages
            .first()
            .and_then(|message| {
                let payload = message.get_payload_str();
                payload.parse::<u64>().ok().or_else(|| {
                    serde_json::from_str::<serde_json::Value>(&payload).ok()?["seq"].as_u64()
                })
            })
            .expect("tracking test expects numeric payloads or a `seq` field");
        let delay_ms = 10 * (6u64.saturating_sub(seq.min(6)));
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        self.inner.send_batch(messages).await
    }

    async fn send(&self, msg: crate::CanonicalMessage) -> Result<Sent, PublisherError> {
        self.inner.send(msg).await
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.inner.flush().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

async fn assert_route_commits_are_ordered_and_non_overlapping(concurrency: usize) {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let tracking_name = format!("track_commit_{}", unique_id);
    let reorder_name = format!("reorder_publish_{}", unique_id);
    let in_topic = format!("ordered_commit_in_{}", unique_id);
    let observation = Arc::new(CommitObservation::default());

    register_middleware_factory(
        &tracking_name,
        Arc::new(CommitTrackingMiddlewareFactory {
            observation: Arc::clone(&observation),
            requires_order: true,
        }),
    )
    .unwrap();
    register_middleware_factory(
        &reorder_name,
        Arc::new(ReorderingPublisherMiddlewareFactory),
    )
    .unwrap();

    let input = Endpoint::new_memory(&in_topic, 32).add_middleware(Middleware::Custom {
        name: tracking_name,
        config: serde_json::Value::Null,
    });
    let output = Endpoint::new(EndpointType::Null).add_middleware(Middleware::Custom {
        name: reorder_name,
        config: serde_json::Value::Null,
    });

    let route = Route::new(input.clone(), output)
        .with_concurrency(concurrency)
        .with_batch_size(1)
        .with_commit_concurrency_limit(1);

    let input_channel = input.channel().unwrap();
    let messages = (0..6)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();
    input_channel.close();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        route.run_until_err("ordered_commit_regression", None, None),
    )
    .await
    .expect("Route should not hang while draining finite input")
    .expect("Route should complete without commit errors");
    assert_eq!(
        *observation.completed.lock().unwrap(),
        vec![0, 1, 2, 3, 4, 5],
        "Commit execution must follow receive order",
    );
    assert_eq!(
        observation.max_active.load(Ordering::SeqCst),
        1,
        "Broker-facing commit functions must never overlap",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_sequential_route_commits_are_ordered_and_non_overlapping() {
    assert_route_commits_are_ordered_and_non_overlapping(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrent_route_commits_are_ordered_and_non_overlapping() {
    assert_route_commits_are_ordered_and_non_overlapping(4).await;
}

/// Counts the batches read from an ordered source and holds every commit until released.
#[derive(Debug)]
struct StalledCommitFactory {
    read: Arc<std::sync::atomic::AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

struct StalledCommitConsumer {
    inner: Box<dyn MessageConsumer>,
    read: Arc<std::sync::atomic::AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for StalledCommitFactory {
    async fn apply_consumer(
        &self,
        consumer: Box<dyn MessageConsumer>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        Ok(Box::new(StalledCommitConsumer {
            inner: consumer,
            read: Arc::clone(&self.read),
            release: Arc::clone(&self.release),
        }))
    }
}

#[async_trait::async_trait]
impl MessageConsumer for StalledCommitConsumer {
    fn commit_requires_order(&self) -> bool {
        true
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut batch = self.inner.receive_batch(max_messages).await?;
        if batch.messages.is_empty() {
            return Ok(batch);
        }
        self.read.fetch_add(1, Ordering::SeqCst);
        let original_commit = batch.commit;
        let release = Arc::clone(&self.release);
        batch.commit = Box::new(move |dispositions| {
            Box::pin(async move {
                let _released = release.acquire().await;
                original_commit(dispositions).await
            })
        });
        Ok(batch)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// While one ordered commit stalls, the runner stops reading instead of piling up
/// commit tasks. `allowed` is `commit_concurrency_limit` plus the batches in the runner.
async fn assert_stalled_ordered_commit_stops_reads(concurrency: usize, allowed: usize) {
    const TOTAL: usize = 60;
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let name = format!("stalled_commit_{unique_id}");
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    register_middleware_factory(
        &name,
        Arc::new(StalledCommitFactory {
            read: Arc::clone(&read),
            release: Arc::clone(&release),
        }),
    )
    .unwrap();

    let input = Endpoint::new_memory(&format!("stalled_in_{unique_id}"), TOTAL).add_middleware(
        Middleware::Custom {
            name,
            config: serde_json::Value::Null,
        },
    );
    let route = Route::new(input.clone(), Endpoint::new(EndpointType::Null))
        .with_concurrency(concurrency)
        .with_batch_size(1)
        .with_commit_concurrency_limit(1);
    let input_channel = input.channel().unwrap();
    let messages = (0..TOTAL)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();
    input_channel.close();

    let running = tokio::spawn(async move {
        route
            .run_until_err("stalled_ordered_commit", None, None)
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stalled_at = read.load(Ordering::SeqCst);
    assert!(
        (1..=allowed).contains(&stalled_at),
        "read {stalled_at} batches while the first commit was stalled, allowed {allowed}"
    );

    release.add_permits(TOTAL);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the route must finish once commits run again")
        .unwrap()
        .unwrap();
    assert_eq!(read.load(Ordering::SeqCst), TOTAL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_ordered_commit_stops_the_sequential_runner_reading() {
    assert_stalled_ordered_commit_stops_reads(1, 3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_ordered_commit_stops_the_concurrent_runner_reading() {
    assert_stalled_ordered_commit_stops_reads(4, 10).await;
}

#[derive(Debug)]
struct PanicOnFirstBatchFactory;

struct PanicOnFirstBatch(Box<dyn MessagePublisher>);

#[async_trait::async_trait]
impl CustomMiddlewareFactory for PanicOnFirstBatchFactory {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(PanicOnFirstBatch(publisher)))
    }
}

#[async_trait::async_trait]
impl MessagePublisher for PanicOnFirstBatch {
    async fn send_batch(
        &self,
        messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if messages[0].get_payload_str() == "0" {
            // Long enough for later batches to queue their commits behind this one.
            tokio::time::sleep(Duration::from_millis(100)).await;
            panic!("injected worker panic");
        }
        self.0.send_batch(messages).await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The panicked worker's batch leaves a gap in the commit sequence; the commits queued
/// behind it must fail instead of holding the route open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panicked_worker_fails_the_route_instead_of_blocking_ordered_commits() {
    assert_panicked_send_fails_the_route(4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicked_send_fails_the_sequential_route_instead_of_blocking_ordered_commits() {
    assert_panicked_send_fails_the_route(1).await;
}

async fn assert_panicked_send_fails_the_route(concurrency: usize) {
    const TOTAL: usize = 20;
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let ordered = format!("panic_ordered_{unique_id}");
    let panicking = format!("panic_publisher_{unique_id}");
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    register_middleware_factory(
        &ordered,
        Arc::new(StalledCommitFactory {
            read: Arc::clone(&read),
            release: Arc::new(tokio::sync::Semaphore::new(TOTAL)),
        }),
    )
    .unwrap();
    register_middleware_factory(&panicking, Arc::new(PanicOnFirstBatchFactory)).unwrap();

    let custom = |name| Middleware::Custom {
        name,
        config: serde_json::Value::Null,
    };
    let input = Endpoint::new_memory(&format!("panic_in_{unique_id}"), TOTAL)
        .add_middleware(custom(ordered));
    let output = Endpoint::new(EndpointType::Null).add_middleware(custom(panicking));
    let route = Route::new(input.clone(), output)
        .with_concurrency(concurrency)
        .with_batch_size(1);
    let input_channel = input.channel().unwrap();
    let messages = (0..TOTAL)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();
    input_channel.close();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        route.run_until_err("panicked_worker", None, None),
    )
    .await
    .expect("a worker panic must not leave the route waiting on its commit");
    assert!(result.is_err(), "a panicked worker is not a completion");
}

/// Refuses the first `refuse` batches, each held by its own worker, then panics once.
#[derive(Debug)]
struct RefuseThenPanicFactory {
    refuse: usize,
    all_held: Arc<tokio::sync::Barrier>,
    panicked: Arc<tokio::sync::Semaphore>,
}

struct RefuseThenPanic {
    inner: Box<dyn MessagePublisher>,
    refuse: usize,
    all_held: Arc<tokio::sync::Barrier>,
    panicked: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for RefuseThenPanicFactory {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(RefuseThenPanic {
            inner: publisher,
            refuse: self.refuse,
            all_held: Arc::clone(&self.all_held),
            panicked: Arc::clone(&self.panicked),
        }))
    }
}

#[async_trait::async_trait]
impl MessagePublisher for RefuseThenPanic {
    async fn send_batch(
        &self,
        mut messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let id: usize = messages[0].get_payload_str().parse().unwrap();
        if id < self.refuse {
            // A redelivered batch comes back alone.
            if self.panicked.available_permits() == 0 {
                self.all_held.wait().await;
            }
            let refused = PublisherError::NonRetryable(anyhow::anyhow!("refused"));
            return Ok(SentBatch::Partial {
                responses: None,
                failed: vec![(messages.remove(0), refused)],
            });
        }
        if id == self.refuse && self.panicked.available_permits() == 0 {
            self.panicked.add_permits(1);
            panic!("injected worker panic");
        }
        self.inner.send_batch(messages).await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The sequencer commits a batch although the worker that sent it panicked on a later one, so
/// the messages dropped in it must still be counted. A batch whose commit came too late for
/// the sequencer is back in the source instead.
async fn assert_drops_are_counted_when_a_later_send_panics(concurrency: usize) {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let stalled = format!("counted_stalled_{unique_id}");
    let panicking = format!("counted_panicking_{unique_id}");
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let panicked = Arc::new(tokio::sync::Semaphore::new(0));
    register_middleware_factory(
        &stalled,
        Arc::new(StalledCommitFactory {
            read: Arc::default(),
            release: Arc::clone(&release),
        }),
    )
    .unwrap();
    register_middleware_factory(
        &panicking,
        Arc::new(RefuseThenPanicFactory {
            refuse: concurrency,
            all_held: Arc::new(tokio::sync::Barrier::new(concurrency)),
            panicked: Arc::clone(&panicked),
        }),
    )
    .unwrap();
    let custom = |name| Middleware::Custom {
        name,
        config: serde_json::Value::Null,
    };
    let input = Endpoint::new_memory(&format!("counted_in_{unique_id}"), 10)
        .add_middleware(custom(stalled));
    let output = Endpoint::new(EndpointType::Null).add_middleware(custom(panicking));
    let input_channel = input.channel().unwrap();
    let messages = (0..=concurrency)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();

    let handle = Route::new(input, output)
        .with_concurrency(concurrency)
        .with_batch_size(1)
        .with_reconnect_interval_ms(5)
        .with_exit_on_empty(true)
        .run("drops_counted_after_panic")
        .await
        .unwrap();
    let _ = panicked.acquire().await.unwrap();
    // Commits stay open until the panic has unwound its worker.
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.add_permits(100);
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the route ends");
    let mut returned = 0;
    // The commits of the panicked worker run on their own, so their count may come later.
    let accounted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            returned += input_channel
                .drain_messages()
                .iter()
                .filter(|m| m.get_payload_str().parse::<usize>().unwrap() < concurrency)
                .count() as u64;
            if handle.dropped().total + returned >= concurrency as u64 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let counted = handle.dropped().total;
    assert!(
        accounted.is_ok() && counted + returned == concurrency as u64,
        "{counted} counted and {returned} returned of {concurrency}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sequential_runner_counts_drops_when_a_later_send_panics() {
    assert_drops_are_counted_when_a_later_send_panics(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_concurrent_runner_counts_drops_when_a_later_send_panics() {
    assert_drops_are_counted_when_a_later_send_panics(3).await;
}

/// Counts reads and records each committed payload with its disposition.
#[derive(Debug)]
struct ReadAheadProbe {
    read: AtomicUsize,
    committed: Mutex<Vec<(String, bool)>>,
    sent: Mutex<Vec<String>>,
    /// One permit per send; the send of payload `fail_on` returns a retryable error.
    gate: tokio::sync::Semaphore,
    fail_on: Option<&'static str>,
    /// The commit of this payload fails once `commit_release` is notified.
    fail_commit_on: Option<&'static str>,
    commit_release: tokio::sync::Notify,
}

impl ReadAheadProbe {
    fn new(fail_on: Option<&'static str>) -> Arc<Self> {
        Self::failing(fail_on, None)
    }

    fn failing(fail_on: Option<&'static str>, fail_commit_on: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            read: AtomicUsize::new(0),
            committed: Mutex::default(),
            sent: Mutex::default(),
            gate: tokio::sync::Semaphore::new(0),
            fail_on,
            fail_commit_on,
            commit_release: tokio::sync::Notify::new(),
        })
    }
}

#[derive(Debug)]
struct ReadAheadProbeFactory(Arc<ReadAheadProbe>);

struct ProbedConsumer(Box<dyn MessageConsumer>, Arc<ReadAheadProbe>);
struct ProbedPublisher(Box<dyn MessagePublisher>, Arc<ReadAheadProbe>);

#[async_trait::async_trait]
impl CustomMiddlewareFactory for ReadAheadProbeFactory {
    async fn apply_consumer(
        &self,
        consumer: Box<dyn MessageConsumer>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        Ok(Box::new(ProbedConsumer(consumer, Arc::clone(&self.0))))
    }

    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(ProbedPublisher(publisher, Arc::clone(&self.0))))
    }
}

#[async_trait::async_trait]
impl MessageConsumer for ProbedConsumer {
    fn commit_requires_order(&self) -> bool {
        self.0.commit_requires_order()
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut batch = self.0.receive_batch(max_messages).await?;
        if batch.messages.is_empty() {
            return Ok(batch);
        }
        self.1.read.fetch_add(1, Ordering::SeqCst);
        let payloads: Vec<String> = batch
            .messages
            .iter()
            .map(|m| m.get_payload_str().to_string())
            .collect();
        let probe = Arc::clone(&self.1);
        let inner = batch.commit;
        batch.commit = Box::new(move |dispositions: Vec<MessageDisposition>| {
            let fails = payloads
                .iter()
                .any(|p| probe.fail_commit_on == Some(p.as_str()));
            let mut committed = probe.committed.lock().unwrap();
            for (payload, disposition) in payloads.into_iter().zip(&dispositions) {
                let acked = !matches!(disposition, MessageDisposition::Nack);
                committed.push((payload, acked));
            }
            drop(committed);
            if fails {
                let probe = Arc::clone(&probe);
                return Box::pin(async move {
                    probe.commit_release.notified().await;
                    Err(anyhow::anyhow!("injected commit failure"))
                });
            }
            inner(dispositions)
        });
        Ok(batch)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl MessagePublisher for ProbedPublisher {
    async fn send_batch(
        &self,
        messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        self.1.gate.acquire().await.unwrap().forget();
        let payload = messages[0].get_payload_str().to_string();
        if self.1.fail_on == Some(payload.as_str()) {
            return Err(PublisherError::Retryable(anyhow::anyhow!("injected")));
        }
        self.1.sent.lock().unwrap().push(payload);
        self.0.send_batch(messages).await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Runs a route over `total` single-message batches with a probe on both ends.
fn probed_route(
    probe: &Arc<ReadAheadProbe>,
    total: usize,
    concurrency: usize,
) -> (Route, tokio::task::JoinHandle<()>) {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let name = format!("read_ahead_probe_{unique_id}");
    register_middleware_factory(&name, Arc::new(ReadAheadProbeFactory(Arc::clone(probe)))).unwrap();
    let custom = || Middleware::Custom {
        name: name.clone(),
        config: serde_json::Value::Null,
    };
    let input =
        Endpoint::new_memory(&format!("read_ahead_in_{unique_id}"), total).add_middleware(custom());
    let output = Endpoint::new(EndpointType::Null).add_middleware(custom());
    let route = Route::new(input.clone(), output)
        .with_concurrency(concurrency)
        .with_batch_size(1);
    let fill = tokio::spawn(async move {
        let channel = input.channel().unwrap();
        let messages = (0..total).map(|seq| CanonicalMessage::from(seq.to_string()));
        channel.fill_messages(messages.collect()).await.unwrap();
        channel.close();
    });
    (route, fill)
}

async fn wait_for_reads(probe: &ReadAheadProbe, reads: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while probe.read.load(Ordering::SeqCst) < reads {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runner should read ahead while a send is pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sequential_runner_reads_one_batch_ahead_and_sends_in_order() {
    const TOTAL: usize = 10;
    let probe = ReadAheadProbe::new(None);
    let (route, fill) = probed_route(&probe, TOTAL, 1);
    fill.await.unwrap();
    let running = tokio::spawn(async move { route.run_until_err("read_ahead", None, None).await });

    wait_for_reads(&probe, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        probe.read.load(Ordering::SeqCst),
        2,
        "one batch ahead, no more"
    );

    probe.gate.add_permits(TOTAL);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let expected: Vec<String> = (0..TOTAL).map(|seq| seq.to_string()).collect();
    assert_eq!(*probe.sent.lock().unwrap(), expected);
    let committed = probe.committed.lock().unwrap();
    assert!(committed.iter().all(|(_, acked)| *acked), "{committed:?}");
    assert_eq!(committed.len(), TOTAL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_send_returns_the_batch_read_ahead_unsent() {
    let probe = ReadAheadProbe::new(Some("0"));
    let (route, fill) = probed_route(&probe, 4, 1);
    fill.await.unwrap();
    let running =
        tokio::spawn(async move { route.run_until_err("read_ahead_fail", None, None).await });

    wait_for_reads(&probe, 2).await;
    probe.gate.add_permits(4);
    let result = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err(), "a failed send ends the route");
    assert!(probe.sent.lock().unwrap().is_empty());
    assert_eq!(
        *probe.committed.lock().unwrap(),
        vec![("0".to_string(), false), ("1".to_string(), false)],
    );
}

/// A commit error that arrives while the sequential runner waits for the send ahead ends the
/// route with it; the batch read meanwhile goes back unsent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_error_during_the_send_ahead_returns_the_next_batch_unsent() {
    let probe = ReadAheadProbe::failing(None, Some("0"));
    let (route, fill) = probed_route(&probe, 4, 1);
    fill.await.unwrap();
    let running =
        tokio::spawn(async move { route.run_until_err("commit_fail_ahead", None, None).await });

    // "0" is sent and its commit waits; "1" is being sent; "2" waits for it.
    probe.gate.add_permits(1);
    wait_for_reads(&probe, 3).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    probe.commit_release.notify_one();
    // Send 1 may only finish once this route's commit error is queued.
    #[cfg(feature = "test-utils")]
    tokio::time::timeout(Duration::from_secs(5), async {
        while !crate::support::probe::noted(
            "route.commit_failure_reported",
            "injected commit failure",
        ) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the commit failure is reported");
    #[cfg(not(feature = "test-utils"))]
    tokio::time::sleep(Duration::from_millis(200)).await;
    probe.gate.add_permits(4);
    let result = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    let err = result.expect_err("the commit failure ends the route");
    assert!(
        err.to_string().contains("injected commit failure"),
        "{err:#}"
    );
    assert_eq!(*probe.sent.lock().unwrap(), vec!["0", "1"]);
    let committed = probe.committed.lock().unwrap();
    assert!(
        committed.contains(&("2".to_string(), false)),
        "{committed:?}"
    );
    assert!(!committed.iter().any(|(p, _)| p == "3"), "{committed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_workers_leave_no_batch_unanswered() {
    const TOTAL: usize = 20;
    let probe = ReadAheadProbe::new(Some("0"));
    let (route, fill) = probed_route(&probe, TOTAL, 4);
    fill.await.unwrap();
    probe.gate.add_permits(TOTAL);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        route.run_until_err("workers_gone", None, None),
    )
    .await
    .expect("the route must end once its workers are gone");
    assert!(result.is_err(), "a failed send ends the route");
    let committed = probe.committed.lock().unwrap();
    assert_eq!(
        committed.len(),
        probe.read.load(Ordering::SeqCst),
        "every batch read is committed or nacked: {committed:?}"
    );
}

/// Counts reads that were dropped before they finished.
#[derive(Debug)]
struct CancelCountingFactory(Arc<AtomicUsize>);

struct CancelCountingConsumer(Box<dyn MessageConsumer>, Arc<AtomicUsize>);

struct UnfinishedRead<'a>(&'a AtomicUsize, bool);

impl Drop for UnfinishedRead<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for CancelCountingFactory {
    async fn apply_consumer(
        &self,
        consumer: Box<dyn MessageConsumer>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        Ok(Box::new(CancelCountingConsumer(
            consumer,
            Arc::clone(&self.0),
        )))
    }
}

#[async_trait::async_trait]
impl MessageConsumer for CancelCountingConsumer {
    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut guard = UnfinishedRead(&self.1, false);
        // Slow enough that the previous batch's send finishes first.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let batch = self.0.receive_batch(max_messages).await;
        guard.1 = true;
        batch
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_send_does_not_cancel_the_read_ahead() {
    const TOTAL: usize = 20;
    let cancelled = Arc::new(AtomicUsize::new(0));
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let name = format!("cancel_counting_{unique_id}");
    register_middleware_factory(&name, Arc::new(CancelCountingFactory(cancelled.clone()))).unwrap();
    let input = Endpoint::new_memory(&format!("cancel_counting_in_{unique_id}"), TOTAL)
        .add_middleware(Middleware::Custom {
            name,
            config: serde_json::Value::Null,
        });
    let channel = input.channel().unwrap();
    let messages = (0..TOTAL).map(|seq| CanonicalMessage::from(seq.to_string()));
    channel.fill_messages(messages.collect()).await.unwrap();
    channel.close();
    let route = Route::new(input, Endpoint::new(EndpointType::Null))
        .with_concurrency(1)
        .with_batch_size(1);

    tokio::time::timeout(
        Duration::from_secs(5),
        route.run_until_err("cancel_counting", None, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cancelled.load(Ordering::SeqCst), 0);
}

#[derive(Debug, Default)]
struct PublishObservation {
    /// Batch sequence numbers in the order their `send_batch` completed.
    arrived: Mutex<Vec<u64>>,
    active: std::sync::atomic::AtomicUsize,
    max_active: std::sync::atomic::AtomicUsize,
    /// The batch whose send fails with a retryable error.
    fail_at: Option<u64>,
}

#[derive(Debug)]
struct OrderedPublishMiddlewareFactory {
    observation: Arc<PublishObservation>,
    /// Drives the wrapped publisher's `requires_ordered_publish()`, so one factory
    /// exercises both an order-sensitive sink (file, object_store) and a plain one.
    requires_order: bool,
}

struct OrderedPublishTracker {
    inner: Box<dyn MessagePublisher>,
    observation: Arc<PublishObservation>,
    requires_order: bool,
}

#[async_trait::async_trait]
impl CustomMiddlewareFactory for OrderedPublishMiddlewareFactory {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(OrderedPublishTracker {
            inner: publisher,
            observation: Arc::clone(&self.observation),
            requires_order: self.requires_order,
        }))
    }
}

#[async_trait::async_trait]
impl MessagePublisher for OrderedPublishTracker {
    fn requires_ordered_publish(&self) -> bool {
        self.requires_order
    }

    async fn send_batch(
        &self,
        messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let seq = messages
            .first()
            .and_then(|message| {
                let payload = message.get_payload_str();
                payload.parse::<u64>().ok().or_else(|| {
                    serde_json::from_str::<serde_json::Value>(&payload).ok()?["seq"].as_u64()
                })
            })
            .expect("tracking test expects numeric payloads or a `seq` field");
        let active_now = self.observation.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.observation
            .max_active
            .fetch_max(active_now, Ordering::SeqCst);
        // Later batches are faster, so unsequenced sends land in reverse order.
        tokio::time::sleep(Duration::from_millis(
            10 * (6u64.saturating_sub(seq.min(6))),
        ))
        .await;
        if self.observation.fail_at == Some(seq) {
            self.observation.active.fetch_sub(1, Ordering::SeqCst);
            return Err(PublisherError::Retryable(anyhow::anyhow!("sink is down")));
        }
        let result = self.inner.send_batch(messages).await;
        self.observation.arrived.lock().unwrap().push(seq);
        self.observation.active.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.inner.flush().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

async fn run_publish_order_route(requires_order: bool) -> Arc<PublishObservation> {
    let (observation, result) = run_publish_order_route_with(requires_order, None).await;
    result.expect("Route should complete without errors");
    observation
}

async fn run_publish_order_route_with(
    requires_order: bool,
    fail_at: Option<u64>,
) -> (Arc<PublishObservation>, anyhow::Result<bool>) {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let tracking_name = format!("track_publish_{}", unique_id);
    let in_topic = format!("publish_order_in_{}", unique_id);
    let observation = Arc::new(PublishObservation {
        fail_at,
        ..Default::default()
    });

    register_middleware_factory(
        &tracking_name,
        Arc::new(OrderedPublishMiddlewareFactory {
            observation: Arc::clone(&observation),
            requires_order,
        }),
    )
    .unwrap();

    let input = Endpoint::new_memory(&in_topic, 32);
    let output = Endpoint::new(EndpointType::Null).add_middleware(Middleware::Custom {
        name: tracking_name,
        config: serde_json::Value::Null,
    });

    let route = Route::new(input.clone(), output)
        .with_concurrency(4)
        .with_batch_size(1);

    let input_channel = input.channel().unwrap();
    let messages = (0..6)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();
    input_channel.close();

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        route.run_until_err("publish_order_test", None, None),
    )
    .await
    .expect("Route should not hang while draining finite input");

    (observation, result)
}

// A batch behind a failed one is redelivered after it, so writing it now would put it
// ahead of the failed batch in the sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_sensitive_sink_gets_nothing_past_a_failed_batch() {
    let (observation, result) = run_publish_order_route_with(true, Some(1)).await;

    assert!(result.is_err(), "The failed send must stop the route");
    assert_eq!(*observation.arrived.lock().unwrap(), vec![0]);
}

// Regression (issue #71): with `concurrency > 1` the workers used to call `send_batch`
// in parallel, so whole batches reached the sink out of source order — silently
// shuffling a file/object_store export. A sink that declares
// `requires_ordered_publish()` now gets its sends sequenced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_order_sensitive_sink_receives_batches_in_source_order() {
    let observation = run_publish_order_route(true).await;

    assert_eq!(
        *observation.arrived.lock().unwrap(),
        vec![0, 1, 2, 3, 4, 5],
        "An order-sensitive sink must see batches in source order",
    );
    assert_eq!(
        observation.max_active.load(Ordering::SeqCst),
        1,
        "Sequenced sends must never overlap",
    );
}

// With `parallel` on the output the route no longer waits before `send_batch`; the marker
// waits instead. The tracker below it delays early batches, so a lost turn shows up as
// batches arriving out of order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_output_parallel_marker_keeps_an_ordered_sink_in_source_order() {
    let (observation, result) = run_output_marker_route(None).await;
    result.expect("Route should complete without errors");

    assert_eq!(*observation.arrived.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(observation.max_active.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_output_parallel_marker_sends_nothing_past_a_failed_batch() {
    let (observation, result) = run_output_marker_route(Some(1)).await;

    assert!(result.is_err(), "The failed send must stop the route");
    assert_eq!(*observation.arrived.lock().unwrap(), vec![0]);
}

async fn run_output_marker_route(
    fail_at: Option<u64>,
) -> (Arc<PublishObservation>, anyhow::Result<bool>) {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let tracking_name = format!("track_marker_{unique_id}");
    let observation = Arc::new(PublishObservation {
        fail_at,
        ..Default::default()
    });
    register_middleware_factory(
        &tracking_name,
        Arc::new(OrderedPublishMiddlewareFactory {
            observation: Arc::clone(&observation),
            requires_order: true,
        }),
    )
    .unwrap();
    let middleware = |value| serde_json::from_value::<Middleware>(value).unwrap();
    let input = Endpoint::new_memory(&format!("marker_in_{unique_id}"), 32);
    let mut output = Endpoint::new(EndpointType::Null);
    output.middlewares = vec![
        middleware(serde_json::json!({
            "lookup": { "from": { "static": { "body": "{\"tier\":\"gold\"}", "raw": true } }, "into": "customer" }
        })),
        middleware(serde_json::json!({ "parallel": {} })),
        Middleware::Custom {
            name: tracking_name,
            config: serde_json::Value::Null,
        },
    ];
    let route = Route::new(input.clone(), output)
        .with_concurrency(4)
        .with_batch_size(1);

    let channel = input.channel().unwrap();
    let messages = (0..6)
        .map(|seq| crate::CanonicalMessage::from(format!("{{\"seq\":{seq}}}")))
        .collect();
    channel.fill_messages(messages).await.unwrap();
    channel.close();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        route.run_until_err("output_marker_test", None, None),
    )
    .await
    .expect("Route should not hang while draining finite input");

    (observation, result)
}

// The default stays unordered so concurrent sinks keep their throughput: batches may
// arrive in any order, but every one of them must arrive exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_unordered_sink_still_receives_every_batch() {
    let observation = run_publish_order_route(false).await;

    let mut arrived = observation.arrived.lock().unwrap().clone();
    arrived.sort_unstable();
    assert_eq!(arrived, vec![0, 1, 2, 3, 4, 5]);
}

/// Drives a route whose consumer reports `commit_requires_order() == false`
/// and returns what the commit tracker observed. Each commit sleeps 20ms, so
/// overlapping commits push `max_active` above 1.
async fn run_unordered_commit_route(
    concurrency: usize,
    commit_concurrency_limit: usize,
    message_count: u64,
) -> Arc<CommitObservation> {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let tracking_name = format!("track_unordered_{}", unique_id);
    let in_topic = format!("unordered_commit_in_{}", unique_id);
    let observation = Arc::new(CommitObservation::default());

    register_middleware_factory(
        &tracking_name,
        Arc::new(CommitTrackingMiddlewareFactory {
            observation: Arc::clone(&observation),
            requires_order: false,
        }),
    )
    .unwrap();

    let input = Endpoint::new_memory(&in_topic, 64).add_middleware(Middleware::Custom {
        name: tracking_name,
        config: serde_json::Value::Null,
    });
    let output = Endpoint::new(EndpointType::Null);

    let route = Route::new(input.clone(), output)
        .with_concurrency(concurrency)
        .with_batch_size(1)
        .with_commit_concurrency_limit(commit_concurrency_limit);

    let input_channel = input.channel().unwrap();
    let messages = (0..message_count)
        .map(|seq| crate::CanonicalMessage::from(seq.to_string()))
        .collect();
    input_channel.fill_messages(messages).await.unwrap();
    input_channel.close();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        route.run_until_err("unordered_commit_test", None, None),
    )
    .await
    .expect("Route should not hang while draining finite input")
    .expect("Route should complete without commit errors");

    observation
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_unordered_commits_run_concurrently_without_loss() {
    let observation = run_unordered_commit_route(4, 4, 6).await;

    // Every batch must still be committed exactly once (no data loss), even
    // though completion order is not guaranteed.
    let mut completed = observation.completed.lock().unwrap().clone();
    completed.sort_unstable();
    assert_eq!(
        completed,
        (0..6).collect::<Vec<u64>>(),
        "Every message must be committed exactly once",
    );

    // The whole point of the unordered path: commits overlap instead of being
    // serialized one-at-a-time by the sequencer.
    assert!(
        observation.max_active.load(Ordering::SeqCst) > 1,
        "Unordered commits must run concurrently (max_active was {})",
        observation.max_active.load(Ordering::SeqCst),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_unordered_commits_respect_concurrency_limit() {
    // commit_concurrency_limit caps how many commits run at once even when the
    // route concurrency is higher.
    let observation = run_unordered_commit_route(4, 2, 8).await;

    let mut completed = observation.completed.lock().unwrap().clone();
    completed.sort_unstable();
    assert_eq!(completed, (0..8).collect::<Vec<u64>>());

    assert!(
        observation.max_active.load(Ordering::SeqCst) <= 2,
        "Concurrent commits must stay within commit_concurrency_limit (max_active was {})",
        observation.max_active.load(Ordering::SeqCst),
    );
}

// Helper function to run a fault injection test on the consumer side.
async fn run_consumer_fault_test(
    mode: FaultMode,
    expected_payload: &str,
    route_should_restart: bool,
    concurrency: usize,
) {
    let unique_suffix = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("fault_in_{}_{}_{}", mode, concurrency, unique_suffix);
    let out_topic = format!("fault_out_{}_{}_{}", mode, concurrency, unique_suffix);

    let fault_config = RandomPanicMiddleware {
        mode,
        trigger_on_message: Some(1), // Panic on the first message
        enabled: true,
        ..Default::default()
    };

    let input =
        Endpoint::new_memory(&in_topic, 10).add_middleware(Middleware::RandomPanic(fault_config));
    let output = Endpoint::new_memory(&out_topic, 10);

    let route_name = format!("fault_test_{}_{}", mode, concurrency);
    let route = Route::new(input.clone(), output.clone())
        .with_concurrency(concurrency)
        .with_fault_injection(true)
        .with_reconnect_interval_ms(100);

    // Start the route
    route
        .deploy(&route_name)
        .await
        .expect("Failed to deploy route");
    // Send a message. The consumer will inject a fault when it tries to receive it.
    let input_ch = input.channel().unwrap();
    input_ch
        .send_message("persistent_msg".into())
        .await
        .unwrap();

    if route_should_restart {
        // The route's worker will fail, then the supervisor will restart it.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    } else {
        // Route doesn't restart, just wait a bit for the (faulty) message to pass through.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // Verify the outcome.
    let mut verifier = route.connect_to_output("verifier").await.unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(10), verifier.receive())
        .await
        .expect("Timed out waiting for message after fault")
        .expect("Stream closed while waiting for message");

    assert_eq!(received.message.get_payload_str(), expected_payload);
    (received.commit)(MessageDisposition::Ack).await.unwrap();

    // Cleanup
    Route::stop(&route_name).await;
}

// Helper function to run a fault injection test on the publisher side.
async fn run_publisher_fault_test(
    mode: FaultMode,
    expected_payload: &str,
    route_should_restart: bool,
) {
    let unique_suffix = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("pub_fault_in_{}_{}", mode, unique_suffix);
    let out_topic = format!("pub_fault_out_{}_{}", mode, unique_suffix);

    let fault_config = RandomPanicMiddleware {
        mode,
        trigger_on_message: Some(1), // Trigger on the first message
        enabled: true,
        ..Default::default()
    };

    let mut input = Endpoint::new_memory(&in_topic, 10);
    // Enable NACK on input so messages aren't lost when publisher crashes
    if let EndpointType::Memory(ref mut cfg) = input.endpoint_type {
        cfg.enable_nack = true;
    }
    // Apply fault middleware to output
    let output =
        Endpoint::new_memory(&out_topic, 10).add_middleware(Middleware::RandomPanic(fault_config));

    let route_name = format!("pub_fault_test_{}", mode);
    let route = Route::new(input.clone(), output.clone())
        .with_fault_injection(true)
        .with_reconnect_interval_ms(100);

    route
        .deploy(&route_name)
        .await
        .expect("Failed to deploy route");

    let input_ch = input.channel().unwrap();
    input_ch
        .send_message(expected_payload.into())
        .await
        .unwrap();

    if route_should_restart {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    let mut verifier = route.connect_to_output("verifier").await.unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(10), verifier.receive())
        .await
        .expect("Timed out waiting for message after publisher fault")
        .expect("Stream closed");

    assert_eq!(received.message.get_payload_str(), expected_payload);
    (received.commit)(MessageDisposition::Ack).await.unwrap();

    Route::stop(&route_name).await;
}

// No Docker. Ignored to keep default `cargo test` focused on the fast path.
// Locally measured on 2026-06-21: this plus the sequential variant ran in ~2s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Takes too much time for regular tests"]
async fn test_route_recovery_from_faults() {
    let original_payload = "persistent_msg";

    // Test with concurrency > 1
    run_consumer_fault_test(FaultMode::Panic, original_payload, true, 2).await;
    run_consumer_fault_test(FaultMode::Disconnect, original_payload, true, 2).await;
    run_consumer_fault_test(FaultMode::Timeout, original_payload, true, 2).await;
    run_consumer_fault_test(FaultMode::Nack, original_payload, true, 2).await;

    // This fault replaces the message but does not restart the route.
    run_consumer_fault_test(FaultMode::JsonFormatError, "{invalid json}", false, 2).await;
}

// No Docker. Run with `cargo test test_route_recovery_from_faults -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Takes too much time for regular tests"]
async fn test_route_recovery_from_faults_sequential() {
    let original_payload = "persistent_msg";

    // Test with concurrency = 1
    run_consumer_fault_test(FaultMode::Panic, original_payload, true, 1).await;
    run_consumer_fault_test(FaultMode::Disconnect, original_payload, true, 1).await;
}

// No Docker. Locally measured on 2026-06-21 at ~1s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "Takes too much time for regular tests"]
async fn test_publisher_recovery_from_faults() {
    let original_payload = "persistent_msg";
    // Test publisher-side faults causing restart/retry.
    // `FaultMode::Panic` is not tested here because the `MemoryConsumer` used for input
    // does not support crash-safe at-least-once delivery. A panic in the publisher
    // worker would cause the in-flight message to be lost.
    run_publisher_fault_test(FaultMode::Disconnect, original_payload, true).await;
    run_publisher_fault_test(FaultMode::Timeout, original_payload, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_route_sequencer_deadlock_fix() {
    // This test ensures that when a worker fails to send a batch (and thus drops the commit handle),
    // the sequencer doesn't deadlock waiting for that sequence number.
    // The fix ensures that even on failure, the commit function is called (with Nack) to fill the sequence gap.

    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("fail_factory_{}", unique_id);
    let in_topic = format!("deadlock_in_{}", unique_id);
    let out_topic = format!("deadlock_out_{}", unique_id);

    #[derive(Debug)]
    struct FailingMiddlewareFactory {
        fail_flag: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl CustomMiddlewareFactory for FailingMiddlewareFactory {
        async fn apply_publisher(
            &self,
            publisher: Box<dyn MessagePublisher>,
            _route_name: &str,
            _config: &serde_json::Value,
        ) -> anyhow::Result<Box<dyn MessagePublisher>> {
            Ok(Box::new(FailingPublisher {
                inner: publisher,
                fail_flag: self.fail_flag.clone(),
            }))
        }
        async fn apply_consumer(
            &self,
            consumer: Box<dyn MessageConsumer>,
            _route_name: &str,
            _config: &serde_json::Value,
        ) -> anyhow::Result<Box<dyn MessageConsumer>> {
            Ok(consumer)
        }
    }

    struct FailingPublisher {
        inner: Box<dyn MessagePublisher>,
        fail_flag: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl MessagePublisher for FailingPublisher {
        async fn send_batch(
            &self,
            messages: Vec<crate::CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            // We want to fail one batch to trigger the error path in the worker.
            // We use compare_exchange to ensure only one failure happens.
            if self
                .fail_flag
                .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Err(PublisherError::Retryable(anyhow::anyhow!(
                    "Simulated failure"
                )));
            }
            // Add a small delay for successful batches to ensure the failed one (if it created a gap)
            // would block the sequencer if the gap wasn't filled.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            self.inner.send_batch(messages).await
        }
        async fn send(
            &self,
            msg: crate::CanonicalMessage,
        ) -> Result<crate::traits::Sent, PublisherError> {
            self.inner.send(msg).await
        }
        async fn flush(&self) -> anyhow::Result<()> {
            self.inner.flush().await
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    let fail_flag = Arc::new(AtomicBool::new(true));
    register_middleware_factory(
        &factory_name,
        Arc::new(FailingMiddlewareFactory {
            fail_flag: fail_flag.clone(),
        }),
    )
    .unwrap();

    let input = Endpoint::new_memory(&in_topic, 100);
    let output = Endpoint::new_memory(&out_topic, 100).add_middleware(Middleware::Custom {
        name: factory_name,
        config: serde_json::Value::Null,
    });

    // Concurrency > 1 is required to have multiple workers and potential out-of-order completion
    let route = Route::new(input.clone(), output.clone())
        .with_concurrency(2)
        .with_batch_size(1);

    // Send messages
    let input_ch = input.channel().unwrap();
    input_ch.send_message("msg1".into()).await.unwrap();
    input_ch.send_message("msg2".into()).await.unwrap();
    input_ch.send_message("msg3".into()).await.unwrap();

    // Run the route. It should fail eventually due to the simulated error,
    // but it MUST NOT deadlock.
    let run_fut = async {
        let (_shutdown_tx, shutdown_rx) = async_channel::bounded(1);
        route
            .run_until_err("deadlock_test", Some(shutdown_rx), None)
            .await
    };

    // If deadlock exists, this timeout will trigger.
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), run_fut).await;

    match result {
        Ok(res) => {
            // We expect an error because the publisher returns Err.
            assert!(
                res.is_err(),
                "Route should have failed with simulated error"
            );
        }
        Err(_) => {
            panic!(
                "Route deadlocked! The sequencer likely didn't receive the Nack for the failed batch."
            );
        }
    }
}

// Regression: once every worker had failed, the producer stayed blocked on the full
// work channel and the batches queued in it kept the commit sequencer alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_route_returns_when_every_worker_fails() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("always_fail_factory_{}", unique_id);

    #[derive(Debug)]
    struct AlwaysFailingFactory;

    #[async_trait::async_trait]
    impl CustomMiddlewareFactory for AlwaysFailingFactory {
        async fn apply_publisher(
            &self,
            _publisher: Box<dyn MessagePublisher>,
            _route_name: &str,
            _config: &serde_json::Value,
        ) -> anyhow::Result<Box<dyn MessagePublisher>> {
            Ok(Box::new(AlwaysFailingPublisher))
        }
        async fn apply_consumer(
            &self,
            consumer: Box<dyn MessageConsumer>,
            _route_name: &str,
            _config: &serde_json::Value,
        ) -> anyhow::Result<Box<dyn MessageConsumer>> {
            Ok(consumer)
        }
    }

    struct AlwaysFailingPublisher;

    #[async_trait::async_trait]
    impl MessagePublisher for AlwaysFailingPublisher {
        async fn send_batch(
            &self,
            _messages: Vec<crate::CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            // Long enough for the producer to fill the work channel behind the workers.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Err(PublisherError::Retryable(anyhow::anyhow!("sink is down")))
        }
        async fn send(
            &self,
            _msg: crate::CanonicalMessage,
        ) -> Result<crate::traits::Sent, PublisherError> {
            Err(PublisherError::Retryable(anyhow::anyhow!("sink is down")))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    register_middleware_factory(&factory_name, Arc::new(AlwaysFailingFactory)).unwrap();

    let input = Endpoint::new_memory(&format!("all_fail_in_{}", unique_id), 100);
    let output = Endpoint::new_memory(&format!("all_fail_out_{}", unique_id), 100).add_middleware(
        Middleware::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
    );
    let route = Route::new(input.clone(), output)
        .with_concurrency(4)
        .with_batch_size(1);

    let input_ch = input.channel().unwrap();
    for i in 0..40 {
        input_ch
            .send_message(format!("msg{i}").into())
            .await
            .unwrap();
    }

    let (_shutdown_tx, shutdown_rx) = async_channel::bounded(1);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        route.run_until_err("all_workers_fail_test", Some(shutdown_rx), None),
    )
    .await
    .expect("route hung after every worker failed");
    assert!(result.is_err(), "route should report the sink failure");
}

#[tokio::test]
async fn test_sequencer_ordered_commits() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (seq_tx, sequencer_handle) = spawn_sequencer(16);
    let processed: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));

    // Send sequences out of order to ensure the sequencer enforces ordering.
    let seqs = [2u64, 0u64, 1u64, 3u64];
    let mut receivers = Vec::new();

    for seq in seqs.iter().cloned() {
        let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
        let processed_clone = processed.clone();
        let commit: BatchCommitFunc = Box::new(move |_dispositions| {
            let processed = processed_clone.clone();
            Box::pin(async move {
                // Simulate variable work durations
                tokio::time::sleep(Duration::from_millis(10 * seq)).await;
                processed.lock().unwrap().push(seq);
                Ok(())
            })
        });
        seq_tx
            .send((seq, (Vec::new(), commit, notify_tx)))
            .await
            .unwrap();
        receivers.push(notify_rx);
    }

    // Wait for all commits to complete (with timeout to catch deadlocks)
    for rx in receivers {
        let res = timeout(Duration::from_secs(2), rx)
            .await
            .expect("Sequencer notify timed out");
        assert!(res.is_ok(), "Sequencer reported an error on commit");
        assert!(res.unwrap().0.is_ok(), "Commit returned an error");
    }

    // Close sender to allow sequencer task to exit and await it.
    drop(seq_tx);
    let _ = sequencer_handle.await;

    let result = processed.lock().unwrap().clone();
    assert_eq!(
        result,
        vec![0u64, 1u64, 2u64, 3u64],
        "Sequencer must process commits in order"
    );
}

/// A commit that moved nothing says so through the sequencer as well.
#[tokio::test]
async fn an_ordered_commit_reports_that_it_moved_nothing() {
    let (seq_tx, sequencer_handle) = spawn_sequencer(4);
    let commit = |moves: bool| -> BatchCommitFunc {
        Box::new(move |_| {
            Box::pin(async move {
                if !moves {
                    crate::traits::commit_moved_nothing();
                }
                Ok(())
            })
        })
    };
    for (seq, moves) in [(0, false), (1, true)] {
        let ordered = wrap_commit(commit(moves), seq, seq_tx.clone(), None);
        let (result, moved) = crate::traits::commit_and_see_progress(ordered, Vec::new()).await;
        assert!(result.is_ok());
        assert_eq!(moved, moves);
    }
    drop(seq_tx);
    let _ = sequencer_handle.await;
}

#[tokio::test]
async fn test_sequencer_shutdown_notifies_pending() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (seq_tx, sequencer_handle) = spawn_sequencer(8);

    // Prepare two pending items for sequences 1 and 2 while sequence 0 is missing.
    let (notify_tx1, notify_rx1) = tokio::sync::oneshot::channel();
    let (notify_tx2, notify_rx2) = tokio::sync::oneshot::channel();

    let commit1: BatchCommitFunc = Box::new(|_dispositions| {
        Box::pin(async move {
            // Should not be executed because next_seq is missing (0)
            panic!("Commit should not be executed during shutdown drain");
            #[allow(unreachable_code)]
            Ok(())
        })
    });

    let commit2: BatchCommitFunc = Box::new(|_dispositions| {
        Box::pin(async move {
            panic!("Commit should not be executed during shutdown drain");
            #[allow(unreachable_code)]
            Ok(())
        })
    });

    seq_tx
        .send((1u64, (Vec::new(), commit1, notify_tx1)))
        .await
        .unwrap();
    seq_tx
        .send((2u64, (Vec::new(), commit2, notify_tx2)))
        .await
        .unwrap();

    // Trigger shutdown of the sequencer by dropping the sender.
    drop(seq_tx);

    // Sequencer should drain buffered items and reply with an error to the notifiers.
    let r1 = timeout(Duration::from_secs(1), notify_rx1)
        .await
        .expect("Timeout waiting for notify_rx1")
        .expect("Sequencer closed notify channel");
    assert!(
        r1.0.is_err(),
        "Pending commit should receive Err on sequencer shutdown"
    );

    let r2 = timeout(Duration::from_secs(1), notify_rx2)
        .await
        .expect("Timeout waiting for notify_rx2")
        .expect("Sequencer closed notify channel");
    assert!(
        r2.0.is_err(),
        "Pending commit should receive Err on sequencer shutdown"
    );

    let _ = sequencer_handle.await;
}

use crate::traits::{BoxFuture, CustomEndpointFactory, Sent};
use std::sync::Mutex;

type ConsumerBehavior =
    Arc<Mutex<dyn FnMut() -> Result<Box<dyn MessageConsumer>, anyhow::Error> + Send + Sync>>;
type PublisherBehavior =
    Arc<Mutex<dyn FnMut() -> Result<Box<dyn MessagePublisher>, anyhow::Error> + Send + Sync>>;

struct MockEndpointFactory {
    create_consumer_fail: bool,
    consumer_behavior: ConsumerBehavior,
    publisher_behavior: PublisherBehavior,
}

impl std::fmt::Debug for MockEndpointFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockEndpointFactory")
            .field("create_consumer_fail", &self.create_consumer_fail)
            .finish()
    }
}

impl MockEndpointFactory {
    fn new() -> Self {
        Self {
            create_consumer_fail: false,
            consumer_behavior: Arc::new(Mutex::new(|| Err(anyhow::anyhow!("Not implemented")))),
            publisher_behavior: Arc::new(Mutex::new(|| {
                Ok(Box::new(NoOpPublisher) as Box<dyn MessagePublisher>)
            })),
        }
    }
}

#[derive(Clone)]
struct NoOpPublisher;
#[async_trait::async_trait]
impl MessagePublisher for NoOpPublisher {
    async fn send_batch(
        &self,
        _: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        Ok(SentBatch::Ack)
    }
    async fn send(&self, _: crate::CanonicalMessage) -> Result<Sent, PublisherError> {
        Ok(Sent::Ack)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl CustomEndpointFactory for MockEndpointFactory {
    async fn create_consumer(
        &self,
        _: &str,
        _: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        if self.create_consumer_fail {
            return Err(anyhow::anyhow!("Endpoint unavailable"));
        }
        (self.consumer_behavior.lock().unwrap())()
    }
    async fn create_publisher(
        &self,
        _: &str,
        _: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        (self.publisher_behavior.lock().unwrap())()
    }
}

#[derive(Clone, Default)]
struct HookState {
    consumer_connects: Arc<AtomicUsize>,
    consumer_disconnects: Arc<AtomicUsize>,
    publisher_connects: Arc<AtomicUsize>,
    publisher_disconnects: Arc<AtomicUsize>,
    shared_mutations: Arc<AtomicUsize>,
    fail_consumer_connect: Arc<AtomicBool>,
    fail_consumer_disconnect: Arc<AtomicBool>,
    permanent_disconnect_error: Arc<AtomicBool>,
    fail_publisher_disconnect: Arc<AtomicBool>,
    publisher_outcome: Arc<Mutex<Option<DisconnectOutcome>>>,
}

struct HookConsumer {
    state: HookState,
}

struct HookPublisher {
    state: HookState,
}

#[async_trait::async_trait]
impl MessageConsumer for HookConsumer {
    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            self.state.consumer_connects.fetch_add(1, Ordering::SeqCst);
            self.state.shared_mutations.fetch_add(1, Ordering::SeqCst);
            if self.state.fail_consumer_connect.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("consumer hook failed"));
            }
            Ok(())
        }))
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            self.state
                .consumer_disconnects
                .fetch_add(1, Ordering::SeqCst);
            if self.state.fail_consumer_disconnect.load(Ordering::SeqCst) {
                let error = anyhow::anyhow!("consumer disconnect hook failed");
                if self.state.permanent_disconnect_error.load(Ordering::SeqCst) {
                    return Err(ConsumerError::Permanent(error).into());
                }
                return Err(error);
            }
            Ok(())
        }))
    }

    async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
        Err(ConsumerError::EndOfStream)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait::async_trait]
impl MessagePublisher for HookPublisher {
    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            self.state.publisher_connects.fetch_add(1, Ordering::SeqCst);
            self.state.shared_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }))
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            self.state
                .publisher_disconnects
                .fetch_add(1, Ordering::SeqCst);
            *self.state.publisher_outcome.lock().unwrap() = crate::traits::disconnect_outcome();
            if self.state.fail_publisher_disconnect.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("publisher disconnect hook failed"));
            }
            Ok(())
        }))
    }

    async fn send_batch(
        &self,
        _: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        Ok(SentBatch::Ack)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn hook_route(state: HookState, concurrency: usize) -> Route {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("hooks_{}", unique_id);
    let mut factory = MockEndpointFactory::new();

    let consumer_state = state.clone();
    factory.consumer_behavior = Arc::new(Mutex::new(move || {
        Ok(Box::new(HookConsumer {
            state: consumer_state.clone(),
        }) as Box<dyn MessageConsumer>)
    }));

    let publisher_state = state;
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        Ok(Box::new(HookPublisher {
            state: publisher_state.clone(),
        }) as Box<dyn MessagePublisher>)
    }));

    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name.clone(),
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    Route::new(input, output).with_concurrency(concurrency)
}

#[tokio::test]
async fn test_lifecycle_hooks_called_once_sequentially() {
    let state = HookState::default();
    let route = hook_route(state.clone(), 1);

    let stopped_by_shutdown = route
        .run_until_err("test_lifecycle_sequential", None, None)
        .await
        .unwrap();

    assert!(!stopped_by_shutdown);
    assert_eq!(state.consumer_connects.load(Ordering::SeqCst), 1);
    assert_eq!(state.consumer_disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(state.publisher_connects.load(Ordering::SeqCst), 1);
    assert_eq!(state.publisher_disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(state.shared_mutations.load(Ordering::SeqCst), 2);
    assert_eq!(
        *state.publisher_outcome.lock().unwrap(),
        Some(DisconnectOutcome::Completed)
    );
}

/// A source that can't save its position at the end fails the drain, and isn't drained again.
#[tokio::test]
async fn test_permanent_consumer_disconnect_failure_fails_a_drained_route() {
    let state = HookState::default();
    state
        .permanent_disconnect_error
        .store(true, Ordering::SeqCst);
    state.fail_consumer_disconnect.store(true, Ordering::SeqCst);
    let route = hook_route(state.clone(), 1);

    let err = route
        .run_until_err("test_consumer_disconnect_failure", None, None)
        .await
        .unwrap_err();

    assert!(matches!(
        err.downcast_ref::<ConsumerError>(),
        Some(ConsumerError::Permanent(_))
    ));
    assert_eq!(state.publisher_disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(
        *state.publisher_outcome.lock().unwrap(),
        Some(DisconnectOutcome::Failed)
    );
}

#[tokio::test]
async fn test_final_commit_failure_after_end_of_stream_fails_sequential_route() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("final_commit_failure_{unique_id}");
    let eof_seen = Arc::new(tokio::sync::Notify::new());
    let consumer_eof_seen = eof_seen.clone();
    let mut factory = MockEndpointFactory::new();
    let reads = Arc::new(AtomicUsize::new(0));
    let consumer_reads = reads.clone();
    factory.consumer_behavior = Arc::new(Mutex::new(move || {
        struct FiniteConsumer {
            reads: Arc<AtomicUsize>,
            eof_seen: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl MessageConsumer for FiniteConsumer {
            async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
                if self.reads.fetch_add(1, Ordering::SeqCst) > 0 {
                    self.eof_seen.notify_one();
                    return Err(ConsumerError::EndOfStream);
                }
                let eof_seen = self.eof_seen.clone();
                Ok(ReceivedBatch {
                    messages: vec![crate::CanonicalMessage::from("only")],
                    commit: Box::new(move |_| {
                        Box::pin(async move {
                            eof_seen.notified().await;
                            Err(anyhow::anyhow!("final commit failed"))
                        })
                    }),
                })
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(FiniteConsumer {
            reads: consumer_reads.clone(),
            eof_seen: consumer_eof_seen.clone(),
        }) as Box<dyn MessageConsumer>)
    }));

    let disconnect_outcome = Arc::new(Mutex::new(None));
    let publisher_outcome = disconnect_outcome.clone();
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        struct OutcomePublisher(Arc<Mutex<Option<DisconnectOutcome>>>);
        #[async_trait::async_trait]
        impl MessagePublisher for OutcomePublisher {
            fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
                Some(Box::pin(async move {
                    *self.0.lock().unwrap() = crate::traits::disconnect_outcome();
                    Ok(())
                }))
            }
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Ok(SentBatch::Ack)
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(OutcomePublisher(publisher_outcome.clone())) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let endpoint = |name: String| Endpoint {
        endpoint_type: EndpointType::Custom {
            name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(endpoint(factory_name.clone()), endpoint(factory_name));

    let err = route
        .run_until_err("test_final_commit_failure", None, None)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("final commit failed"));
    assert_eq!(
        *disconnect_outcome.lock().unwrap(),
        Some(DisconnectOutcome::Failed)
    );
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_lifecycle_hooks_called_once_concurrently() {
    let state = HookState::default();
    let route = hook_route(state.clone(), 4);

    route
        .run_until_err("test_lifecycle_concurrent", None, None)
        .await
        .unwrap();

    assert_eq!(state.consumer_connects.load(Ordering::SeqCst), 1);
    assert_eq!(state.consumer_disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(state.publisher_connects.load(Ordering::SeqCst), 1);
    assert_eq!(state.publisher_disconnects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_lifecycle_on_connect_failure_stops_route() {
    let state = HookState::default();
    state.fail_consumer_connect.store(true, Ordering::SeqCst);
    let route = hook_route(state.clone(), 1);

    let err = route
        .run_until_err("test_lifecycle_connect_failure", None, None)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("on_connect hook failed"));
    assert_eq!(state.publisher_connects.load(Ordering::SeqCst), 1);
    assert_eq!(state.consumer_connects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_lifecycle_on_disconnect_failure_does_not_stop_route() {
    let state = HookState::default();
    state.fail_consumer_disconnect.store(true, Ordering::SeqCst);
    state
        .fail_publisher_disconnect
        .store(true, Ordering::SeqCst);
    let route = hook_route(state.clone(), 1);

    let stopped_by_shutdown = route
        .run_until_err("test_lifecycle_disconnect_failure", None, None)
        .await
        .unwrap();

    assert!(!stopped_by_shutdown);
    assert_eq!(state.consumer_disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(state.publisher_disconnects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_forward_buffered_ready_delivers_a_signal_the_loop_never_observed() {
    // The terminal arms of the reconnect loop can win the `select!` race against a
    // ready signal the run task already buffered. Forwarding it from there is what
    // keeps a route that ran to completion from being reported as one that never
    // started.
    let (iter_ready_tx, iter_ready_rx) = bounded::<()>(1);
    let (ready_tx, ready_rx) = bounded::<()>(1);
    iter_ready_tx.send(()).await.unwrap();

    let mut startup_notified = false;
    forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
    assert!(startup_notified);
    assert!(
        ready_rx.try_recv().is_ok(),
        "buffered ready must reach `run()`"
    );

    // `run()` consumes the startup channel once, so a second send would sit unread.
    iter_ready_tx.send(()).await.unwrap();
    forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
    assert!(
        ready_rx.try_recv().is_err(),
        "startup must not be notified twice"
    );
}

#[tokio::test]
async fn test_forward_buffered_ready_keeps_a_never_ready_route_a_failure() {
    let (_iter_ready_tx, iter_ready_rx) = bounded::<()>(1);
    let (ready_tx, ready_rx) = bounded::<()>(1);

    let mut startup_notified = false;
    forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
    assert!(!startup_notified);
    assert!(ready_rx.try_recv().is_err());
}

#[tokio::test]
async fn test_start_fails_on_unavailable_endpoint() {
    // tokio::time::pause();
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("unavailable_{}", unique_id);

    let factory = Arc::new(MockEndpointFactory {
        create_consumer_fail: true,
        ..MockEndpointFactory::new()
    });
    register_endpoint_factory(&factory_name, factory).unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let output = Endpoint::new_memory("out", 10);
    let route = Route::new(input, output);

    // The route should fail to start because the input endpoint fails to create.
    // The run() method waits for a ready signal which never comes.
    let result = route.run("test_start_fail").await;
    let err = result.expect_err("must fail").to_string();
    // A stalled connect is a timeout, not a route that ended: the two now read
    // differently, and the recorded cause rides along.
    assert!(
        err.contains("failed to start: did not become ready within 5000ms")
            && err.contains("Endpoint unavailable"),
        "got: {err}"
    );
}

#[tokio::test]
async fn test_start_failure_distinguishes_an_ended_route_from_a_timeout() {
    // A drain gives up after DRAIN_MAX_RECONNECT_ATTEMPTS, so the route task ends
    // long before the startup timeout. `ready_rx` then fails immediately, and
    // calling that a 5000ms timeout sends the reader after a stall that never
    // happened.
    let factory_name = format!("ended_before_ready_{}", fast_uuid_v7::gen_id());
    register_endpoint_factory(
        &factory_name,
        Arc::new(MockEndpointFactory {
            create_consumer_fail: true,
            ..MockEndpointFactory::new()
        }),
    )
    .unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(input, Endpoint::new_memory("out", 10))
        .with_exit_on_empty(true)
        .with_reconnect_interval_ms(1);

    let err = route
        .run("test_ended_before_ready")
        .await
        .expect_err("must fail")
        .to_string();
    assert!(
        err.contains("failed to start: ended before it signalled ready")
            && err.contains("outcome: failed"),
        "got: {err}"
    );
}

#[tokio::test]
async fn test_display_name_replaces_the_route_key_in_a_start_failure() {
    let factory_name = format!("display_name_{}", fast_uuid_v7::gen_id());
    register_endpoint_factory(
        &factory_name,
        Arc::new(MockEndpointFactory {
            create_consumer_fail: true,
            ..MockEndpointFactory::new()
        }),
    )
    .unwrap();
    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(input, Endpoint::new_memory("out", 10))
        .with_exit_on_empty(true)
        .with_reconnect_interval_ms(1);

    set_route_display_name("test_display_name_long_key", "short");
    let err = route
        .run("test_display_name_long_key")
        .await
        .expect_err("must fail")
        .to_string();
    assert!(
        err.contains("Route 'short' failed to start")
            && !err.contains("test_display_name_long_key"),
        "got: {err}"
    );
    assert_eq!(
        route_display_name("no_display_name_set"),
        "no_display_name_set"
    );
    // Only the embedded route name changes, not the same word elsewhere in the text.
    assert_eq!(
        show_route_name(
            "[route:orders] Route 'orders': table orders not found".to_string(),
            "orders",
            "short"
        ),
        "[route:short] Route 'short': table orders not found"
    );
    // A display name that contains the quoted key isn't changed again.
    assert_eq!(
        show_route_name("[route:orders] `orders`".into(), "orders", "Team 'orders'"),
        "[route:Team 'orders'] `Team 'orders'`"
    );
}

#[tokio::test]
async fn test_reconnect_on_consumer_error() {
    // tokio::time::pause();
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("reconnect_{}", unique_id);

    // Shared state to track connection attempts
    let connection_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = connection_attempts.clone();

    let consumer_logic = move || -> Result<Box<dyn MessageConsumer>, anyhow::Error> {
        let attempt = attempts_clone.fetch_add(1, Ordering::SeqCst);

        struct FlakyConsumer {
            attempt: usize,
        }
        #[async_trait::async_trait]
        impl MessageConsumer for FlakyConsumer {
            async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
                if self.attempt == 0 {
                    // First connection works for one batch, then fails
                    self.attempt = 999; // prevent infinite loop in this instance
                    Ok(ReceivedBatch {
                        messages: vec![crate::CanonicalMessage::from("msg1")],
                        commit: Box::new(|_| Box::pin(async { Ok(()) })),
                    })
                } else if self.attempt == 999 {
                    // Simulate connection drop
                    Err(ConsumerError::Connection(anyhow::anyhow!(
                        "Connection dropped"
                    )))
                } else {
                    // Subsequent connections work
                    // Sleep a bit to prevent busy loop in test
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(ReceivedBatch {
                        messages: vec![crate::CanonicalMessage::from("msg2")],
                        commit: Box::new(|_| Box::pin(async { Ok(()) })),
                    })
                }
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(FlakyConsumer { attempt }))
    };

    let mut factory = MockEndpointFactory::new();
    factory.consumer_behavior = Arc::new(Mutex::new(consumer_logic));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let output = Endpoint::new_memory(&format!("out_{}", unique_id), 10);
    let route = Route::new(input, output.clone());

    route.deploy("test_reconnect").await.unwrap();

    // Wait for reconnection and messages
    let mut verifier = create_consumer_from_route("verifier", &output)
        .await
        .unwrap();

    // Should receive msg1
    let msg1 = tokio::time::timeout(std::time::Duration::from_secs(10), verifier.receive())
        .await
        .expect("Timed out waiting for msg1")
        .unwrap();
    assert_eq!(msg1.message.get_payload_str(), "msg1");

    // Route encounters error, sleeps 5s (skipped by pause), reconnects.
    // Should receive msg2
    let msg2 = tokio::time::timeout(std::time::Duration::from_secs(10), verifier.receive())
        .await
        .expect("Timed out waiting for msg2")
        .unwrap();
    assert_eq!(msg2.message.get_payload_str(), "msg2");

    assert!(connection_attempts.load(Ordering::SeqCst) >= 2);
    Route::stop("test_reconnect").await;
}

#[tokio::test]
async fn test_route_handle_status_reports_async_connection_failure() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("status_fail_{}", unique_id);

    // Consumer is created successfully (so `run()` reports ready and returns Ok),
    // but every `receive_batch` fails with a retryable Connection error — mirroring
    // an endpoint that connects on a background thread and fails asynchronously.
    let consumer_logic = move || -> Result<Box<dyn MessageConsumer>, anyhow::Error> {
        struct FailingConsumer;
        #[async_trait::async_trait]
        impl MessageConsumer for FailingConsumer {
            async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
                Err(ConsumerError::Connection(anyhow::anyhow!(
                    "queue manager unreachable"
                )))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(FailingConsumer))
    };

    let mut factory = MockEndpointFactory::new();
    factory.consumer_behavior = Arc::new(Mutex::new(consumer_logic));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let output = Endpoint::new_memory(&format!("out_{}", unique_id), 10);
    let mut route = Route::new(input, output);
    // Long enough to observe the unhealthy/reconnecting state, short enough that the
    // backoff sleep (which the loop can't interrupt) doesn't slow the test down.
    route.options.reconnect_interval_ms = 2_000;

    // `run()` returns Ok because the consumer was created and ready was signalled.
    let handle = route.run("test_status_fail").await.unwrap();

    // The async receive failure should flip the live status to unhealthy.
    let mut status = handle.status();
    for _ in 0..50 {
        if !status.healthy {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        status = handle.status();
    }

    assert!(!status.healthy, "expected route to report unhealthy status");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("queue manager unreachable"),
        "expected last connection error in status, got {:?}",
        status.error
    );

    handle.stop().await;
    let _ = handle.join().await;
}

// N3 (regression): `retry` used to wrap the handler, so a sink that retried N times
// ran the handler N times for the same message — every side effect in it repeated.
// The handler now sits outside the middlewares and runs once; only the publish is
// retried.
#[tokio::test]
async fn test_retry_does_not_re_invoke_the_handler() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("retry_handler_{}", unique_id);

    let sends = Arc::new(AtomicUsize::new(0));
    let sends_pub = sends.clone();
    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        struct CountingFailPublisher(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl MessagePublisher for CountingFailPublisher {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(PublisherError::Retryable(anyhow::anyhow!("sink down")))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(CountingFailPublisher(sends_pub.clone())) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let handler_calls = Arc::new(AtomicUsize::new(0));
    let handler_calls_inner = handler_calls.clone();
    let handler = move |msg: crate::CanonicalMessage| {
        let calls = handler_calls_inner.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::Handled::Publish(msg))
        }
    };

    let in_topic = format!("retry_handler_in_{}", unique_id);
    let input = Endpoint::new_memory(&in_topic, 10);
    let input_ch = input.channel().unwrap();

    const ATTEMPTS: usize = 4;
    let mut output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    output
        .middlewares
        .push(Middleware::Retry(crate::models::RetryMiddleware {
            max_attempts: ATTEMPTS,
            initial_interval_ms: 1,
            max_interval_ms: 2,
            multiplier: 1.0,
        }));

    let route = Route::new(input, output).with_handler(handler);
    route.deploy("test_retry_handler_once").await.unwrap();
    input_ch.send_message("one".into()).await.unwrap();

    // Wait for the sink to have exhausted its attempts.
    for _ in 0..200 {
        if sends.load(Ordering::SeqCst) >= ATTEMPTS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        sends.load(Ordering::SeqCst) >= ATTEMPTS,
        "expected the publish itself to be retried"
    );
    assert_eq!(
        handler_calls.load(Ordering::SeqCst),
        1,
        "the handler must run once per message, not once per retry attempt"
    );

    Route::stop("test_retry_handler_once").await;
}

#[tokio::test]
async fn test_a_send_that_never_returns_reports_the_route_unhealthy() {
    let factory_name = format!("stuck_output_{}", fast_uuid_v7::gen_id());
    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(|| {
        struct StuckPublisher;
        #[async_trait::async_trait]
        impl MessagePublisher for StuckPublisher {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                std::future::pending().await
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(StuckPublisher) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input = Endpoint::new_memory("stuck_send_in", 10);
    let input_ch = input.channel().unwrap();
    let output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let handle = Route::new(input, output)
        .run("test_stuck_send_health")
        .await
        .unwrap();
    let threshold = Duration::from_millis(50);
    assert!(handle.status_with_stall_threshold(threshold).healthy);

    input_ch.send_message("one".into()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = handle.status_with_stall_threshold(threshold);
    assert!(!status.healthy, "a stuck send must not report healthy");
    assert_eq!(status.details["state"], "send pending");
    assert!(status.details["send_pending_ms"].as_u64().unwrap() >= 50);

    handle.stop().await;
}

// N5 (regression): a drain route whose output leg is at a dead address used to
// reconnect forever — `finished: false`, no outcome, and `healthy: true` on every
// poll, because reconnecting flipped health back the moment the consumer was ready.
// It must now report unhealthy while it flaps and end as `Failed`.
#[tokio::test]
async fn test_drain_route_with_a_dead_output_fails_instead_of_reconnecting_forever() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("dead_output_{}", unique_id);

    // Constructs fine (so the route reports ready), then fails every send with a
    // connection error — an HTTP sink pointed at a closed port behaves this way.
    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(|| {
        struct DeadPublisher;
        #[async_trait::async_trait]
        impl MessagePublisher for DeadPublisher {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Err(PublisherError::Connection(anyhow::anyhow!(
                    "connection refused"
                )))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(DeadPublisher) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    // A file source, like the reported repro: it re-reads the same records after a
    // reconnect, so the failing batch comes back around every pass. That is what
    // turned "retry the connection" into "never finish".
    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("in.jsonl");
    std::fs::write(&in_path, "a\nb\nc\n").unwrap();
    let input = Endpoint::new(EndpointType::File(crate::models::FileConfig {
        path: in_path.to_str().unwrap().to_string(),
        format: crate::models::FileFormat::Raw,
        ..Default::default()
    }));

    let output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(input, output)
        .with_exit_on_empty(true)
        .with_reconnect_interval_ms(10);

    let handle = route.run("test_dead_output_drain").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("drain route reconnected forever instead of giving up");

    assert_eq!(handle.outcome(), Some(RouteOutcome::Failed));
    let status = handle.status();
    assert!(!status.healthy, "a wedged route must not report healthy");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("connection refused"),
        "status should carry the leg's error, got {:?}",
        status.error
    );

    Route::stop("test_dead_output_drain").await;
}

// A drain copies what is there: a sink that never accepted anything is not waited for.
#[tokio::test]
async fn test_drain_does_not_reconnect_before_anything_was_delivered() {
    let factory_name = format!("never_up_{}", fast_uuid_v7::gen_id());
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_pub = attempts.clone();

    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        struct NeverUp(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl MessagePublisher for NeverUp {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(PublisherError::Retryable(anyhow::anyhow!("no such stream")))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(NeverUp(attempts_pub.clone())) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("in.jsonl");
    std::fs::write(&in_path, "a\nb\nc\n").unwrap();
    let input = Endpoint::new(EndpointType::File(crate::models::FileConfig {
        path: in_path.to_str().unwrap().to_string(),
        format: crate::models::FileFormat::Raw,
        ..Default::default()
    }));
    let output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(input, output)
        .with_exit_on_empty(true)
        .with_reconnect_interval_ms(10);

    let handle = route.run("test_drain_no_reconnect").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the drain should end on its first failure");

    assert_eq!(handle.outcome(), Some(RouteOutcome::Failed));
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "no second pass");
    Route::stop("test_drain_no_reconnect").await;
}

// Regression: with `concurrency > 1`, a source that reports `EndOfStream` used to
// fall through to `Ok(shutdown_rx.is_empty())` at the end of `run_concurrently`.
// No shutdown had been requested, so that read as "reconnect" and the outer loop
// reran the source from the top, forever — `copy --drain` from a MongoDB snapshot
// never exited and rewrote its whole sink on every pass. The sequential runner
// always got this right, so the bug only showed above concurrency 1.
#[tokio::test]
async fn test_end_of_stream_completes_a_concurrent_route_instead_of_reconnecting() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("eos_concurrent_{}", unique_id);

    // One batch, then end of stream — a finite source, like a snapshot read.
    let batches = Arc::new(AtomicUsize::new(0));
    let consumer_batches = batches.clone();
    let mut factory = MockEndpointFactory::new();
    factory.consumer_behavior = Arc::new(Mutex::new(move || {
        struct FiniteConsumer {
            batches: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl MessageConsumer for FiniteConsumer {
            async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
                if self.batches.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Err(ConsumerError::EndOfStream);
                }
                Ok(ReceivedBatch {
                    messages: vec![crate::CanonicalMessage::from("only")],
                    commit: Box::new(|_| Box::pin(async { Ok(()) })),
                })
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(FiniteConsumer {
            batches: consumer_batches.clone(),
        }) as Box<dyn MessageConsumer>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };
    let route = Route::new(input, Endpoint::new(EndpointType::Null))
        .with_concurrency(4)
        .with_reconnect_interval_ms(10);

    let handle = route.run("test_eos_concurrent").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a drained source must end the route, not restart it");

    assert_eq!(handle.outcome(), Some(RouteOutcome::Completed));
    // Two reads: the batch and the end-of-stream. A restart would read again.
    assert_eq!(
        batches.load(Ordering::SeqCst),
        2,
        "the route reconnected and reread the source after end of stream"
    );

    Route::stop("test_eos_concurrent").await;
}

// N5 as originally reported: the dead leg sits inside a `fanout` next to a working
// one. `FanoutPublisher::send_batch` propagates a hard error from any leg, so this
// must reach the same bound rather than wedging at `healthy: true` forever.
#[tokio::test]
async fn test_drain_fanout_with_one_dead_leg_fails_instead_of_wedging() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("dead_leg_{}", unique_id);

    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(|| {
        struct DeadLeg;
        #[async_trait::async_trait]
        impl MessagePublisher for DeadLeg {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Err(PublisherError::Connection(anyhow::anyhow!(
                    "dead leg refused"
                )))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(DeadLeg) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("in5.jsonl");
    std::fs::write(&in_path, "a\nb\nc\nd\ne\n").unwrap();
    let good_path = dir.path().join("fan_ok.jsonl");

    let input = Endpoint::new(EndpointType::File(crate::models::FileConfig {
        path: in_path.to_str().unwrap().to_string(),
        format: crate::models::FileFormat::Raw,
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::Fanout(vec![
        Endpoint::new(EndpointType::File(crate::models::FileConfig {
            path: good_path.to_str().unwrap().to_string(),
            format: crate::models::FileFormat::Raw,
            ..Default::default()
        })),
        Endpoint::new(EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        }),
    ]));

    let handle = Route::new(input, output)
        .with_exit_on_empty(true)
        .with_batch_size(1)
        .with_reconnect_interval_ms(10)
        .run("test_dead_fanout_leg")
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fanout with a dead leg wedged instead of giving up");

    assert_eq!(handle.outcome(), Some(RouteOutcome::Failed));
    let status = handle.status();
    assert!(!status.healthy, "a wedged fanout must not report healthy");
    assert!(
        status
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("dead leg refused"),
        "status should carry the failing leg's error, got {:?}",
        status.error
    );

    Route::stop("test_dead_fanout_leg").await;
}

/// A fanout leg carrying its own `retry` + `dlq` must dead-letter its failures exactly
/// like the same endpoint would as a route's sole output.
#[tokio::test]
async fn test_fanout_leg_middleware_dead_letters_its_own_failures() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("failing_leg_{}", unique_id);

    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(|| {
        struct AlwaysFails;
        #[async_trait::async_trait]
        impl MessagePublisher for AlwaysFails {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Err(PublisherError::Retryable(anyhow::anyhow!("leg refused")))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        Ok(Box::new(AlwaysFails) as Box<dyn MessagePublisher>)
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("fan_in.jsonl");
    std::fs::write(&in_path, "a\n").unwrap();
    let good_path = dir.path().join("fan_good.jsonl");
    let dlq_path = dir.path().join("fan_dlq.jsonl");

    let raw_file = |path: &std::path::Path| {
        Endpoint::new(EndpointType::File(crate::models::FileConfig {
            path: path.to_str().unwrap().to_string(),
            format: crate::models::FileFormat::Raw,
            ..Default::default()
        }))
    };

    let mut failing_leg = Endpoint::new(EndpointType::Custom {
        name: factory_name,
        config: serde_json::Value::Null,
    });
    failing_leg.middlewares = vec![
        crate::models::Middleware::Retry(crate::models::RetryMiddleware {
            max_attempts: 2,
            initial_interval_ms: 1,
            max_interval_ms: 2,
            multiplier: 1.0,
        }),
        crate::models::Middleware::Dlq(Box::new(crate::models::DeadLetterQueueMiddleware {
            endpoint: raw_file(&dlq_path),
            ..Default::default()
        })),
    ];

    let output = Endpoint::new(EndpointType::Fanout(vec![
        raw_file(&good_path),
        failing_leg,
    ]));

    let handle = Route::new(raw_file(&in_path), output)
        .with_exit_on_empty(true)
        .with_batch_size(1)
        .with_reconnect_interval_ms(10)
        .run("test_fanout_leg_dlq")
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("route never finished");
    Route::stop("test_fanout_leg_dlq").await;

    let dlq = std::fs::read_to_string(&dlq_path).unwrap_or_default();
    assert!(
        dlq.contains('a'),
        "the fanout leg's own dlq never received the failed message, got {dlq:?}"
    );
}

/// The reported N20 shape verbatim: a real `http` leg pointed at a closed port. The mock
/// above only proves the wiring; this proves the classification an unreachable sink
/// actually produces still reaches that leg's dlq.
#[cfg(feature = "http")]
#[tokio::test]
async fn test_fanout_http_leg_dead_letters_a_connection_refusal() {
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("http_fan_in.jsonl");
    std::fs::write(&in_path, "a\n").unwrap();
    let good_path = dir.path().join("http_fan_good.jsonl");
    let dlq_path = dir.path().join("http_fan_dlq.jsonl");

    let raw_file = |path: &std::path::Path| {
        Endpoint::new(EndpointType::File(crate::models::FileConfig {
            path: path.to_str().unwrap().to_string(),
            format: crate::models::FileFormat::Raw,
            ..Default::default()
        }))
    };

    let mut dead_leg = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: "http://127.0.0.1:1/dead".to_string(),
        request_timeout_ms: Some(500),
        ..Default::default()
    }));
    dead_leg.middlewares = vec![
        crate::models::Middleware::Retry(crate::models::RetryMiddleware {
            max_attempts: 2,
            initial_interval_ms: 1,
            max_interval_ms: 2,
            multiplier: 1.0,
        }),
        crate::models::Middleware::Dlq(Box::new(crate::models::DeadLetterQueueMiddleware {
            endpoint: raw_file(&dlq_path),
            ..Default::default()
        })),
    ];

    let output = Endpoint::new(EndpointType::Fanout(vec![raw_file(&good_path), dead_leg]));

    let handle = Route::new(raw_file(&in_path), output)
        .with_exit_on_empty(true)
        .with_batch_size(1)
        .with_reconnect_interval_ms(10)
        .run("test_fanout_http_leg_dlq")
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(30), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("route never finished");
    Route::stop("test_fanout_http_leg_dlq").await;

    let dlq = std::fs::read_to_string(&dlq_path).unwrap_or_default();
    assert!(
        dlq.contains('a'),
        "the http leg's own dlq never received the failed message, got {dlq:?}"
    );
}

/// A `Connection` failure is deliberately never dead-lettered: `retry` does not retry it
/// and `dlq` propagates it so the route reconnects instead of dead-lettering a whole
/// backlog while a sink is merely down. That has to hold identically inside and outside a
/// fanout — a leg must not be the reason a message stops reaching its dlq.
#[tokio::test]
async fn test_connection_failures_bypass_the_dlq_identically_in_and_out_of_a_fanout() {
    async fn dlq_content_for(in_fanout: bool) -> String {
        let factory_name = format!("conn_fail_{}", fast_uuid_v7::gen_id());
        let mut factory = MockEndpointFactory::new();
        factory.publisher_behavior = Arc::new(Mutex::new(|| {
            struct Disconnected;
            #[async_trait::async_trait]
            impl MessagePublisher for Disconnected {
                async fn send_batch(
                    &self,
                    _: Vec<crate::CanonicalMessage>,
                ) -> Result<SentBatch, PublisherError> {
                    Err(PublisherError::Connection(anyhow::anyhow!(
                        "Simulated connection loss"
                    )))
                }
                fn as_any(&self) -> &dyn Any {
                    self
                }
            }
            Ok(Box::new(Disconnected) as Box<dyn MessagePublisher>)
        }));
        register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let in_path = dir.path().join("in.jsonl");
        std::fs::write(&in_path, "a\n").unwrap();
        let dlq_path = dir.path().join("dlq.jsonl");
        let good_path = dir.path().join("good.jsonl");
        let raw_file = |path: &std::path::Path| {
            Endpoint::new(EndpointType::File(crate::models::FileConfig {
                path: path.to_str().unwrap().to_string(),
                format: crate::models::FileFormat::Raw,
                ..Default::default()
            }))
        };

        let mut failing = Endpoint::new(EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        });
        failing.middlewares = vec![
            crate::models::Middleware::Retry(crate::models::RetryMiddleware {
                max_attempts: 2,
                initial_interval_ms: 1,
                max_interval_ms: 2,
                multiplier: 1.0,
            }),
            crate::models::Middleware::Dlq(Box::new(crate::models::DeadLetterQueueMiddleware {
                endpoint: raw_file(&dlq_path),
                ..Default::default()
            })),
        ];
        let output = if in_fanout {
            Endpoint::new(EndpointType::Fanout(vec![raw_file(&good_path), failing]))
        } else {
            failing
        };

        let route_name = format!("conn_dlq_{in_fanout}");
        let handle = Route::new(raw_file(&in_path), output)
            .with_exit_on_empty(true)
            .with_batch_size(1)
            .with_reconnect_interval_ms(10)
            .run(&route_name)
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while handle.outcome().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        Route::stop(&route_name).await;
        std::fs::read_to_string(&dlq_path).unwrap_or_default()
    }

    assert_eq!(
        dlq_content_for(true).await,
        dlq_content_for(false).await,
        "a fanout leg must dead-letter a connection failure the same way a sole output does"
    );
}

/// Same as above but driven by an `http` webhook input, which is the shape the finding
/// was reported in — a request/reply consumer, not a file drain.
#[cfg(feature = "http")]
#[tokio::test]
async fn test_fanout_leg_dlq_works_behind_an_http_webhook_input() {
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let dir = tempfile::tempdir().unwrap();
    let good_path = dir.path().join("wh_good.jsonl");
    let dlq_path = dir.path().join("wh_dlq.jsonl");
    let raw_file = |path: &std::path::Path| {
        Endpoint::new(EndpointType::File(crate::models::FileConfig {
            path: path.to_str().unwrap().to_string(),
            format: crate::models::FileFormat::Raw,
            ..Default::default()
        }))
    };

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let input = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: format!("127.0.0.1:{port}"),
        fire_and_forget: true,
        ..Default::default()
    }));

    let mut dead_leg = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: "http://127.0.0.1:1/dead".to_string(),
        request_timeout_ms: Some(500),
        ..Default::default()
    }));
    dead_leg.middlewares = vec![
        crate::models::Middleware::Retry(crate::models::RetryMiddleware {
            max_attempts: 2,
            initial_interval_ms: 1,
            max_interval_ms: 2,
            multiplier: 1.0,
        }),
        crate::models::Middleware::Dlq(Box::new(crate::models::DeadLetterQueueMiddleware {
            endpoint: raw_file(&dlq_path),
            ..Default::default()
        })),
    ];
    let output = Endpoint::new(EndpointType::Fanout(vec![raw_file(&good_path), dead_leg]));

    let _handle = Route::new(input, output)
        .run("test_fanout_webhook_dlq")
        .await
        .unwrap();

    let addr = format!("127.0.0.1:{port}");
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let client = reqwest::Client::new();
    client
        .post(format!("http://{addr}/"))
        .body(r#"{"order_id":"o1"}"#)
        .send()
        .await
        .expect("webhook POST failed");

    let mut dlq = String::new();
    for _ in 0..200 {
        dlq = std::fs::read_to_string(&dlq_path).unwrap_or_default();
        if dlq.contains("o1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Route::stop("test_fanout_webhook_dlq").await;

    assert!(
        dlq.contains("o1"),
        "the fanout leg's dlq never received the failed message, got {dlq:?}"
    );
}

#[cfg(feature = "http")]
#[tokio::test]
async fn referenced_http_input_survives_transient_sink_failure_sequentially_and_concurrently() {
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    for concurrency in [1, 4] {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let addr = format!("127.0.0.1:{port}");
        let input_name = format!("referenced_http_{}", fast_uuid_v7::gen_id());
        register_endpoint(
            &input_name,
            Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
                url: addr.clone(),
                request_timeout_ms: Some(1_000),
                ..Default::default()
            })),
        );
        let input = Endpoint::new(EndpointType::Ref(input_name));
        let output = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
            url: "http://127.0.0.1:1/dead".to_string(),
            request_timeout_ms: Some(250),
            pass_through_status: true,
            ..Default::default()
        }));
        let route_name = format!(
            "referenced_http_listener_survives_{concurrency}_{}",
            fast_uuid_v7::gen_id()
        );
        let handle = Route::new(input, output)
            .with_concurrency(concurrency)
            .with_reconnect_interval_ms(10)
            .run(&route_name)
            .await
            .unwrap();

        for _ in 0..200 {
            if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        for attempt in 1..=2 {
            let response = reqwest::Client::new()
                .post(format!("http://{addr}/test"))
                .body("x")
                .send()
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "concurrency {concurrency} request {attempt} could not reach listener: {e}"
                    )
                });
            assert_eq!(
                response.status(),
                reqwest::StatusCode::BAD_GATEWAY,
                "concurrency {concurrency} request {attempt} should receive a request-level failure"
            );
            assert_eq!(
                handle.outcome(),
                None,
                "concurrency {concurrency} route stopped after request {attempt}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Route::stop(&route_name).await;
    }
}

#[test]
fn transient_sink_failures_keep_existing_etl_reconnect_policy() {
    let synchronous_http = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: "127.0.0.1:8081".to_string(),
        ..Default::default()
    }));
    let fire_and_forget_http = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: "127.0.0.1:8080".to_string(),
        fire_and_forget: true,
        ..Default::default()
    }));
    let streamable_http = Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
        url: "127.0.0.1:8082".to_string(),
        receive_streamable: true,
        ..Default::default()
    }));
    let grpc_server = Endpoint::new(EndpointType::Grpc(crate::models::GrpcConfig {
        url: "127.0.0.1:50051".to_string(),
        server_mode: true,
        ..Default::default()
    }));
    let websocket_server = Endpoint::new(EndpointType::WebSocket(crate::models::WebSocketConfig {
        url: "127.0.0.1:9000".to_string(),
        ..Default::default()
    }));

    for input in [
        &fire_and_forget_http,
        &streamable_http,
        &grpc_server,
        &websocket_server,
    ] {
        assert!(matches!(
            transient_publish_failure_policy(input, false),
            TransientPublishFailurePolicy::StopRoute
        ));
    }
    assert!(matches!(
        transient_publish_failure_policy(&synchronous_http, false),
        TransientPublishFailurePolicy::StopRoute
    ));

    let opted_in_nested_output = Endpoint::new(EndpointType::Fanout(vec![Endpoint::new(
        EndpointType::Http(crate::models::HttpConfig {
            url: "http://127.0.0.1:9001".to_string(),
            pass_through_status: true,
            ..Default::default()
        }),
    )]));
    assert!(output_passes_through_http_status("proxy", &opted_in_nested_output).unwrap());
    let mixed_output = Endpoint::new(EndpointType::Fanout(vec![
        Endpoint::new(EndpointType::Http(crate::models::HttpConfig {
            url: "http://127.0.0.1:9001".to_string(),
            pass_through_status: true,
            ..Default::default()
        })),
        Endpoint::new(EndpointType::Kafka(crate::models::KafkaConfig {
            url: "127.0.0.1:9092".to_string(),
            ..Default::default()
        })),
    ]));
    assert!(!output_passes_through_http_status("proxy", &mixed_output).unwrap());
    assert!(matches!(
        transient_publish_failure_policy(&synchronous_http, true),
        TransientPublishFailurePolicy::ReplyBadGateway
    ));

    let suffix = fast_uuid_v7::gen_id();
    let http_name = format!("policy_http_{suffix}");
    let http_alias = format!("policy_http_alias_{suffix}");
    register_endpoint(&http_name, synchronous_http);
    register_endpoint(&http_alias, Endpoint::new(EndpointType::Ref(http_name)));
    assert!(matches!(
        transient_publish_failure_policy(&Endpoint::new(EndpointType::Ref(http_alias)), true),
        TransientPublishFailurePolicy::ReplyBadGateway
    ));

    let memory_name = format!("policy_memory_{suffix}");
    register_endpoint(&memory_name, Endpoint::new_memory("policy-memory", 1));
    for input in [
        Endpoint::new(EndpointType::Ref(memory_name)),
        Endpoint::new(EndpointType::Ref(format!("missing_policy_input_{suffix}"))),
    ] {
        assert!(matches!(
            transient_publish_failure_policy(&input, true),
            TransientPublishFailurePolicy::StopRoute
        ));
    }
}

// The flip side of the test above: gating health on "the pass stayed up" must not
// leave a route that recovered stuck reporting the failure forever.
#[tokio::test(start_paused = true)]
async fn test_route_reports_healthy_again_after_it_recovers() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let factory_name = format!("recovering_{}", unique_id);

    // Fails the first connection, then serves a working publisher.
    let attempts = Arc::new(AtomicUsize::new(0));
    let mut factory = MockEndpointFactory::new();
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        struct OneShotFail;
        #[async_trait::async_trait]
        impl MessagePublisher for OneShotFail {
            async fn send_batch(
                &self,
                _: Vec<crate::CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Err(PublisherError::Connection(anyhow::anyhow!("first flap")))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Box::new(OneShotFail) as Box<dyn MessagePublisher>)
        } else {
            Ok(Box::new(NoOpPublisher) as Box<dyn MessagePublisher>)
        }
    }));
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let in_topic = format!("recovering_in_{}", unique_id);
    let input = Endpoint::new_memory(&in_topic, 10);
    let input_ch = input.channel().unwrap();
    let output = Endpoint {
        endpoint_type: EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        },
        middlewares: vec![],
        handler: None,
    };

    let handle = Route::new(input, output)
        .with_reconnect_interval_ms(10)
        .run("test_route_recovers")
        .await
        .unwrap();
    input_ch.send_message("one".into()).await.unwrap();

    // Provoke the failure, then let the replacement connection run past STABLE_RUN.
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::sleep(STABLE_RUN + Duration::from_secs(1)).await;

    let status = handle.status();
    assert!(
        status.healthy,
        "a route that recovered must not stay unhealthy: {:?}",
        status.error
    );
    assert!(status.error.is_none(), "stale error: {:?}", status.error);

    Route::stop("test_route_recovers").await;
}

#[tokio::test]
async fn test_non_retryable_handler_error_does_not_crash_route() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("bad_input_in_{}", unique_id);
    let out_topic = format!("bad_input_out_{}", unique_id); // Not used, but good practice

    let input = Endpoint::new_memory(&in_topic, 10);
    let output = Endpoint::new_memory(&out_topic, 10);

    // A handler that fails on specific input
    let handler = |msg: crate::CanonicalMessage| async move {
        if msg.get_payload_str() == "poison" {
            Err(HandlerError::NonRetryable(anyhow::anyhow!("Invalid input")))
        } else {
            Ok(crate::Handled::Publish(msg))
        }
    };

    let route = Route::new(input.clone(), output).with_handler(handler);
    route.deploy("test_invalid_input").await.unwrap();

    let input_ch = input.channel().unwrap();
    let out_channel = route.output.channel().unwrap();

    input_ch.send_message("poison".into()).await.unwrap();

    input_ch.send_message("valid".into()).await.unwrap();

    // Verify the valid message was processed and published
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(msg) = out_channel.drain_messages().pop() {
                return msg;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Timed out waiting for valid message to be processed");
    assert_eq!(received.get_payload_str(), "valid");
    Route::stop("test_invalid_input").await;
}

/// `handler_errors` sends a message the handler rejects to the `dlq`; without it the route
/// drops the message, instead of nacking it for redelivery forever.
#[tokio::test]
async fn a_dlq_with_handler_errors_takes_what_the_handler_rejects() {
    for handler_errors in [true, false] {
        let id = fast_uuid_v7::gen_id().to_string();
        let input = Endpoint::new_memory(&format!("hdlq_in_{id}"), 10);
        let dlq = Endpoint::new_memory(&format!("hdlq_dlq_{id}"), 10);
        let mut output = Endpoint::new_memory(&format!("hdlq_out_{id}"), 10);
        output.middlewares = vec![Middleware::Dlq(Box::new(
            crate::models::DeadLetterQueueMiddleware {
                endpoint: dlq.clone(),
                handler_errors,
            },
        ))];
        let poison_seen = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&poison_seen);
        let handler = move |msg: crate::CanonicalMessage| {
            let seen = Arc::clone(&seen);
            async move {
                if msg.get_payload_str() == "poison" {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err(HandlerError::NonRetryable(anyhow::anyhow!("Invalid input")))
                } else {
                    Ok(crate::Handled::Publish(msg))
                }
            }
        };
        let route = Route::new(input.clone(), output).with_handler(handler);
        let name = format!("handler_dlq_{id}");
        route.deploy(&name).await.unwrap();
        let input_ch = input.channel().unwrap();
        input_ch.send_message("poison".into()).await.unwrap();
        input_ch.send_message("valid".into()).await.unwrap();

        let out_channel = route.output.channel().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while out_channel.drain_messages().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the valid message was not published");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        Route::stop(&name).await;
        assert_eq!(
            poison_seen.load(Ordering::SeqCst),
            1,
            "the poison message came back"
        );

        let dead: Vec<_> = dlq.channel().unwrap().drain_messages();
        if handler_errors {
            assert_eq!(dead.len(), 1);
            assert_eq!(dead[0].get_payload_str(), "poison");
            assert!(
                dead[0]
                    .metadata
                    .get("mq_bridge.dlq.error")
                    .is_some_and(|e| e.contains("Invalid input"))
            );
        } else {
            assert!(dead.is_empty());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_dlq_and_retry_batch_integration() {
    use crate::models::{DeadLetterQueueMiddleware, Middleware, RetryMiddleware};
    use crate::traits::{MessagePublisher, PublisherError, SentBatch};
    use std::collections::HashMap;
    use std::sync::Mutex;

    // Mock publisher that fails messages with even-numbered IDs
    #[derive(Clone)]
    struct PartialFailPublisher {
        attempts: Arc<Mutex<HashMap<u128, usize>>>,
    }

    #[async_trait::async_trait]
    impl MessagePublisher for PartialFailPublisher {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let mut failed = Vec::new();
            let mut attempts = self.attempts.lock().unwrap();

            for msg in messages {
                let msg_num: u32 = serde_json::from_slice::<serde_json::Value>(&msg.payload)
                    .unwrap()["id"]
                    .as_u64()
                    .unwrap() as u32;

                let attempt_count = attempts.entry(msg.message_id).or_insert(0);
                *attempt_count += 1;

                if msg_num.is_multiple_of(2) {
                    // Fail even numbers
                    failed.push((
                        msg,
                        PublisherError::Retryable(anyhow::anyhow!("simulated failure")),
                    ));
                }
                // Odd numbers succeed implicitly by not being in `failed`
            }

            Ok(SentBatch::from_failures(failed))
        }
        async fn send(
            &self,
            _msg: CanonicalMessage,
        ) -> Result<crate::traits::Sent, PublisherError> {
            unimplemented!()
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    let in_topic = "batch_retry_dlq_in";
    let out_topic = "batch_retry_dlq_out";
    let dlq_topic = "batch_retry_dlq_dlq";

    let input = Endpoint::new_memory(in_topic, 10);
    let dlq_endpoint = Endpoint::new_memory(dlq_topic, 10);

    let mock_publisher = PartialFailPublisher {
        attempts: Arc::new(Mutex::new(HashMap::new())),
    };

    let mut output_with_middlewares = Endpoint::new_memory(out_topic, 10);
    output_with_middlewares.middlewares = vec![
        Middleware::Retry(RetryMiddleware {
            max_attempts: 2,
            initial_interval_ms: 1,
            ..Default::default()
        }),
        Middleware::Dlq(Box::new(DeadLetterQueueMiddleware {
            endpoint: dlq_endpoint.clone(),
            ..Default::default()
        })),
    ];

    let route = Route::new(input.clone(), output_with_middlewares).with_batch_size(4);
    // Inject the mock publisher into the route's output
    let final_publisher = crate::middleware::apply_middlewares_to_publisher(
        Box::new(mock_publisher.clone()),
        &route.output,
        "test_route",
    )
    .await
    .unwrap();

    // We need a way to run the route with our mocked publisher.
    // The simplest way is to manually drive the core logic.
    let (work_tx, work_rx) =
        async_channel::bounded::<(Vec<crate::CanonicalMessage>, BatchCommitFunc)>(1);
    let (seq_tx, _sequencer_handle) = spawn_sequencer(1);

    // Spawn a worker to process one batch
    tokio::spawn(async move {
        if let Ok((messages, commit)) = work_rx.recv().await {
            let batch_len = messages.len();
            match final_publisher.send_batch(messages).await {
                Ok(SentBatch::Ack) => {
                    let _ = commit(vec![MessageDisposition::Ack; batch_len]).await;
                }
                Ok(SentBatch::Partial { failed, .. }) => {
                    // In a real route, we'd map responses, but here we just care about failure.
                    let dispositions = if failed.is_empty() {
                        vec![MessageDisposition::Ack; batch_len]
                    } else {
                        // This is a simplification for the test. A real implementation
                        // would map dispositions based on message IDs.
                        vec![MessageDisposition::Nack; batch_len]
                    };
                    let _ = commit(dispositions).await;
                }
                Err(_) => {
                    let _ = commit(vec![MessageDisposition::Nack; batch_len]).await;
                }
            }
        }
    });

    let mut messages = Vec::new();
    for i in 1..=4 {
        // 1 (ok), 2 (fail), 3 (ok), 4 (fail)
        messages.push(CanonicalMessage::from_json(serde_json::json!({"id": i})).unwrap());
    }
    let commit = wrap_commit(
        Box::new(|_| Box::pin(async { Ok(()) })),
        0,
        seq_tx.clone(),
        None,
    );
    work_tx.send((messages, commit)).await.unwrap();

    let dlq_channel = dlq_endpoint.channel().unwrap();

    let start = std::time::Instant::now();
    while dlq_channel.len() < 2 {
        if start.elapsed() > std::time::Duration::from_secs(5) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let dlq_msgs = dlq_channel.drain_messages();

    assert_eq!(dlq_msgs.len(), 2, "Expected 2 messages to go to DLQ");

    let dlq_ids: std::collections::HashSet<u32> = dlq_msgs
        .iter()
        .map(|m| {
            serde_json::from_slice::<serde_json::Value>(&m.payload).unwrap()["id"]
                .as_u64()
                .unwrap() as u32
        })
        .collect();

    assert!(dlq_ids.contains(&2));
    assert!(dlq_ids.contains(&4));

    // Verify retry attempts
    let attempts = mock_publisher.attempts.lock().unwrap();
    // Messages 2 and 4 should be tried `max_attempts` times.
    assert_eq!(attempts.values().filter(|&&c| c == 2).count(), 2);
    // Messages 1 and 3 should be tried once.
    assert_eq!(attempts.values().filter(|&&c| c == 1).count(), 2);
}

/// A sink that rejects permanently with no DLQ configured drops the batch so
/// the route is not wedged re-reading a poison message — but the drop must
/// not be silent. The route still completes; it just carries the cause, so a
/// caller polling only `outcome` cannot mistake a discarded batch for a
/// clean delivery.
#[tokio::test(flavor = "multi_thread")]
async fn test_dropped_poison_batch_is_recorded_on_the_route_status() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("drop_in_{}", unique_id);
    let out_topic = format!("drop_out_{}", unique_id);
    let input = Endpoint::new_memory(&in_topic, 10);

    let mut output = Endpoint::new_memory(&out_topic, 10);
    output.middlewares = vec![Middleware::RandomPanic(RandomPanicMiddleware {
        mode: FaultMode::JsonFormatError,
        trigger_on_message: None,
        enabled: true,
        ..Default::default()
    })];

    let input_ch = input.channel().unwrap();
    input_ch.send_message("poison".into()).await.unwrap();

    let route = Route::new(input, output)
        .with_fault_injection(true)
        .with_exit_on_empty(true);
    let handle = route.run("test_dropped_poison_recorded").await.unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(outcome) = handle.outcome() {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the drain finishes rather than retrying the poison batch forever");

    assert_eq!(
        outcome,
        RouteOutcome::Completed,
        "dropping the batch lets the drain finish"
    );
    let error = handle.status().error.unwrap_or_default();
    assert!(
        error.contains("dropped 1 message"),
        "the discarded batch is reported, not silently swallowed: {error:?}"
    );
    assert!(
        error.contains("JSON format error"),
        "the reported cause names the underlying rejection: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_route_dlq_integration() {
    // Setup: Input -> [Panic(Disconnect) -> Retry -> DLQ] -> Output
    // Panic(Disconnect) simulates transient failure.
    // Retry handles it up to N times.
    // If max attempts reached, DLQ catches it.
    // Note: Middleware application order is [Panic, Retry, DLQ] in list to wrap as DLQ(Retry(Panic(Endpoint))).

    let unique_id = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("dlq_in_{}", unique_id);
    let out_topic = format!("dlq_out_{}", unique_id);
    let dlq_topic = format!("dlq_target_{}", unique_id);
    let input = Endpoint::new_memory(&in_topic, 10);
    let dlq_endpoint = Endpoint::new_memory(&dlq_topic, 10);

    let mut output = Endpoint::new_memory(&out_topic, 10);
    output.middlewares = vec![
        // Inner-most: Fail always
        Middleware::RandomPanic(RandomPanicMiddleware {
            mode: FaultMode::Timeout, // Returns Retryable error, does NOT cause route restart
            trigger_on_message: None, // Fail always
            enabled: true,
            ..Default::default()
        }),
        // Middle: Retry
        Middleware::Retry(crate::models::RetryMiddleware {
            max_attempts: 2,
            initial_interval_ms: 10,
            max_interval_ms: 100,
            multiplier: 1.0,
        }),
        // Outer-most: DLQ
        Middleware::Dlq(Box::new(crate::models::DeadLetterQueueMiddleware {
            endpoint: dlq_endpoint.clone(),
            ..Default::default()
        })),
    ];

    let route = Route::new(input.clone(), output).with_fault_injection(true);
    route.deploy("test_dlq_integration").await.unwrap();

    // Send message
    let input_ch = input.channel().unwrap();
    input_ch.send_message("fail_msg".into()).await.unwrap();

    // Verify:
    // Output channel is empty (msg failed to go there)
    // DLQ channel has message

    let dlq_ch = dlq_endpoint.channel().unwrap();

    // Wait for DLQ
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let batch = dlq_ch.drain_messages();
            if !batch.is_empty() {
                return batch[0].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Timed out waiting for DLQ");

    assert_eq!(received.get_payload_str(), "fail_msg");

    let out_ch_target = mq_bridge::endpoints::memory::get_or_create_channel(
        &mq_bridge::models::MemoryConfig::new(&out_topic, None),
    );
    assert!(out_ch_target.is_empty(), "Message should not reach target");

    Route::stop("test_dlq_integration").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_large_message_handling() {
    let unique_id = fast_uuid_v7::gen_id().to_string();
    let in_topic = format!("large_in_{}", unique_id);
    let out_topic = format!("large_out_{}", unique_id);

    let input = Endpoint::new_memory(&in_topic, 5); // Small capacity
    let output = Endpoint::new_memory(&out_topic, 5);

    let route = Route::new(input.clone(), output.clone());
    route.deploy("test_large_msg").await.unwrap();

    let large_payload = vec![b'x'; 5 * 1024 * 1024]; // 5MB
    let input_ch = input.channel().unwrap();

    input_ch
        .send_message(large_payload.clone().into())
        .await
        .unwrap();

    let mut verifier = route.connect_to_output("verifier").await.unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(10), verifier.receive())
        .await
        .expect("Timed out receiving large message")
        .unwrap();

    assert_eq!(received.message.payload.len(), large_payload.len());
    assert_eq!(received.message.payload, large_payload.as_slice());

    Route::stop("test_large_msg").await;
}

#[test]
fn test_map_responses_to_dispositions_unit() {
    test_map_responses_to_dispositions_logic();
}

// Creates a temporary SQLite file with a `messages` table, mirroring the
// setup used by the sqlx endpoint tests.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
async fn setup_drain_db() -> (tempfile::TempDir, String) {
    use sqlx::Connection;
    sqlx::any::install_default_drivers();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drain.db");

    #[cfg(windows)]
    let url = format!("sqlite:///{}", path.to_string_lossy().replace('\\', "/"));
    #[cfg(not(windows))]
    let url = format!("sqlite://{}", path.to_str().unwrap());

    drop(tokio::fs::File::create(&path).await.unwrap());

    let mut conn = sqlx::AnyConnection::connect(&url).await.unwrap();
    sqlx::query(
        "CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                payload BLOB NOT NULL,
                locked_until DATETIME,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    (dir, url)
}

// A sqlx -> memory route with exit_on_empty drains the source table and then
// completes on its own; all rows must arrive at the output.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
#[tokio::test]
async fn test_route_exit_on_empty_drains_and_stops() {
    use crate::endpoints::sqlx::SqlxPublisher;
    use crate::models::SqlxConfig;

    let (_dir, url) = setup_drain_db().await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };

    const N: usize = 25;
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    for i in 0..N {
        let msg = CanonicalMessage::new(format!("row-{i}").into_bytes(), None);
        publisher.send(msg).await.unwrap();
    }

    let out_topic = format!("drain_out_{}", fast_uuid_v7::gen_id());
    let input = Endpoint::new(EndpointType::Sqlx(config));
    let output = Endpoint::new_memory(&out_topic, 10);

    let route = Route::new(input, output)
        .with_batch_size(10)
        .with_exit_on_empty(true);

    // Drain the output concurrently so the route is never blocked on
    // memory-channel backpressure while it forwards rows.
    let mut verifier = route.connect_to_output("drain_verifier").await.unwrap();
    let collector = tokio::spawn(async move {
        let mut received = Vec::new();
        while received.len() < N {
            let item = tokio::time::timeout(Duration::from_secs(5), verifier.receive())
                .await
                .expect("timed out draining output")
                .expect("output stream closed early");
            received.push(item.message.get_payload_str().to_string());
            (item.commit)(MessageDisposition::Ack).await.unwrap();
        }
        received
    });

    let handle = route.run("drain_test").await.unwrap();

    // A supervisor holding the handle (rather than consuming it via `join`)
    // must be able to observe the drain, so poll the borrowing accessor.
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("route did not exit on its own after draining");

    // A drained batch job must report success, not just "no longer running".
    assert_eq!(handle.outcome(), Some(RouteOutcome::Completed));

    // The route future must complete on its own once the table is drained.
    handle.join().await.expect("route task panicked");

    // All N rows must have been forwarded to the memory output.
    let received = tokio::time::timeout(Duration::from_secs(5), collector)
        .await
        .expect("timed out collecting output")
        .expect("collector task panicked");
    assert_eq!(received.len(), N);
}

// Regression: without exit_on_empty, a drained route keeps polling and does
// not terminate on an empty batch.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
#[tokio::test]
async fn test_route_without_exit_on_empty_keeps_running() {
    use crate::models::SqlxConfig;

    let (_dir, url) = setup_drain_db().await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };

    let out_topic = format!("drain_out_running_{}", fast_uuid_v7::gen_id());
    let input = Endpoint::new(EndpointType::Sqlx(config));
    let output = Endpoint::new_memory(&out_topic, 10);

    let route = Route::new(input, output).with_batch_size(10);
    let handle = route.run("no_drain_test").await.unwrap();

    // Give the route time to poll past the drained (empty) table.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The route must still be running after the source is empty.
    assert_eq!(
        handle.outcome(),
        None,
        "route exited on empty batch without exit_on_empty set"
    );

    handle.stop().await;

    // An explicit stop must be distinguishable from a drain.
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("route did not exit after stop()");
    assert_eq!(handle.outcome(), Some(RouteOutcome::Stopped));

    Route::stop("no_drain_test").await;
}

// A plain SQLite table with an `id`/`payload` schema but NO `locked_until` lease
// column — used to exercise both queue-mode failure (Issue 3) and cursor-mode
// full-table reads (Issue 2).
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
async fn setup_plain_db(rows: usize) -> (tempfile::TempDir, String) {
    use sqlx::Connection;
    sqlx::any::install_default_drivers();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.db");

    #[cfg(windows)]
    let url = format!("sqlite:///{}", path.to_string_lossy().replace('\\', "/"));
    #[cfg(not(windows))]
    let url = format!("sqlite://{}", path.to_str().unwrap());

    drop(tokio::fs::File::create(&path).await.unwrap());

    let mut conn = sqlx::AnyConnection::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, payload TEXT NOT NULL)")
        .execute(&mut conn)
        .await
        .unwrap();
    for i in 0..rows {
        sqlx::query("INSERT INTO items (payload) VALUES (?)")
            .bind(format!("row-{i}"))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn.close().await.unwrap();
    (dir, url)
}

// Issue 3 (regression): a queue-mode SQLx source (`delete_after_read`, no
// `cursor_column`) on a table lacking the `locked_until` lease column hits an
// unrecoverable "no such column" error. It must fail fast (RouteOutcome::Failed)
// instead of reconnecting every reconnect_interval_ms forever.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
#[tokio::test]
async fn test_route_sqlite_missing_locked_until_fails_fast() {
    use crate::models::SqlxConfig;

    let (_dir, url) = setup_plain_db(5).await;
    let config = SqlxConfig {
        url,
        table: "items".to_string(),
        delete_after_read: true, // queue-lease mode
        ..Default::default()
    };

    let out_topic = format!("plain_fail_{}", fast_uuid_v7::gen_id());
    let input = Endpoint::new(EndpointType::Sqlx(config));
    let output = Endpoint::new_memory(&out_topic, 10);
    let route = Route::new(input, output)
        .with_exit_on_empty(true)
        // Short interval: a reconnect-loop regression times out fast instead of hanging.
        .with_reconnect_interval_ms(100);

    let handle = route.run("plain_fail_test").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("route did not fail fast on the missing-column error");
    assert_eq!(
        handle.outcome(),
        Some(RouteOutcome::Failed),
        "an unrecoverable schema error must terminate the route as Failed"
    );

    Route::stop("plain_fail_test").await;
}

// Issue 2: SQLite gets a full-table read via `cursor_column`, exactly like
// Postgres (the ETL path) — read mode is config-driven, not driver-specific. A
// cursor-mode drain of the plain table reads every row and exits Completed.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
#[tokio::test]
async fn test_route_sqlite_cursor_column_drains_full_table() {
    use crate::models::SqlxConfig;

    const N: usize = 25;
    let (_dir, url) = setup_plain_db(N).await;
    let config = SqlxConfig {
        url,
        table: "items".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some(format!("plain-cur-{}", fast_uuid_v7::gen_id())),
        ..Default::default()
    };

    let out_topic = format!("plain_cursor_{}", fast_uuid_v7::gen_id());
    let input = Endpoint::new(EndpointType::Sqlx(config));
    let output = Endpoint::new_memory(&out_topic, 10);
    let route = Route::new(input, output)
        .with_batch_size(10)
        .with_exit_on_empty(true);

    let mut verifier = route
        .connect_to_output("plain_cursor_verifier")
        .await
        .unwrap();
    let collector = tokio::spawn(async move {
        let mut received = 0usize;
        while received < N {
            let item = tokio::time::timeout(Duration::from_secs(5), verifier.receive())
                .await
                .expect("timed out draining output")
                .expect("output stream closed early");
            received += 1;
            (item.commit)(MessageDisposition::Ack).await.unwrap();
        }
        received
    });

    let handle = route.run("plain_cursor_test").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cursor route did not drain and exit");
    assert_eq!(handle.outcome(), Some(RouteOutcome::Completed));
    handle.join().await.expect("route task panicked");

    let received = tokio::time::timeout(Duration::from_secs(5), collector)
        .await
        .expect("timed out collecting output")
        .expect("collector task panicked");
    assert_eq!(received, N);
}

// exit_on_empty must stop the route in concurrent mode too, not just sequential:
// the drain reports empty so the reconnect loop stops instead of looping forever.
#[cfg(any(feature = "sqlite", feature = "sqlx"))]
#[tokio::test]
async fn test_route_exit_on_empty_drains_and_stops_concurrent() {
    use crate::endpoints::sqlx::SqlxPublisher;
    use crate::models::SqlxConfig;

    let (_dir, url) = setup_drain_db().await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };

    const N: usize = 25;
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    for i in 0..N {
        let msg = CanonicalMessage::new(format!("row-{i}").into_bytes(), None);
        publisher.send(msg).await.unwrap();
    }

    let out_topic = format!("drain_out_conc_{}", fast_uuid_v7::gen_id());
    let input = Endpoint::new(EndpointType::Sqlx(config));
    let output = Endpoint::new_memory(&out_topic, 10);

    let route = Route::new(input, output)
        .with_batch_size(10)
        .with_concurrency(4)
        .with_exit_on_empty(true);

    let mut verifier = route
        .connect_to_output("drain_verifier_conc")
        .await
        .unwrap();
    let collector = tokio::spawn(async move {
        let mut received = Vec::new();
        while received.len() < N {
            let item = tokio::time::timeout(Duration::from_secs(5), verifier.receive())
                .await
                .expect("timed out draining output")
                .expect("output stream closed early");
            received.push(item.message.get_payload_str().to_string());
            (item.commit)(MessageDisposition::Ack).await.unwrap();
        }
        received
    });

    let handle = route.run("drain_test_conc").await.unwrap();

    // The route future must complete on its own once the table is drained.
    tokio::time::timeout(Duration::from_secs(10), handle.join())
        .await
        .expect("concurrent route did not exit on its own after draining")
        .expect("route task panicked");

    let received = tokio::time::timeout(Duration::from_secs(5), collector)
        .await
        .expect("timed out collecting output")
        .expect("collector task panicked");
    assert_eq!(received.len(), N);
}

// A file -> memory route with exit_on_empty must drain the file and then stop
// on its own. Parameterized over the two watcher-backed consumer modes:
// Consume{delete:false} (Tail backend) and Consume{delete:true} (Queue backend).
async fn run_file_exit_on_empty(delete: bool) {
    use crate::models::{FileConfig, FileConsumerMode};

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("drain.log");
    const N: usize = 25;
    let contents: String = (0..N).map(|i| format!("row-{i}\n")).collect();
    tokio::fs::write(&file_path, contents.as_bytes())
        .await
        .unwrap();

    let input = Endpoint::new(EndpointType::File(FileConfig {
        path: file_path.to_str().unwrap().to_string(),
        mode: Some(FileConsumerMode::Consume { delete }),
        ..Default::default()
    }));
    let out_topic = format!("file_drain_out_{}", fast_uuid_v7::gen_id());
    let output = Endpoint::new_memory(&out_topic, 10);

    let route = Route::new(input, output)
        .with_batch_size(10)
        .with_exit_on_empty(true);

    let mut verifier = route
        .connect_to_output("file_drain_verifier")
        .await
        .unwrap();
    let collector = tokio::spawn(async move {
        let mut received = Vec::new();
        while received.len() < N {
            let item = tokio::time::timeout(Duration::from_secs(5), verifier.receive())
                .await
                .expect("timed out draining output")
                .expect("output stream closed early");
            received.push(item.message.get_payload_str().to_string());
            (item.commit)(MessageDisposition::Ack).await.unwrap();
        }
        received
    });

    let handle = route.run("file_drain_test").await.unwrap();

    // The route future must complete on its own once the file is drained.
    tokio::time::timeout(Duration::from_secs(10), handle.join())
        .await
        .expect("file route did not exit on its own after draining")
        .expect("route task panicked");

    let received = tokio::time::timeout(Duration::from_secs(5), collector)
        .await
        .expect("timed out collecting output")
        .expect("collector task panicked");
    assert_eq!(received.len(), N);
}

#[tokio::test]
async fn test_route_exit_on_empty_file_tail() {
    run_file_exit_on_empty(false).await;
}

#[tokio::test]
async fn test_route_exit_on_empty_file_queue() {
    run_file_exit_on_empty(true).await;
}

/// Only the route output's disconnect hook commits a load, so `load_mode` inside another
/// endpoint would lose its rows. The route refuses it at start.
#[test]
fn load_mode_inside_sequence_reader_or_agent_tool_is_refused() {
    use serde_json::json;
    let loading = json!({"sqlx": {"url": "sqlite::memory:", "table": "t", "load_mode": "replace"}});
    let tool = json!({"name": "save", "description": "d", "schema": {}, "endpoint": loading});
    let cases = [
        ("input", json!({"sequence": {"endpoints": [loading]}})),
        ("output", json!({"reader": loading})),
        (
            "output",
            json!({"llm_agent": {"model": "m", "tools": [tool]}}),
        ),
        (
            "output",
            json!({"ref": "load_nested_target", "middlewares": [{"dlq": {"endpoint": loading}}]}),
        ),
    ];
    for (side, nested) in cases {
        let nested: Endpoint = serde_json::from_value(nested).unwrap();
        let (input, output) = match side {
            "input" => (nested, Endpoint::new_memory("load_nested_out", 1)),
            _ => (Endpoint::new_memory("load_nested_in", 1), nested),
        };
        let route = Route::new(input, output).with_exit_on_empty(true);
        let err = route.check_load_mode("nested_sink", false).unwrap_err();
        assert!(
            format!("{err:#}").contains("`load_mode` is only supported"),
            "{err:#}"
        );
    }
}

/// A CSV source packs its records into `text/csv` blocks for a schema-only `transform` and a
/// `raw` file sink. The file must come out as the row path writes it, with quoted cells and a
/// bad row whose block falls back to rows. `retry` and an observing handler pass blocks on; a
/// `dlq` below `transform` keeps the last route on rows.
#[tokio::test]
async fn packed_csv_blocks_write_what_rows_write() {
    use serde_json::json;
    struct Observer;
    #[async_trait::async_trait]
    impl crate::traits::Handler for Observer {
        async fn handle(
            &self,
            msg: CanonicalMessage,
        ) -> Result<crate::Handled, crate::HandlerError> {
            Ok(crate::Handled::Publish(msg))
        }
        fn observe(&self, _: &[CanonicalMessage]) -> Option<crate::Passthrough> {
            Some(crate::Passthrough::Forward)
        }
        fn accepts_packed(&self, _: &str) -> crate::traits::PackSupport {
            crate::traits::PackSupport::Accept
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name,note,doc\n");
    for i in 0..1500 {
        match i {
            700 => csv.push_str("oops,bad,x,{}\n"),
            i if i % 7 == 0 => csv.push_str(&format!(
                "{i},\"n, \"\"{i}\"\"\",\"two\nlines\",\"{{\"\"k\"\": [{i}]}}\"\n"
            )),
            i if i % 5 == 0 => csv.push_str(&format!("{i},,,[]\n")),
            _ => csv.push_str(&format!("{i},n{i},ü,{i}\n")),
        }
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let typed = json!({"type": "object", "required": ["id"],
        "properties": {"id": {"type": "integer"}, "name": {"type": "string"}}});
    let nulls = json!({"type": "object", "properties": {"id": {"type": "integer"},
        "name": {"type": "string", "nullable": true},
        "doc": {"type": "string", "contentMediaType": "application/json"}}});
    let probe = |_name: &str| {
        #[cfg(feature = "test-utils")]
        return crate::support::probe::count(_name);
        #[cfg(not(feature = "test-utils"))]
        0
    };
    let rows = probe("transform.csv_block.rows");
    for (case, (batch, step)) in [
        (64, json!({"schema": typed})),
        (600, json!({"schema": typed})),
        (600, json!({"schema": nulls, "coerce_empty_as_null": true})),
    ]
    .into_iter()
    .enumerate()
    {
        let mut written = Vec::new();
        for (name, wrapper) in [
            ("packed", json!({"retry": {}})),
            ("observed", json!({"timeout": {"timeout_ms": 20000}})),
            ("rows", json!({"dlq": {"endpoint": {"null": null}}})),
        ] {
            let out = dir.path().join(format!("{name}{case}.jsonl"));
            let middlewares = match name {
                "rows" => vec![wrapper, json!({"transform": step})],
                _ => vec![json!({"transform": step}), wrapper],
            };
            let input: Endpoint =
                serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
            let output: Endpoint = serde_json::from_value(
                json!({"file": {"path": out, "format": "raw"}, "middlewares": middlewares}),
            )
            .unwrap();
            let mut route = Route::new(input, output)
                .with_batch_size(batch)
                .with_exit_on_empty(true);
            if name == "observed" {
                route = route.with_handler(Observer);
            }
            let direct = probe("transform.csv_block.typed");
            let handle = route
                .run(&format!("packed_csv_{name}_{}", fast_uuid_v7::gen_id()))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(20), handle.join())
                .await
                .expect("route did not drain")
                .expect("route task panicked");
            written.push(tokio::fs::read_to_string(&out).await.unwrap());
            assert!(
                !cfg!(feature = "test-utils")
                    || name == "rows"
                    || probe("transform.csv_block.typed") > direct,
                "{name}: {step}"
            );
        }
        assert_eq!(written[0], written[2], "batch {batch}, {step}");
        assert_eq!(written[1], written[2], "batch {batch}, {step}");
        assert_eq!(written[0].lines().count(), 1499, "the bad row is dropped");
        assert!(
            written[0].starts_with("{\"id\":0,\"name\":\"n, \\\"0\\\"\",\"note\":\"two\\nlines\",")
        );
    }
    if cfg!(feature = "test-utils") {
        assert!(
            probe("transform.csv_block.rows") > rows,
            "the bad row's block fell back"
        );
    }
}

/// A schema-only `transform` hands a Parquet `object_store` Arrow blocks typed by the schema.
/// They hold the values the row path writes; a bad row and an integer beyond i64 fail alone.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn packed_csv_blocks_reach_parquet_as_typed_arrow_blocks() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name,score,ok,doc,extra\n");
    for i in 0..1500 {
        match i {
            700 => csv.push_str("oops,bad,1,true,{},x\n"),
            900 => csv.push_str("18446744073709551615,big,1,true,{},x\n"),
            i if i % 7 == 0 => csv.push_str(&format!(
                "{i},\"n, \"\"{i}\"\"\",-0,1,\"{{\"\"k\"\": [{i}]}}\",\"two\nlines\"\n"
            )),
            i if i % 5 == 0 => csv.push_str(&format!("{i},,,,[],\n")),
            _ => csv.push_str(&format!("{i},n{i},{i}.25,false,{i},ü\n")),
        }
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let schema = json!({"type": "object", "required": ["id"], "properties": {
        "id": {"type": "integer"}, "name": {"type": "string", "nullable": true},
        "score": {"type": "number", "nullable": true}, "ok": {"type": "boolean", "nullable": true},
        "doc": {"type": "string", "contentMediaType": "application/json"}}});
    let step = json!({"transform": {"schema": schema, "coerce_empty_as_null": true}});
    let probe = |_name: &str| {
        #[cfg(feature = "test-utils")]
        return crate::support::probe::count(_name);
        #[cfg(not(feature = "test-utils"))]
        0
    };
    let mut written = Vec::new();
    for (name, middlewares) in [
        ("packed", vec![step.clone()]),
        (
            "rows",
            vec![json!({"dlq": {"endpoint": {"null": null}}}), step.clone()],
        ),
    ] {
        let out = dir.path().join(name);
        std::fs::create_dir(&out).unwrap();
        let input: Endpoint =
            serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
        let output: Endpoint = serde_json::from_value(json!({"object_store": {
            "url": format!("file://{}", out.display()), "format": "parquet"},
            "middlewares": middlewares}))
        .unwrap();
        let arrow = probe("transform.csv_block.arrow");
        let handle = Route::new(input, output)
            .with_batch_size(600)
            .with_exit_on_empty(true)
            .run(&format!("arrow_csv_{name}_{}", fast_uuid_v7::gen_id()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), handle.join())
            .await
            .expect("route did not drain")
            .expect("route task panicked");
        assert!(
            !cfg!(feature = "test-utils")
                || name == "rows"
                || probe("transform.csv_block.arrow") > arrow
        );
        let (mut rows, mut dirs) = (Vec::new(), vec![out]);
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let body = std::fs::read(path).unwrap();
                for row in crate::support::parquet::decode_rows(body, None).unwrap() {
                    rows.push(serde_json::from_slice::<Value>(&row.payload).unwrap());
                }
            }
        }
        // The row path writes `id` as text in the object that holds the integer beyond i64.
        rows.sort_by_key(|row| (row["id"].as_u64()).or_else(|| row["id"].as_str()?.parse().ok()));
        written.push(rows);
    }
    let (packed, rows) = (&written[0], &written[1]);
    assert_eq!(
        packed.len(),
        1498,
        "the bad row and the integer beyond i64 fail alone"
    );
    assert_eq!(
        rows.len(),
        1499,
        "the row path keeps the integer beyond i64"
    );
    let rows: Vec<&Value> = rows.iter().filter(|row| row["name"] != "big").collect();
    // Typed by the schema: `score` stays a float, `doc` is the document's text.
    let same = |a: &Value, b: &Value| match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::String(a), Value::String(b)) if a != b => {
            serde_json::from_str::<Value>(a).ok() == serde_json::from_str::<Value>(b).ok()
        }
        (Value::String(text), other) | (other, Value::String(text)) if !other.is_string() => {
            serde_json::from_str::<Value>(text).ok().as_ref() == Some(other)
        }
        _ => a == b,
    };
    for (a, b) in packed.iter().zip(&rows) {
        for (key, value) in a.as_object().unwrap() {
            assert!(same(value, &b[key]), "{key}: {value} vs {}", b[key]);
        }
    }
    assert_eq!(
        packed[0]["score"].as_f64().map(f64::is_sign_negative),
        Some(true)
    );
    assert_eq!(packed[1]["score"], json!(1.25));
    assert!(
        packed.iter().all(|row| row["doc"].is_string()),
        "doc is text"
    );
}

/// Without a `transform`, a CSV file reaches Parquet as Arrow blocks of text columns, named by
/// source position: in name order, the rows the row path writes, for quoted, short, long and
/// blank records.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn csv_reaches_parquet_as_text_blocks_named_like_rows() {
    use serde_json::{Value, json};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name,note\n");
    for i in 0..1500 {
        match i {
            i if i % 7 == 0 => csv.push_str(&format!("{i},\"n, \"\"{i}\"\"\",\"two\nlines\"\n")),
            i if i % 11 == 0 => csv.push_str(&format!("{i}\n\n")),
            i if i % 13 == 0 => csv.push_str(&format!("{i},a,b,extra\n")),
            _ => csv.push_str(&format!("{i},ü{i},\n")),
        }
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let mut written = Vec::new();
    for (name, middlewares) in [
        ("packed", vec![]),
        ("rows", vec![json!({"dlq": {"endpoint": {"null": null}}})]),
    ] {
        let out = dir.path().join(name);
        std::fs::create_dir(&out).unwrap();
        let input: Endpoint =
            serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
        let output: Endpoint = serde_json::from_value(json!({"object_store": {
            "url": format!("file://{}", out.display()), "format": "parquet"},
            "middlewares": middlewares}))
        .unwrap();
        let handle = Route::new(input, output)
            .with_batch_size(600)
            .with_exit_on_empty(true)
            .run(&format!(
                "csv_text_blocks_{name}_{}",
                fast_uuid_v7::gen_id()
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), handle.join())
            .await
            .expect("route did not drain")
            .expect("route task panicked");
        let (mut objects, mut dirs) = (Vec::new(), vec![out.clone()]);
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let rows: Vec<Value> =
                    (crate::support::parquet::decode_rows(std::fs::read(&path).unwrap(), None))
                        .unwrap()
                        .iter()
                        .map(|row| serde_json::from_slice(&row.payload).unwrap())
                        .collect();
                let key = path.strip_prefix(&out).unwrap().display().to_string();
                objects.push((key, rows));
            }
        }
        objects.sort_by(|a, b| a.0.cmp(&b.0));
        written.push(
            objects
                .into_iter()
                .flat_map(|(_, rows)| rows)
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(written[0].len(), 1500);
    assert_eq!(written[0], written[1]);
}

/// Objects named by source position keep their names when a rejecting transform sits in
/// front: the transform's blocks carry no positions, so the source hands it rows.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn rejecting_transform_keeps_source_position_names() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name\n");
    for i in 0..1500 {
        match i % 10 {
            0 => csv.push_str(&format!("x{i},n{i}\n")),
            _ => csv.push_str(&format!("{i},n{i}\n")),
        }
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let input: Endpoint =
        serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
    let output: Endpoint = serde_json::from_value(json!({"object_store": {
        "url": format!("file://{}", out.display()), "format": "parquet",
        "name_by": "source_position"},
        "middlewares": [{"transform": {"on_error": "reject", "schema": {"type": "object",
            "properties": {"id": {"type": "integer"}, "name": {"type": "string"}}}}}]}))
    .unwrap();
    let handle = Route::new(input, output)
        .with_batch_size(600)
        .with_exit_on_empty(true)
        .run(&format!(
            "csv_rejecting_positions_{}",
            fast_uuid_v7::gen_id()
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), handle.join())
        .await
        .expect("route did not drain")
        .expect("route task panicked");
    let (mut ids, mut dirs) = (Vec::new(), vec![out.clone()]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let rows = crate::support::parquet::decode_rows(std::fs::read(&path).unwrap(), None);
            for row in rows.unwrap() {
                let row: serde_json::Value = serde_json::from_slice(&row.payload).unwrap();
                ids.push((name.clone(), row["id"].as_i64().expect("typed id")));
            }
        }
    }
    let mut written: Vec<i64> = ids.iter().map(|(_, id)| *id).collect();
    written.sort_unstable();
    assert_eq!(
        written,
        (0..1500).filter(|i| i % 10 != 0).collect::<Vec<_>>()
    );
    // Each object's name holds the record range of exactly the rows in it.
    for (name, id) in &ids {
        let record = *id as u64;
        let mut range = name.trim_end_matches(".parquet").rsplit('-');
        let end: u64 = range.next().unwrap().parse().unwrap();
        let start: u64 = range.next().unwrap().parse().unwrap();
        assert!(
            (start..=end).contains(&record),
            "{name} holds record {record}"
        );
    }
}

/// The batch that holds the CSV header packs too, so a rolled Parquet object takes Arrow
/// blocks only and keeps every row: one that started with rows refused the blocks after.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn packed_csv_rolls_every_row_into_parquet() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let csv: String = std::iter::once("id,name\n".to_string())
        .chain((0..3000).map(|i| format!("{i},n{i}\n")))
        .collect();
    tokio::fs::write(&source, csv).await.unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let input: Endpoint =
        serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
    let schema = json!({"type": "object", "properties": {"id": {"type": "integer"}}});
    let output: Endpoint = serde_json::from_value(json!({"object_store": {
        "url": format!("file://{}", out.display()), "format": "parquet",
        "roll_interval_ms": 60000},
        "middlewares": [{"transform": {"schema": schema}}]}))
    .unwrap();
    let handle = Route::new(input, output)
        .with_batch_size(1000)
        .with_exit_on_empty(true)
        .run(&format!("arrow_csv_roll_{}", fast_uuid_v7::gen_id()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), handle.join())
        .await
        .expect("route did not drain")
        .expect("route task panicked");
    let (mut rows, mut dirs) = (0, vec![out]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let body = std::fs::read(path).unwrap();
                rows += crate::support::parquet::decode_rows(body, None)
                    .unwrap()
                    .len();
            }
        }
    }
    assert_eq!(rows, 3000);
}

/// A CSV file's Arrow blocks carry record positions: named by source position, every row
/// gets the record number the row path gives it, blank lines included, and a replay into
/// the same prefix writes nothing again.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn csv_text_blocks_number_records_like_rows_and_replay_writes_nothing() {
    use serde_json::json;
    use std::collections::BTreeMap;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name\n");
    for i in 0..1500 {
        match i {
            i if i % 7 == 0 => csv.push_str(&format!("{i},\"two\nlines\"\n")),
            i if i % 11 == 0 => csv.push_str(&format!("{i},n\n\n")),
            _ => csv.push_str(&format!("{i},n{i}\n")),
        }
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let run = |out: std::path::PathBuf, middlewares: serde_json::Value| {
        let source = source.clone();
        async move {
            let input: Endpoint =
                serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
            let output: Endpoint = serde_json::from_value(json!({"object_store": {
                "url": format!("file://{}", out.display()), "format": "parquet",
                "name_by": "source_position"},
                "middlewares": middlewares}))
            .unwrap();
            let handle = Route::new(input, output)
                .with_batch_size(600)
                .with_exit_on_empty(true)
                .run(&format!("csv_block_positions_{}", fast_uuid_v7::gen_id()))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(20), handle.join())
                .await
                .expect("route did not drain")
                .expect("route task panicked");
        }
    };
    // Record number of each id, read from the name of the object holding it.
    let records = |out: &std::path::Path| {
        let mut records = BTreeMap::new();
        for path in object_paths(out) {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let mut range = name.trim_end_matches(".parquet").rsplit('-');
            let end: u64 = range.next().unwrap().parse().unwrap();
            let start: u64 = range.next().unwrap().parse().unwrap();
            let rows =
                crate::support::parquet::decode_rows(std::fs::read(&path).unwrap(), None).unwrap();
            assert_eq!(rows.len() as u64, end - start + 1, "{name}");
            for (offset, row) in rows.iter().enumerate() {
                let row: serde_json::Value = serde_json::from_slice(&row.payload).unwrap();
                let fresh = records.insert(row["id"].to_string(), start + offset as u64);
                assert!(fresh.is_none(), "{name}");
            }
        }
        records
    };
    // What the source hands the sink once both legs have negotiated, as `run` would.
    let first_batch_is_arrow = |out: std::path::PathBuf, middlewares: serde_json::Value| {
        let source = source.clone();
        async move {
            let input: Endpoint =
                serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
            let output: Endpoint = serde_json::from_value(json!({"object_store": {
                "url": format!("file://{}", out.display()), "format": "parquet",
                "name_by": "source_position"},
                "middlewares": middlewares}))
            .unwrap();
            let name = format!("csv_block_probe_{}", fast_uuid_v7::gen_id());
            let mut consumer = crate::endpoints::create_consumer_from_route_with_source_metadata(
                &name, &input, true,
            )
            .await
            .unwrap();
            let publisher = crate::endpoints::create_publisher_from_route_with_source_position(
                &name, &output, true,
            )
            .await
            .unwrap();
            consumer.offer_packed(&|format| publisher.accepts_packed(format));
            let batch = consumer.receive_batch(600).await.unwrap();
            let arrow = crate::support::pack::ARROW_STREAM;
            !batch.messages.is_empty()
                && (batch.messages.iter()).all(|m| crate::support::pack::is_block(m, arrow))
        }
    };
    let (packed, rows) = (dir.path().join("packed"), dir.path().join("rows"));
    std::fs::create_dir(&packed).unwrap();
    std::fs::create_dir(&rows).unwrap();
    let probe = dir.path().join("probe");
    std::fs::create_dir(&probe).unwrap();
    assert!(first_batch_is_arrow(probe.clone(), json!([])).await);
    assert!(!first_batch_is_arrow(probe, json!([{"dlq": {"endpoint": {"null": null}}}])).await);
    run(packed.clone(), json!([])).await;
    run(rows.clone(), json!([{"dlq": {"endpoint": {"null": null}}}])).await;
    let written = records(&packed);
    assert_eq!(written.len(), 1500);
    assert_eq!(written, records(&rows));

    let before = object_paths(&packed);
    run(packed.clone(), json!([])).await;
    assert_eq!(object_paths(&packed), before);
}

#[cfg(feature = "parquet")]
/// The files under `out`, sorted.
fn object_paths(out: &std::path::Path) -> Vec<std::path::PathBuf> {
    let (mut names, mut dirs) = (Vec::new(), vec![out.to_path_buf()]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => dirs.push(path),
                false => names.push(path),
            }
        }
    }
    names.sort();
    names
}

/// A run of blank lines long enough to fill a whole block makes no block, rather than
/// turning its batch into rows that a rolled Parquet object of Arrow blocks refuses.
#[cfg(feature = "parquet")]
#[tokio::test]
async fn blank_lines_between_csv_blocks_keep_every_row() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let mut csv = String::from("id,name\n");
    for i in 0..3000 {
        if i == 1500 {
            csv.push_str(&"\n".repeat(600));
        }
        csv.push_str(&format!("{i},n{i}\n"));
    }
    tokio::fs::write(&source, csv).await.unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let input: Endpoint =
        serde_json::from_value(json!({"file": {"path": source, "format": "csv"}})).unwrap();
    let output: Endpoint = serde_json::from_value(json!({"object_store": {
        "url": format!("file://{}", out.display()), "format": "parquet",
        "roll_interval_ms": 60000, "name_by": "write_time"}}))
    .unwrap();
    let handle = Route::new(input, output)
        .with_batch_size(1000)
        .with_exit_on_empty(true)
        .run(&format!("csv_blank_blocks_{}", fast_uuid_v7::gen_id()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), handle.join())
        .await
        .expect("route did not drain")
        .expect("route task panicked");
    let (mut ids, mut dirs) = (Vec::new(), vec![out]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let rows = crate::support::parquet::decode_rows(std::fs::read(path).unwrap(), None);
            for row in rows.unwrap() {
                let row: serde_json::Value = serde_json::from_slice(&row.payload).unwrap();
                ids.push(row["id"].as_str().unwrap().parse::<u32>().unwrap());
            }
        }
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..3000).collect::<Vec<_>>());
}

/// A shutdown during the pause after an empty read stops the route at once.
#[tokio::test]
async fn shutdown_does_not_wait_for_the_empty_batch_pause() {
    use crate::endpoints::memory::MemoryPublisher;
    struct Empty;
    #[async_trait::async_trait]
    impl MessageConsumer for Empty {
        async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
            Ok(ReceivedBatch {
                messages: Vec::new(),
                commit: Box::new(|_| Box::pin(async { Ok(()) })),
            })
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
    for concurrency in [1, 4] {
        let mut options = RouteOptions::default().with_concurrency(concurrency);
        options.empty_batch_delay_ms = 10_000;
        let to = format!("empty_pause_{concurrency}");
        let handle = crate::route::run_with_connect("empty_pause", &options, move || {
            let to = to.clone();
            async move {
                let consumer: Box<dyn MessageConsumer> = Box::new(Empty);
                let publisher: Arc<dyn MessagePublisher> =
                    Arc::new(MemoryPublisher::new_local(&to, 10));
                Ok((consumer, publisher))
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stopped = tokio::time::timeout(Duration::from_secs(1), async {
            handle.stop().await;
            handle.join().await.unwrap();
        });
        assert!(
            stopped.await.is_ok(),
            "concurrency {concurrency}: the shutdown waited for the pause"
        );
    }
}

#[tokio::test]
async fn a_panic_during_shutdown_shows_in_the_status() {
    use crate::endpoints::memory::MemoryPublisher;
    struct PanicsOnDisconnect;
    #[async_trait::async_trait]
    impl MessageConsumer for PanicsOnDisconnect {
        async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
            std::future::pending().await
        }
        fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
            Some(Box::pin(async { panic!("disconnect hook panicked") }))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
    let options = RouteOptions::default();
    let handle = crate::route::run_with_connect("panic_on_shutdown", &options, || async {
        let consumer: Box<dyn MessageConsumer> = Box::new(PanicsOnDisconnect);
        let publisher: Arc<dyn MessagePublisher> =
            Arc::new(MemoryPublisher::new_local("panic_on_shutdown_out", 10));
        Ok((consumer, publisher))
    })
    .await
    .unwrap();
    handle.stop().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(handle.outcome(), Some(RouteOutcome::Failed));
    let status = handle.status();
    assert!(!status.healthy);
    let error = status.error.unwrap_or_default();
    assert!(error.contains("disconnect hook panicked"), "{error}");
}

#[test]
fn a_schema_only_input_transform_moves_to_the_output_unless_that_changes_the_route() {
    use crate::route::schema_transform_to_output;
    let transform = |config: serde_json::Value| -> Middleware {
        serde_json::from_value(serde_json::json!({ "transform": config })).unwrap()
    };
    let schema = || transform(serde_json::json!({ "schema": { "type": "object" } }));
    let endpoints = || {
        let mut input = Endpoint::new_memory("schema_move_in", 1);
        input.middlewares = vec![schema()];
        (input, Endpoint::new_memory("schema_move_out", 1))
    };

    let (mut input, mut output) = endpoints();
    assert!(schema_transform_to_output(&mut input, &mut output));
    assert!(input.middlewares.is_empty());
    assert!(matches!(
        output.middlewares.last(),
        Some(Middleware::Transform(_))
    ));

    let (mut input, mut output) = endpoints();
    input.middlewares = vec![transform(
        serde_json::json!({ "mapping": { "a": "$.b" }, "schema": { "type": "object" } }),
    )];
    assert!(!schema_transform_to_output(&mut input, &mut output));

    let (mut input, mut output) = endpoints();
    output.middlewares = vec![Middleware::Dlq(Box::new(
        crate::models::DeadLetterQueueMiddleware {
            endpoint: Endpoint::new_memory("schema_move_dlq", 1),
            ..Default::default()
        },
    ))];
    assert!(!schema_transform_to_output(&mut input, &mut output));
    assert_eq!(input.middlewares.len(), 1);

    let (mut input, mut output) = endpoints();
    output.handler = Some(Arc::new(|msg: crate::CanonicalMessage| async move {
        Ok(crate::Handled::Publish(msg))
    }));
    assert!(!schema_transform_to_output(&mut input, &mut output));
}

/// A sink that fails one message of the last batch transiently, once, while the route reads the
/// end of the file: with `retry` the route nacks it and goes on, and reads it again.
#[tokio::test]
async fn a_message_nacked_after_a_file_drains_is_read_again() {
    struct FailsOnceSink {
        failed: AtomicBool,
        delivered: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl MessagePublisher for FailsOnceSink {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let fails = !self.failed.load(Ordering::SeqCst)
                && messages.iter().any(|m| m.get_payload_str() == "18");
            if fails {
                // Long enough for the route to read the end of the file meanwhile.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let mut failed = Vec::new();
            let mut delivered = self.delivered.lock().unwrap();
            for message in messages {
                if message.get_payload_str() == "18" && !self.failed.swap(true, Ordering::SeqCst) {
                    let err = PublisherError::Retryable(anyhow::anyhow!("busy"));
                    failed.push((message, err));
                } else {
                    delivered.push(message.get_payload_str().to_string());
                }
            }
            Ok(match failed.is_empty() {
                true => SentBatch::Ack,
                false => SentBatch::Partial {
                    responses: None,
                    failed,
                },
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    let id = fast_uuid_v7::gen_id().to_string();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.jsonl");
    let lines: Vec<String> = (0..20).map(|i| i.to_string()).collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

    let delivered = Arc::new(Mutex::new(Vec::new()));
    let mut factory = MockEndpointFactory::new();
    let sink_delivered = Arc::clone(&delivered);
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        Ok(Box::new(FailsOnceSink {
            failed: AtomicBool::new(false),
            delivered: Arc::clone(&sink_delivered),
        }) as Box<dyn MessagePublisher>)
    }));
    let factory_name = format!("fails_once_{id}");
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input: Endpoint = serde_json::from_value(serde_json::json!({
        "file": { "path": path.to_str().unwrap(), "format": "payload" }
    }))
    .unwrap();
    let mut output = Endpoint::new(EndpointType::Custom {
        name: factory_name,
        config: serde_json::Value::Null,
    });
    output.middlewares = vec![
        serde_json::from_value(serde_json::json!({ "retry": { "max_attempts": 1 } })).unwrap(),
    ];
    let mut route = Route::new(input, output).with_batch_size(4);
    route.options.exit_on_empty = true;

    let handle = route.run(&format!("nack_after_drain_{id}")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the route did not finish");
    assert_eq!(handle.outcome(), Some(RouteOutcome::Completed));
    let mut delivered = delivered.lock().unwrap().clone();
    delivered.sort_by_key(|p| p.parse::<usize>().unwrap());
    assert_eq!(delivered, lines);
}

/// A message failed both for good and transiently, as a block with a refused and a busy row
/// is, is nacked and comes again: it is not dropped, so it isn't counted as dropped either.
#[tokio::test]
async fn a_nacked_message_with_a_permanent_failure_is_not_counted_as_dropped() {
    struct MixedFailureSink {
        failed: Arc<AtomicBool>,
        delivered: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl MessagePublisher for MixedFailureSink {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let mut failed = Vec::new();
            let mut delivered = self.delivered.lock().unwrap();
            for message in messages {
                if message.get_payload_str() == "3" && !self.failed.swap(true, Ordering::SeqCst) {
                    let refused = anyhow::anyhow!("row refused");
                    failed.push((message.clone(), PublisherError::NonRetryable(refused)));
                    failed.push((message, PublisherError::Retryable(anyhow::anyhow!("busy"))));
                } else {
                    delivered.push(message.get_payload_str().to_string());
                }
            }
            Ok(match failed.is_empty() {
                true => SentBatch::Ack,
                false => SentBatch::Partial {
                    responses: None,
                    failed,
                },
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    let id = fast_uuid_v7::gen_id().to_string();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.jsonl");
    let lines: Vec<String> = (0..8).map(|i| i.to_string()).collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

    let delivered = Arc::new(Mutex::new(Vec::new()));
    let failed = Arc::new(AtomicBool::new(false));
    let mut factory = MockEndpointFactory::new();
    let (sink_delivered, sink_failed) = (Arc::clone(&delivered), Arc::clone(&failed));
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        Ok(Box::new(MixedFailureSink {
            failed: Arc::clone(&sink_failed),
            delivered: Arc::clone(&sink_delivered),
        }) as Box<dyn MessagePublisher>)
    }));
    let factory_name = format!("mixed_failure_{id}");
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let input: Endpoint = serde_json::from_value(serde_json::json!({
        "file": { "path": path.to_str().unwrap(), "format": "payload" }
    }))
    .unwrap();
    let mut output = Endpoint::new(EndpointType::Custom {
        name: factory_name,
        config: serde_json::Value::Null,
    });
    output.middlewares = vec![
        serde_json::from_value(serde_json::json!({ "retry": { "max_attempts": 1 } })).unwrap(),
    ];
    let mut route = Route::new(input, output).with_batch_size(4);
    route.options.exit_on_empty = true;

    let handle = route.run(&format!("mixed_failure_{id}")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the route did not finish");
    assert!(failed.load(Ordering::SeqCst), "the sink never failed");
    let mut delivered = delivered.lock().unwrap().clone();
    delivered.sort_by_key(|p| p.parse::<usize>().unwrap());
    delivered.dedup();
    assert_eq!(delivered, lines);
    assert_eq!(handle.dropped().total, 0, "{:?}", handle.status().error);
}

/// A file drain whose sink breaks after two batches: the route reconnects and the file goes on
/// after what was committed, so every row arrives once and the CSV header stays a header,
/// in rows and in packed `text/csv` blocks.
#[tokio::test]
async fn a_reconnect_resumes_a_file_after_its_committed_rows() {
    struct BreakingSink {
        first: bool,
        sends: AtomicUsize,
        packed: bool,
        delivered: Arc<Mutex<Vec<u64>>>,
        blocks: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl MessagePublisher for BreakingSink {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            if self.first && self.sends.fetch_add(1, Ordering::SeqCst) >= 2 {
                return Err(PublisherError::Connection(anyhow::anyhow!(
                    "broker restarted"
                )));
            }
            let mut delivered = self.delivered.lock().unwrap();
            for message in &messages {
                let payload = message.get_payload_str();
                if crate::support::pack::is_block(message, crate::support::pack::CSV) {
                    self.blocks.fetch_add(1, Ordering::SeqCst);
                    let rows = payload.lines().skip(1);
                    delivered.extend(
                        rows.map(|row| row.split(',').next().unwrap().parse::<u64>().unwrap()),
                    );
                } else {
                    let row: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    delivered.push(row["id"].as_str().unwrap().parse().unwrap());
                }
            }
            Ok(SentBatch::Ack)
        }

        fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
            match self.packed && format == crate::support::pack::CSV {
                true => crate::traits::PackSupport::Accept,
                false => crate::traits::PackSupport::Unsupported("test sink".into()),
            }
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    for (concurrency, packed) in [(1, false), (4, false), (1, true), (4, true)] {
        let id = fast_uuid_v7::gen_id().to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.csv");
        let rows: Vec<String> = (0..30).map(|i| format!("{i},row {i}")).collect();
        std::fs::write(&path, format!("id,name\n{}\n", rows.join("\n"))).unwrap();

        let (builds, delivered) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(Mutex::new(Vec::new())),
        );
        let blocks = Arc::new(AtomicUsize::new(0));
        let mut factory = MockEndpointFactory::new();
        let (sink_builds, sink_delivered) = (Arc::clone(&builds), Arc::clone(&delivered));
        let sink_blocks = Arc::clone(&blocks);
        factory.publisher_behavior = Arc::new(Mutex::new(move || {
            Ok(Box::new(BreakingSink {
                first: sink_builds.fetch_add(1, Ordering::SeqCst) == 0,
                sends: AtomicUsize::new(0),
                packed,
                delivered: Arc::clone(&sink_delivered),
                blocks: Arc::clone(&sink_blocks),
            }) as Box<dyn MessagePublisher>)
        }));
        let factory_name = format!("breaking_sink_{id}");
        register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

        let input: Endpoint = serde_json::from_value(serde_json::json!({
            "file": { "path": path.to_str().unwrap(), "format": "csv" }
        }))
        .unwrap();
        let output = Endpoint::new(EndpointType::Custom {
            name: factory_name,
            config: serde_json::Value::Null,
        });
        let mut route = Route::new(input, output)
            .with_batch_size(4)
            .with_concurrency(concurrency);
        route.options.exit_on_empty = true;
        route.options.reconnect_interval_ms = 10;

        let handle = route.run(&format!("resume_file_{id}")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while handle.outcome().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the route did not finish");
        assert_eq!(handle.outcome(), Some(RouteOutcome::Completed));
        assert!(builds.load(Ordering::SeqCst) >= 2, "the sink never failed");
        let mut ids = delivered.lock().unwrap().clone();
        assert_eq!(blocks.load(Ordering::SeqCst) > 0, packed, "packed {packed}");
        ids.sort_unstable();
        assert_eq!(
            ids,
            (0..30).collect::<Vec<u64>>(),
            "concurrency {concurrency}, packed {packed}"
        );
    }
}

/// Says how many messages of a batch holding these rows get through before the rest fails.
type FailAfter = Arc<dyn Fn(&[u64]) -> Option<usize> + Send + Sync>;

/// Delivers rows as their id and `mqb.src.file_record`, and fails where `fail_after` says so.
struct RowSink {
    packed: bool,
    fail_after: FailAfter,
    delivered: Arc<Mutex<Vec<(u64, String)>>>,
}

#[async_trait::async_trait]
impl MessagePublisher for RowSink {
    async fn send_batch(
        &self,
        mut messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let rows_of = |message: &CanonicalMessage| -> Vec<(u64, String)> {
            let payload = message.get_payload_str();
            let record = message.get_metadata("mqb.src.file_record");
            let record = record.unwrap_or_default().to_string();
            if crate::support::pack::is_block(message, crate::support::pack::CSV) {
                let ids = payload
                    .lines()
                    .skip(1)
                    .map(|r| r.split(',').next().unwrap());
                return ids.map(|id| (id.parse().unwrap(), String::new())).collect();
            }
            let row: serde_json::Value = serde_json::from_str(&payload).unwrap();
            vec![(row["id"].as_str().unwrap().parse().unwrap(), record)]
        };
        let rows: Vec<_> = messages.iter().map(rows_of).collect();
        let ids: Vec<u64> = rows.iter().flatten().map(|(id, _)| *id).collect();
        let Some(sent) = (self.fail_after)(&ids) else {
            tokio::task::yield_now().await;
            self.delivered
                .lock()
                .unwrap()
                .extend(rows.into_iter().flatten());
            return Ok(SentBatch::Ack);
        };
        // The other workers deliver the batches behind this one meanwhile.
        tokio::time::sleep(Duration::from_millis(50)).await;
        if sent == 0 {
            return Err(PublisherError::Connection(anyhow::anyhow!("restarted")));
        }
        let sent = sent.min(messages.len());
        let delivered = rows.into_iter().take(sent).flatten();
        self.delivered.lock().unwrap().extend(delivered);
        let busy = || PublisherError::Retryable(anyhow::anyhow!("busy"));
        let failed = messages.drain(sent..).map(|m| (m, busy())).collect();
        Ok(SentBatch::Partial {
            responses: None,
            failed,
        })
    }

    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        match self.packed && format == crate::support::pack::CSV {
            true => crate::traits::PackSupport::Accept,
            false => crate::traits::PackSupport::Unsupported("test sink".into()),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Drains the CSV `content` into a [`RowSink`] and returns the delivered rows, sorted.
async fn drain_rows(
    content: &str,
    mode: Option<&str>,
    packed: bool,
    retry: bool,
    concurrency: usize,
    fail_after: FailAfter,
) -> Vec<(u64, String)> {
    let id = fast_uuid_v7::gen_id().to_string();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.csv");
    std::fs::write(&path, content).unwrap();

    let delivered = Arc::new(Mutex::new(Vec::new()));
    let mut factory = MockEndpointFactory::new();
    let sink_delivered = Arc::clone(&delivered);
    factory.publisher_behavior = Arc::new(Mutex::new(move || {
        Ok(Box::new(RowSink {
            packed,
            fail_after: Arc::clone(&fail_after),
            delivered: Arc::clone(&sink_delivered),
        }) as Box<dyn MessagePublisher>)
    }));
    let factory_name = format!("row_sink_{id}");
    register_endpoint_factory(&factory_name, Arc::new(factory)).unwrap();

    let mut file = serde_json::json!({
        "path": path.to_str().unwrap(), "format": "csv", "source_metadata": !packed
    });
    if let Some(mode) = mode {
        file["mode"] = mode.into();
        file["group_id"] = "g".into();
    }
    let input: Endpoint = serde_json::from_value(serde_json::json!({ "file": file })).unwrap();
    let mut output = Endpoint::new(EndpointType::Custom {
        name: factory_name,
        config: serde_json::Value::Null,
    });
    if retry {
        let retry = serde_json::json!({ "retry": { "max_attempts": 1 } });
        output.middlewares = vec![serde_json::from_value(retry).unwrap()];
    }
    let mut route = Route::new(input, output)
        .with_batch_size(4)
        .with_concurrency(concurrency);
    route.options.exit_on_empty = true;
    route.options.reconnect_interval_ms = 1;

    let handle = route.run(&format!("drain_rows_{id}")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the route did not finish");
    let error = handle.status().error;
    assert_eq!(handle.outcome(), Some(RouteOutcome::Completed), "{error:?}");
    let mut rows = delivered.lock().unwrap().clone();
    rows.sort_unstable();
    rows
}

/// Workers behind a failed batch deliver theirs before the route reconnects. The file source
/// reads again only what was not delivered: no row twice, and none lost.
#[tokio::test]
async fn a_reconnect_skips_what_other_workers_delivered_behind_a_failed_batch() {
    let rows: String = (0..400).map(|i| format!("{i},row {i}\n")).collect();
    let content = format!("id,name\n{rows}");
    for (case, mode, packed) in [
        ("group", Some("group_subscribe"), false),
        ("rows", None, false),
        ("blocks", None, true),
    ] {
        let failed = AtomicBool::new(false);
        let fail_after: FailAfter = Arc::new(move |ids| {
            (ids.contains(&5) && !failed.swap(true, Ordering::SeqCst)).then_some(0)
        });
        let rows = drain_rows(&content, mode, packed, false, 4, fail_after).await;
        let ids: Vec<u64> = rows.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, (0..400).collect::<Vec<u64>>(), "{case}");
        // The positions a sink names its parts by stay those of a run without a failure.
        if case == "rows" {
            assert!(rows.iter().all(|(id, record)| *record == id.to_string()));
        }
    }
}

/// Random outages and partly failed batches lose no row, and where every row's position is
/// known none comes twice. Blank lines hide positions: a row may come again, never be lost.
#[tokio::test]
async fn random_sink_failures_lose_and_repeat_no_file_row() {
    for seed in 1..=24u64 {
        let packed = seed % 3 == 0;
        let mode = (seed % 3 == 1).then_some("group_subscribe");
        let (retry, blanks) = (seed % 2 == 0, seed % 8 >= 6);
        let concurrency = [1, 4, 8][(seed % 5 % 3) as usize];
        let blank = |i: u64| if blanks && i % 7 == 3 { "\n" } else { "" };
        let rows: String = (0..1000)
            .map(|i| format!("{i},row {i}\n{}", blank(i)))
            .collect();

        let random = Mutex::new((seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 6));
        let fail_after: FailAfter = Arc::new(move |ids| {
            // A drain that delivered nothing yet gives up instead of reconnecting.
            if ids.contains(&0) {
                return None;
            }
            let mut random = random.lock().unwrap();
            for shift in [13, 7, 17] {
                random.0 ^= if shift == 7 {
                    random.0 >> shift
                } else {
                    random.0 << shift
                };
            }
            let value = random.0 >> 20;
            if random.1 == 0 || value % 12 != 0 {
                return None;
            }
            random.1 -= 1;
            Some((value / 12 % 4) as usize)
        });
        let content = format!("id,name\n{rows}");
        let rows = drain_rows(&content, mode, packed, retry, concurrency, fail_after).await;
        let mut ids: Vec<u64> = rows.iter().map(|(id, _)| *id).collect();
        if blanks {
            ids.dedup();
        }
        assert_eq!(ids.len(), 1000, "seed {seed}: rows lost or repeated");
        assert_eq!(ids, (0..1000).collect::<Vec<u64>>(), "seed {seed}");
        if mode.is_none() && !packed {
            let kept = rows.iter().all(|(id, record)| *record == id.to_string());
            assert!(kept, "seed {seed}: a row changed its record index");
        }
    }
}

/// A source of requests outside the crate gets the output of a route that answers them.
#[tokio::test]
async fn a_custom_source_is_offered_an_output_that_answers_requests() {
    type Offered = Arc<std::sync::Mutex<Option<Arc<dyn MessagePublisher>>>>;

    struct Requests(Offered);
    #[async_trait::async_trait]
    impl crate::traits::MessageConsumer for Requests {
        fn offer_direct(&mut self, output: &Arc<dyn MessagePublisher>) -> bool {
            *self.0.lock().unwrap() = Some(output.clone());
            true
        }
        async fn receive_batch(
            &mut self,
            _: usize,
        ) -> Result<crate::traits::ReceivedBatch, crate::traits::ConsumerError> {
            std::future::pending().await
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct Source;
    static OFFERED: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Offered>>,
    > = std::sync::LazyLock::new(Default::default);
    #[async_trait::async_trait]
    impl crate::traits::CustomEndpointFactory for Source {
        async fn create_consumer(
            &self,
            route: &str,
            _: &serde_json::Value,
        ) -> anyhow::Result<Box<dyn crate::traits::MessageConsumer>> {
            let offered = Offered::default();
            (OFFERED.lock().unwrap()).insert(route.to_string(), offered.clone());
            Ok(Box::new(Requests(offered)))
        }
    }
    let _ = crate::extensions::register_endpoint_factory("direct_requests", Arc::new(Source));

    let offered = async |name: &str, route: Route| {
        let handle = route.run(name).await.unwrap();
        let output = OFFERED.lock().unwrap()[name].lock().unwrap().take();
        let answer = match &output {
            Some(output) => Some(output.send("ask".into()).await.unwrap()),
            None => None,
        };
        handle.stop().await;
        handle.join().await.unwrap();
        answer
    };
    let input = || {
        Endpoint::new(EndpointType::Custom {
            name: "direct_requests".to_string(),
            config: serde_json::json!({}),
        })
    };
    let shout = |msg: crate::CanonicalMessage| async move {
        let text = msg.get_payload_str().to_uppercase();
        Ok(crate::Handled::Publish(text.into()))
    };

    let answering = Route::new(input(), Endpoint::new_response()).with_handler(shout);
    match offered("direct_answers", answering.clone()).await {
        Some(crate::traits::Sent::Response(reply)) => assert_eq!(reply.get_payload_str(), "ASK"),
        other => panic!("the handler's reply was expected, got {other:?}"),
    }

    let storing = Route::new(input(), Endpoint::new_memory("direct_sink", 1));
    assert!(offered("direct_storing", storing).await.is_none());

    let mut tuned = answering;
    tuned.options.concurrency = 4;
    assert!(offered("direct_tuned", tuned).await.is_none());

    // Each request that waits counts on its own as a pending send.
    let hanging = Route::new(input(), Endpoint::new_response())
        .with_handler(|_: crate::CanonicalMessage| std::future::pending());
    let handle = hanging.run("direct_hanging").await.unwrap();
    let output = OFFERED.lock().unwrap()["direct_hanging"]
        .lock()
        .unwrap()
        .take();
    let output = output.unwrap();
    let healthy = || handle.status_with_stall_threshold(Duration::ZERO).healthy;
    let (mut first, mut second) = (output.send("a".into()), output.send("b".into()));
    assert!(healthy());
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    drop(second);
    assert!(!healthy(), "the first one still waits");
    drop(first);
    assert!(healthy());
    handle.stop().await;
    handle.join().await.unwrap();
}
