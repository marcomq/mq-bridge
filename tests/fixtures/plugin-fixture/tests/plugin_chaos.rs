//! Chaos runs: a route between fixture queues whose sink fails, delays, panics and hangs
//! as a seed decides, linked directly and loaded as a plugin. Whatever happened, every run
//! must end, and every message must still be in the source or settled for a reason:
//! delivered, dead-lettered or counted as dropped.
//!
//! `MQB_CHAOS_CASES=<n>` runs `n` scenarios per leg instead of the few that fit the time
//! budget of an ordinary `cargo test`. A failing scenario is shrunk and saved under
//! `proptest-regressions/`, and runs first from then on.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mq_bridge::CanonicalMessage;
use mq_bridge::extensions::{get_endpoint_factory, register_endpoint_factory};
use mq_bridge::models::Endpoint;
use mq_bridge::plugin::load_endpoint_plugin;
use mq_bridge::plugin::test_support::build_plugin_cdylib;
use mq_bridge::route::{Route, RouteOutcome};
use mq_bridge::traits::{CustomEndpointFactory, MessageDisposition};
use mq_bridge_plugin_fixture::{FixtureFactory, commit_log_queue, send_log_queue, send_peak};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use serde_json::{Value, json};

const WORKSPACE: &str = env!("CARGO_MANIFEST_DIR");
/// Scenarios per leg in an ordinary `cargo test`.
const NATIVE_CASES: u32 = 16;
const PLUGIN_CASES: u32 = 8;
/// In an ordinary `cargo test`, a leg starts no further scenario after this long: how long one
/// takes depends on its faults and on the machine.
const LEG_BUDGET: Duration = Duration::from_secs(2);
/// A run still going after this hangs.
const WATCHDOG: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
struct Scenario {
    seed: u64,
    messages: usize,
    concurrency: usize,
    batch_size: usize,
    /// The sink requires ordered publishing.
    ordered: bool,
    max_concurrent_sends: Option<usize>,
    retry: bool,
    dlq: bool,
    fault_percent: u8,
    panics: bool,
    max_delay_ms: u64,
    /// Stop the route after this long instead of draining it.
    stop_after_ms: Option<u64>,
    hang_first_send_ms: u64,
}

fn scenarios() -> impl Strategy<Value = Scenario> {
    (
        any::<u64>(),
        1usize..200,
        prop::sample::select(vec![1usize, 2, 8]),
        prop::sample::select(vec![1usize, 7, 64]),
        any::<bool>(),
        prop::option::of(1usize..3),
        any::<bool>(),
        any::<bool>(),
        0u8..40,
        any::<bool>(),
        0u64..3,
        prop::option::weighted(0.25, 5u64..60),
    )
        .prop_map(
            |(
                seed,
                messages,
                concurrency,
                batch_size,
                ordered,
                limit,
                retry,
                dlq,
                faults,
                panics,
                delay,
                stop,
            )| Scenario {
                seed,
                messages,
                concurrency,
                batch_size,
                ordered,
                max_concurrent_sends: limit,
                retry,
                dlq,
                fault_percent: faults,
                panics,
                max_delay_ms: delay,
                stop_after_ms: stop,
                hang_first_send_ms: 0,
            },
        )
}

/// One way to reach the fixture: linked into this test, or loaded as a plugin.
struct Leg {
    name: &'static str,
    factory: Arc<dyn CustomEndpointFactory>,
    /// Whether this process sees the sink's counters, which a loaded plugin keeps to itself.
    sees_counters: bool,
}

impl Leg {
    fn endpoint(&self, config: Value, middlewares: Vec<Value>) -> Endpoint {
        Endpoint::from_json(json!({ self.name: config, "middlewares": middlewares }))
            .expect("a valid endpoint")
    }

    async fn publish(&self, queue: &str, payloads: impl Iterator<Item = String>) {
        let publisher = (self.factory)
            .create_publisher("chaos-fill", &json!({ "queue": queue }))
            .await
            .unwrap();
        let messages = payloads.map(CanonicalMessage::from).collect();
        publisher.send_batch(messages).await.unwrap();
    }

    /// Everything waiting in `queue`, taken out.
    async fn take_all(&self, queue: &str) -> Vec<CanonicalMessage> {
        let mut consumer = (self.factory)
            .create_consumer("chaos-read", &json!({ "queue": queue }))
            .await
            .unwrap();
        let mut taken = Vec::new();
        loop {
            let batch = consumer.receive_batch(100_000).await.unwrap();
            if batch.messages.is_empty() {
                return taken;
            }
            let acks = vec![MessageDisposition::Ack; batch.messages.len()];
            taken.extend(batch.messages);
            (batch.commit)(acks).await.unwrap();
        }
    }
}

fn ids(messages: &[CanonicalMessage]) -> Vec<u64> {
    let id = |m: &CanonicalMessage| m.get_payload_str().parse::<u64>().expect("numeric payload");
    messages.iter().map(id).collect()
}

/// The prefix of the queues and the route of one scenario.
fn queue_base(leg: &Leg, case: usize, scenario: &Scenario) -> String {
    format!("chaos-{}-{case}-{:x}", leg.name, scenario.seed)
}

/// Runs one scenario and checks what it left behind.
async fn run(leg: &Leg, case: usize, scenario: &Scenario) -> Result<(), String> {
    let base = queue_base(leg, case, scenario);
    let (input, output, dlq) = (
        format!("{base}-in"),
        format!("{base}-out"),
        format!("{base}-dlq"),
    );
    leg.publish(&input, (0..scenario.messages).map(|id| id.to_string()))
        .await;

    // Partial deliveries would break a sink's order on their own, so an ordered sink fails
    // whole batches only, as `file` does.
    let mut faults = vec!["retryable", "permanent"];
    if !scenario.ordered {
        faults.push("partial");
    }
    if scenario.panics {
        faults.push("panic");
    }
    let mut sink = json!({
        "queue": output,
        "requires_ordered_publish": scenario.ordered,
        "chaos": {
            "seed": scenario.seed,
            "fault_percent": scenario.fault_percent,
            "faults": faults,
            "max_delay_ms": scenario.max_delay_ms,
            "hang_first_send_ms": scenario.hang_first_send_ms,
        },
    });
    if let Some(limit) = scenario.max_concurrent_sends {
        sink["max_concurrent_sends"] = json!(limit);
    }
    let mut middlewares = Vec::new();
    if scenario.retry {
        middlewares.push(json!({ "retry": { "max_attempts": 3, "initial_interval_ms": 1, "max_interval_ms": 2 } }));
    }
    if scenario.dlq {
        middlewares.push(json!({ "dlq": { "endpoint": { leg.name: { "queue": dlq } } } }));
    }
    let route = Route::new(
        leg.endpoint(json!({ "queue": input }), Vec::new()),
        leg.endpoint(sink, middlewares),
    )
    .with_concurrency(scenario.concurrency)
    .with_batch_size(scenario.batch_size)
    .with_reconnect_interval_ms(5)
    .with_empty_batch_delay_ms(1)
    .with_exit_on_empty(scenario.stop_after_ms.is_none());

    let handle = route
        .run(&base)
        .await
        .map_err(|e| format!("did not start: {e:#}"))?;
    if let Some(after) = scenario.stop_after_ms {
        tokio::time::sleep(Duration::from_millis(after)).await;
        handle.stop().await;
    }
    let ended = tokio::time::timeout(WATCHDOG, async {
        while handle.outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    if ended.is_err() {
        handle.stop().await;
        return Err(format!("the route did not end within {WATCHDOG:?}"));
    }
    let outcome = handle.outcome();
    let dropped = handle.dropped().total;
    handle
        .join()
        .await
        .map_err(|e| format!("route task: {e}"))?;

    let log = leg.take_all(&commit_log_queue(&input)).await;
    let settled: HashSet<u64> = log
        .iter()
        .filter(|m| m.get_metadata("disposition") != Some("nack"))
        .flat_map(|m| ids(std::slice::from_ref(m)))
        .collect();
    let delivered = ids(&leg.take_all(&output).await);
    let dead: HashSet<u64> = ids(&leg.take_all(&dlq).await).into_iter().collect();
    let left: HashSet<u64> = ids(&leg.take_all(&input).await).into_iter().collect();
    let delivered_set: HashSet<u64> = delivered.iter().copied().collect();

    let all = 0..scenario.messages as u64;
    let lost: BTreeSet<u64> = all
        .clone()
        .filter(|id| !settled.contains(id) && !left.contains(id))
        .collect();
    if !lost.is_empty() {
        return Err(format!(
            "lost (neither settled nor back in the source): {lost:?}"
        ));
    }
    let acked_unsent: BTreeSet<u64> = all
        .clone()
        .filter(|id| settled.contains(id) && !delivered_set.contains(id) && !dead.contains(id))
        .collect();
    if acked_unsent.len() as u64 != dropped {
        return Err(format!(
            "settled without delivery or dlq: {acked_unsent:?}, but the route counted {dropped} dropped ({outcome:?})"
        ));
    }
    if scenario.ordered {
        let mut seen = HashSet::new();
        let first_seen: Vec<u64> = delivered
            .iter()
            .copied()
            .filter(|id| seen.insert(*id))
            .collect();
        if first_seen.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(format!(
                "an ordered sink got its messages out of order: {first_seen:?}"
            ));
        }
    }
    if let Some(limit) = scenario.max_concurrent_sends.filter(|_| leg.sees_counters) {
        let peak = send_peak(&output);
        if peak > limit {
            return Err(format!(
                "{peak} sends at once into a sink that allows {limit}"
            ));
        }
    }
    if scenario.stop_after_ms.is_none() && scenario.fault_percent == 0 {
        let undelivered: BTreeSet<u64> = all
            .clone()
            .filter(|id| !delivered_set.contains(id))
            .collect();
        if outcome != Some(RouteOutcome::Completed)
            || dropped != 0
            || !left.is_empty()
            || !undelivered.is_empty()
        {
            return Err(format!(
                "a fault-free drain ended {outcome:?} with {dropped} dropped, {} left in the \
                 source and {undelivered:?} undelivered",
                left.len()
            ));
        }
    }
    if scenario.stop_after_ms.is_none()
        && outcome == Some(RouteOutcome::Completed)
        && !left.is_empty()
    {
        let left: BTreeSet<u64> = left.into_iter().collect();
        return Err(format!(
            "the drain completed but left {left:?} unsettled in the source"
        ));
    }
    Ok(())
}

/// Runs `cases` generated scenarios on `leg`, shrinking the first one that fails.
fn explore(runtime: &tokio::runtime::Runtime, leg: &Leg, (cases, budgeted): (u32, bool)) {
    let mut runner = TestRunner::new(Config {
        cases,
        source_file: Some(file!()),
        ..Config::default()
    });
    let started = Instant::now();
    let (case, skipped, failed) = (Cell::new(0), Cell::new(0), Cell::new(false));
    let result = runner.run(&scenarios(), |scenario| {
        // Shrinking a failure goes on past the budget.
        if budgeted && !failed.get() && started.elapsed() > LEG_BUDGET {
            skipped.set(skipped.get() + 1);
            return Ok(());
        }
        let result = runtime.block_on(run(leg, case.replace(case.get() + 1), &scenario));
        failed.set(failed.get() || result.is_err());
        result.map_err(TestCaseError::fail)
    });
    if skipped.get() > 0 {
        eprintln!("{} leg: {} scenarios skipped", leg.name, skipped.get());
    }
    if let Err(failure) = result {
        panic!("{} leg: {failure}", leg.name);
    }
}

fn cases(default: u32) -> (u32, bool) {
    match std::env::var("MQB_CHAOS_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
    {
        Some(cases) => (cases, false),
        None => (default, true),
    }
}

/// The only test in this binary: it sets the plugin call timeout before any thread starts.
#[test]
fn chaos_runs_lose_nothing_and_always_end() {
    // SAFETY: the only test of this binary sets it before it starts any thread or runtime.
    unsafe { std::env::set_var("MQB_PLUGIN_CALL_TIMEOUT_SECS", "1") };
    register_endpoint_factory("chaos-native", Arc::new(FixtureFactory)).unwrap();
    let library = build_plugin_cdylib(WORKSPACE, "mq-bridge-plugin-fixture")
        .unwrap_or_else(|err| panic!("could not build the fixture plugin: {err:#}"));
    let info = load_endpoint_plugin(library).expect("the fixture plugin should load");
    let native = Leg {
        name: "chaos-native",
        factory: get_endpoint_factory("chaos-native").unwrap(),
        sees_counters: true,
    };
    let plugin = Leg {
        name: "fixture",
        factory: get_endpoint_factory(&info.name).unwrap(),
        sees_counters: false,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    explore(&runtime, &native, cases(NATIVE_CASES));
    explore(&runtime, &plugin, cases(PLUGIN_CASES));

    // A send that hangs past the plugin's call timeout is cancelled; once the other worker has
    // delivered, the route reconnects and sends its batch again.
    let hang = Scenario {
        seed: 1,
        messages: 20,
        concurrency: 2,
        batch_size: 5,
        ordered: false,
        max_concurrent_sends: None,
        retry: false,
        dlq: false,
        fault_percent: 0,
        panics: false,
        max_delay_ms: 0,
        stop_after_ms: None,
        hang_first_send_ms: 1500,
    };
    if let Err(failure) = runtime.block_on(run(&plugin, 0, &hang)) {
        panic!("hanging send through the plugin: {failure}");
    }
    let output = format!("{}-out", queue_base(&plugin, 0, &hang));
    let sends: Vec<String> = runtime
        .block_on(plugin.take_all(&send_log_queue(&output)))
        .iter()
        .map(|m| m.get_payload_str().into_owned())
        .collect();
    let cancelled = sends.iter().position(|s| s == "cancelled");
    assert!(
        cancelled.is_some_and(|at| sends[at + 1..].iter().any(|s| s == "sent")),
        "the hung send should be cancelled and its batch sent again: {sends:?}"
    );
}
