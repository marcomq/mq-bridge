//! `copy` against real brokers and databases, where `cli_copy_test.rs` uses
//! files and in-process fixtures.
//!
//! Every test is `#[ignore]`d, so `cargo test` stays local and offline. The
//! services are the engine's own integration stacks in
//! `tests/integration/docker-compose`, so a stack that is already up serves
//! these too and the run costs only its own time:
//!
//! ```text
//! crates/cli/tests/docker/run_docker_tests.sh          # default set, ~50s cold
//! crates/cli/tests/docker/run_docker_tests.sh all      # all nine
//! ```
//!
//! By hand, the backend name has to filter the test names as well as select the
//! service: `backend!` skips by returning, so an excluded test still reports
//! `ok` and a run against the wrong service looks green.
//!
//! ```text
//! docker compose -f tests/integration/docker-compose/kafka.yml up -d --wait
//! MQB_TEST_BACKEND=kafka cargo test -p mq-bridge-app \
//!     --test cli_copy_docker_test -- --ignored --test-threads=1 kafka
//! ```
//!
//! These cover what the local suite cannot reach: that a seeded topic drains
//! exactly once, that a consumer group or SQL cursor resumes where the last run
//! stopped, that `--batch-size`/`--concurrency` neither drop nor duplicate a row
//! against a live server, and that payloads survive each backend's storage model.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

mod common;
use common::*;

/// The seeded rows the shared `amount >= 500` filter must keep.
fn above_500(rows: &[String]) -> Vec<String> {
    let kept: Vec<String> = rows
        .iter()
        .filter(|row| {
            let value: serde_json::Value = serde_json::from_str(row).expect("seeded row is JSON");
            value["amount"].as_i64().expect("amount is a number") >= 500
        })
        .cloned()
        .collect();
    assert!(
        !kept.is_empty() && kept.len() < rows.len(),
        "the filter must keep some rows and drop others to prove anything"
    );
    kept
}

// --------------------------------------------------------- the shared matrix

/// The three things every store-and-forward backend must get right, against one
/// freshly named topic/stream/collection: a byte-exact round trip, a `--filter`
/// over what the backend returned, and an awkward `--batch-size`/`--concurrency`
/// pair that still moves each row exactly once.
///
/// Phases 2 and 3 need the same rows again, and backends offer that in one of
/// two ways — see [`Replay`].
fn run_backend_matrix(
    backend: &str,
    rows: usize,
    sink: &str,
    source: &dyn Fn(&str) -> String,
    replay: Replay,
) {
    let dir = TestDir::new();
    let seeded = numbered_rows(rows);
    let input = seed_rows(&dir, "input.jsonl", &seeded);

    let seed = |case: &str| {
        copy_ok(
            &format!("{backend}: {case}"),
            &raw_uri(&input),
            sink,
            &["--batch-size", "64"],
        );
    };
    let phase = |case: &str, options: &[&str], expected: &[String]| {
        let out = dir.path().join(format!("{case}.jsonl"));
        copy_ok(
            &format!("{backend}: {case}"),
            &source(case),
            &raw_uri(&out),
            options,
        );
        assert_rows_eq(
            &sorted(&read_rows(&out)),
            &sorted(expected),
            &format!("{backend}: {case}"),
        );
    };
    let reseed = |case: &str| {
        if matches!(replay, Replay::Reseed) {
            seed(case);
        }
    };

    seed("seed");
    phase("roundtrip", &[], &seeded);
    reseed("re-seed for the filtered read");
    phase(
        "filtered",
        &["--filter", "amount >= 500"],
        &above_500(&seeded),
    );
    reseed("re-seed for the batched read");
    phase(
        "batched",
        &["--batch-size", "7", "--concurrency", "3"],
        &seeded,
    );
}

/// How a backend gives the matrix the same rows a second time.
#[derive(Clone, Copy)]
enum Replay {
    /// The messages are still stored and a fresh consumer group re-reads them
    /// from the start (see [`per_phase_source`]).
    Group,
    /// The previous phase's read cannot be repeated, so the phase writes the
    /// rows again (see [`fixed_source`]). Two different causes: AMQP hands each
    /// message to one reader and drops it, while NATS keeps its messages but
    /// reads them through a durable consumer that resumes at its ack floor.
    Reseed,
}

/// A source whose consumer group is unique per phase, so each phase reads the
/// whole backlog instead of resuming after the one before it.
fn per_phase_source(base: &str, group_param: &str, stem: &str) -> impl Fn(&str) -> String + use<> {
    let (base, group_param, stem) = (base.to_string(), group_param.to_string(), stem.to_string());
    move |phase: &str| format!("{base}&{group_param}={stem}_{phase}")
}

/// A source that ignores the phase, for reads that always start from the beginning.
fn fixed_source(uri: &str) -> impl Fn(&str) -> String + use<> {
    let uri = uri.to_string();
    move |_phase: &str| uri.clone()
}

// ============================================================== SQL backends

#[cfg(any(feature = "full", feature = "sqlx"))]
mod sql {
    use super::*;

    pub const POSTGRES: &str = "postgres://testuser:testpass@localhost:5432/testdb";
    pub const MYSQL: &str = "mysql://testuser:testpass@localhost:3306/testdb";
    pub const MARIADB: &str = "mysql://testuser:testpass@localhost:3307/testdb";

    /// Decodes the base16 a `BYTEA`/`BLOB` column becomes on the way out — there
    /// is no JSON scalar for bytes, so asserting on it pins that encoding too.
    pub fn unhex(hex: &str) -> String {
        assert!(
            hex.len().is_multiple_of(2),
            "base16 has an even length, got {hex:?}"
        );
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("payload is base16"))
            .collect();
        String::from_utf8(bytes).expect("payload is UTF-8")
    }

    /// Reads a table back through the CLI's own cursor source, as `(id, payload)`.
    fn read_back(dir: &TestDir, name: &str, source: &str, options: &[&str]) -> Vec<(i64, String)> {
        let out = dir.path().join(name);
        copy_ok("sql read-back", source, &raw_uri(&out), options);
        read_rows(&out)
            .iter()
            .map(|line| {
                let row: serde_json::Value =
                    serde_json::from_str(line).unwrap_or_else(|e| panic!("row {line:?}: {e}"));
                let id = row["id"].as_i64().expect("auto-created table has an id");
                (
                    id,
                    unhex(row["payload"].as_str().expect("payload is base16")),
                )
            })
            .collect()
    }

    /// A bulk insert into a table the copy creates itself, then a cursor read
    /// back that has to reproduce every payload under a distinct key.
    pub fn round_trip(flavour: &str, base: &str) {
        let dir = TestDir::new();
        let table = unique("cli_rt");
        let seeded = numbered_rows(120);
        let input = seed_rows(&dir, "input.jsonl", &seeded);

        let sink = format!("{base}?table={table}&auto_create_table=true");
        copy_ok(
            &format!("{flavour}: insert"),
            &raw_uri(&input),
            &sink,
            &["--batch-size", "32"],
        );

        let source = format!("{base}?table={table}&cursor_column=id");
        let back = read_back(&dir, "out.jsonl", &source, &[]);

        let payloads: Vec<String> = back.iter().map(|(_, p)| p.clone()).collect();
        assert_rows_eq(
            &sorted(&payloads),
            &sorted(&seeded),
            &format!("{flavour}: round trip"),
        );

        let ids: std::collections::BTreeSet<i64> = back.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids.len(),
            back.len(),
            "{flavour}: the auto-created key repeated itself"
        );
    }

    /// A resumed cursor copy must neither re-emit what it moved nor skip what
    /// arrived in between.
    pub fn cursor_resume(flavour: &str, base: &str) {
        let dir = TestDir::new();
        let table = unique("cli_resume");
        let sink = format!("{base}?table={table}&auto_create_table=true");
        let checkpoint = dir.path().join("cursor.json");
        // `cursor_id` names the checkpoint and the file store carries it between
        // the two CLI processes; without it the second run starts over.
        let source = format!(
            "{base}?table={table}&cursor_column=id&cursor_id=cli_resume&checkpoint_store={}",
            nested(&format!("file://{}", checkpoint.display()))
        );

        let first = numbered_rows(50);
        copy_ok(
            &format!("{flavour}: seed first"),
            &raw_uri(seed_rows(&dir, "first.jsonl", &first)),
            &sink,
            &[],
        );
        let run_one = read_back(&dir, "run1.jsonl", &source, &["--resume"]);
        assert_eq!(
            run_one.len(),
            first.len(),
            "{flavour}: the first resumable run moved {} of {} rows",
            run_one.len(),
            first.len()
        );

        // These arrive only after the first run committed its cursor.
        let second: Vec<String> = (50..80).map(row).collect();
        copy_ok(
            &format!("{flavour}: seed second"),
            &raw_uri(seed_rows(&dir, "second.jsonl", &second)),
            &sink,
            &[],
        );

        let run_two = read_back(&dir, "run2.jsonl", &source, &["--resume"]);
        let payloads: Vec<String> = run_two.iter().map(|(_, p)| p.clone()).collect();
        assert_rows_eq(
            &sorted(&payloads),
            &sorted(&second),
            &format!("{flavour}: the resumed run"),
        );
    }
}

/// A nested endpoint URI, escaped to travel as a query value.
#[cfg(any(feature = "full", feature = "sqlx"))]
fn nested(uri: &str) -> String {
    url::form_urlencoded::byte_serialize(uri.as_bytes()).collect()
}

#[cfg(any(feature = "full", feature = "sqlx"))]
#[test]
#[ignore = "requires docker compose"]
fn postgres_round_trips_every_row_through_a_table_the_copy_created() {
    backend!("postgres");
    sql::round_trip("postgres", sql::POSTGRES);
}

#[cfg(any(feature = "full", feature = "sqlx"))]
#[test]
#[ignore = "requires docker compose"]
fn postgres_resume_moves_each_row_exactly_once_across_runs() {
    backend!("postgres");
    sql::cursor_resume("postgres", sql::POSTGRES);
}

#[cfg(any(feature = "full", feature = "sqlx"))]
#[test]
#[ignore = "requires docker compose"]
fn mysql_round_trips_every_row_through_a_table_the_copy_created() {
    backend!("mysql");
    sql::round_trip("mysql", sql::MYSQL);
}

#[cfg(any(feature = "full", feature = "sqlx"))]
#[test]
#[ignore = "requires docker compose"]
fn mysql_resume_moves_each_row_exactly_once_across_runs() {
    backend!("mysql");
    sql::cursor_resume("mysql", sql::MYSQL);
}

/// MariaDB shares the endpoint with MySQL, so this is a wire-compatibility
/// check rather than a second copy of the MySQL test.
#[cfg(any(feature = "full", feature = "sqlx"))]
#[test]
#[ignore = "requires docker compose"]
fn mariadb_round_trips_every_row_through_a_table_the_copy_created() {
    backend!("mariadb");
    sql::round_trip("mariadb", sql::MARIADB);
}

// ==================================================================== Kafka

#[cfg(any(feature = "full", feature = "kafka"))]
#[test]
#[ignore = "requires docker compose"]
fn kafka_round_trips_every_row_and_filters_and_batches_it() {
    backend!("kafka");
    let topic = unique("cli_kafka");
    let sink = format!("kafka://localhost:9092?topic={topic}");
    // A fresh group per phase: with a `group_id` the consumer starts at the
    // earliest offset, so reusing one group would leave later phases nothing.
    let source = per_phase_source(&sink, "group_id", &format!("g_{topic}"));
    run_backend_matrix("kafka", 120, &sink, &source, Replay::Group);
}

/// The broker-side counterpart of the SQL cursor test: the group's committed
/// offsets are what the second run resumes from.
#[cfg(any(feature = "full", feature = "kafka"))]
#[test]
#[ignore = "requires docker compose"]
fn kafka_consumer_group_resumes_where_the_previous_run_stopped() {
    backend!("kafka");
    let dir = TestDir::new();
    let topic = unique("cli_kafka_resume");
    let sink = format!("kafka://localhost:9092?topic={topic}");
    let source = format!("{sink}&group_id=g_{topic}");

    let first = numbered_rows(40);
    copy_ok(
        "kafka resume: seed first",
        &raw_uri(seed_rows(&dir, "first.jsonl", &first)),
        &sink,
        &[],
    );
    let run_one = dir.path().join("run1.jsonl");
    copy_ok("kafka resume: first run", &source, &raw_uri(&run_one), &[]);
    assert_rows_eq(
        &sorted(&read_rows(&run_one)),
        &sorted(&first),
        "kafka resume: the first run",
    );

    let second: Vec<String> = (100..130).map(row).collect();
    copy_ok(
        "kafka resume: seed second",
        &raw_uri(seed_rows(&dir, "second.jsonl", &second)),
        &sink,
        &[],
    );
    let run_two = dir.path().join("run2.jsonl");
    copy_ok("kafka resume: second run", &source, &raw_uri(&run_two), &[]);
    assert_rows_eq(
        &sorted(&read_rows(&run_two)),
        &sorted(&second),
        "kafka resume: the second run saw only what arrived after the first",
    );
}

// ===================================================================== NATS

#[cfg(any(feature = "full", feature = "nats"))]
#[test]
#[ignore = "requires docker compose"]
fn nats_jetstream_round_trips_every_row_and_filters_and_batches_it() {
    backend!("nats");
    let stream = unique("CLI_NATS");
    // The subject sits under the stream name deliberately: a JetStream publisher
    // given a wildcard-free subject creates the stream with `<stream>.>` as its
    // only subject, so a subject outside that prefix would not be captured.
    let subject = format!("{stream}.data");
    let sink = format!("nats://localhost:4222?subject={subject}&stream={stream}");
    // The durable consumer's name is derived from stream+subject, so all three
    // phases share it and each resumes at the previous phase's ack floor — the
    // stream still holds every message (retention is Limits), but this consumer
    // will not redeliver them. Hence `Reseed`, and hence no `deliver_policy`:
    // it only applies when the durable is created, so it would be a no-op here.
    // Anything that changed the durable's name would make phases 2 and 3 read
    // the whole accumulated backlog instead.
    run_backend_matrix("nats", 120, &sink, &fixed_source(&sink), Replay::Reseed);
}

// ================================================================== MongoDB

#[cfg(any(feature = "full", feature = "mongodb"))]
const MONGO: &str = "mongodb://localhost:27017?database=testdb";

#[cfg(any(feature = "full", feature = "mongodb"))]
#[test]
#[ignore = "requires docker compose"]
fn mongodb_round_trips_every_document_and_filters_and_batches_it() {
    backend!("mongodb");
    let collection = unique("cli_mongo");
    let sink = format!("{MONGO}&collection={collection}&format=raw&id_field=id");
    // `snapshot` reads the existing documents and ends, which is what `--drain`
    // needs. The default `capture_all` tails a change stream, and that requires
    // a replica set the compose file does not run.
    let source = format!("{MONGO}&collection={collection}&format=raw&consume=snapshot");

    let dir = TestDir::new();
    let seeded = numbered_rows(120);
    copy_ok(
        "mongodb: seed",
        &raw_uri(seed_rows(&dir, "input.jsonl", &seeded)),
        &sink,
        &["--batch-size", "64"],
    );

    let out = dir.path().join("out.jsonl");
    copy_ok("mongodb: round trip", &source, &raw_uri(&out), &[]);
    assert_rows_eq(
        &sorted(&strip_mongo_ids(&read_rows(&out))),
        &sorted(&seeded),
        "mongodb: round trip",
    );

    let filtered = dir.path().join("filtered.jsonl");
    copy_ok(
        "mongodb: filtered read",
        &source,
        &raw_uri(&filtered),
        &["--filter", "amount >= 500", "--batch-size", "7"],
    );
    assert_rows_eq(
        &sorted(&strip_mongo_ids(&read_rows(&filtered))),
        &sorted(&above_500(&seeded)),
        "mongodb: filtered read",
    );
}

/// `format=raw` stores the payload as the document, so a read back carries the
/// `_id` Mongo assigned; everything else must match what was sent.
#[cfg(any(feature = "full", feature = "mongodb"))]
fn strip_mongo_ids(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|line| {
            let mut doc: BTreeMap<String, serde_json::Value> =
                serde_json::from_str(line).unwrap_or_else(|e| panic!("document {line:?}: {e}"));
            doc.remove("_id");
            // Rebuilt in the seeded rows' shape, so the comparison is on content
            // rather than key order or spacing.
            format!(
                r#"{{"id":{},"name":{},"amount":{}}}"#,
                doc["id"], doc["name"], doc["amount"]
            )
        })
        .collect()
}

/// `id_field` keys the document by the row's own id, so a re-run upserts instead
/// of storing everything twice — the idempotency an ETL re-run depends on.
#[cfg(any(feature = "full", feature = "mongodb"))]
#[test]
#[ignore = "requires docker compose"]
fn mongodb_id_field_makes_a_repeated_copy_idempotent() {
    backend!("mongodb");
    let dir = TestDir::new();
    let collection = unique("cli_mongo_idem");
    let sink = format!("{MONGO}&collection={collection}&format=raw&id_field=id");
    let source = format!("{MONGO}&collection={collection}&format=raw&consume=snapshot");
    let seeded = numbered_rows(60);
    let input = seed_rows(&dir, "input.jsonl", &seeded);

    for run in 1..=2 {
        copy_ok(
            &format!("mongodb idempotency: run {run}"),
            &raw_uri(&input),
            &sink,
            &[],
        );
    }

    let out = dir.path().join("out.jsonl");
    copy_ok(
        "mongodb idempotency: read back",
        &source,
        &raw_uri(&out),
        &[],
    );
    assert_rows_eq(
        &sorted(&strip_mongo_ids(&read_rows(&out))),
        &sorted(&seeded),
        "mongodb: copying the same rows twice stored them twice",
    );
}

// ============================================================ Redis Streams

#[cfg(any(feature = "full", feature = "redis-streams"))]
#[test]
#[ignore = "requires docker compose"]
fn redis_streams_round_trips_every_row_and_filters_and_batches_it() {
    backend!("redis");
    let stream = unique("cli_redis");
    let sink = format!("redis://localhost:6379?stream={stream}");
    // `read_from_start` makes a new group begin at the head of the stream rather
    // than its tail, so every phase replays what was seeded.
    let base = format!("{sink}&read_from_start=true");
    let source = per_phase_source(&base, "group", &format!("g_{stream}"));
    run_backend_matrix("redis", 120, &sink, &source, Replay::Group);
}

// ======================================================== AMQP (RabbitMQ)

/// A queue read is destructive, so each phase re-seeds rather than replaying.
#[cfg(any(feature = "full", feature = "amqp"))]
#[test]
#[ignore = "requires docker compose"]
fn amqp_round_trips_every_row_and_filters_and_batches_it() {
    backend!("amqp");
    let queue = unique("cli_amqp");
    let uri = format!("amqp://guest:guest@localhost:5672?queue={queue}");
    run_backend_matrix("amqp", 120, &uri, &fixed_source(&uri), Replay::Reseed);
}

// ===================================================================== MQTT

/// MQTT keeps nothing for a topic nobody subscribes to, so this is the one
/// backend that cannot be seeded first: the reader has to be running before the
/// writer publishes.
#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
#[test]
#[ignore = "requires docker compose"]
fn mqtt_delivers_to_a_subscriber_that_was_already_running() {
    backend!("mqtt");
    let dir = TestDir::new();
    let topic = unique("cli_mqtt");
    let out = dir.path().join("out.jsonl");
    let base = format!("mqtt://localhost:1883?topic={topic}&qos=1");
    let source = format!("{base}&client_id={}", unique("sub"));
    let sink = format!("{base}&client_id={}", unique("pub"));

    let _reader = BackgroundCopy(
        cli()
            .args(["copy", "--from", &source, "--to", &raw_uri(&out)])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start background MQTT reader"),
    );

    // The broker only routes to an established subscription, and the reader's
    // output is discarded so there is no readiness line to synchronise on.
    // Republishing is safe -- the assertion below is on the distinct set, and
    // QoS 1 already permits duplicates -- so retry until it lands rather than
    // sleeping long enough to be sure.
    let seeded = numbered_rows(40);
    let input = raw_uri(seed_rows(&dir, "input.jsonl", &seeded));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        copy_ok("mqtt: publish", &input, &sink, &[]);
        let settle = Instant::now() + Duration::from_millis(500);
        while Instant::now() < settle && distinct(&read_rows(&out)).len() < seeded.len() {
            std::thread::sleep(Duration::from_millis(25));
        }
        if distinct(&read_rows(&out)).len() >= seeded.len() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the MQTT subscriber never received the published rows"
        );
    }

    // QoS 1 is at-least-once, so a redelivery is protocol-legal and the count is
    // not fixed. What must hold is that every row arrived and nothing else did.
    assert_rows_eq(
        &distinct(&read_rows(&out)),
        &sorted(&seeded),
        "mqtt: what the subscriber received",
    );
}

/// Kills the spawned copy on drop, so a failed assertion or a deadline loop
/// running out cannot leave a background reader running.
#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
struct BackgroundCopy(std::process::Child);

#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
impl Drop for BackgroundCopy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
fn distinct(rows: &[String]) -> Vec<String> {
    let set: std::collections::BTreeSet<&String> = rows.iter().collect();
    set.into_iter().cloned().collect()
}

// ====================================================================== TLS

/// A broker started for one test with a certificate made for that run, removed
/// on drop. The shared stacks have no TLS listener, and adding one would make
/// every other user of them generate certificates first.
#[cfg(unix)]
struct TlsContainer {
    name: String,
    /// The certificate clients have to trust; it is its own CA.
    ca_file: PathBuf,
}

#[cfg(unix)]
impl TlsContainer {
    /// Mounts a directory at `/tls` and waits for `ready` in the container's log. It holds
    /// `server.pem` and `server.key`, a client certificate (`client.pem`, `client.key`, both in
    /// `client-with-key.pem`) with the CA that signed it (`client-ca.pem`), and `files`.
    fn start(
        dir: &TestDir,
        name: &str,
        port: u16,
        files: &[(&str, &str)],
        image_and_command: &[&str],
        ready: &str,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let mount = dir.path().join("tls");
        std::fs::create_dir(&mount).expect("create the tls directory");
        let generated =
            rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()])
                .expect("generate a certificate");
        let ca_file = mount.join("server.pem");
        std::fs::write(&ca_file, generated.cert.pem()).expect("write certificate");
        std::fs::write(
            mount.join("server.key"),
            generated.signing_key.serialize_pem(),
        )
        .expect("write key");
        let (client_ca, client_pem, client_key) = signed_client_certificate();
        let client_with_key = format!("{client_key}{client_pem}");
        let client_files = [
            ("client-ca.pem", client_ca.as_str()),
            ("client.pem", &client_pem),
            ("client.key", &client_key),
            ("client-with-key.pem", &client_with_key),
        ];
        for (file, body) in client_files.iter().chain(files) {
            std::fs::write(mount.join(file), body).expect("write broker file");
        }
        // The broker runs as its own user inside the container.
        for path in [dir.path(), mount.as_path()] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("open the tls directory");
        }

        let _ = Command::new("docker").args(["rm", "-f", name]).output();
        let container = Self {
            name: name.to_string(),
            ca_file,
        };
        let started = Command::new("docker")
            .args(["run", "-d", "--name", name])
            .args(["-p", &format!("127.0.0.1:{port}:{port}")])
            .args(["-v", &format!("{}:/tls:ro", mount.display())])
            .args(image_and_command)
            .output()
            .expect("run docker");
        assert!(
            started.status.success(),
            "could not start {name}: {}",
            String::from_utf8_lossy(&started.stderr)
        );

        let deadline = Instant::now() + Duration::from_secs(120);
        while !container.logs().contains(ready) {
            assert!(
                Instant::now() < deadline,
                "{name} never logged {ready:?}: {}",
                container.logs()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        container
    }

    fn logs(&self) -> String {
        let output = Command::new("docker")
            .args(["logs", &self.name])
            .output()
            .expect("read container logs");
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// The `tls={...}` URI parameter that trusts this broker.
    fn trusting(&self) -> String {
        format!(r#"tls={{"ca_file":"{}"}}"#, self.ca_file.display())
    }

    /// The path of a file in the `/tls` directory, as the client sees it.
    fn file(&self, name: &str) -> String {
        self.ca_file.with_file_name(name).display().to_string()
    }

    /// The client certificate as the fields of a `tls` block.
    fn client_certificate(&self) -> Vec<(&'static str, String)> {
        vec![
            ("cert_file", self.file("client.pem")),
            ("key_file", self.file("client.key")),
        ]
    }
}

#[cfg(unix)]
impl Drop for TlsContainer {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.name])
            .output();
    }
}

/// Whether a draining copy ended successfully within `limit`. A copy that is
/// still retrying its connection by then is stopped and counts as not delivered.
#[cfg(unix)]
fn copy_succeeds_within(from: &str, to: &str, limit: Duration) -> bool {
    let mut child = cli()
        .args(["copy", "--from", from, "--to", to, "--drain"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start CLI copy");
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("poll CLI copy") {
            return status.success();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An `mqtts://` URL has to mean TLS with a verified broker: a plain client and a
/// client without the broker's CA must both be unable to publish.
#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
#[test]
#[ignore = "requires docker"]
fn mqtt_tls_delivers_only_from_clients_that_trust_the_broker() {
    backend!("mqtt");
    let dir = TestDir::new();
    let broker = TlsContainer::start(
        &dir,
        "mqb-cli-mqtt-tls",
        8883,
        &[(
            "mosquitto.conf",
            "listener 8883\nallow_anonymous true\ncertfile /tls/server.pem\nkeyfile /tls/server.key\n",
        )],
        &[
            "eclipse-mosquitto:2.0.22",
            "mosquitto",
            "-c",
            "/tls/mosquitto.conf",
        ],
        "running",
    );

    let url = "mqtts://localhost:8883";
    let trusted = format!("{url}?{}", broker.trusting());
    let refused = [
        ("a client without TLS", "mqtt://localhost:8883?".to_string()),
        ("a client that cannot verify the broker", format!("{url}?")),
    ];
    assert_mqtt_delivers_only_from("mqtt tls", &dir, &broker, &refused, &trusted);
}

/// An `mqtts://` URL is enough to turn TLS on, so the client certificate has to be presented
/// without `tls.required` too.
#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
#[test]
#[ignore = "requires docker"]
fn mqtt_tls_takes_only_clients_with_a_known_certificate() {
    backend!("mqtt");
    let dir = TestDir::new();
    let broker = TlsContainer::start(
        &dir,
        "mqb-cli-mqtt-mtls",
        8884,
        &[(
            "mosquitto.conf",
            "listener 8884\nallow_anonymous true\ncertfile /tls/server.pem\nkeyfile /tls/server.key\n\
             cafile /tls/client-ca.pem\nrequire_certificate true\n",
        )],
        &[
            "eclipse-mosquitto:2.0.22",
            "mosquitto",
            "-c",
            "/tls/mosquitto.conf",
        ],
        "running",
    );

    let url = "mqtts://localhost:8884";
    let ca = broker.ca_file.display();
    let certificate = format!(
        r#""cert_file":"{}","key_file":"{}""#,
        broker.file("client.pem"),
        broker.file("client.key")
    );
    let refused = [
        ("a client without TLS", "mqtt://localhost:8884?".to_string()),
        (
            "a client that cannot verify the broker",
            format!("{url}?tls={{{certificate}}}"),
        ),
        (
            "a client without a certificate",
            format!("{url}?{}", broker.trusting()),
        ),
    ];
    let known = format!(r#"{url}?tls={{"ca_file":"{ca}",{certificate}}}"#);
    assert_mqtt_delivers_only_from("mqtt mutual tls", &dir, &broker, &refused, &known);
}

/// None of the `refused` clients `(who, uri)` can publish; what `trusted` publishes arrives.
#[cfg(all(unix, any(feature = "full", feature = "mqtt")))]
fn assert_mqtt_delivers_only_from(
    case: &str,
    dir: &TestDir,
    broker: &TlsContainer,
    refused: &[(&str, String)],
    trusted: &str,
) {
    let query = format!("topic={}&qos=1", unique("cli_mqtt_tls"));
    let out = dir.path().join("out.jsonl");
    let source = format!("{trusted}&{query}&client_id={}", unique("sub"));
    let client = |base: &str| format!("{base}&{query}&client_id={}", unique("pub"));

    let _reader = BackgroundCopy(
        cli()
            .args(["copy", "--from", &source, "--to", &raw_uri(&out)])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start background MQTT reader"),
    );

    let seeded = numbered_rows(40);
    let input = raw_uri(seed_rows(dir, "input.jsonl", &seeded));
    let refused: Vec<(&str, String)> = refused
        .iter()
        .map(|(who, uri)| (*who, client(uri)))
        .collect();
    assert_refused(case, &input, &refused);

    // As in the plain test: republish until the subscription is established.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        copy_ok(&format!("{case}: publish"), &input, &client(trusted), &[]);
        let settle = Instant::now() + Duration::from_millis(500);
        while Instant::now() < settle && distinct(&read_rows(&out)).len() < seeded.len() {
            std::thread::sleep(Duration::from_millis(25));
        }
        if distinct(&read_rows(&out)).len() >= seeded.len() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{case}: the subscriber never received the rows: {}",
            broker.logs()
        );
    }
    assert_rows_eq(
        &distinct(&read_rows(&out)),
        &sorted(&seeded),
        &format!("{case}: what the subscriber received"),
    );
}

/// Seeds through `trusted` and drains it again, after showing that neither
/// `plain` nor `untrusting` can write to the same broker.
#[cfg(unix)]
fn assert_only_trusting_tls_clients_get_through(
    case: &str,
    dir: &TestDir,
    plain: &str,
    untrusting: &str,
    trusted: &str,
) {
    let seeded = numbered_rows(40);
    let input = raw_uri(seed_rows(dir, "input.jsonl", &seeded));
    let limit = Duration::from_secs(15);
    assert!(
        !copy_succeeds_within(&input, plain, limit),
        "{case}: a client without TLS wrote to a TLS listener"
    );
    assert!(
        !copy_succeeds_within(&input, untrusting, limit),
        "{case}: a client wrote to a broker whose certificate it cannot verify"
    );

    copy_ok(&format!("{case}: seed"), &input, trusted, &[]);
    let out = dir.path().join("out.jsonl");
    copy_ok(&format!("{case}: drain"), trusted, &raw_uri(&out), &[]);
    assert_rows_eq(
        &sorted(&read_rows(&out)),
        &sorted(&seeded),
        &format!("{case}: only the trusted client's rows are there"),
    );
}

/// `uri` with a `tls` block that has `required` set and `fields`.
#[cfg(unix)]
fn with_tls_block(uri: &str, fields: &[(&'static str, String)]) -> String {
    let mut tls = serde_json::json!({ "required": true });
    for (name, value) in fields {
        tls[*name] = value.clone().into();
    }
    format!("{uri}&tls={tls}")
}

/// Every one of `(who, uri)` fails to write to a server that refuses it.
#[cfg(unix)]
fn assert_refused(case: &str, input: &str, clients: &[(&str, String)]) {
    // Each is one more process waiting for its limit, so they wait together.
    std::thread::scope(|scope| {
        for (who, uri) in clients {
            scope.spawn(move || {
                assert!(
                    !copy_succeeds_within(input, uri, Duration::from_secs(15)),
                    "{case}: {who} got through"
                );
            });
        }
    });
}

/// Against a server that wants a client certificate: `sink` works with the CA and
/// `certificate`, and with neither of them missing. `source` then reads the rows back.
#[cfg(unix)]
fn assert_mutual_tls(
    case: &str,
    server: &TlsContainer,
    dir: &TestDir,
    plain: &str,
    sink: &str,
    source: &str,
    certificate: Vec<(&'static str, String)>,
) {
    let seeded = numbered_rows(40);
    let input = raw_uri(seed_rows(dir, "input.jsonl", &seeded));
    let ca = vec![("ca_file", server.ca_file.display().to_string())];
    let known = [ca.clone(), certificate.clone()].concat();
    assert_refused(
        case,
        &input,
        &[
            ("a client without TLS", plain.to_string()),
            (
                "a client that cannot verify the server",
                with_tls_block(sink, &certificate),
            ),
            ("a client without a certificate", with_tls_block(sink, &ca)),
        ],
    );

    copy_ok(
        &format!("{case}: write"),
        &input,
        &with_tls_block(sink, &known),
        &[],
    );
    let out = dir.path().join("out.jsonl");
    copy_ok(
        &format!("{case}: read back"),
        &with_tls_block(source, &known),
        &raw_uri(&out),
        &[],
    );
    assert_eq!(
        read_rows(&out).len(),
        seeded.len(),
        "{case}: only the known client's rows are there"
    );
}

/// The client certificate is checked on both sides of the route: a produce and a group read.
#[cfg(all(unix, any(feature = "full", feature = "kafka")))]
#[test]
#[ignore = "requires docker"]
fn kafka_tls_takes_only_clients_with_a_known_certificate() {
    backend!("kafka");
    let dir = TestDir::new();
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-kafka-mtls",
        9094,
        &[],
        // The image wants JKS files for a listener named SSL, so this one has another name.
        &[
            "-e",
            "KAFKA_NODE_ID=1",
            "-e",
            "KAFKA_PROCESS_ROLES=broker,controller",
            "-e",
            "KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093",
            "-e",
            "KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER",
            "-e",
            "CLUSTER_ID=ci-cluster-id-for-mq-bridge-12345",
            "-e",
            "KAFKA_LISTENERS=INNER://:9092,CONTROLLER://:9093,SECURE://:9094",
            "-e",
            "KAFKA_ADVERTISED_LISTENERS=INNER://localhost:9092,SECURE://localhost:9094",
            "-e",
            "KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=INNER:PLAINTEXT,CONTROLLER:PLAINTEXT,SECURE:SSL",
            "-e",
            "KAFKA_INTER_BROKER_LISTENER_NAME=INNER",
            "-e",
            "KAFKA_SSL_KEYSTORE_TYPE=PEM",
            "-e",
            "KAFKA_SSL_KEYSTORE_LOCATION=/tmp/server-with-key.pem",
            "-e",
            "KAFKA_SSL_TRUSTSTORE_TYPE=PEM",
            "-e",
            "KAFKA_SSL_TRUSTSTORE_LOCATION=/tls/client-ca.pem",
            "-e",
            "KAFKA_SSL_CLIENT_AUTH=required",
            "-e",
            "KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1",
            "-e",
            "KAFKA_TRANSACTION_STATE_LOG_MIN_ISR=1",
            "-e",
            "KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1",
            "-e",
            "KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS=0",
            "confluentinc/cp-kafka:7.9.5",
            "sh",
            "-c",
            "cat /tls/server.key /tls/server.pem > /tmp/server-with-key.pem \
             && exec /etc/confluent/docker/run",
        ],
        "Kafka Server started",
    );

    let topic = unique("cli_kafka_mtls");
    let sink = format!("kafka://localhost:9094?topic={topic}");
    assert_mutual_tls(
        "kafka mutual tls",
        &server,
        &dir,
        &sink,
        &sink,
        &format!("{sink}&group_id=g_{topic}"),
        server.client_certificate(),
    );
}

/// The driver takes one file, so `cert_file` holds the certificate and its key.
#[cfg(all(unix, any(feature = "full", feature = "mongodb")))]
#[test]
#[ignore = "requires docker"]
fn mongodb_tls_takes_only_clients_with_a_known_certificate() {
    backend!("mongodb");
    let dir = TestDir::new();
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-mongodb-mtls",
        27018,
        &[],
        &[
            "mongo:8.2",
            "sh",
            "-c",
            "cat /tls/server.key /tls/server.pem > /tmp/server-with-key.pem \
             && exec docker-entrypoint.sh mongod --port 27018 --bind_ip_all --tlsMode requireTLS \
             --tlsCertificateKeyFile /tmp/server-with-key.pem --tlsCAFile /tls/client-ca.pem",
        ],
        "Waiting for connections",
    );

    let sink = format!(
        "mongodb://localhost:27018?database=testdb&collection={}&format=raw",
        unique("cli_mongo_mtls")
    );
    assert_mutual_tls(
        "mongodb mutual tls",
        &server,
        &dir,
        &sink,
        &sink,
        &format!("{sink}&consume=snapshot"),
        vec![("cert_file", server.file("client-with-key.pem"))],
    );
}

/// MySQL and MariaDB: the server takes TLS only, and the user needs a client certificate.
#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
fn mysql_mutual_tls(case: &str, name: &str, port: u16, image: &str, client: &str) {
    let dir = TestDir::new();
    let server = TlsContainer::start(
        &dir,
        name,
        port,
        &[],
        &[
            "-e",
            "MYSQL_ROOT_PASSWORD=rootpass",
            "-e",
            "MYSQL_DATABASE=testdb",
            "-e",
            "MYSQL_USER=testuser",
            "-e",
            "MYSQL_PASSWORD=testpass",
            image,
            &format!("--port={port}"),
            "--ssl-ca=/tls/client-ca.pem",
            "--ssl-cert=/tls/server.pem",
            "--ssl-key=/tls/server.key",
            "--require-secure-transport=ON",
        ],
        // The server of the init phase has no port.
        &format!("port: {port}"),
    );
    let altered = Command::new("docker")
        .args(["exec", name, client, "-uroot", "-prootpass", "-e"])
        .arg("ALTER USER 'testuser'@'%' REQUIRE X509")
        .output()
        .expect("run the SQL client");
    assert!(
        altered.status.success(),
        "{case}: {}",
        String::from_utf8_lossy(&altered.stderr)
    );

    let table = unique("cli_mtls");
    let base = format!("mysql://testuser:testpass@localhost:{port}/testdb?table={table}");
    let sink = format!("{base}&auto_create_table=true");
    assert_mutual_tls(
        case,
        &server,
        &dir,
        &format!("{sink}&ssl-mode=DISABLED"),
        &sink,
        &format!("{base}&cursor_column=id"),
        server.client_certificate(),
    );
}

#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
#[test]
#[ignore = "requires docker"]
fn mysql_tls_takes_only_clients_with_a_known_certificate() {
    backend!("mysql");
    mysql_mutual_tls(
        "mysql mutual tls",
        "mqb-cli-mysql-mtls",
        3316,
        "mysql:8.4",
        "mysql",
    );
}

#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
#[test]
#[ignore = "requires docker"]
fn mariadb_tls_takes_only_clients_with_a_known_certificate() {
    backend!("mariadb");
    mysql_mutual_tls(
        "mariadb mutual tls",
        "mqb-cli-mariadb-mtls",
        3317,
        "mariadb:11",
        "mariadb",
    );
}

#[cfg(all(unix, any(feature = "full", feature = "nats")))]
#[test]
#[ignore = "requires docker"]
fn nats_tls_takes_only_clients_with_a_known_certificate() {
    backend!("nats");
    let dir = TestDir::new();
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-nats-mtls",
        4224,
        &[],
        &[
            "nats:2.12.2-alpine3.22",
            "-js",
            "-p",
            "4224",
            "--tlsverify",
            "--tlscert=/tls/server.pem",
            "--tlskey=/tls/server.key",
            "--tlscacert=/tls/client-ca.pem",
        ],
        "Server is ready",
    );

    let stream = unique("CLI_NATS_MTLS");
    let uri = format!("nats://localhost:4224?subject={stream}.data&stream={stream}");
    assert_mutual_tls(
        "nats mutual tls",
        &server,
        &dir,
        &uri,
        &uri,
        &uri,
        server.client_certificate(),
    );
}

#[cfg(all(unix, any(feature = "full", feature = "nats")))]
#[test]
#[ignore = "requires docker"]
fn nats_tls_takes_only_clients_that_trust_the_server() {
    backend!("nats");
    let dir = TestDir::new();
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-nats-tls",
        4223,
        &[],
        &[
            "nats:2.12.2-alpine3.22",
            "-js",
            "-p",
            "4223",
            "--tls",
            "--tlscert=/tls/server.pem",
            "--tlskey=/tls/server.key",
        ],
        "Server is ready",
    );

    let stream = unique("CLI_NATS_TLS");
    let base = format!("nats://localhost:4223?subject={stream}.data&stream={stream}");
    assert_only_trusting_tls_clients_get_through(
        "nats tls",
        &dir,
        &base,
        &format!(r#"{base}&tls={{"required":true}}"#),
        &format!(
            r#"{base}&tls={{"required":true,"ca_file":"{}"}}"#,
            server.ca_file.display()
        ),
    );
}

#[cfg(all(unix, any(feature = "full", feature = "amqp")))]
#[test]
#[ignore = "requires docker"]
fn amqp_tls_takes_only_clients_that_trust_the_broker() {
    backend!("amqp");
    let dir = TestDir::new();
    let broker = TlsContainer::start(
        &dir,
        "mqb-cli-amqp-tls",
        5671,
        &[(
            "rabbitmq.conf",
            "listeners.tcp = none\nlisteners.ssl.default = 5671\n\
             ssl_options.cacertfile = /tls/server.pem\nssl_options.certfile = /tls/server.pem\n\
             ssl_options.keyfile = /tls/server.key\nloopback_users = none\n",
        )],
        &[
            "-e",
            "RABBITMQ_CONFIG_FILE=/tls/rabbitmq.conf",
            "rabbitmq:4.1.6-management-alpine",
        ],
        "Server startup complete",
    );

    let queue = unique("cli_amqp_tls");
    let host = "guest:guest@localhost:5671";
    assert_only_trusting_tls_clients_get_through(
        "amqp tls",
        &dir,
        &format!("amqp://{host}?queue={queue}"),
        &format!("amqps://{host}?queue={queue}"),
        &format!(
            r#"amqps://{host}?queue={queue}&tls={{"required":true,"ca_file":"{}"}}"#,
            broker.ca_file.display()
        ),
    );
}

/// With `verify_peer` the broker wants a client certificate. `cert_file` and
/// `key_file` are PEM, as on every other endpoint.
#[cfg(all(unix, any(feature = "full", feature = "amqp")))]
#[test]
#[ignore = "requires docker"]
fn amqp_tls_presents_a_pem_client_certificate() {
    backend!("amqp");
    let dir = TestDir::new();
    let broker = TlsContainer::start(
        &dir,
        "mqb-cli-amqp-mtls",
        5671,
        &[(
            "rabbitmq.conf",
            "listeners.tcp = none\nlisteners.ssl.default = 5671\n\
                 ssl_options.cacertfile = /tls/client-ca.pem\nssl_options.certfile = /tls/server.pem\n\
                 ssl_options.keyfile = /tls/server.key\nssl_options.verify = verify_peer\n\
                 ssl_options.fail_if_no_peer_cert = true\nloopback_users = none\n",
        )],
        &[
            "-e",
            "RABBITMQ_CONFIG_FILE=/tls/rabbitmq.conf",
            "rabbitmq:4.1.6-management-alpine",
        ],
        "Server startup complete",
    );

    let queue = unique("cli_amqp_mtls");
    let tls = dir.path().join("tls");
    let ca = broker.ca_file.display();
    let anonymous = format!(
        r#"amqps://guest:guest@localhost:5671?queue={queue}&tls={{"required":true,"ca_file":"{ca}"}}"#
    );
    let known = format!(
        r#"amqps://guest:guest@localhost:5671?queue={queue}&tls={{"required":true,"ca_file":"{ca}","cert_file":"{}","key_file":"{}"}}"#,
        tls.join("client.pem").display(),
        tls.join("client.key").display()
    );
    assert_only_trusting_tls_clients_get_through(
        "amqp mutual tls",
        &dir,
        &format!("amqp://guest:guest@localhost:5671?queue={queue}"),
        &anonymous,
        &known,
    );
}

/// A CA and a client certificate it signed, as PEM: (CA, certificate, key).
/// Brokers do not take a self-signed leaf as its own CA.
#[cfg(unix)]
fn signed_client_certificate() -> (String, String, String) {
    let ca_key = rcgen::KeyPair::generate().expect("generate the CA key");
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    // rcgen gives every certificate the same subject, which reads as self-signed.
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "mqb test CA");
    let ca_pem = ca_params.self_signed(&ca_key).expect("sign the CA").pem();
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let client_key = rcgen::KeyPair::generate().expect("generate the client key");
    let client_pem = rcgen::CertificateParams::new(vec!["mqb-client".to_string()])
        .expect("client parameters")
        .signed_by(&client_key, &issuer)
        .expect("sign the client certificate")
        .pem();
    (ca_pem, client_pem, client_key.serialize_pem())
}

#[cfg(all(unix, any(feature = "full", feature = "redis-streams")))]
const REDIS_TLS: [&str; 10] = [
    "redis:8.8-alpine",
    "redis-server",
    "--port",
    "0",
    "--tls-port",
    "6380",
    "--tls-cert-file",
    "/tls/server.pem",
    "--tls-key-file",
    "/tls/server.key",
];

/// `stream` read from its start by a group of its own, so a drain sees the seed.
#[cfg(all(unix, any(feature = "full", feature = "redis-streams")))]
fn redis_tls_uri(scheme: &str, stream: &str, tls: &str) -> String {
    format!("{scheme}://localhost:6380?stream={stream}&group=g_{stream}&read_from_start=true{tls}")
}

#[cfg(all(unix, any(feature = "full", feature = "redis-streams")))]
#[test]
#[ignore = "requires docker"]
fn redis_tls_takes_only_clients_that_trust_the_server() {
    backend!("redis");
    let dir = TestDir::new();
    let mut command = REDIS_TLS.to_vec();
    command.extend(["--tls-auth-clients", "no"]);
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-redis-tls",
        6380,
        &[],
        &command,
        "Ready to accept connections",
    );

    let stream = unique("cli_redis_tls");
    assert_only_trusting_tls_clients_get_through(
        "redis tls",
        &dir,
        &redis_tls_uri("redis", &stream, ""),
        &redis_tls_uri("rediss", &stream, ""),
        &redis_tls_uri("rediss", &stream, &format!("&{}", server.trusting())),
    );
}

#[cfg(all(unix, any(feature = "full", feature = "redis-streams")))]
#[test]
#[ignore = "requires docker"]
fn redis_tls_presents_a_client_certificate() {
    backend!("redis");
    let dir = TestDir::new();
    let mut command = REDIS_TLS.to_vec();
    command.extend([
        "--tls-auth-clients",
        "yes",
        "--tls-ca-cert-file",
        "/tls/client-ca.pem",
    ]);
    let server = TlsContainer::start(
        &dir,
        "mqb-cli-redis-mtls",
        6380,
        &[],
        &command,
        "Ready to accept connections",
    );

    let stream = unique("cli_redis_mtls");
    let tls = dir.path().join("tls");
    let ca = server.ca_file.display();
    let known = format!(
        r#"&tls={{"ca_file":"{ca}","cert_file":"{}","key_file":"{}"}}"#,
        tls.join("client.pem").display(),
        tls.join("client.key").display()
    );
    assert_only_trusting_tls_clients_get_through(
        "redis mutual tls",
        &dir,
        &redis_tls_uri("redis", &stream, ""),
        &redis_tls_uri("rediss", &stream, &format!("&{}", server.trusting())),
        &redis_tls_uri("rediss", &stream, &known),
    );
}

/// A Postgres that takes TLS connections only, for SQL and for replication, and with
/// `client_certificate` only from clients that present a known one. The key is
/// copied inside the container, as the server refuses one a bind mount leaves readable.
#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
fn postgres_tls(dir: &TestDir, name: &str, client_certificate: bool) -> TlsContainer {
    let check = if client_certificate {
        " clientcert=verify-ca"
    } else {
        ""
    };
    let server = TlsContainer::start(
        dir,
        name,
        5433,
        &[(
            "pg_hba.conf",
            &format!(
                "local all all trust\nhostssl all all all scram-sha-256{check}\n\
                 hostssl replication all all scram-sha-256{check}\n"
            ),
        )],
        &[
            "-e",
            "POSTGRES_USER=testuser",
            "-e",
            "POSTGRES_PASSWORD=testpass",
            "-e",
            "POSTGRES_DB=testdb",
            "--entrypoint",
            "sh",
            "postgres:19-alpine",
            "-c",
            "cp /tls/server.pem /tls/server.key /tls/pg_hba.conf /var/lib/postgresql/ \
             && chown postgres /var/lib/postgresql/server.* /var/lib/postgresql/pg_hba.conf \
             && chmod 600 /var/lib/postgresql/server.key \
             && exec docker-entrypoint.sh postgres -p 5433 -c ssl=on \
             -c ssl_cert_file=/var/lib/postgresql/server.pem \
             -c ssl_key_file=/var/lib/postgresql/server.key \
             -c ssl_ca_file=/tls/client-ca.pem \
             -c hba_file=/var/lib/postgresql/pg_hba.conf -c wal_level=logical",
        ],
        // The server of the init phase listens on its socket only.
        "listening on IPv4 address",
    );
    // The final server listens before it has finished starting up.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !server
        .logs()
        .split_once("listening on IPv4 address")
        .is_some_and(|(_, after)| after.contains("ready to accept connections"))
    {
        assert!(
            Instant::now() < deadline,
            "{name} never became ready: {}",
            server.logs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    server
}

#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
const POSTGRES_TLS: &str = "testuser:testpass@localhost:5433/testdb";

#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
#[test]
#[ignore = "requires docker"]
fn postgres_tls_takes_only_clients_that_trust_the_server() {
    backend!("postgres");
    let dir = TestDir::new();
    let server = postgres_tls(&dir, "mqb-cli-postgres-tls", false);

    let table = unique("cli_pg_tls");
    let sink = format!("postgres://{POSTGRES_TLS}?table={table}&auto_create_table=true");
    let trusting = format!(
        r#"tls={{"required":true,"ca_file":"{}"}}"#,
        server.ca_file.display()
    );
    let seeded = numbered_rows(40);
    let input = raw_uri(seed_rows(&dir, "input.jsonl", &seeded));
    let limit = Duration::from_secs(15);
    assert!(
        !copy_succeeds_within(&input, &format!("{sink}&sslmode=disable"), limit),
        "a client without TLS wrote to a server that takes TLS only"
    );
    assert!(
        !copy_succeeds_within(&input, &format!(r#"{sink}&tls={{"required":true}}"#), limit),
        "a client wrote to a server whose certificate it cannot verify"
    );

    copy_ok(
        "postgres tls: insert",
        &input,
        &format!("{sink}&{trusting}"),
        &[],
    );
    let out = dir.path().join("out.jsonl");
    let source = format!("postgres://{POSTGRES_TLS}?table={table}&cursor_column=id&{trusting}");
    copy_ok("postgres tls: read back", &source, &raw_uri(&out), &[]);
    assert_eq!(
        read_rows(&out).len(),
        seeded.len(),
        "postgres tls: only the trusted client's rows are there"
    );
}

#[cfg(all(unix, any(feature = "full", feature = "sqlx")))]
#[test]
#[ignore = "requires docker"]
fn postgres_tls_takes_only_clients_with_a_known_certificate() {
    backend!("postgres");
    let dir = TestDir::new();
    let server = postgres_tls(&dir, "mqb-cli-postgres-mtls", true);
    let base = format!("postgres://{POSTGRES_TLS}?table={}", unique("cli_pg_mtls"));
    let sink = format!("{base}&auto_create_table=true");
    assert_mutual_tls(
        "postgres mutual tls",
        &server,
        &dir,
        &format!("{sink}&sslmode=disable"),
        &sink,
        &format!("{base}&cursor_column=id"),
        server.client_certificate(),
    );
}

/// The replication stream is a second connection with its own TLS setup: the server
/// here refuses a plain one, so the changes can only arrive when the stream uses TLS.
#[cfg(all(
    unix,
    any(feature = "full", all(feature = "sqlx", feature = "postgres-cdc"))
))]
#[test]
#[ignore = "requires docker"]
fn postgres_cdc_tls_streams_only_to_clients_that_trust_the_server() {
    backend!("postgres");
    let dir = TestDir::new();
    let server = postgres_tls(&dir, "mqb-cli-postgres-cdc-tls", false);

    let trusting = vec![("ca_file", server.ca_file.display().to_string())];
    let refused = [
        ("a client without TLS", None),
        ("a client that cannot verify the server", Some(vec![])),
    ];
    assert_cdc_streams_only_to(&dir, &refused, &trusting);
}

#[cfg(all(
    unix,
    any(feature = "full", all(feature = "sqlx", feature = "postgres-cdc"))
))]
#[test]
#[ignore = "requires docker"]
fn postgres_cdc_tls_streams_only_to_clients_with_a_known_certificate() {
    backend!("postgres");
    let dir = TestDir::new();
    let server = postgres_tls(&dir, "mqb-cli-postgres-cdc-mtls", true);
    let ca = vec![("ca_file", server.ca_file.display().to_string())];
    let known = [ca.clone(), server.client_certificate()].concat();
    let refused = [
        ("a client without TLS", None),
        (
            "a client that cannot verify the server",
            Some(server.client_certificate()),
        ),
        ("a client without a certificate", Some(ca)),
    ];
    assert_cdc_streams_only_to(&dir, &refused, &known);
}

#[cfg(all(
    unix,
    any(feature = "full", all(feature = "sqlx", feature = "postgres-cdc"))
))]
type TlsBlock = Vec<(&'static str, String)>;

/// None of the `refused` clients `(who, tls block)` can stream; `trusting` gets the changes.
#[cfg(all(
    unix,
    any(feature = "full", all(feature = "sqlx", feature = "postgres-cdc"))
))]
fn assert_cdc_streams_only_to(
    dir: &TestDir,
    refused: &[(&str, Option<TlsBlock>)],
    trusting: &[(&'static str, String)],
) {
    let table = unique("cli_cdc_tls");
    let sink = with_tls_block(
        &format!("postgres://{POSTGRES_TLS}?table={table}&auto_create_table=true"),
        trusting,
    );
    let seed = |name: &str, rows: &[String]| {
        copy_ok(
            &format!("postgres cdc tls: {name}"),
            &raw_uri(seed_rows(dir, name, rows)),
            &sink,
            &[],
        );
    };
    // The table has to exist before the publication and the slot do.
    seed("before.jsonl", &numbered_rows(5));

    let stem = unique("cli_cdc");
    let cdc = format!(
        "postgres-cdc://{POSTGRES_TLS}?publication={stem}_pub&slot_name={stem}_slot\
         &create_publication=true&consume=capture_new"
    );
    let ignored = raw_uri(dir.path().join("ignored.jsonl"));
    for (who, tls) in refused {
        let source = match tls {
            Some(tls) => with_tls_block(&cdc, tls),
            None => cdc.clone(),
        };
        assert!(
            !copy_succeeds_within(&source, &ignored, Duration::from_secs(15)),
            "postgres cdc tls: {who} streamed the changes"
        );
    }

    let trusted = with_tls_block(&cdc, trusting);
    // Creates the publication and the slot; nothing has changed yet.
    copy_ok("postgres cdc tls: create the slot", &trusted, &ignored, &[]);
    let changed: Vec<String> = (5..45).map(row).collect();
    seed("after.jsonl", &changed);

    let out = dir.path().join("changes.jsonl");
    copy_ok("postgres cdc tls: stream", &trusted, &raw_uri(&out), &[]);
    assert_eq!(
        read_rows(&out).len(),
        changed.len(),
        "postgres cdc tls: the changes made after the slot existed"
    );
}
