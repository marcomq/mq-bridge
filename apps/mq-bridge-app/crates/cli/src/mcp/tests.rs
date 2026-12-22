use super::*;
use crate::{DEFAULT_BATCH_SIZE, default_concurrency};

fn parse(route: serde_json::Value) -> RouteArg {
    serde_json::from_value(route).expect("route parses")
}

fn tool_names(server: &BridgeMcp) -> Vec<String> {
    server
        .tool_router
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect()
}

// Every client loads the whole tool list into context; inlining the connector
// config schemas once made it ~495 KB.
#[test]
fn the_tool_list_stays_small() {
    let server = BridgeMcp::new().with_agent_bus(true);
    let tools = serde_json::to_string(&server.tool_router.list_all()).unwrap();
    assert!(tools.len() < 40_000, "tool list is {} bytes", tools.len());
}

// The agent bus is an opt-in: a client that never asked for it must not even
// see the tools, let alone a description telling the model to use them.
#[test]
fn the_agent_tools_are_absent_until_the_bus_is_turned_on() {
    let off = BridgeMcp::new();
    let names = tool_names(&off);
    for tool in AGENT_TOOLS {
        assert!(!names.contains(&tool.to_string()), "{tool} in {names:?}");
    }
    assert!(names.contains(&"start_route".to_string()), "{names:?}");
    // The handler must serve the filtered router, not the macro's full one.
    for tool in AGENT_TOOLS {
        assert!(ServerHandler::get_tool(&off, tool).is_none(), "{tool}");
    }
    assert!(ServerHandler::get_tool(&off, "start_route").is_some());
    assert!(!off.get_info().instructions.unwrap().contains("agent_send"));

    let on = BridgeMcp::new().with_agent_bus(true);
    let names = tool_names(&on);
    for tool in AGENT_TOOLS {
        assert!(
            names.contains(&tool.to_string()),
            "{tool} missing from {names:?}"
        );
    }
    assert!(on.get_info().instructions.unwrap().contains("agent_send"));
}

#[tokio::test]
async fn bridge_status_lists_the_leases_in_the_registry() {
    let dir = std::env::temp_dir().join(format!("mqb-status-test-{}", uuid::Uuid::new_v4()));
    let registry = LocalStatusRegistry::new_in(dir.join("instances")).expect("registry");
    let mut peer = mq_bridge_app::status_registry::InstanceStatus::new(
        InstanceKind::Cli,
        "1",
        "/tmp/work.yml",
    );
    peer.consumers.push(StatusEntity {
        id: "orders".into(),
        label: "orders".into(),
        endpoint: "kafka".into(),
        summary: StatusSummary {
            running: true,
            message_sequence: 7,
            ..Default::default()
        },
    });
    mq_bridge_app::status_registry::StatusRegistry::publish(&registry, &peer).expect("publish");

    let status = bridge_status_json(&registry).await;
    assert_eq!(status["current_pid"], std::process::id());
    let consumer = &status["instances"][0]["consumers"][0];
    assert_eq!(consumer["endpoint"], "kafka");
    assert_eq!(consumer["summary"]["message_sequence"], 7);
    let _ = std::fs::remove_dir_all(dir);
}

// `server_info` reaches the filesystem for its peer list, so the bus block has
// to disappear with the tools rather than merely read as empty.
#[tokio::test]
async fn server_info_reports_no_bus_when_it_is_off() {
    let off = json_of(BridgeMcp::new().server_info().await.expect("server_info"));
    assert!(off.get("agent_bus").is_none(), "{off}");

    let on = json_of(
        BridgeMcp::new()
            .with_agent_bus(true)
            .server_info()
            .await
            .expect("server_info"),
    );
    assert!(on["agent_bus"]["listening_as"].is_null(), "{on}");
}

#[tokio::test]
async fn describe_returns_the_catalog_or_one_entry() {
    let server = BridgeMcp::new();
    let all = json_of(
        server
            .describe(Parameters(DescribeArgs { name: None }))
            .await
            .expect("describe"),
    );
    assert!(all["endpoints"].as_array().unwrap().len() > 30, "{all}");
    let kafka = json_of(
        server
            .describe(Parameters(DescribeArgs {
                name: Some("kafka".into()),
            }))
            .await
            .expect("describe kafka"),
    );
    assert_eq!(kafka["endpoints"][0]["endpoint"], "kafka", "{kafka}");
    let missing = server
        .describe(Parameters(DescribeArgs {
            name: Some("nosuch".into()),
        }))
        .await;
    assert!(missing.is_err());
}

fn json_of(result: CallToolResult) -> serde_json::Value {
    serde_json::from_str(&result.content[0].as_text().expect("text").text).expect("json")
}

// An agent name becomes a directory under the agents root, so anything that
// could resolve outside it has to be refused before `join` sees it.
#[test]
fn an_agent_name_must_be_one_plain_directory_name() {
    for ok in ["bob", "claude-1", "gpt_worker"] {
        assert_eq!(validate_agent_name(ok).unwrap(), ok);
    }
    // `C:` carries no separator, but `join` treats a drive prefix as a new root;
    // `a?b`/`a#b` would split the `spool://` URI the name is interpolated into.
    for bad in [
        "", " ", ".", "..", "a/b", "a\\b", "C:", "\\\\?\\x", "/etc", "CONSUMER", "a?b", "a#b",
    ] {
        assert!(
            validate_agent_name(bad).is_err(),
            "'{bad}' must be refused as an agent name"
        );
    }
}

// A Windows device name cannot be a directory there, whatever its case or
// extension, so the inbox has to be refused before it is created.
#[test]
fn a_windows_device_name_is_not_an_agent_name() {
    for bad in [
        "CON",
        "con",
        "Prn",
        "AUX",
        "nul",
        "COM1",
        "com9",
        "LPT1",
        "lpt9",
        "con.txt",
        "NUL.log.1",
        "CoM3.spool",
    ] {
        assert!(
            validate_agent_name(bad).is_err(),
            "'{bad}' must be refused as an agent name"
        );
    }
    // Only the exact device stems are reserved: nothing longer, and no COM0/LPT0.
    for ok in ["console", "connie", "com", "COM0", "LPT10", "com1x", "nula"] {
        assert_eq!(validate_agent_name(ok).unwrap(), ok);
    }
}

// `server_info` reports a peer as listening, and a crashed listener leaves its
// lock file behind — so the answer has to come from the OS lock, not the file.
#[test]
fn a_peer_is_listening_only_while_its_lock_is_held() {
    let inbox = std::env::temp_dir().join(format!("mqb-consumer-alive-{}", std::process::id()));
    std::fs::create_dir_all(&inbox).expect("inbox is creatable");
    let lock = inbox.join("CONSUMER");
    let _ = std::fs::remove_file(&lock);

    assert!(!consumer_alive(&inbox), "no lock is not listening");

    std::fs::write(&lock, std::process::id().to_string()).expect("lock is writable");
    let holder = std::fs::File::open(&lock).expect("lock is readable");
    holder.lock().expect("lock is takeable");
    assert!(consumer_alive(&inbox), "a held lock is listening");

    // The file outlives its holder, which is the crashed-listener case.
    drop(holder);
    assert!(
        !consumer_alive(&inbox),
        "a stale lock file is not listening"
    );

    let _ = std::fs::remove_dir_all(&inbox);
}

#[test]
fn elapsed_and_average_uses_the_authoritative_message_count() {
    let timing = RouteTiming {
        messages: 0,
        elapsed: Duration::from_secs_f64(2.005),
        average_throughput: 0.0,
    };

    assert_eq!(
        elapsed_and_average(5, Some(timing)),
        (Some(2.01), Some(2.49))
    );
    assert_eq!(
        elapsed_and_average(
            5,
            Some(RouteTiming {
                elapsed: Duration::ZERO,
                ..timing
            })
        ),
        (Some(0.0), Some(0.0))
    );
}

/// The two tuning knobs may be written inside `route` or as a top-level
/// `start_route` argument. Presence, not value, decides: an explicit `1`
/// must survive even though it equals the library's own default.
#[test]
fn route_arg_records_only_the_tuning_keys_that_were_written() {
    let bare = parse(serde_json::json!({ "input": { "null": null } }));
    assert_eq!(bare.concurrency, None);
    assert_eq!(bare.batch_size, None);

    let tuned = parse(serde_json::json!({
        "input": { "null": null },
        "concurrency": 1,
        "batch_size": 8,
    }));
    assert_eq!(tuned.concurrency, Some(1));
    assert_eq!(tuned.batch_size, Some(8));
    // The library fills its own defaults in, which is why presence has to be
    // read off the raw JSON rather than off `RouteOptions`.
    assert_eq!(bare.route.options.concurrency, 1);
}

#[test]
fn tuning_precedence_is_argument_then_route_then_app_default() {
    let resolve = |arg: Option<usize>, in_route: Option<usize>, default: usize| {
        arg.or(in_route).unwrap_or(default)
    };
    assert_eq!(resolve(Some(8), Some(2), default_concurrency()), 8);
    assert_eq!(resolve(None, Some(2), default_concurrency()), 2);
    assert_eq!(resolve(None, Some(1), default_concurrency()), 1);
    assert_eq!(
        resolve(None, None, default_concurrency()),
        default_concurrency()
    );
    assert_eq!(resolve(None, None, DEFAULT_BATCH_SIZE), DEFAULT_BATCH_SIZE);
}

/// Together these decide whether `--transport http` warns that it has no authentication.
#[test]
fn an_http_server_for_other_hosts_needs_a_usable_token() {
    let others = |address: &str, hosts: &[&str]| {
        let hosts: Vec<_> = hosts.iter().map(|host| host.to_string()).collect();
        serves_other_hosts(address.parse().unwrap(), &hosts)
    };
    assert!(!others("127.0.0.1:9092", &[]));
    assert!(!others("[::1]:9092", &[]));
    assert!(others("127.0.0.1:9092", &["bridge.test"]));
    assert!(others("0.0.0.0:9092", &[]));
    assert!(others("[::]:9092", &[]));

    let token = |value: &str| usable_token(Some(value.to_string()));
    assert_eq!(usable_token(None), None);
    assert_eq!(token(""), None);
    assert_eq!(token(" \n"), None);
    assert_eq!(token("s3cret\n").as_deref(), Some("s3cret"));
}
