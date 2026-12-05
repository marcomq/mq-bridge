use super::*;
use crate::config::ConfigSecurity;
use crate::encrypted_config::{
    clear_process_config_master_key, set_process_config_master_key_hex, test_config_master_key_lock,
};
use mq_bridge::models::MemoryConfig;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn publishers_resolve_by_name_until_removed() {
    let publisher = |name: &str| PublisherClient {
        id: String::new(),
        name: name.to_string(),
        endpoint: Endpoint::null(),
        comment: String::new(),
        payload: String::new(),
        headers: Vec::new(),
        sort_order: None,
    };
    let (kept, dropped) = (
        format!("kept-{}", Uuid::new_v4()),
        format!("dropped-{}", Uuid::new_v4()),
    );
    let before = [publisher(&kept), publisher(&dropped), publisher("  ")];
    register_publisher_refs(&[], &before);
    assert!(mq_bridge::route::get_endpoint(&dropped).is_some());

    register_publisher_refs(&before, &[publisher(&format!(" {kept} "))]);
    assert!(mq_bridge::route::get_endpoint(&kept).is_some());
    assert!(mq_bridge::route::get_endpoint(&dropped).is_none());
}

#[tokio::test]
async fn consumers_read_publisher_refs_and_failed_updates_register_nothing() {
    let app = test_app(AppConfig::default());
    let topic = format!("inbox-{}", Uuid::new_v4());
    let publisher = |name: &str| PublisherClient {
        id: String::new(),
        name: name.to_string(),
        endpoint: Endpoint::new(EndpointType::Memory(MemoryConfig::new(&topic, Some(8)))),
        comment: String::new(),
        payload: String::new(),
        headers: Vec::new(),
        sort_order: None,
    };
    let with_ref_input = |target: &str| {
        let mut consumer = memory_consumer("c1", "c1", "unused");
        consumer.endpoint = Endpoint::new(EndpointType::Ref(target.to_string()));
        consumer
    };

    let rejected = format!("rejected-{}", Uuid::new_v4());
    let config = AppConfig {
        publishers: vec![publisher(&rejected)],
        consumers: vec![with_ref_input(&format!("missing-{}", Uuid::new_v4()))],
        ..Default::default()
    };
    assert!(app.update_config(config).await.is_err());
    assert!(mq_bridge::route::get_endpoint(&rejected).is_none());

    let inbox = format!("inbox-{}", Uuid::new_v4());
    let config = AppConfig {
        publishers: vec![publisher(&inbox)],
        consumers: vec![with_ref_input(&inbox)],
        ..Default::default()
    };
    app.update_config(config).await.unwrap();
    let registered = mq_bridge::route::get_endpoint(&inbox).unwrap();
    assert!(matches!(registered.endpoint_type, EndpointType::Memory(_)));
}

#[derive(Default)]
struct NoopSecretStore;

impl SecretStore for NoopSecretStore {
    fn store(&self, _secrets: &HashMap<String, String>) -> anyhow::Result<()> {
        Ok(())
    }
}

fn sample_storage_security(config: &AppConfig) -> StorageSecurityInfoResponse {
    match config.security_mode() {
        ConfigSecurityMode::Sensitive => StorageSecurityInfoResponse {
            target: "cli".to_string(),
            encrypted: true,
            persistent: false,
            key_source: "ephemeral-process".to_string(),
            key_store_available: false,
            encrypted_config_available: true,
            persistent_messages_available: false,
            config_encrypted: true,
            messages_encrypted: true,
            messages_persistent: false,
            reason: None,
            message_key_hex: Some("abc".to_string()),
            kid: Some("kid".to_string()),
        },
        _ => StorageSecurityInfoResponse {
            target: "cli".to_string(),
            encrypted: false,
            persistent: true,
            key_source: "none".to_string(),
            key_store_available: false,
            encrypted_config_available: false,
            persistent_messages_available: false,
            config_encrypted: false,
            messages_encrypted: false,
            messages_persistent: true,
            reason: None,
            message_key_hex: None,
            kid: None,
        },
    }
}

#[tokio::test]
async fn update_config_runs_storage_hooks_and_refreshes_security() {
    let _guard = test_config_master_key_lock().lock().await;
    let initial_config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::Balanced,
        }),
        ..Default::default()
    };

    let temp_path = std::env::temp_dir().join(format!("mqb-ui-app-test-{}.yaml", Uuid::new_v4()));
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let resolver_calls = Arc::new(AtomicUsize::new(0));

    let prepare_counter = Arc::clone(&prepare_calls);
    let resolver_counter = Arc::clone(&resolver_calls);
    let app = UiApp::new_with_secret_store_and_storage_hooks(
        initial_config.clone(),
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle(),
        temp_path.to_string_lossy().to_string(),
        Arc::new(NoopSecretStore),
        sample_storage_security(&initial_config),
        Arc::new(move |config| {
            resolver_counter.fetch_add(1, Ordering::SeqCst);
            sample_storage_security(config)
        }),
        Arc::new(move |config| {
            prepare_counter.fetch_add(1, Ordering::SeqCst);
            if matches!(
                config.security_mode(),
                ConfigSecurityMode::Sensitive | ConfigSecurityMode::Durable
            ) {
                set_process_config_master_key_hex(
                    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".to_string(),
                );
            }
            Ok(())
        }),
    )
    .unwrap();

    let mut next_config = initial_config.clone();
    next_config.config_security = Some(ConfigSecurity {
        mode: ConfigSecurityMode::Sensitive,
    });

    app.update_config(next_config).await.unwrap();

    assert_eq!(prepare_calls.load(Ordering::SeqCst), 1);
    assert_eq!(resolver_calls.load(Ordering::SeqCst), 1);
    assert!(app.storage_security().config_encrypted);

    let _ = std::fs::remove_file(temp_path);
    clear_process_config_master_key();
}

#[tokio::test]
async fn update_config_reports_a_secret_key_clash_as_invalid() {
    let initial_config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::Balanced,
        }),
        ..Default::default()
    };
    let temp_path = std::env::temp_dir().join(format!("mqb-ui-app-test-{}.yaml", Uuid::new_v4()));
    let app = UiApp::new_with_secret_store_and_storage_hooks(
        initial_config.clone(),
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle(),
        temp_path.to_string_lossy().to_string(),
        Arc::new(NoopSecretStore),
        sample_storage_security(&initial_config),
        Arc::new(sample_storage_security),
        Arc::new(|_| Ok(())),
    )
    .unwrap();

    let mut next_config = initial_config;
    for name in ["orders-http", "orders_http"] {
        next_config.publishers.push(
            serde_json::from_value(serde_json::json!({ "name": name, "endpoint": {} })).unwrap(),
        );
    }

    let error = app.update_config(next_config).await.unwrap_err();
    assert!(
        matches!(&error, UpdateConfigError::Validation(message) if message.contains("same secret key")),
        "{error}"
    );
    assert!(!temp_path.exists());
}

#[tokio::test]
async fn reset_config_recovery_clears_pending_status() {
    let initial_config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::Balanced,
        }),
        ..Default::default()
    };

    let app = UiApp::new_with_secret_store_and_runtime_hooks(
        initial_config.clone(),
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle(),
        "/tmp/mqb-config.yml".to_string(),
        Arc::new(NoopSecretStore),
        sample_storage_security(&initial_config),
        UiAppRuntimeHooks::default()
            .with_storage_security_resolver(Arc::new(sample_storage_security))
            .with_storage_save_prepare(Arc::new(|_| Ok(())))
            .with_config_recovery(Some(ConfigRecoveryStatusResponse {
                mode: Some("sensitive".to_string()),
                reason: "decrypt-failed".to_string(),
                message: "The encrypted config could not be decrypted.".to_string(),
                detail: Some("Failed to decrypt sensitive config".to_string()),
            }))
            .with_config_recovery_reset(Some(Arc::new(|_| {
                Ok(ConfigRecoveryResetResponse {
                    backup_path: "/tmp/mqb-config.yml.recovery.bak".to_string(),
                })
            }))),
    )
    .unwrap();

    let handled = app.handle_reset_config_recovery().await.unwrap();
    let Handled::Publish(message) = handled else {
        panic!("expected publish response");
    };
    let payload = message.get_payload_str();

    assert!(payload.contains("backup_path"));
    assert!(app.config_recovery().is_none());
}

#[test]
fn storage_security_for_cli_uses_explicit_temporary_messages_mode() {
    let config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::EnvTemporaryMessages,
        }),
        ..Default::default()
    };

    let info = storage_security_for_cli(&config);

    assert_eq!(info.target, "cli");
    assert!(info.encrypted);
    assert!(!info.persistent);
    assert_eq!(info.key_source, "ephemeral-process");
    assert!(!info.config_encrypted);
    assert!(info.messages_encrypted);
    assert!(!info.messages_persistent);
    assert!(info.message_key_hex.is_some());
    assert!(info.kid.is_some());
}

#[test]
fn storage_security_for_cli_reuses_ephemeral_message_key_within_process() {
    let config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::TemporaryMessages,
        }),
        ..Default::default()
    };

    let first = storage_security_for_cli(&config);
    let second = storage_security_for_cli(&config);

    assert_eq!(first.message_key_hex, second.message_key_hex);
    assert_eq!(first.kid, second.kid);
}

#[test]
fn storage_security_for_cli_uses_config_master_key_for_sensitive_modes() {
    let _guard = test_config_master_key_lock().blocking_lock();
    clear_process_config_master_key();

    let config = AppConfig {
        config_security: Some(ConfigSecurity {
            mode: ConfigSecurityMode::Sensitive,
        }),
        ..Default::default()
    };
    assert!(!storage_security_for_cli(&config).config_encrypted);

    set_process_config_master_key_hex(
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff".to_string(),
    );
    assert!(storage_security_for_cli(&config).config_encrypted);

    clear_process_config_master_key();
}

#[test]
fn collector_routes_run_under_their_name_and_share_it_only_when_free() {
    let claim = |key: &str, name: &str, running: &dyn Fn(&str) -> bool| {
        claim_collector_route_name(&memory_consumer(key, name, "t"), key, running)
    };
    assert_eq!(claim("e6-a", "orders_e6", &|_| true), "orders_e6");
    assert_eq!(claim("e6-b", "orders_e6", &|_| true), "orders_e6#2");
    assert_eq!(claim("e6-a", "orders_e6", &|_| true), "orders_e6");
    assert_eq!(
        collector_consumer_key("orders_e6#2").as_deref(),
        Some("e6-b")
    );
    // A stopped or deleted consumer leaves its name to the next one.
    assert_eq!(
        claim("e6-c", "orders_e6", &|key| key != "e6-a"),
        "orders_e6"
    );
    // A renamed consumer runs under its new name.
    assert_eq!(claim("e6-b", "invoices_e6", &|_| true), "invoices_e6");
    assert_eq!(collector_route_name("e6-b").as_deref(), Some("invoices_e6"));
    // Renamed to a name whose `#2` form it ran under, it takes the free name itself.
    assert_eq!(claim("e6-d", "pay_e6", &|_| true), "pay_e6");
    assert_eq!(claim("e6-e", "pay_e6", &|_| true), "pay_e6#2");
    assert_eq!(claim("e6-e", "pay_e6#2", &|_| true), "pay_e6#2");
    assert_eq!(claim("e6-e", "pay_e6", &|key| key != "e6-d"), "pay_e6");
}

#[tokio::test]
async fn a_failed_consumer_start_releases_its_route_name() {
    let mut consumer = memory_consumer("e7-a", "broken_e7", "e7");
    consumer.options.concurrency = 0;
    let app = test_app(AppConfig {
        consumers: vec![consumer],
        ..Default::default()
    });
    assert!(app.start_consumer("e7-a").await.is_err());
    assert_eq!(collector_route_name("e7-a"), None);
    assert_eq!(collector_consumer_key("broken_e7"), None);
}

fn memory_consumer(id: &str, name: &str, topic: &str) -> crate::config::ConsumerConfig {
    crate::config::ConsumerConfig {
        id: id.to_string(),
        name: name.to_string(),
        enabled: true,
        endpoint: Endpoint::new(EndpointType::Memory(MemoryConfig::new(topic, Some(8)))),
        comment: String::new(),
        response: None,
        output: crate::config::ConsumerOutputConfig::None,
        message_capture: crate::config::ConsumerMessageCaptureConfig::default(),
        options: Default::default(),
    }
}

fn test_app(config: AppConfig) -> UiApp {
    UiApp::new(
        config,
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle(),
        std::env::temp_dir()
            .join(format!("mqb-status-{}.yml", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string(),
    )
    .unwrap()
}

#[tokio::test]
async fn the_config_api_masks_secrets_and_takes_the_mask_back() {
    let config: AppConfig = serde_yaml_ng::from_str(
        r#"
config_security:
  mode: balanced
publishers:
  - name: "p1"
    endpoint:
      http:
        url: "http://app:hunter1@127.0.0.1:1/x"
        basic_auth: ["app", "hunter2"]
"#,
    )
    .unwrap();
    let app = test_app(config);
    let call = |method: &'static str, body: Vec<u8>| {
        let app = app.clone();
        async move {
            let request = CanonicalMessage::new(body, None)
                .with_metadata_kv("http_method", method)
                .with_metadata_kv("http_path", "/config");
            let Handled::Publish(response) = app.handle_ui_message(request, false).await.unwrap()
            else {
                panic!("the UI should return an HTTP response")
            };
            response
        }
    };

    let shown = call("GET", Vec::new()).await;
    let text = shown.get_payload_str().to_string();
    assert!(!text.contains("hunter"), "{text}");
    assert!(text.contains("http://app:${MQB__PUBLISHERS__"), "{text}");

    let saved = call("POST", shown.payload.to_vec()).await;
    assert_eq!(saved.get_metadata("http_status_code").unwrap(), "200");
    let kept = serde_json::to_string(&app.get_config().await).unwrap();
    assert!(
        kept.contains("hunter1") && kept.contains("hunter2"),
        "{kept}"
    );
}

#[tokio::test]
async fn a_loopback_ui_refuses_a_foreign_host_header() {
    let app = test_app(AppConfig::default());
    let status = |host: &'static str, loopback: &'static str| {
        let app = app.clone();
        async move {
            let request = CanonicalMessage::new(Vec::new(), None)
                .with_metadata_kv("http_method", "GET")
                .with_metadata_kv("http_path", "/config")
                .with_metadata_kv("host", host)
                .with_metadata_kv("mqb_peer_loopback", loopback);
            let Handled::Publish(response) = app.handle_ui_message(request, false).await.unwrap()
            else {
                panic!("the UI should return an HTTP response")
            };
            response
                .get_metadata("http_status_code")
                .unwrap()
                .to_owned()
        }
    };

    for host in [
        "localhost:9091",
        "127.0.0.1:9091",
        "[::1]:9091",
        "LOCALHOST",
    ] {
        assert_eq!(status(host, "true").await, "200", "{host}");
    }
    for host in [
        "evil.example:9091",
        "evil.example",
        "127.0.0.1.evil.example",
    ] {
        assert_eq!(status(host, "true").await, "403", "{host}");
    }
    // A network bind is reached under whatever name the operator gave it.
    assert_eq!(status("bridge.internal:9091", "false").await, "200");
}

#[tokio::test]
async fn peer_status_requires_server_asserted_loopback() {
    let app = test_app(AppConfig::default());
    let request = CanonicalMessage::new(Vec::new(), None)
        .with_metadata_kv("http_method", "GET")
        .with_metadata_kv("http_path", "/peer-status");
    let response = app.handle_ui_message(request, false).await.unwrap();
    let Handled::Publish(response) = response else {
        panic!("peer status should return an HTTP response")
    };
    assert_eq!(response.get_metadata("http_status_code"), Some("403"));

    let request = CanonicalMessage::new(Vec::new(), None)
        .with_metadata_kv("http_method", "GET")
        .with_metadata_kv("http_path", "/peer-status")
        .with_metadata_kv("mqb_peer_loopback", "true");
    let response = app.handle_ui_message(request, false).await.unwrap();
    let Handled::Publish(response) = response else {
        panic!("peer status should return an HTTP response")
    };
    assert_eq!(response.get_metadata("http_status_code"), Some("200"));
    // Reading peers must not publish: without a running heartbeat there is
    // no lease for this process, and the read path never creates one.
    let peers: PeerStatusResponse = serde_json::from_slice(&response.payload).unwrap();
    assert!(peers.current_instance_id.is_empty());
    assert!(
        !peers
            .instances
            .iter()
            .any(|peer| peer.instance_id == "not-running-instance")
    );
}

// Once the heartbeat is running, this process is one of the instances the
// registry reports — that is what makes it visible to other UIs.
#[tokio::test]
async fn a_running_publisher_lists_its_own_instance() {
    let app = test_app(AppConfig::default());
    app.spawn_status_registry_publisher();
    let peers = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let peers = app.peer_status().await;
            if !peers.current_instance_id.is_empty()
                && peers
                    .instances
                    .iter()
                    .any(|peer| peer.instance_id == peers.current_instance_id)
            {
                break peers;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("status registry publication should complete within 2 seconds");
    app.remove_status_registry_lease();

    assert!(!peers.current_instance_id.is_empty());
    assert!(
        peers
            .instances
            .iter()
            .any(|peer| peer.instance_id == peers.current_instance_id)
    );

    let peers = app.peer_status().await;
    assert!(
        !peers
            .instances
            .iter()
            .any(|peer| peer.pid == std::process::id())
    );
}

// Reading `/messages` before the collector route exists must not create the
// capture buffer at some default size, or the writer that follows silently
// inherits it and `keep_last` stops meaning anything.
#[tokio::test]
async fn reading_messages_before_the_collector_starts_keeps_the_configured_capacity() {
    let consumer_id = format!("cap-{}", uuid::Uuid::new_v4());
    let mut consumer = memory_consumer(&consumer_id, "capacity probe", "capacity_probe_topic");
    consumer.message_capture = crate::config::ConsumerMessageCaptureConfig {
        enabled: true,
        keep_last: 2,
    };
    let config = AppConfig {
        consumers: vec![consumer],
        ..Default::default()
    };
    let app = test_app(config);

    // Reader first: no collector route has run yet.
    assert!(app.get_messages(Some(&consumer_id)).await.is_empty());

    // Writer second, as `start_ui_collector_routes` would open it.
    let topic = format!("ui_collector_{consumer_id}");
    let capture = MessageCapture::with_capacity(&topic, 2);
    capture.push("src", CanonicalMessage::from("first"));
    capture.push("src", CanonicalMessage::from("second"));
    capture.push("src", CanonicalMessage::from("third"));

    let payloads: Vec<String> = capture
        .drain()
        .iter()
        .map(|m| m.get_payload_str().to_string())
        .collect();
    assert_eq!(payloads, vec!["second", "third"]);
}

// A running consumer's status must reflect the live route health read from the
// stored handle (`RouteHandle::status()`), not a hardcoded `healthy: true`.
// The unhealthy/reconnecting transition itself is covered by mq-bridge's own
// route-status test; the app side is a direct passthrough of `handle.status()`.
#[tokio::test]
async fn running_consumer_status_reflects_live_route_health() {
    let mut config = AppConfig::default();
    config.consumers.push(memory_consumer(
        "mem-status-test",
        "MemConsumer",
        "mem_status_test_topic",
    ));
    let app = test_app(config);

    assert!(app.start_consumer("mem-status-test").await.unwrap());

    let mut snapshot = None;
    for _ in 0..100 {
        let rs = app.runtime_status().await;
        if let Some(s) = rs.consumers.get("mem-status-test")
            && s.running
            && s.status.healthy
        {
            snapshot = Some(s.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let snapshot = snapshot.expect("consumer should become running and healthy via live status");
    assert!(snapshot.running);
    assert!(snapshot.status.healthy);
    // Live status target is the internal collector route id; the snapshot must keep
    // the consumer's display name so it does not leak to the UI.
    assert_eq!(snapshot.status.target, "MemConsumer");
    assert!(snapshot.status.error.is_none());

    app.stop_consumer("mem-status-test").await;
}

// The UI's start button is a plain POST, so a double click (or two browser
// tabs) calls `start_consumer` twice. The second start used to insert its
// handle over the first, and `RouteHandle` has no `Drop` — so the displaced
// route kept running, consuming the same source, invisible to the UI and
// impossible to stop, while every message it handled was counted again.
//
// What a config file describes has to actually run at boot, and a consumer
// the operator turned off has to stay off.
#[tokio::test]
async fn boot_starts_the_enabled_consumers_only() {
    let mut config = AppConfig::default();
    config
        .consumers
        .push(memory_consumer("on", "On", "boot-enabled"));
    let mut paused = memory_consumer("off", "Off", "boot-disabled");
    paused.enabled = false;
    config.consumers.push(paused);

    let app = test_app(config);
    assert_eq!(app.start_configured_consumers().await, 1);

    let handles = app.ui_handles.read().await;
    assert!(handles.contains_key("on"));
    assert!(
        !handles.contains_key("off"),
        "a disabled consumer must not be started at boot"
    );
    drop(handles);
    app.stop_consumer("on").await;
}

// A file source makes the duplicate unambiguous: each route reads the whole
// file, so a second one doubles the message count instead of merely sharing
// a queue with the first.
#[tokio::test]
async fn starting_a_running_consumer_twice_leaves_no_untracked_route() {
    let source = std::env::temp_dir().join(format!("mqb-restart-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&source, "a\nb\nc\n").expect("write the source file");

    let mut consumer = memory_consumer("double-start", "DoubleStart", "unused");
    consumer.endpoint = Endpoint::new(EndpointType::File(mq_bridge::models::FileConfig {
        path: source.to_string_lossy().to_string(),
        mode: None,
        ..Default::default()
    }));
    let mut config = AppConfig::default();
    config.consumers.push(consumer);
    let app = test_app(config);

    assert!(app.start_consumer("double-start").await.unwrap());
    for _ in 0..100 {
        if app.metrics.sequence("double-start").await >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The second start must be a no-op while the first route is alive.
    assert!(app.start_consumer("double-start").await.unwrap());
    assert_eq!(
        app.ui_handles.read().await.len(),
        1,
        "one consumer must never track more than one route"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        app.metrics.sequence("double-start").await,
        3,
        "the file must be read once; a higher count means a second, untracked \
             route is consuming the same source"
    );

    app.stop_consumer("double-start").await;
    let _ = std::fs::remove_file(&source);
}

// A consumer configured to drain and exit finishes on its own, with nothing
// removing its handle. Membership of `ui_handles` therefore reported it as
// running forever, with a green badge taken from its last connection health.
// The handle's own outcome is what says it is done, and how it ended.
#[tokio::test]
async fn a_drained_consumer_reports_not_running_with_a_completed_outcome() {
    // A file source, as in the reported case: it has a real end, so the route
    // drains and exits on its own with nobody calling `stop`.
    let source = std::env::temp_dir().join(format!("mqb-drain-{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&source, "first\nsecond\n").expect("write drain source");

    let mut consumer = memory_consumer("file-drain-test", "FileDrain", "file_drain_test_topic");
    consumer.endpoint = Endpoint::new(EndpointType::File(mq_bridge::models::FileConfig {
        path: source.to_string_lossy().to_string(),
        mode: None,
        ..Default::default()
    }));
    consumer.options.exit_on_empty = true;
    let mut config = AppConfig::default();
    config.consumers.push(consumer);
    let app = test_app(config);

    assert!(app.start_consumer("file-drain-test").await.unwrap());

    // Wait for the drain, then for the task to publish its outcome.
    let mut response = None;
    for _ in 0..100 {
        let status = app
            .consumer_status("file-drain-test")
            .await
            .expect("configured consumer has a status");
        if !status.running {
            response = Some(status);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let response = response.expect("drained consumer should stop reporting as running");
    assert_eq!(response.outcome, Some(RouteOutcomeSnapshot::Completed));
    // Reported from the retained handle, not from a fresh probe of a source
    // the route already drained.
    assert_eq!(response.status.target, "FileDrain");

    // `/runtime-status` reads the same liveness, so the consumer must also
    // drop out of `active_consumers`.
    let runtime = app.runtime_status().await;
    assert!(
        !runtime
            .active_consumers
            .contains(&"file-drain-test".to_string())
    );
    let snapshot = runtime
        .consumers
        .get("file-drain-test")
        .expect("drained consumer is still configured");
    assert!(!snapshot.running);
    assert_eq!(snapshot.outcome, Some(RouteOutcomeSnapshot::Completed));
}
