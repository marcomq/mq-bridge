//! The delivery contract through middlewares: every stack on every local source. A middleware
//! that holds, splits, drops or reorders messages must not lose any on a nack, a crash or a stop.
//!
//! `MQB_CONTRACT_STACK=filter` limits a run to the stacks, `MQB_TEST_BACKEND` to the sources
//! whose name contains it.

// The benchmarks include this module without its tests.
#![allow(dead_code, unused_imports)]

use futures::StreamExt;
use mq_bridge::test_utils::contract::{Contract, Report};
use serde_json::{Value, json};
use std::time::Duration;

/// Not `sled`: its syncs slow every other source down, and it has its own contract test.
const SOURCES: [&str; 5] = [
    "memory",
    "file",
    "file_group_subscribe",
    "sqlite",
    "dir_spool",
];
const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

struct Stack {
    name: &'static str,
    input: Value,
    output: Value,
    /// It reads the payload as JSON.
    json: bool,
}

fn stacks() -> Vec<Stack> {
    let stack = |name, input, output| Stack {
        name,
        input,
        output,
        json: false,
    };
    let json_stack = |name, input, output| Stack {
        json: true,
        ..stack(name, input, output)
    };
    let filter = json!({ "filter": "meta.absent != \"x\"" });
    let dedup = json!({ "deduplication": { "store": "memory://$ID", "ttl_seconds": 600, "key": "%{payload:payload}" } });
    let encryption = json!({ "encryption": { "key": KEY, "on_error": "fail" } });
    let compression = json!({ "compression": { "algorithm": "zstd" } });
    let count = json!({ "aggregate": {
        "consistency": "single_writer", "key": "%{metadata:all}", "into": "n", "fields": { "count": "count" } } });
    let one_key = json!({ "metadata": { "set": { "all": "all" } } });
    let lookup = json!({ "lookup": {
        "from": { "static": { "body": "{\"tier\":\"gold\"}", "raw": true } }, "into": "customer" } });
    vec![
        stack("filter", json!([filter]), json!([])),
        json_stack("deduplication", json!([dedup]), json!([])),
        stack("delay", json!([{ "delay": { "delay_ms": 5 } }]), json!([])),
        stack(
            "limiter",
            json!([{ "limiter": { "messages_per_second": 5000 } }]),
            json!([{ "limiter": { "messages_per_second": 5000 } }]),
        ),
        stack(
            "metadata",
            json!([{ "metadata": { "set": { "tenant": "acme" } } }]),
            json!([{ "metadata": { "remove": ["other"] } }]),
        ),
        stack("compression", json!([compression]), json!([compression])),
        stack("encryption", json!([encryption]), json!([encryption])),
        stack(
            "pack",
            json!([{ "unpack": {} }]),
            json!([{ "pack": { "max_messages": 7 } }]),
        ),
        stack(
            "wire",
            json!([{ "unpack": {} }, compression, encryption]),
            json!([encryption, compression, { "pack": {} }, { "buffer": { "max_messages": 50, "max_delay_ms": 5 } }]),
        ),
        stack(
            "parallel",
            json!([compression, { "parallel": { "max_in_flight": 3 } }]),
            json!([compression]),
        ),
        json_stack("aggregate", json!([count, one_key]), json!([])),
        json_stack("lookup", json!([lookup]), json!([])),
        stack(
            "output",
            json!([]),
            json!([{ "timeout": { "timeout_ms": 20000 } }, { "retry": {} }, { "dlq": { "endpoint": { "memory": { "topic": "dlq-$ID" } } } }]),
        ),
        stack(
            "filter_unpack",
            json!([filter, { "unpack": {} }]),
            json!([{ "pack": { "max_messages": 7 } }]),
        ),
        json_stack(
            "everything",
            json!([lookup, { "parallel": { "max_in_flight": 3 } }, count, one_key, dedup, filter, { "unpack": {} }]),
            json!([{ "pack": { "max_messages": 7 } }]),
        ),
    ]
}

fn contract(source: &str, stack: Stack, dir: &str) -> Contract {
    let path = format!("{dir}/{source}-{}", stack.name);
    std::fs::create_dir_all(&path).expect("source dir");
    let url = format!("sqlite://{path}/$ID.db?mode=rwc");
    let (mut input, mut output) = match source {
        "memory" => {
            let topic = format!("{}-$ID", stack.name);
            let memory = json!({ "memory": { "topic": topic, "capacity": 10000 } });
            (memory.clone(), memory)
        }
        "file" | "file_group_subscribe" => {
            let output = json!({ "file": { "path": format!("{path}/$ID.jsonl") } });
            let mut input = output.clone();
            input["file"]["mode"] = json!(if source == "file" {
                "consume"
            } else {
                "group_subscribe"
            });
            if source == "file" {
                input["file"]["delete"] = json!(true);
            } else {
                input["file"]["group_id"] = json!("contract");
            }
            (input, output)
        }
        "sqlite" => (
            json!({ "sqlx": { "url": url, "table": "contract", "delete_after_read": true, "polling_interval_ms": 50 } }),
            json!({ "sqlx": { "url": url, "table": "contract", "auto_create_table": true } }),
        ),
        "dir_spool" => {
            let spool = json!({ "dir_spool": {
                "path": format!("{path}/$ID"), "poll_interval_ms": 20, "fsync": "off" } });
            (spool.clone(), spool)
        }
        _ => unreachable!("{source}"),
    };
    input["middlewares"] = stack.input;
    output["middlewares"] = stack.output;
    let mut contract = Contract::new(format!("{source}/{}", stack.name), input, output)
        .timeout(Duration::from_secs(20));
    if stack.json {
        contract = contract.json_payloads();
    }
    if source == "sqlite" {
        contract = contract.unstable_id().id_not_kept().no_metadata().expire_locks(move |id| {
            let url = format!("sqlite://{path}/{id}.db");
            async move {
                let pool = sqlx::SqlitePool::connect(&url).await.expect("sqlite pool");
                sqlx::query("UPDATE contract SET locked_until = datetime('now', '-1 second') WHERE locked_until IS NOT NULL")
                    .execute(&pool)
                    .await
                    .expect("expire locks");
            }
        });
    }
    contract
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "delivery contract, run with the broker contracts"]
async fn test_middleware_contract() {
    let only = |variable: &str, name: &str| {
        std::env::var(variable).map_or(true, |wanted| name.contains(&wanted))
    };
    let dir = tempfile::tempdir().expect("source dir");
    let path = dir.path().to_str().expect("utf-8 path");
    let contracts: Vec<Contract> = SOURCES
        .into_iter()
        .filter(|source| only("MQB_TEST_BACKEND", source))
        .flat_map(|source| {
            stacks()
                .into_iter()
                .filter(|stack| only("MQB_CONTRACT_STACK", stack.name))
                .map(move |stack| contract(source, stack, path))
        })
        .collect();
    let reports: Vec<Report> = futures::stream::iter(contracts)
        .map(|contract| tokio::spawn(contract.run()))
        .buffer_unordered(6)
        .map(|report| report.expect("the contract run"))
        .collect()
        .await;
    let failed: String = reports
        .iter()
        .filter(|report| !report.passed())
        .map(Report::to_string)
        .collect();
    assert!(failed.is_empty(), "delivery contract failed:\n{failed}");
}
