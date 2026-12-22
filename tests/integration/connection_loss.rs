//! Two routes through a real broker, `memory -> broker -> memory`, while a TCP proxy in between
//! cuts, halves and stalls their connections. Nothing may be lost, and both routes must go on
//! by themselves and stop cleanly afterwards. Unlike a broker restart this hits connections in
//! the middle of a request, or between a commit and its answer.
//!
//! `MQB_RANDOM_SEED` repeats the faults of a run, though not their exact timing.

#![allow(dead_code)]

use mq_bridge::endpoints::create_publisher_from_route;
use mq_bridge::test_utils::{run_test_with_docker, setup_logging, should_run};
use mq_bridge::{CanonicalMessage, Route};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const MESSAGES: usize = 3000;
const FAULTS: usize = 24;
/// With those sent after the open connections went silent.
const TOTAL: usize = MESSAGES + 48;
/// The message that shows that both routes run. Not part of the load.
const WARM_UP: usize = TOTAL;
/// A silent connection may be noticed by a lease of 60 s, and its claims end 60 s later.
const SILENCE: Duration = Duration::from_secs(150);
const STOP: Duration = Duration::from_secs(20);

const NONE: u8 = 0;
/// The next request is cut in the middle.
const HALF_REQUEST: u8 = 1;
/// The next answer is cut in the middle.
const HALF_ANSWER: u8 = 2;
/// The next answer never arrives, though the broker did what it was asked.
const LOST_ANSWER: u8 = 3;

struct Proxy {
    /// Taken by the next chunk that it fits.
    armed: AtomicU8,
    struck: AtomicUsize,
    /// Connections opened before the last change end.
    cut: watch::Sender<()>,
    refusing: watch::Sender<bool>,
    stalled: watch::Sender<bool>,
    /// Connections opened before the last change carry nothing any more, and never end.
    silenced: watch::Sender<()>,
}

impl Proxy {
    async fn start(listen: &str, upstream: &'static str) -> (Arc<Self>, String) {
        let listener = TcpListener::bind(listen).await.expect("proxy port");
        let address = listener.local_addr().unwrap().to_string();
        let proxy = Arc::new(Self {
            armed: AtomicU8::new(NONE),
            struck: AtomicUsize::new(0),
            cut: watch::Sender::new(()),
            refusing: watch::Sender::new(false),
            stalled: watch::Sender::new(false),
            silenced: watch::Sender::new(()),
        });
        let accepting = proxy.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if !*accepting.refusing.borrow() {
                    let proxy = accepting.clone();
                    tokio::spawn(async move { proxy.connection(client, upstream).await });
                }
            }
        });
        (proxy, address)
    }

    async fn connection(&self, client: TcpStream, upstream: &str) {
        let mut cut = self.cut.subscribe();
        let mut silenced = self.silenced.subscribe();
        let Ok(server) = TcpStream::connect(upstream).await else {
            return;
        };
        for stream in [&client, &server] {
            let _ = stream.set_nodelay(true);
        }
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        tokio::select! {
            _ = cut.changed() => {}
            _ = silenced.changed() => std::future::pending().await,
            _ = self.pump(&mut from_client, &mut to_server, true) => {}
            _ = self.pump(&mut from_server, &mut to_client, false) => {}
        }
    }

    async fn pump(
        &self,
        from: &mut (impl AsyncReadExt + Unpin),
        to: &mut (impl AsyncWriteExt + Unpin),
        request: bool,
    ) {
        let mut buffer = vec![0; 64 * 1024];
        let mut stalled = self.stalled.subscribe();
        while let Ok(read @ 1..) = from.read(&mut buffer).await {
            let _ = stalled.wait_for(|stalled| !stalled).await;
            let armed = self.armed.load(Ordering::Relaxed);
            let strikes = armed != NONE && (armed == HALF_REQUEST) == request;
            let mut pass = read;
            if strikes && self.armed.swap(NONE, Ordering::Relaxed) == armed {
                self.struck.fetch_add(1, Ordering::Relaxed);
                pass = if armed == LOST_ANSWER { 0 } else { read / 2 };
            }
            if to.write_all(&buffer[..pass]).await.is_err() || pass < read {
                return;
            }
        }
    }

    async fn inject(&self, rng: &mut StdRng) -> &'static str {
        match rng.random_range(0..12) {
            0 => {
                self.cut.send_replace(());
                "cut"
            }
            1 => {
                self.refusing.send_replace(true);
                self.cut.send_replace(());
                tokio::time::sleep(Duration::from_millis(rng.random_range(100..1500))).await;
                self.refusing.send_replace(false);
                "outage"
            }
            2 => {
                self.stalled.send_replace(true);
                tokio::time::sleep(Duration::from_millis(rng.random_range(100..1500))).await;
                if rng.random() {
                    self.cut.send_replace(());
                }
                self.stalled.send_replace(false);
                "stall"
            }
            3..6 => {
                self.armed.store(HALF_REQUEST, Ordering::Relaxed);
                "half a request"
            }
            6..9 => {
                self.armed.store(HALF_ANSWER, Ordering::Relaxed);
                "half an answer"
            }
            _ => {
                self.armed.store(LOST_ANSWER, Ordering::Relaxed);
                "a lost answer"
            }
        }
    }
}

struct Broker {
    name: &'static str,
    compose: &'static str,
    listen: &'static str,
    upstream: &'static str,
    /// `$PROXY` stands for the address of the proxy.
    input: Value,
    output: Value,
    /// The output creates the table, and an input without one fails for good.
    auto_create: bool,
    /// Longest pause without a new message, such as the end of a lock.
    patience: Duration,
}

impl Broker {
    fn new(name: &'static str, upstream: &'static str, input: Value, output: Value) -> Self {
        Self {
            name,
            compose: name,
            listen: "127.0.0.1:0",
            upstream,
            input,
            output,
            auto_create: false,
            patience: Duration::from_secs(30),
        }
    }

    fn compose(self, compose: &'static str) -> Self {
        Self { compose, ..self }
    }

    /// The broker frees what a lost connection held only after a while: a claimed row after 60 s,
    /// the partitions of a Kafka consumer after a session timeout of 45 s.
    fn holds_on(self) -> Self {
        let patience = Duration::from_secs(80);
        Self { patience, ..self }
    }

    async fn test(self) {
        self.test_after(async || {}).await;
    }

    async fn test_after(self, setup: impl AsyncFnOnce()) {
        if !should_run(self.name) {
            return;
        }
        setup_logging();
        let file = format!("tests/integration/docker-compose/{}.yml", self.compose);
        let run = async || {
            setup().await;
            self.run().await;
        };
        run_test_with_docker(&file, run).await;
    }

    fn route(&self, input: Value, output: Value, address: &str) -> Route {
        let route = json!({
            "input": input, "output": output,
            "batch_size": 16, "concurrency": 4, "reconnect_interval_ms": 100,
        });
        let route = route.to_string().replace("$PROXY", address);
        serde_json::from_str(&route).expect("route")
    }

    async fn run(&self) {
        let name = self.name;
        let seed = std::env::var("MQB_RANDOM_SEED").map_or_else(
            |_| rand::random_range(0..100_000),
            |seed| seed.parse().expect("MQB_RANDOM_SEED"),
        );
        println!("{name}: MQB_RANDOM_SEED={seed}");
        let mut rng = StdRng::seed_from_u64(seed);
        let (proxy, address) = Proxy::start(self.listen, self.upstream).await;
        let memory = |side: &str| json!({ "memory": { "topic": format!("loss-{name}-{side}"), "capacity": 100_000 } });

        let sending = self.route(memory("in"), self.output.clone(), &address);
        let receiving = self.route(self.input.clone(), memory("out"), &address);
        let source = sending.input.channel().unwrap();
        let sink = receiving.output.channel().unwrap();
        if self.auto_create {
            let connected = create_publisher_from_route(name, &sending.output).await;
            connected.expect("create the table");
        }
        // The reader first: a broker may drop what nobody subscribed to yet.
        let receiving = receiving.run(&format!("{name}-receiving")).await.unwrap();
        let sending = sending.run(&format!("{name}-sending")).await.unwrap();

        let arrived = Arc::new(Mutex::new(HashMap::<usize, usize>::new()));
        let collect = || {
            let mut arrived = arrived.lock().unwrap();
            for message in sink.drain_messages() {
                let payload: Value = serde_json::from_slice(&message.payload).expect("payload");
                let number = payload["n"].as_u64().expect("number") as usize;
                *arrived.entry(number).or_default() += 1;
            }
            arrived.len() - usize::from(arrived.contains_key(&WARM_UP))
        };

        let first = CanonicalMessage::from(json!({ "n": WARM_UP }).to_string());
        source.fill_messages(vec![first]).await.unwrap();
        let started = Instant::now();
        while !arrived.lock().unwrap().contains_key(&WARM_UP) {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{name}: no start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            collect();
        }

        // Load for as long as there are faults, one share of the messages before each.
        let mut faults = Vec::new();
        for share in 0..FAULTS {
            let numbers = (0..MESSAGES).skip(share).step_by(FAULTS);
            let messages = numbers.map(|n| CanonicalMessage::from(json!({ "n": n }).to_string()));
            source.fill_messages(messages.collect()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(rng.random_range(0..50))).await;
            faults.push(proxy.inject(&mut rng).await);
            tokio::time::sleep(Duration::from_millis(rng.random_range(100..500))).await;
            collect();
        }
        proxy.armed.store(NONE, Ordering::Relaxed);
        println!(
            "{name}: {} of {MESSAGES} there after the faults, {} chunks hit: {faults:?}",
            collect(),
            proxy.struck.load(Ordering::Relaxed),
        );

        let wait_for = async |expected: usize, patience: Duration| {
            let (started, mut last, mut progress) = (Instant::now(), 0, Instant::now());
            while last < expected && progress.elapsed() < patience {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let count = collect();
                if count > last {
                    (last, progress) = (count, Instant::now());
                }
            }
            let arrived = arrived.lock().unwrap();
            let missing: Vec<_> = (0..expected).filter(|n| !arrived.contains_key(n)).collect();
            assert!(
                missing.is_empty(),
                "{name}, seed {seed}: missing {missing:?} while the routes run, still waiting to be sent: {}",
                source.len()
            );
            started.elapsed()
        };
        let healed = wait_for(MESSAGES, self.patience).await;

        // Nothing tells the routes that their open connections are dead; only a limit does.
        proxy.silenced.send_replace(());
        let messages = (MESSAGES..TOTAL)
            .map(|n| CanonicalMessage::from(json!({ "n": n }).to_string()))
            .collect();
        source.fill_messages(messages).await.unwrap();
        let noticed = wait_for(TOTAL, SILENCE).await;

        let mut stuck = Vec::new();
        for (side, route) in [("sending", sending), ("receiving", receiving)] {
            route.stop().await;
            match tokio::time::timeout(STOP, route.join()).await {
                Ok(joined) => joined.expect("route task"),
                Err(_) => stuck.push(side),
            }
        }
        collect();
        let arrived = arrived.lock().unwrap();
        let missing: Vec<_> = (0..TOTAL).filter(|n| !arrived.contains_key(n)).collect();
        let repeated = arrived.values().sum::<usize>() - arrived.len();
        println!(
            "{name}: {} missing, {repeated} repeated, done {healed:.1?} after the last fault \
             and {noticed:.1?} after a silence",
            missing.len()
        );
        assert!(
            missing.is_empty(),
            "{name}, seed {seed}: missing {missing:?}, still waiting to be sent: {}",
            source.len()
        );
        assert!(
            stuck.is_empty(),
            "{name}, seed {seed}: {stuck:?} did not stop"
        );
    }
}

#[cfg(feature = "nats")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_nats_connection_loss() {
    let nats = json!({ "nats": { "url": "nats://$PROXY", "subject": "loss.all", "stream": "loss", "stream_max_bytes": 67108864 } });
    Broker::new("nats", "localhost:4222", nats.clone(), nats)
        .test()
        .await;
}

#[cfg(feature = "amqp")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_amqp_connection_loss() {
    let amqp = json!({ "amqp": { "url": "amqp://guest:guest@$PROXY/%2f", "queue": "loss" } });
    Broker::new("amqp", "localhost:5672", amqp.clone(), amqp)
        .test()
        .await;
}

/// The broker sends its clients to the address it advertises, so the proxy has a fixed one.
#[cfg(feature = "kafka")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_kafka_connection_loss() {
    let input = json!({ "kafka": { "url": "$PROXY", "topic": "loss", "group_id": "loss" } });
    let output = json!({ "kafka": { "url": "$PROXY", "topic": "loss" } });
    Broker {
        listen: "127.0.0.1:19092",
        ..Broker::new("kafka", "localhost:19093", input, output).holds_on()
    }
    .test()
    .await;
}

#[cfg(feature = "redis-streams")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_redis_streams_connection_loss() {
    let input = json!({ "redis_streams": { "url": "redis://$PROXY", "stream": "loss", "group": "loss", "redelivery_timeout_ms": 1000 } });
    let output = json!({ "redis_streams": { "url": "redis://$PROXY", "stream": "loss" } });
    Broker::new("redis_streams", "localhost:6379", input, output)
        .compose("redis")
        .test()
        .await;
}

#[cfg(feature = "mongodb")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_mongodb_connection_loss() {
    let output = json!({ "mongodb": { "url": "mongodb://$PROXY/?directConnection=true", "database": "loss", "collection": "loss" } });
    let mut input = output.clone();
    input["mongodb"]["consume"] = json!("consumer");
    Broker::new("mongodb", "localhost:27017", input, output)
        .holds_on()
        .test()
        .await;
}

#[cfg(feature = "mqtt")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_mqtt_connection_loss() {
    let mqtt = |client_id: &str| {
        json!({ "mqtt": {
            "url": "mqtt://$PROXY", "topic": "loss", "qos": 1,
            "client_id": client_id, "clean_session": false, "protocol": "v5",
        } })
    };
    Broker::new("mqtt", "localhost:1883", mqtt("loss-in"), mqtt("loss-out"))
        .test()
        .await;
}

#[cfg(feature = "sqlx")]
/// SQL has no limit of its own for an insert, so the output needs the `timeout` middleware.
fn queue_table(name: &'static str, upstream: &'static str, scheme: &str) -> Broker {
    let url = format!("{scheme}://testuser:testpass@$PROXY/testdb");
    let input = json!({ "sqlx": { "url": url, "table": "loss", "delete_after_read": true, "polling_interval_ms": 50 } });
    let output = json!({ "sqlx": { "url": url, "table": "loss", "auto_create_table": true },
        "middlewares": [{ "timeout": { "timeout_ms": 10_000 } }] });
    Broker {
        auto_create: true,
        ..Broker::new(name, upstream, input, output).holds_on()
    }
}

#[cfg(feature = "sqlx")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_mysql_connection_loss() {
    queue_table("mysql", "localhost:3306", "mysql").test().await;
}

#[cfg(feature = "sqlx")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_mariadb_connection_loss() {
    queue_table("mariadb", "localhost:3307", "mysql")
        .test()
        .await;
}

#[cfg(feature = "sqlx")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_postgres_connection_loss() {
    queue_table("postgres", "localhost:5432", "postgres")
        .test()
        .await;
}

#[cfg(feature = "postgres-cdc")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_postgres_cdc_connection_loss() {
    let url = "postgres://testuser:testpass@$PROXY/testdb";
    let input = json!({ "postgres_cdc": {
        "url": url, "publication": "loss", "slot_name": "loss",
        "create_publication": true, "publication_tables": ["loss"], "status_interval_ms": 200 } });
    let output = json!({ "sqlx": { "url": url, "table": "loss", "columns": "auto" },
        "middlewares": [{ "timeout": { "timeout_ms": 10_000 } }] });
    Broker::new("postgres_cdc", "localhost:5432", input, output)
        .test_after(async || {
            let direct = "postgres://testuser:testpass@localhost:5432/testdb";
            let pool = sqlx::PgPool::connect(direct).await.expect("postgres pool");
            sqlx::query("CREATE TABLE loss (id BIGSERIAL PRIMARY KEY, n BIGINT NOT NULL)")
                .execute(&pool)
                .await
                .expect("create table");
        })
        .await;
}

#[cfg(feature = "aws")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires docker compose"]
async fn test_aws_connection_loss() {
    let sqs = json!({ "aws": {
        "queue_url": "http://$PROXY/000000000000/loss",
        "region": "us-east-1", "endpoint_url": "http://$PROXY",
        "access_key": "test", "secret_key": "test", "wait_time_seconds": 1,
    } });
    Broker::new("aws", "localhost:4566", sqs.clone(), sqs)
        .test_after(async || super::contract::create_sqs_queue("loss").await)
        .await;
}
