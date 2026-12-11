//! Route-level scenarios against the real binary: what the engine's
//! `tests/integration` pipeline and chaos tests check in-process, here through
//! `--config` and `copy` runs, plus what only a process can show — a graceful
//! SIGTERM and a `kill -9` followed by a resume.
//!
//! The in-process `memory` legs become files: one route writes the seeded rows
//! to the backend, a second reads them back into a file the test watches.
//!
//! ```text
//! docker compose -f tests/integration/docker-compose/kafka.yml up -d --wait
//! MQB_TEST_BACKEND=kafka cargo test -p mq-bridge-app \
//!     --test cli_scenario_docker_test -- --ignored --test-threads=1 kafka
//! ```
//!
//! `MQB_TEST_BIN=/path/to/mq-bridge-app` runs the scenarios against another build,
//! such as an older release. `MQB_TEST_PLUGIN` loads plugin libraries, and
//! `MQB_TEST_TARGET` describes an endpoint for the `external` module:
//!
//! ```text
//! MQB_TEST_PLUGIN=/path/to/libmy_plugin.dylib MQB_TEST_BACKEND=external \
//! MQB_TEST_TARGET='{"compose": "/abs/compose.yml", "service": "broker",
//!   "input": {"custom": {"name": "my", "config": {"queue": "$ID"}}},
//!   "output": {"custom": {"name": "my", "config": {"queue": "$ID"}}},
//!   "input_uri": "my://localhost?queue=$ID", "output_uri": "my://localhost?queue=$ID"}' \
//! cargo test -p mq-bridge-app --test cli_scenario_docker_test -- --ignored --test-threads=1 external
//! ```
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

mod common;
use common::*;

// ------------------------------------------------------------ process control

/// A headless `--config` run whose log stays readable for failure messages.
struct Headless {
    child: Child,
    log: PathBuf,
}

impl Headless {
    fn start(dir: &TestDir, routes: &str) -> Self {
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, format!("routes:\n{routes}")).expect("write config");
        let log = dir.path().join("mqb.log");
        // The CLI logs to stdout, so both streams go to the log.
        let file = std::fs::File::create(&log).expect("create log");
        let child = cli()
            .args(["--no-ui", "--no-metrics", "--config"])
            .arg(&config)
            .stdout(file.try_clone().expect("clone log"))
            .stderr(file)
            .spawn()
            .expect("start headless CLI");
        Self { child, log }
    }

    fn log_tail(&self) -> String {
        tail(&self.log)
    }

    /// One SIGTERM, then the graceful stop must finish on its own.
    fn terminate(mut self, timeout: Duration) -> ExitStatus {
        signal(&self.child, "TERM");
        let status = exit_within(&mut self.child, timeout);
        if status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        status
            .unwrap_or_else(|| panic!("no exit within {timeout:?} of SIGTERM\n{}", self.log_tail()))
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Kills and reaps the child when dropped, including on a failed assertion.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn signal(child: &Child, name: &str) {
    let status = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(child.id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{name} failed");
}

fn tail(path: &Path) -> String {
    let body = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = body.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

// ------------------------------------------------------------------- services

/// `docker compose` on the engine's integration stacks, which the CI job and
/// `run_docker_tests.sh` bring up before the tests run.
struct Compose(PathBuf);

impl Compose {
    fn new(backend: &str) -> Self {
        Self(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../tests/integration/docker-compose")
                .join(format!("{backend}.yml")),
        )
    }

    fn run(&self, args: &[&str]) {
        let status = Command::new("docker")
            .arg("compose")
            .arg("-f")
            .arg(&self.0)
            .args(args)
            .status()
            .expect("run docker compose");
        assert!(status.success(), "docker compose {args:?} failed");
    }

    fn stop(&self, service: &str) {
        self.run(&["stop", service]);
    }

    /// Back up and healthy, so the route's reconnect is what the test measures.
    fn start(&self, service: &str) {
        self.run(&["up", "-d", "--wait", "--wait-timeout", "120", service]);
    }
}

// ----------------------------------------------------------------- assertions

/// Complete JSON lines only: a process killed mid-write may leave a torn last line.
fn complete_rows(path: &Path) -> Vec<String> {
    read_rows(path)
        .into_iter()
        .filter(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
        .collect()
}

fn distinct(rows: &[String]) -> BTreeSet<String> {
    rows.iter().cloned().collect()
}

/// Waits until `path` holds `expected` distinct rows, or fails with the log.
fn wait_for_rows(path: &Path, expected: usize, timeout: Duration, run: &Headless) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let rows = complete_rows(path);
        if distinct(&rows).len() >= expected {
            return rows;
        }
        assert!(
            Instant::now() < deadline,
            "{} of {expected} distinct rows after {timeout:?}\n{}",
            distinct(&rows).len(),
            run.log_tail()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn assert_all_arrived(seeded: &[String], got: &[String], case: &str) {
    assert_lost_at_most(seeded, got, case, 0);
}

fn assert_lost_at_most(seeded: &[String], got: &[String], case: &str, allowed: usize) {
    let got = distinct(got);
    let missing: Vec<&String> = seeded.iter().filter(|row| !got.contains(*row)).collect();
    assert!(
        missing.len() <= allowed,
        "{case}: {} of {} rows missing, first {:?}",
        missing.len(),
        seeded.len(),
        missing.first()
    );
}

/// Seeds `sink`, `kill -9`s a drain of `source` a quarter in, then drains again right
/// away: what the killed run held must come back, so the two outputs hold every row.
fn killed_mid_run_resumes(case: &str, sink: &str, source: &str) {
    let dir = TestDir::new();
    let seeded = numbered_rows(50_000);
    copy_ok(
        &format!("{case}: seed"),
        &raw_uri(seed_rows(&dir, "input.jsonl", &seeded)),
        sink,
        &["--batch-size", "1024"],
    );

    let first = dir.path().join("first.jsonl");
    // A slow sink keeps claimed batches in flight, so the kill always strands some.
    // Small batches on one worker make the run take ~10 s on any core count.
    let slow_first = format!("{}|delay?delay_ms=20", raw_uri(&first));
    let mut child = Reap(
        cli()
            .args(["copy", "--from", source, "--to", &slow_first, "--drain"])
            .args(["--batch-size", "100", "--concurrency", "1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start copy"),
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    while complete_rows(&first).len() < seeded.len() / 4 {
        assert!(
            Instant::now() < deadline,
            "{case}: first run never got a quarter in"
        );
        assert!(
            child.0.try_wait().expect("poll copy").is_none(),
            "{case}: the first run finished before it could be killed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    signal(&child.0, "KILL");
    let _ = child.0.wait();
    let first_rows = complete_rows(&first);
    assert!(
        first_rows.len() < seeded.len(),
        "{case}: the first run copied everything before the kill; nothing to resume"
    );

    let second = dir.path().join("second.jsonl");
    copy_ok(&format!("{case}: resume"), source, &raw_uri(&second), &[]);
    let second_rows = complete_rows(&second);

    let mut union = first_rows.clone();
    union.extend(second_rows.iter().cloned());
    assert_all_arrived(&seeded, &union, case);
    eprintln!(
        "{case}: first {} rows, second {} rows, {} duplicates",
        first_rows.len(),
        second_rows.len(),
        union.len() - distinct(&union).len()
    );
}

// ------------------------------------------------------------------- scenarios

/// A backend's legs, copied from the engine's `CONFIG_YAML` for it, so the
/// scenarios run the options its in-process pipeline and chaos tests ran.
struct Broker {
    backend: &'static str,
    /// The compose file, when it is not named after `backend`.
    stack: Option<&'static str>,
    /// A compose file outside the engine's integration stacks.
    compose_file: Option<fn() -> PathBuf>,
    service: &'static str,
    concurrency: u32,
    batch_size: u32,
    retries: u32,
    /// Output and input endpoint for queue `q`, one YAML flow mapping each.
    sink: fn(&str) -> String,
    source: fn(&str) -> String,
    /// A sink URI that creates the queue before the reader polls it.
    create: Option<fn(&str) -> String>,
    allowed_loss: usize,
    /// Paces the sink in the restart scenario, so the stream is still running at the stop.
    restart_rate: Option<u32>,
    /// False skips the scenarios, e.g. without a runtime client library.
    available: fn() -> bool,
}

const BASE: Broker = Broker {
    backend: "",
    stack: None,
    compose_file: None,
    service: "",
    concurrency: 4,
    batch_size: 1024,
    retries: 20,
    sink: |_| String::new(),
    source: |_| String::new(),
    create: None,
    allowed_loss: 0,
    restart_rate: None,
    available: || true,
};

/// The engine's `memory → backend` and `backend → memory` pair with file legs.
fn routes(b: &Broker, q: &str, input: &Path, output: &Path, rate: Option<u32>) -> String {
    let (c, n, r) = (b.concurrency, b.batch_size, b.retries);
    let limiter = rate
        .map(|rate| format!("\n        - limiter: {{ messages_per_second: {rate} }}"))
        .unwrap_or_default();
    // Both legs: a slow consumer join must not let the read side catch up in one burst.
    let read_limiter = rate
        .map(|rate| {
            format!("\n      middlewares:\n        - limiter: {{ messages_per_second: {rate} }}")
        })
        .unwrap_or_default();
    format!(
        r#"  to_backend:
    concurrency: {c}
    batch_size: {n}
    exit_on_empty: true
    input:
      file: {{ path: '{input}', format: raw }}
    output:
      middlewares:
        - retry: {{ max_attempts: {r}, initial_interval_ms: 500, max_interval_ms: 2000 }}{limiter}
      {sink}
  from_backend:
    concurrency: {c}
    batch_size: {n}
    input:
      {source}
    output:{read_limiter}
      file: {{ path: '{output}', format: raw }}
"#,
        input = input.display(),
        output = output.display(),
        sink = (b.sink)(q),
        source = (b.source)(q),
    )
}

/// Every row arrives, then one SIGTERM stops the run cleanly. With `restart`, the
/// service goes away mid-stream and comes back first, as in the engine's chaos test.
fn scenario(b: &Broker, restart: bool) {
    if !(b.available)() {
        eprintln!("skipping {}: not available here", b.backend);
        return;
    }
    let dir = TestDir::new();
    let seeded = numbered_rows(50_000);
    let input = seed_rows(&dir, "input.jsonl", &seeded);
    let output = dir.path().join("output.jsonl");
    let q = unique(&format!("cli_scn_{}", b.backend));
    if let Some(create) = b.create {
        let empty = raw_uri(seed_rows(&dir, "empty.jsonl", &[]));
        copy_ok("create the queue", &empty, &create(&q), &[]);
    }
    let rate = b.restart_rate.filter(|_| restart);
    let run = Headless::start(&dir, &routes(b, &q, &input, &output, rate));
    let mut allowed = 0;
    if restart {
        let compose = b.compose_file.map_or_else(
            || Compose::new(b.stack.unwrap_or(b.backend)),
            |file| Compose(file()),
        );
        wait_for_rows(&output, 1, Duration::from_secs(60), &run);
        // Counted before the stop: Kafka's graceful shutdown keeps serving for seconds.
        let at_stop = distinct(&complete_rows(&output)).len();
        assert!(at_stop < seeded.len(), "all rows arrived before the stop");
        compose.stop(b.service);
        std::thread::sleep(Duration::from_secs(2));
        compose.start(b.service);
        eprintln!("{}: {at_stop} rows at stop", b.backend);
        allowed = b.allowed_loss;
    }
    let got = wait_for_rows(
        &output,
        seeded.len() - allowed,
        Duration::from_secs(300),
        &run,
    );
    assert_lost_at_most(&seeded, &got, b.backend, allowed);
    eprintln!(
        "{}: {} duplicates",
        b.backend,
        got.len() - distinct(&got).len()
    );
    let status = run.terminate(Duration::from_secs(30));
    assert!(status.success(), "SIGTERM exit: {status}");
}

macro_rules! scenarios {
    ($broker:expr) => {
        #[test]
        #[ignore = "requires docker compose"]
        fn pipeline_delivers_every_row_and_stops_on_sigterm() {
            let broker = $broker;
            backend!(broker.backend);
            scenario(&broker, false);
        }

        #[test]
        #[ignore = "requires docker compose, restarts the service"]
        fn restart_mid_stream_loses_nothing() {
            let broker = $broker;
            backend!(broker.backend);
            scenario(&broker, true);
        }
    };
}

// =================================================================== External

/// Any endpoint the binary can load, described by `MQB_TEST_TARGET`.
mod external {
    use super::*;
    use serde_json::Value;
    use std::sync::OnceLock;

    struct Target {
        compose: PathBuf,
        service: String,
        input: String,
        output: String,
        input_uri: Option<String>,
        output_uri: Option<String>,
    }

    fn text(json: &Value, key: &str) -> String {
        json[key]
            .as_str()
            .unwrap_or_else(|| panic!("MQB_TEST_TARGET needs the string `{key}`"))
            .to_string()
    }

    /// `{"nats": {...}}` as the `nats: {...}` line a route's block mapping takes.
    fn route_entry(json: &Value, key: &str) -> String {
        let entry = json[key].as_object().filter(|object| object.len() == 1);
        let (kind, config) = entry
            .and_then(|object| object.iter().next())
            .unwrap_or_else(|| panic!("MQB_TEST_TARGET `{key}` needs exactly one endpoint key"));
        format!("{kind}: {config}")
    }

    fn parse(raw: &str) -> Target {
        let json: Value = serde_json::from_str(raw).expect("MQB_TEST_TARGET is not JSON");
        let compose = PathBuf::from(text(&json, "compose"));
        assert!(
            compose.is_absolute(),
            "MQB_TEST_TARGET `compose` must be an absolute path"
        );
        let uri = |key: &str| json[key].as_str().map(str::to_string);
        Target {
            compose,
            service: text(&json, "service"),
            input: route_entry(&json, "input"),
            output: route_entry(&json, "output"),
            input_uri: uri("input_uri"),
            output_uri: uri("output_uri"),
        }
    }

    fn target() -> Option<&'static Target> {
        static TARGET: OnceLock<Option<Target>> = OnceLock::new();
        TARGET
            .get_or_init(|| std::env::var("MQB_TEST_TARGET").ok().map(|raw| parse(&raw)))
            .as_ref()
    }

    fn leg(q: &str, pick: fn(&Target) -> &str) -> String {
        target().map_or_else(String::new, |t| pick(t).replace("$ID", q))
    }

    scenarios!(Broker {
        backend: "external",
        compose_file: Some(|| target().expect("MQB_TEST_TARGET").compose.clone()),
        service: target().map_or("", |t| t.service.as_str()),
        sink: |q| leg(q, |t| &t.output),
        source: |q| leg(q, |t| &t.input),
        available: || target().is_some(),
        restart_rate: Some(10_000),
        ..BASE
    });

    #[test]
    #[ignore = "requires MQB_TEST_TARGET"]
    fn external_copy_killed_mid_run_resumes_without_loss() {
        backend!("external");
        let uris = target().and_then(|t| Some((t.output_uri.as_ref()?, t.input_uri.as_ref()?)));
        let Some((sink, source)) = uris else {
            eprintln!("skipping external kill -9: MQB_TEST_TARGET has no input_uri and output_uri");
            return;
        };
        let q = unique("cli_scn_external");
        killed_mid_run_resumes(
            "external kill -9 resume",
            &sink.replace("$ID", &q),
            &source.replace("$ID", &q),
        );
    }
}

// ====================================================================== Kafka

#[cfg(any(feature = "full", feature = "kafka"))]
mod kafka {
    use super::*;

    const BROKER: &str = "localhost:9092";

    scenarios!(Broker {
        backend: "kafka",
        service: "kafka",
        concurrency: 2,
        sink: |q| {
            format!(
                r#"kafka: {{ url: "{BROKER}", topic: "{q}", producer_options: [["queue.buffering.max.ms", "1"], ["acks", "1"], ["compression.type", "snappy"]] }}"#
            )
        },
        source: |q| format!(r#"kafka: {{ url: "{BROKER}", topic: "{q}", group_id: "g_{q}" }}"#),
        restart_rate: Some(10_000),
        ..BASE
    });

    /// `kill -9` mid-copy, then the same group again: what the first run did not
    /// commit is read again. The killed member still holds the group for
    /// `session.timeout.ms`; the drain must wait it out rather than fail.
    #[test]
    #[ignore = "requires docker compose"]
    fn kafka_copy_killed_mid_run_resumes_without_loss() {
        backend!("kafka");
        let topic = unique("cli_scn_kafka_kill");
        let sink = format!("kafka://{BROKER}?topic={topic}");
        killed_mid_run_resumes(
            "kafka kill -9 resume",
            &sink,
            &format!("{sink}&group_id=g_{topic}"),
        );
    }

    fn spawn_copy(from: &str, out: &Path) -> Child {
        cli()
            .args(["copy", "--from", from, "--to", &raw_uri(out), "--drain"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start copy")
    }

    fn wait_until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !done() {
            assert!(Instant::now() < deadline, "{what} within {timeout:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Partitions move while the first member has records prefetched. Whatever it commits
    /// must not pass a record nobody delivered, so a final drain of the group finds every
    /// row the two members missed.
    #[test]
    #[ignore = "requires docker compose"]
    fn kafka_rebalance_between_two_processes_loses_nothing() {
        backend!("kafka");
        let dir = TestDir::new();
        let topic = unique("cli_scn_kafka_rebalance");
        let sink = format!("kafka://{BROKER}?topic={topic}");
        let group = format!("{sink}&group_id=g_{topic}");
        let seeded = numbered_rows(30_000);
        copy_ok(
            "kafka rebalance: seed",
            &raw_uri(seed_rows(&dir, "input.jsonl", &seeded)),
            &sink,
            &["--batch-size", "1024"],
        );

        // Paced, so the prefetcher runs ahead of the route when the partitions move.
        let paced = format!("{group}|limiter?messages_per_second=5000");
        let (out_a, out_b) = (dir.path().join("a.jsonl"), dir.path().join("b.jsonl"));
        let mut a = spawn_copy(&paced, &out_a);
        wait_until("member A started", Duration::from_secs(60), || {
            complete_rows(&out_a).len() >= 5_000
        });
        let mut b = spawn_copy(&paced, &out_b);
        wait_until("member B got partitions", Duration::from_secs(60), || {
            !complete_rows(&out_b).is_empty()
        });
        assert!(
            a.try_wait().expect("poll A").is_none(),
            "member A finished before B joined; no rebalance happened"
        );
        signal(&a, "TERM");
        let a_status = exit_within(&mut a, Duration::from_secs(60));
        assert!(
            a_status.is_some_and(|status| status.success()),
            "member A after SIGTERM: {a_status:?}"
        );
        let Some(b_status) = exit_within(&mut b, Duration::from_secs(180)) else {
            let _ = b.kill();
            let _ = b.wait();
            panic!("member B did not finish its drain within 180s");
        };
        assert!(b_status.success(), "member B drain exit: {b_status}");

        let out_c = dir.path().join("c.jsonl");
        copy_ok(
            "kafka rebalance: final drain",
            &group,
            &raw_uri(&out_c),
            &[],
        );
        let (rows_a, rows_b, rows_c) = (
            complete_rows(&out_a),
            complete_rows(&out_b),
            complete_rows(&out_c),
        );
        let mut union = rows_a.clone();
        union.extend(rows_b.iter().cloned());
        union.extend(rows_c.iter().cloned());
        assert_all_arrived(&seeded, &union, "kafka rebalance");
        eprintln!(
            "kafka rebalance: A {} rows, B {} rows (exit {b_status}), final drain {} rows, \
             {} duplicates",
            rows_a.len(),
            rows_b.len(),
            rows_c.len(),
            union.len() - distinct(&union).len()
        );
    }
}

// ======================================================================= NATS

#[cfg(any(feature = "full", feature = "nats"))]
mod nats {
    use super::*;

    /// JetStream, with the subject under the stream name: a publisher creates the
    /// stream as `<stream>.>`, so a subject outside that prefix would not be kept.
    fn endpoint() -> String {
        let stream = unique("CLI_SCN_NATS");
        format!("nats://localhost:4222?subject={stream}.data&stream={stream}")
    }

    scenarios!(Broker {
        backend: "nats",
        service: "nats",
        batch_size: 512,
        sink: |q| format!(
            r#"nats: {{ url: "nats://localhost:4222", subject: "{q}.data", stream: "{q}" }}"#
        ),
        source: |q| format!(
            r#"nats: {{ url: "nats://localhost:4222", subject: "{q}.data", stream: "{q}" }}"#
        ),
        ..BASE
    });

    /// `kill -9` mid-copy, then the same durable consumer again: the drain must wait
    /// out `ack_wait` for what the killed run held instead of exiting early.
    #[test]
    #[ignore = "requires docker compose"]
    fn nats_copy_killed_mid_run_resumes_without_loss() {
        backend!("nats");
        let uri = endpoint();
        killed_mid_run_resumes("nats kill -9 resume", &uri, &uri);
    }
}

// ============================================== AMQP, MQTT, MongoDB, MySQL, MariaDB

#[cfg(any(feature = "full", feature = "amqp"))]
mod amqp {
    use super::*;

    const URL: &str = "amqp://guest:guest@localhost:5672/%2f";

    scenarios!(Broker {
        backend: "amqp",
        service: "rabbitmq",
        batch_size: 128,
        retries: 10,
        sink: |q| format!(r#"amqp: {{ url: "{URL}", queue: "{q}" }}"#),
        source: |q| format!(r#"amqp: {{ url: "{URL}", queue: "{q}", prefetch_count: 1000 }}"#),
        ..BASE
    });

    /// The broker requeues what a dead connection left unacked.
    #[test]
    #[ignore = "requires docker compose"]
    fn amqp_copy_killed_mid_run_resumes_without_loss() {
        backend!("amqp");
        let queue = unique("cli_scn_amqp_kill");
        let uri = format!("amqp://guest:guest@localhost:5672?queue={queue}");
        killed_mid_run_resumes(
            "amqp kill -9 resume",
            &uri,
            &format!("{uri}&prefetch_count=1000"),
        );
    }
}

#[cfg(any(feature = "full", feature = "mqtt"))]
mod mqtt {
    use super::*;

    const OPTS: &str = r#"url: "mqtt://localhost:1883", clean_session: false, qos: 1, max_inflight: 1000, queue_capacity: 10000"#;

    // Mosquitto may drop a few in-flight QoS 1 messages across a restart.
    scenarios!(Broker {
        backend: "mqtt",
        service: "mosquitto",
        batch_size: 128,
        retries: 10,
        sink: |q| format!(
            r#"mqtt: {{ {OPTS}, topic: "{q}", client_id: "{q}_pub", delayed_ack: false }}"#
        ),
        source: |q| format!(r#"mqtt: {{ {OPTS}, topic: "{q}", client_id: "{q}_sub" }}"#),
        allowed_loss: 5,
        ..BASE
    });
}

#[cfg(any(feature = "full", feature = "mongodb"))]
mod mongodb {
    use super::*;

    const DB: &str = r#"url: "mongodb://localhost:27017", database: "mq_bridge_test""#;

    scenarios!(Broker {
        backend: "mongodb",
        service: "mongodb",
        sink: |q| format!("mongodb: {{ {DB}, collection: {q} }}"),
        source: |q| format!("mongodb: {{ {DB}, collection: {q}, consume: delete }}"),
        ..BASE
    });

    /// Documents the killed run claimed stay locked for their lease; the drain must
    /// wait it out instead of reading the collection as empty.
    #[test]
    #[ignore = "requires docker compose"]
    fn mongodb_copy_killed_mid_run_resumes_without_loss() {
        backend!("mongodb");
        let sink = format!(
            "mongodb://localhost:27017?database=mq_bridge_test&collection={}",
            unique("cli_scn_mongo_kill")
        );
        killed_mid_run_resumes(
            "mongodb kill -9 resume",
            &sink,
            &format!("{sink}&consume=delete"),
        );
    }
}

/// The engine's sqlx queue legs: rows are inserted, then read and deleted.
macro_rules! sql_queue {
    ($backend:literal, $stack:expr, $url:expr) => {
        scenarios!(Broker {
            backend: $backend,
            stack: $stack,
            service: $backend,
            sink: |q| format!(r#"sqlx: {{ url: "{}", table: {q} }}"#, $url),
            source: |q| {
                format!(
                    r#"sqlx: {{ url: "{}", table: {q}, delete_after_read: true, polling_interval_ms: 20 }}"#,
                    $url
                )
            },
            create: Some(|q| format!("{}?table={q}&auto_create_table=true", $url)),
            ..BASE
        });
    };
}

#[cfg(any(feature = "full", feature = "sqlx"))]
mod mysql {
    use super::*;
    sql_queue!(
        "mysql",
        None,
        "mysql://testuser:testpass@localhost:3306/testdb"
    );
}

#[cfg(any(feature = "full", feature = "sqlx"))]
mod mariadb {
    use super::*;
    sql_queue!(
        "mariadb",
        None,
        "mysql://testuser:testpass@localhost:3307/testdb"
    );
}

// =================================================================== Postgres

#[cfg(any(feature = "full", feature = "sqlx"))]
mod postgres {
    use super::*;
    use std::io::Write;

    const URL: &str = "postgres://testuser:testpass@localhost:5432/testdb";

    sql_queue!("postgres", Some(STACK), URL);
    /// The logical-replication stack: CDC needs it, and the cursor tests run on it
    /// too, so one server serves the whole module.
    const STACK: &str = "postgres_cdc";

    fn psql(compose: &Compose) -> Command {
        let mut command = Command::new("docker");
        command.arg("compose").arg("-f").arg(&compose.0).args([
            "exec",
            "-T",
            "postgres",
            "psql",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
            "-U",
            "testuser",
            "-d",
            "testdb",
        ]);
        command
    }

    fn sql(compose: &Compose, statement: &str) {
        let status = psql(compose)
            .args(["-c", statement])
            .status()
            .expect("run psql");
        assert!(status.success(), "psql failed: {statement}");
    }

    fn query(compose: &Compose, statement: &str) -> String {
        let out = psql(compose)
            .args(["-tA", "-c", statement])
            .output()
            .expect("run psql");
        assert!(out.status.success(), "psql failed: {statement}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn file_store(path: &Path) -> String {
        url::form_urlencoded::byte_serialize(format!("file://{}", path.display()).as_bytes())
            .collect()
    }

    /// The `id` of each complete row; snapshot rows and change events are both flat rows.
    fn ids(path: &Path) -> Vec<i64> {
        complete_rows(path)
            .iter()
            .filter_map(|row| serde_json::from_str::<serde_json::Value>(row).ok()?["id"].as_i64())
            .collect()
    }

    /// A crash mid-snapshot must not lose rows. Rows inserted during the snapshot arrive
    /// through it or through the slot; duplicates are allowed.
    #[test]
    #[ignore = "requires docker compose"]
    fn postgres_cdc_capture_all_killed_mid_snapshot_resumes_without_loss() {
        backend!("postgres");
        let dir = TestDir::new();
        let compose = Compose::new(STACK);
        let table = unique("cli_scn_snap");
        const SEEDED: i64 = 500_000;
        const DURING: i64 = 1_000;
        sql(
            &compose,
            &format!(
                "CREATE TABLE {table} (id BIGINT PRIMARY KEY, name TEXT); \
                 INSERT INTO {table} SELECT g, 'row-' || g FROM generate_series(1, {SEEDED}) g; \
                 CREATE PUBLICATION {table}_pub FOR TABLE {table}"
            ),
        );
        let source = format!(
            "postgres-cdc://testuser:testpass@localhost:5432/testdb?publication={table}_pub\
             &slot_name={table}_slot&consume=capture_all&cursor_id={table}\
             &checkpoint_store={}",
            file_store(&dir.path().join("checkpoint.json"))
        );

        let first = dir.path().join("first.jsonl");
        // Small pages keep the snapshot slow enough for the kill to land mid-snapshot.
        let mut child = cli()
            .args([
                "copy",
                "--from",
                &source,
                "--to",
                &raw_uri(&first),
                "--drain",
                "--batch-size",
                "100",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start copy");
        // Counts newlines, not parsed rows: parsing the growing file let the snapshot outrun the kill.
        let written = || {
            std::fs::read(&first)
                .map(|bytes| bytes.iter().filter(|&&b| b == b'\n').count())
                .unwrap_or(0)
        };
        let wait_for = |rows: usize, child: &mut Child| {
            let deadline = Instant::now() + Duration::from_secs(120);
            while written() < rows {
                assert!(
                    Instant::now() < deadline,
                    "first run stalled below {rows} rows"
                );
                assert!(
                    child.try_wait().expect("poll copy").is_none(),
                    "the first run finished before it could be killed"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for(1, &mut child);
        // In the background: `docker exec` takes long enough for the snapshot to finish.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sql(
                    &compose,
                    &format!(
                        "INSERT INTO {table} SELECT g, 'during-' || g \
                         FROM generate_series({}, {}) g",
                        SEEDED + 1,
                        SEEDED + DURING
                    ),
                )
            });
            wait_for(SEEDED as usize / 20, &mut child);
            signal(&child, "KILL");
        });
        let _ = child.wait();
        let first_ids = ids(&first);
        assert!(
            (first_ids.len() as i64) < SEEDED,
            "the snapshot finished before the kill; nothing to resume"
        );

        let second = dir.path().join("second.jsonl");
        copy_ok("cdc snapshot kill: resume", &source, &raw_uri(&second), &[]);
        let second_ids = ids(&second);
        query(
            &compose,
            &format!("SELECT pg_drop_replication_slot('{table}_slot')"),
        );

        let union: BTreeSet<i64> = first_ids.iter().chain(&second_ids).copied().collect();
        let missing: Vec<i64> = (1..=SEEDED + DURING)
            .filter(|id| !union.contains(id))
            .collect();
        assert!(
            missing.is_empty(),
            "{} rows missing, first {:?}; first run {}, second run {}",
            missing.len(),
            missing.first(),
            first_ids.len(),
            second_ids.len()
        );
        eprintln!(
            "cdc snapshot kill: first {} rows, second {} rows, {} duplicates",
            first_ids.len(),
            second_ids.len(),
            first_ids.len() + second_ids.len() - union.len()
        );
    }

    /// While only an unpublished table is written, the slot must still confirm the
    /// server's position, so the server can drop old WAL.
    #[test]
    #[ignore = "requires docker compose"]
    fn postgres_cdc_slot_advances_while_published_tables_are_idle() {
        backend!("postgres");
        let dir = TestDir::new();
        let compose = Compose::new(STACK);
        let table = unique("cli_scn_idle");
        sql(
            &compose,
            &format!(
                "CREATE TABLE {table}_a (id BIGINT PRIMARY KEY); \
                 CREATE TABLE {table}_b (id BIGINT PRIMARY KEY, pad TEXT); \
                 CREATE PUBLICATION {table}_pub FOR TABLE {table}_a"
            ),
        );
        let slot = format!("{table}_slot");
        let out = dir.path().join("out.jsonl");
        let run = Headless::start(
            &dir,
            &format!(
                r#"  idle:
    input:
      postgres_cdc:
        url: "{URL}"
        publication: {table}_pub
        slot_name: {slot}
        status_interval_ms: 500
    output:
      file: {{ path: '{}', format: raw }}
"#,
                out.display()
            ),
        );
        let active = format!("SELECT active FROM pg_replication_slots WHERE slot_name = '{slot}'");
        let deadline = Instant::now() + Duration::from_secs(60);
        while query(&compose, &active) != "t" {
            assert!(
                Instant::now() < deadline,
                "slot never became active\n{}",
                run.log_tail()
            );
            std::thread::sleep(Duration::from_millis(200));
        }

        sql(
            &compose,
            &format!(
                "INSERT INTO {table}_b SELECT g, repeat('x', 200) FROM generate_series(1, 200000) g"
            ),
        );
        let written = query(&compose, "SELECT pg_current_wal_lsn()");
        let caught_up = format!(
            "SELECT confirmed_flush_lsn >= '{written}'::pg_lsn FROM pg_replication_slots \
             WHERE slot_name = '{slot}'"
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while query(&compose, &caught_up) != "t" {
            assert!(
                Instant::now() < deadline,
                "slot stuck at {} behind {written} while only {table}_b was written\n{}",
                query(
                    &compose,
                    &format!(
                        "SELECT confirmed_flush_lsn FROM pg_replication_slots WHERE slot_name = '{slot}'"
                    )
                ),
                run.log_tail()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(run.terminate(Duration::from_secs(30)).success());
        query(
            &compose,
            &format!("SELECT pg_drop_replication_slot('{slot}')"),
        );
        assert!(
            complete_rows(&out).is_empty(),
            "nothing of {table}_a changed"
        );
    }

    /// id=1 commits after id=2. The cursor must hold 2 back until 1 commits, not skip 1.
    #[test]
    #[ignore = "requires docker compose"]
    fn postgres_cursor_keeps_a_row_whose_transaction_commits_late() {
        backend!("postgres");
        let dir = TestDir::new();
        let compose = Compose::new(STACK);
        let table = unique("cli_scn_late");
        sql(
            &compose,
            &format!("CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, name TEXT)"),
        );

        let mut slow = psql(&compose)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start slow transaction");
        let mut stdin = slow.stdin.take().expect("psql stdin");
        writeln!(stdin, "BEGIN; INSERT INTO {table}(name) VALUES ('slow');").unwrap();
        stdin.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        // The open insert holds id=1 once the sequence has been called.
        let probe = format!("SELECT is_called FROM {table}_id_seq");
        loop {
            let out = psql(&compose)
                .args(["-tA", "-c", &probe])
                .output()
                .expect("read sequence");
            if String::from_utf8_lossy(&out.stdout).trim() == "t" {
                break;
            }
            assert!(Instant::now() < deadline, "the slow insert never took id=1");
            std::thread::sleep(Duration::from_millis(100));
        }
        sql(
            &compose,
            &format!("INSERT INTO {table}(name) VALUES ('fast')"),
        );

        let checkpoint = dir.path().join("cursor.json");
        let checkpoint_uri: String = url::form_urlencoded::byte_serialize(
            format!("file://{}", checkpoint.display()).as_bytes(),
        )
        .collect();
        let source = format!(
            "{URL}?table={table}&cursor_column=id&cursor_id=late&checkpoint_store={checkpoint_uri}"
        );
        // The drain waits for the open transaction, so it can only end after the COMMIT.
        let first = dir.path().join("first.jsonl");
        let first_log = dir.path().join("first.log");
        let mut first_run = Reap(
            cli()
                .args([
                    "copy",
                    "--from",
                    &source,
                    "--to",
                    &raw_uri(&first),
                    "--drain",
                ])
                .arg("--resume")
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&first_log).expect("create log"))
                .spawn()
                .expect("start first copy"),
        );
        std::thread::sleep(Duration::from_secs(3));
        assert!(
            first_run.0.try_wait().expect("poll copy").is_none(),
            "the first copy ended while id=1 was still open\n{}",
            tail(&first_log)
        );
        assert!(
            complete_rows(&first).is_empty(),
            "id=2 was read past the open id=1: {:?}",
            read_rows(&first)
        );

        writeln!(stdin, "COMMIT;").unwrap();
        drop(stdin);
        assert!(slow.wait().expect("slow transaction").success());
        let status = exit_within(&mut first_run.0, Duration::from_secs(60));
        if status.is_none() {
            let _ = first_run.0.kill();
            let _ = first_run.0.wait();
        }
        let status = status.unwrap_or_else(|| {
            panic!(
                "first copy did not end after the COMMIT\n{}",
                tail(&first_log)
            )
        });
        assert!(
            status.success(),
            "late commit: first failed\n{}",
            tail(&first_log)
        );

        let second = dir.path().join("second.jsonl");
        copy_ok(
            "late commit: second",
            &source,
            &raw_uri(&second),
            &["--resume"],
        );

        let mut ids: Vec<i64> = complete_rows(&first)
            .iter()
            .chain(complete_rows(&second).iter())
            .map(|row| {
                serde_json::from_str::<serde_json::Value>(row).unwrap()["id"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![1, 2],
            "first {:?}, second {:?}",
            read_rows(&first),
            read_rows(&second)
        );
    }
}
