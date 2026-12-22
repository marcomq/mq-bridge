//! Whole routes with random options, inputs, `sequence`s and trees of `switch`, `fanout`,
//! `request` and sinks, which are stopped, restarted and drained while sources and sinks fail.
//! The sinks know what arrived everywhere it has to, so the source notices an ack that comes
//! too early: `MQB_RANDOM_SEED=17 cargo test --lib --features full random_routes`.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};
use serde_json::{Value, json};

use super::random_tests::{self as source, State, Trace, Traits, World};
use crate::extensions::register_endpoint_factory;
use crate::route::{RouteHandle, RouteOptions, RouteOutcome};
use crate::traits::{
    CustomEndpointFactory, MessageConsumer, MessagePublisher, PublisherError, SentBatch,
};
use crate::{CanonicalMessage, Route};

const FACTORY: &str = "random_route_sink";
const SEEDS: u64 = 1000;
/// Virtual time, so far beyond anything a route may wait for.
const HANG: Duration = Duration::from_secs(600);

/// How far a message got below one endpoint of the output.
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    Open,
    /// Refused for good, and no `dlq` around it so far.
    Refused,
    Done,
}

enum Kind {
    Sink,
    Fanout(Vec<Node>),
    /// By `id % 4`; a group without a case or a default is dropped.
    Switch(HashMap<u64, Node>, Option<Box<Node>>),
    Request(Box<Node>, Box<Node>),
}

struct Node {
    key: usize,
    dlq: bool,
    kind: Kind,
}

impl Node {
    fn fate(&self, seen: &Seen, id: u64) -> Fate {
        if seen.dead.contains(&(self.key, id)) {
            return Fate::Done;
        }
        let fate = match &self.kind {
            Kind::Sink if seen.arrived.contains(&(self.key, id)) => Fate::Done,
            Kind::Sink if seen.refused.contains(&(self.key, id)) => Fate::Refused,
            Kind::Sink => Fate::Open,
            Kind::Fanout(legs) => {
                let fates: Vec<_> = legs.iter().map(|leg| leg.fate(seen, id)).collect();
                let any = |fate| fates.contains(&fate);
                match (any(Fate::Open), any(Fate::Refused)) {
                    (true, _) => Fate::Open,
                    (_, true) => Fate::Refused,
                    _ => Fate::Done,
                }
            }
            Kind::Switch(cases, default) => match (cases.get(&(id % 4)), default) {
                (Some(case), _) => case.fate(seen, id),
                (None, Some(default)) => default.fate(seen, id),
                (None, None) => Fate::Done,
            },
            // A request that was answered, or failed, goes on to the second leg.
            Kind::Request(to, _) if to.fate(seen, id) == Fate::Done => Fate::Done,
            Kind::Request(_, forward) => forward.fate(seen, id),
        };
        match fate {
            Fate::Refused if self.dlq => Fate::Open,
            fate => fate,
        }
    }
}

#[derive(Default)]
struct Seen {
    arrived: HashSet<(usize, u64)>,
    refused: HashSet<(usize, u64)>,
    dead: HashSet<(usize, u64)>,
}

struct Output {
    root: Node,
    sources: Vec<Arc<World>>,
    seen: Mutex<Seen>,
    rng: Mutex<StdRng>,
    trouble: f64,
    concurrency: usize,
    /// Nothing but the route itself may change the order of the source.
    in_order: bool,
    /// Goes up when a run has ended; its sinks may take nothing from then on.
    run: AtomicUsize,
    trace: Trace,
}

impl Output {
    fn faults(&self) -> bool {
        self.sources[0].shared.lock().unwrap().faults
    }

    fn violation(&self, what: String) {
        self.trace.push(format!("    VIOLATION {what}"));
        self.sources[0].shared.lock().unwrap().violations.push(what);
    }

    /// Lets the sources see an ack for what is settled now.
    fn settle(&self, seen: &Seen, ids: impl Iterator<Item = u64>) {
        let done: Vec<_> = ids.filter(|&id| self.root.fate(seen, id) != Fate::Open).collect();
        for source in &self.sources {
            source.shared.lock().unwrap().acked.extend(&done);
        }
    }

    /// A `sequence` reads its next input only once the ones before are settled.
    fn check_phases(&self, id: u64) {
        let holds = |source: &World| {
            let shared = source.shared.lock().unwrap();
            shared.log.iter().any(|(_, ids)| ids.contains(&id))
        };
        let phase = self.sources.iter().position(|source| holds(source)).expect("a known id");
        for (earlier, source) in self.sources[..phase].iter().enumerate() {
            let shared = source.shared.lock().unwrap();
            let open = (0..shared.log.len()).find(|&index| !source.may_ack(&shared, index));
            let open = open.map(|index| shared.log[index].1.clone());
            drop(shared);
            if let Some(open) = open {
                self.violation(format!("{id} of input {phase} before {open:?} of input {earlier}"));
            }
        }
    }
}

struct Sink {
    output: Arc<Output>,
    node: usize,
    dead_letters: bool,
    ordered: bool,
    replies: bool,
    flush_every: Option<Duration>,
    unflushed: Mutex<Vec<u64>>,
    last: Mutex<(usize, Option<u64>)>,
    run: usize,
}

impl Sink {
    fn name(&self) -> String {
        format!("{} {}", if self.dead_letters { "dlq" } else { "sink" }, self.node)
    }

    fn check_order(&self, ids: &[u64]) {
        let connection = |source: &Arc<World>| source.shared.lock().unwrap().connection;
        let connections = self.output.sources.iter().map(connection).sum();
        let mut last = self.last.lock().unwrap();
        if last.0 != connections {
            *last = (connections, None);
        }
        for &id in ids {
            let before = last.1.replace(id);
            if before >= Some(id) {
                self.output.violation(format!("{id} arrived after {before:?} at {}", self.name()));
            }
        }
    }

    fn arrived(&self, ids: Vec<u64>) {
        let mut seen = self.output.seen.lock().unwrap();
        let seen = &mut *seen;
        let set = if self.dead_letters { &mut seen.dead } else { &mut seen.arrived };
        set.extend(ids.iter().map(|&id| (self.node, id)));
        self.output.settle(seen, ids.into_iter());
    }

    fn take(&self, messages: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
        let output = &self.output;
        if self.run != output.run.load(Ordering::Relaxed) {
            output.violation(format!("{} is sent to after its route has ended", self.name()));
        }
        let trouble = if output.faults() { output.trouble } else { 0.0 };
        let mut rng = output.rng.lock().unwrap();
        let whole = rng.random_bool(trouble / 2.0);
        let (mut failed, mut responses, mut line) = (Vec::new(), Vec::new(), String::new());
        for message in messages {
            let mut ids = Vec::new();
            source::ids(&serde_json::from_slice(&message.payload).expect("JSON"), &mut ids);
            line += &format!(" {ids:?}");
            if !self.dead_letters {
                ids.iter().for_each(|&id| output.check_phases(id));
                // `request` sends its first leg side by side unless that one asks for order.
                let one_by_one = output.concurrency == 1 && !self.replies;
                if output.in_order && (self.ordered || one_by_one) {
                    self.check_order(&ids);
                }
            }
            let poison = |id: &u64| id % 7 == 5 && (*id as usize + self.node).is_multiple_of(2);
            if !self.dead_letters && ids.iter().any(poison) {
                line += "!refused";
                let mut seen = output.seen.lock().unwrap();
                seen.refused.extend(ids.iter().map(|&id| (self.node, id)));
                output.settle(&seen, ids.into_iter());
                failed.push((message, PublisherError::NonRetryable(anyhow!("refused"))));
            } else if rng.random_bool(trouble) {
                line += "!busy";
                let error = match rng.random_bool(0.3) {
                    true => PublisherError::Connection(anyhow!("lost")),
                    false => PublisherError::Retryable(anyhow!("busy")),
                };
                failed.push((message, error));
            } else if self.replies && rng.random_bool(0.7) {
                line += "!answered";
                responses.push(message);
            } else if self.flush_every.is_some() {
                self.unflushed.lock().unwrap().extend(ids);
            } else {
                self.arrived(ids);
            }
        }
        line += if whole { " then Err" } else { "" };
        output.trace.push(format!("    {}:{line}", self.name()));
        match whole {
            true => Err(PublisherError::Connection(anyhow!("lost"))),
            false if failed.is_empty() && responses.is_empty() => Ok(SentBatch::Ack),
            false => Ok(SentBatch::Partial {
                responses: (!responses.is_empty()).then_some(responses),
                failed,
            }),
        }
    }

    async fn pause(&self) {
        let wait = self.output.rng.lock().unwrap().random_range(0..6);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

#[async_trait]
impl MessagePublisher for Sink {
    fn requires_ordered_publish(&self) -> bool {
        self.ordered
    }

    fn deferred_commit_interval(&self) -> Option<Duration> {
        self.flush_every
    }

    async fn send_batch(&self, messages: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
        self.pause().await;
        let sent = self.take(messages);
        self.pause().await;
        sent
    }

    async fn flush(&self) -> anyhow::Result<()> {
        let ids = std::mem::take(&mut *self.unflushed.lock().unwrap());
        self.pause().await;
        let trouble = if self.output.faults() { self.output.trouble } else { 0.0 };
        // What a failed flush held is gone.
        let failed = self.output.rng.lock().unwrap().random_bool(trouble);
        let what = if failed { "loses" } else { "wrote" };
        self.output.trace.push(format!("    {} {what} {ids:?}", self.name()));
        anyhow::ensure!(!failed, "injected flush error");
        self.arrived(ids);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn outputs() -> &'static Mutex<HashMap<u64, Arc<Output>>> {
    static OUTPUTS: OnceLock<Mutex<HashMap<u64, Arc<Output>>>> = OnceLock::new();
    OUTPUTS.get_or_init(Default::default)
}

#[derive(Debug)]
struct Factory;

#[async_trait]
impl CustomEndpointFactory for Factory {
    async fn create_consumer(&self, _: &str, _: &Value) -> anyhow::Result<Box<dyn MessageConsumer>> {
        anyhow::bail!("output only")
    }

    async fn create_publisher(&self, _: &str, config: &Value) -> anyhow::Result<Box<dyn MessagePublisher>> {
        let output = outputs().lock().unwrap()[&config["seed"].as_u64().unwrap()].clone();
        let trouble = if output.faults() { output.trouble / 2.0 } else { 0.0 };
        anyhow::ensure!(!output.rng.lock().unwrap().random_bool(trouble), "cannot connect");
        Ok(Box::new(Sink {
            node: config["node"].as_u64().unwrap() as usize,
            dead_letters: config["dlq"] == true,
            ordered: config["ordered"] == true,
            replies: config["replies"] == true,
            flush_every: config["flush_ms"].as_u64().map(Duration::from_millis),
            unflushed: Default::default(),
            last: Default::default(),
            run: output.run.load(Ordering::Relaxed),
            output,
        }))
    }
}

/// Builds a random output and what is known about it.
struct Builder<'a> {
    rng: &'a mut StdRng,
    seed: u64,
    nodes: usize,
    /// `weak_join` leaves no single group to route by.
    routes: bool,
    buffered: bool,
}

impl Builder<'_> {
    fn sink(&mut self, key: usize, replies: bool) -> (Kind, Value) {
        let flush = self.rng.random_bool(0.2).then(|| self.rng.random_range(1..30));
        let config = json!({ "seed": self.seed, "node": key, "replies": replies,
            "ordered": self.rng.random_bool(0.3), "flush_ms": flush });
        (Kind::Sink, json!({ "custom": { "name": FACTORY, "config": config } }))
    }

    fn node(&mut self, depth: usize, replies: bool) -> (Node, Value) {
        let key = self.nodes;
        self.nodes += 1;
        let choice = if depth == 0 || replies { 0 } else { self.rng.random_range(0..5) };
        let (kind, mut endpoint) = match choice {
            2 => {
                let legs = (0..self.rng.random_range(1..4)).map(|_| self.node(depth - 1, false));
                let (legs, configs): (Vec<_>, Vec<_>) = legs.collect();
                (Kind::Fanout(legs), json!({ "fanout": configs }))
            }
            3 if self.routes => {
                let (mut cases, mut configs) = (HashMap::new(), serde_json::Map::new());
                for group in 0..self.rng.random_range(1..4) {
                    let (case, config) = self.node(depth - 1, false);
                    cases.insert(group, case);
                    configs.insert(group.to_string(), config);
                }
                let default = self.rng.random_bool(0.6).then(|| self.node(depth - 1, false));
                let (default, config) = default.unzip();
                let config = json!({ "metadata_key": "group", "cases": configs, "default": config });
                (Kind::Switch(cases, default.map(Box::new)), json!({ "switch": config }))
            }
            4 => {
                let (to, to_config) = self.node(0, true);
                let (forward, forward_config) = self.node(depth - 1, false);
                let config = json!({ "to": to_config, "forward_to": forward_config });
                (Kind::Request(Box::new(to), Box::new(forward)), json!({ "request": config }))
            }
            _ => self.sink(key, replies),
        };
        let letters = json!({ "custom": { "name": FACTORY,
            "config": { "seed": self.seed, "node": key, "dlq": true } } });
        let mut around = vec![
            json!({ "retry": { "max_attempts": self.rng.random_range(1..5),
                "initial_interval_ms": 1, "max_interval_ms": 5 } }),
            json!({ "dlq": { "endpoint": letters } }),
            json!({ "buffer": { "max_messages": self.rng.random_range(1..9), "max_delay_ms": 2 } }),
            json!({ "timeout": { "timeout_ms": self.rng.random_range(100..400) } }),
            json!({ "delay": { "delay_ms": 1 } }),
            json!({ "limiter": { "messages_per_second": 10000 } }),
        ];
        around.shuffle(self.rng);
        around.truncate(self.rng.random_range(0..=2));
        let has = |name: &str| around.iter().any(|entry| entry.get(name).is_some());
        let dlq = has("dlq");
        self.buffered |= has("buffer");
        endpoint["middlewares"] = json!(around);
        (Node { key, dlq, kind }, endpoint)
    }
}

struct Driver {
    /// A `timeout` too short for the first batch rightly fails a drain.
    may_time_out: bool,
    /// Why the last run failed.
    failure: Option<String>,
    route: Route,
    name: String,
    output: Arc<Output>,
    rng: StdRng,
}

async fn ended(handle: &RouteHandle) {
    while handle.outcome().is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

impl Driver {
    fn options(&mut self, exit_on_empty: bool) -> RouteOptions {
        RouteOptions {
            concurrency: self.route.options.concurrency,
            batch_size: self.rng.random_range(1..12),
            commit_concurrency_limit: self.rng.random_range(1..6),
            reconnect_interval_ms: self.rng.random_range(1..20),
            empty_batch_delay_ms: self.rng.random_range(0..10),
            exit_on_empty,
            ..Default::default()
        }
    }

    /// Runs the route until it ends by itself or, after `stop`, is stopped.
    async fn run(&mut self, exit_on_empty: bool, stop: Option<Duration>) -> anyhow::Result<RouteOutcome> {
        let options = self.options(exit_on_empty);
        self.output.trace.push(format!(
            "run concurrency={} batch={} commits={} exit_on_empty={exit_on_empty} stop={stop:?}",
            options.concurrency, options.batch_size, options.commit_concurrency_limit
        ));
        let route = self.route.clone().with_options(options);
        let started = tokio::time::timeout(HANG, route.run(&self.name)).await;
        let handle = match started.map_err(|_| anyhow!("the start hangs"))? {
            Ok(handle) => handle,
            Err(error) => {
                self.output.trace.push(format!("not started: {error:#}"));
                self.output.run.fetch_add(1, Ordering::Relaxed);
                anyhow::ensure!(self.output.faults(), "not started: {error:#}");
                return Ok(RouteOutcome::Failed);
            }
        };
        let stopped = match stop {
            Some(after) => tokio::time::timeout(after, ended(&handle)).await.is_err(),
            None => false,
        };
        if stopped {
            self.output.trace.push("stop".into());
            handle.stop().await;
        }
        let ended = tokio::time::timeout(HANG, ended(&handle)).await;
        ended.map_err(|_| anyhow!("the route does not end, stopped: {stopped}"))?;
        let outcome = handle.outcome().expect("an outcome");
        self.failure = handle.status().error;
        let joined = tokio::time::timeout(HANG, handle.join()).await;
        joined.map_err(|_| anyhow!("the join hangs"))??;
        self.output.trace.push(format!("ended: {outcome:?}"));
        self.output.run.fetch_add(1, Ordering::Relaxed);
        if outcome == RouteOutcome::Completed {
            self.all_acked()?;
        }
        Ok(outcome)
    }

    /// A commit that fails while a drained route disconnects leaves messages unacked, but all
    /// of them were sent.
    fn all_acked(&self) -> anyhow::Result<()> {
        for source in &self.output.sources {
            let shared = source.shared.lock().unwrap();
            let open = |&index: &usize| {
                let settled = shared.commit_failed && source.may_ack(&shared, index);
                shared.log[index].0 != State::Acked && !settled
            };
            let left = (0..shared.log.len()).filter(open);
            let left: Vec<_> = left.map(|index| &shared.log[index]).collect();
            anyhow::ensure!(left.is_empty(), "completed without an ack for {left:?}");
        }
        Ok(())
    }

    async fn drive(&mut self) -> anyhow::Result<()> {
        for _ in 0..self.rng.random_range(0..4) {
            let drains = self.rng.random_bool(0.3);
            let stop = Duration::from_millis(self.rng.random_range(0..150));
            let stop = (!drains || self.rng.random_bool(0.5)).then_some(stop);
            self.run(drains, stop).await?;
        }
        for source in &self.output.sources {
            source.shared.lock().unwrap().faults = false;
        }
        let outcome = self.run(true, None).await?;
        let why = self.failure.as_deref().unwrap_or_default();
        let timed_out = self.may_time_out && why.contains("send did not complete within");
        let failed = outcome == RouteOutcome::Failed && timed_out;
        anyhow::ensure!(failed || outcome == RouteOutcome::Completed, "the last drain: {outcome:?}, {why}");
        Ok(())
    }
}

async fn run(seed: u64) -> Result<(), (String, String)> {
    let mut rng = StdRng::seed_from_u64(seed);
    let trace = Trace::default();
    let (mut sources, mut inputs, mut keys, mut next_id) = (Vec::new(), Vec::new(), Vec::new(), 0);
    let phases = if rng.random_bool(0.2) { rng.random_range(2..4) } else { 1 };
    let mut joins = false;
    for phase in 1..=phases {
        // Apart from the seeds of the tests that share the source.
        let key = seed | phase << 48;
        let packed = rng.random_bool(0.2);
        let stack = source::stack(&mut rng, key, packed);
        joins |= stack.iter().any(|entry| entry.get("weak_join").is_some());
        let traits = Traits::random(&mut rng, &stack, packed);
        let world = World::random(&mut rng, traits, key, &mut next_id, trace.clone());
        source::worlds().lock().unwrap().insert(key, world.clone());
        inputs.push(json!({
            "custom": { "name": source::FACTORY, "config": { "seed": key } }, "middlewares": stack
        }));
        keys.push(key);
        sources.push(world);
    }
    let input = match phases {
        1 => inputs.remove(0),
        _ => json!({ "sequence": { "endpoints": inputs } }),
    };
    let mut builder = Builder { rng: &mut rng, seed, nodes: 0, routes: !joins, buffered: false };
    let (root, output_config) = builder.node(2, false);
    let buffered = builder.buffered;
    let trouble = [0.0, 0.03, 0.15][rng.random_range(0..3)];
    let concurrency = rng.random_range(1..5);
    let ordered = sources.iter().all(|source| source.traits.ordered);
    let output = Arc::new(Output {
        root,
        sources,
        seen: Default::default(),
        rng: Mutex::new(StdRng::seed_from_u64(!seed)),
        trouble,
        in_order: ordered && !joins && !buffered && trouble == 0.0,
        concurrency,
        run: AtomicUsize::new(0),
        trace: trace.clone(),
    });
    // What no `switch` case takes is settled from the start.
    output.settle(&Seen::default(), 0..next_id);
    outputs().lock().unwrap().insert(seed, output.clone());
    let config = json!({ "input": input, "output": output_config, "concurrency": concurrency });
    let mut driver = Driver {
        may_time_out: config.to_string().contains(r#""timeout":"#),
        failure: None,
        route: serde_json::from_value(config.clone()).expect("a valid route"),
        name: format!("random-route-{seed}"),
        output: output.clone(),
        rng,
    };
    let result = driver.drive().await;
    outputs().lock().unwrap().remove(&seed);
    keys.iter().for_each(|key| drop(source::worlds().lock().unwrap().remove(key)));
    let mut problems = Vec::new();
    for source in &output.sources {
        problems.extend(source.shared.lock().unwrap().violations.clone());
    }
    problems.extend(result.err().map(|error| format!("{error:#}")));
    if problems.is_empty() {
        return Ok(());
    }
    problems.truncate(4);
    let traits: Vec<_> = output.sources.iter().map(|source| source.traits).collect();
    let what = format!("seed {seed}: {}\n  {config}\n  {traits:?}", problems.join("; "));
    Err((what, trace.text()))
}

#[test]
fn random_routes_lose_nothing_and_always_end() {
    source::register();
    register_endpoint_factory(FACTORY, Arc::new(Factory)).expect("register");
    source::run_seeds(SEEDS, run);
}
