//! Random stacks of input middlewares under random cancellations, nacks, read errors, failed
//! commits, reconnects and a drain, over a source that knows what may be acked. Runs in virtual
//! time, so a hang shows at once, and every failure names the seed that repeats it:
//! `MQB_RANDOM_SEED=17 cargo test --lib --features full random_stacks`.

use std::any::Any;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde_json::{Value, json};

use crate::CanonicalMessage;
use crate::extensions::register_endpoint_factory;
use crate::models::{Endpoint, PackFormat};
use crate::support::pack::Packer;
use crate::traits::{
    BatchCommitFunc, BoxFuture, ConsumerError, CustomEndpointFactory, MessageConsumer,
    MessageDisposition, MessagePublisher, ReceivedBatch,
};

pub(super) const FACTORY: &str = "random_stack_source";
const SEEDS: u64 = 3000;
/// Virtual time, so far beyond anything a stack may wait for.
const HANG: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum State {
    Ready,
    Locked,
    Acked,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Traits {
    /// An ack settles everything before it, and a nack ends the connection.
    pub(super) ordered: bool,
    /// Reads and commits take turns on one connection.
    one_connection: bool,
    /// A drain ends only once nothing is uncommitted.
    end_waits: bool,
    cancel_safe: bool,
    pub(super) packed: bool,
    pub(super) filtered: bool,
    read_errors: f64,
    commit_errors: f64,
}

/// What happened, in order, over all endpoints of a run.
#[derive(Clone, Default)]
pub(super) struct Trace(Arc<Mutex<Vec<String>>>);

impl Trace {
    pub(super) fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }

    pub(super) fn text(&self) -> String {
        self.0.lock().unwrap().join("\n")
    }
}

pub(super) struct Shared {
    pub(super) log: Vec<(State, Vec<u64>)>,
    pub(super) connection: usize,
    broken: bool,
    /// A commit of the current connection failed.
    pub(super) commit_failed: bool,
    /// Ids that may be acked: the driver, or every sink they go to, is done with them.
    pub(super) acked: HashSet<u64>,
    pub(super) violations: Vec<String>,
    rng: StdRng,
    /// Faults stop for the final drain.
    pub(super) faults: bool,
    trace: Trace,
}

pub(super) struct World {
    pub(super) traits: Traits,
    lane: tokio::sync::Mutex<()>,
    pub(super) shared: Mutex<Shared>,
}

impl Traits {
    pub(super) fn random(rng: &mut StdRng, stack: &[Value], packed: bool) -> Self {
        let has = |name: &str| stack.iter().any(|entry| entry.get(name).is_some());
        Self {
            ordered: rng.random_bool(0.5),
            one_connection: rng.random_bool(0.3),
            end_waits: rng.random_bool(0.3),
            cancel_safe: has("buffer") || rng.random_bool(0.5),
            packed,
            filtered: has("filter"),
            read_errors: [0.0, 0.05][rng.random_range(0..2)],
            commit_errors: [0.0, 0.1][rng.random_range(0..2)],
        }
    }
}

impl World {
    /// A source with ids from `next_id` on, which is moved behind them.
    pub(super) fn random(rng: &mut StdRng, traits: Traits, seed: u64, next_id: &mut u64, trace: Trace) -> Arc<Self> {
        let log = (0..rng.random_range(1..40))
            .map(|_| {
                let first = *next_id;
                *next_id += if traits.packed { rng.random_range(1..8) } else { 1 };
                (State::Ready, (first..*next_id).collect())
            })
            .collect();
        Arc::new(Self {
            traits,
            lane: Default::default(),
            shared: Mutex::new(Shared {
                log,
                connection: 0,
                broken: false,
                commit_failed: false,
                acked: HashSet::new(),
                violations: Vec::new(),
                rng: StdRng::seed_from_u64(!seed),
                faults: true,
                trace,
            }),
        })
    }

    pub(super) fn may_ack(&self, shared: &Shared, index: usize) -> bool {
        let settled = |id: &u64| shared.acked.contains(id) || (self.traits.filtered && !keep(*id));
        shared.log[index].1.iter().all(settled)
    }

    fn ack(&self, shared: &mut Shared, index: usize) {
        if shared.log[index].0 != State::Acked && !self.may_ack(shared, index) {
            let ids = shared.log[index].1.clone();
            shared.trace.push(format!("    source: {ids:?} ACKED TOO EARLY"));
            shared.violations.push(format!("{ids:?} acked too early"));
        }
        shared.log[index].0 = State::Acked;
    }

    fn settle(&self, indices: &[usize], connection: usize, dispositions: Vec<MessageDisposition>) -> anyhow::Result<()> {
        let mut shared = self.shared.lock().unwrap();
        let shared = &mut *shared;
        if indices.len() != dispositions.len() {
            let (got, want) = (dispositions.len(), indices.len());
            (shared.violations).push(format!("{got} dispositions for {want} messages"));
        }
        let ids: Vec<_> = indices.iter().map(|&index| &shared.log[index].1).collect();
        let line = format!("    source: commit {ids:?} {dispositions:?}");
        shared.trace.push(line);
        anyhow::ensure!(shared.connection == connection, "the connection is closed");
        if self.traits.ordered && shared.broken {
            anyhow::bail!("the connection is lost");
        }
        if shared.faults && shared.rng.random_bool(self.traits.commit_errors) {
            // Sometimes only this commit fails, and a later one could pass it.
            shared.broken = shared.rng.random_bool(0.5);
            shared.commit_failed = true;
            anyhow::bail!("injected commit error");
        }
        for (&index, disposition) in indices.iter().zip(dispositions) {
            let nack = matches!(disposition, MessageDisposition::Nack);
            if self.traits.ordered {
                if nack {
                    shared.broken = true;
                    anyhow::bail!("nacked");
                }
                (0..=index).for_each(|earlier| self.ack(shared, earlier));
            } else if nack {
                shared.log[index].0 = State::Ready;
            } else {
                self.ack(shared, index);
            }
        }
        Ok(())
    }
}

pub(super) fn keep(id: u64) -> bool {
    !id.is_multiple_of(3)
}

struct Source {
    world: Arc<World>,
    connection: usize,
    exit_on_empty: bool,
}

impl Drop for Source {
    fn drop(&mut self) {
        let mut shared = self.world.shared.lock().unwrap();
        if shared.connection == self.connection {
            shared.connection += 1;
            for (state, _) in &mut shared.log {
                if *state == State::Locked {
                    *state = State::Ready;
                }
            }
        }
    }
}

impl Source {
    /// The next batch, an empty one at the end of a drain, or `None` to look again later.
    fn take(&self, max: usize) -> Result<Option<ReceivedBatch>, ConsumerError> {
        let traits = self.world.traits;
        let mut shared = self.world.shared.lock().unwrap();
        let shared = &mut *shared;
        if shared.broken || (shared.faults && shared.rng.random_bool(traits.read_errors)) {
            shared.broken = true;
            return Err(ConsumerError::Connection(anyhow::anyhow!("injected")));
        }
        let limit = shared.rng.random_range(1..=max);
        let taken: Vec<usize> = (0..shared.log.len())
            .filter(|&index| shared.log[index].0 == State::Ready)
            .take(limit)
            .collect();
        if taken.is_empty() {
            let open = shared.log.iter().any(|(state, _)| *state == State::Locked);
            let ended = self.exit_on_empty && !(open && traits.end_waits);
            return Ok(ended.then(ReceivedBatch::empty));
        }
        let ids: Vec<_> = taken.iter().map(|&index| &shared.log[index].1).collect();
        let line = format!("    source: read {ids:?}");
        shared.trace.push(line);
        let mut messages = Vec::new();
        for &index in &taken {
            shared.log[index].0 = State::Locked;
            messages.push(message(&shared.log[index].1, traits.packed));
        }
        let (world, connection) = (Arc::clone(&self.world), self.connection);
        let commit: BatchCommitFunc = Box::new(move |dispositions| {
            Box::pin(async move {
                let _turn = match world.traits.one_connection {
                    true => Some(world.lane.lock().await),
                    false => None,
                };
                world.settle(&taken, connection, dispositions)
            })
        });
        Ok(Some(ReceivedBatch { messages, commit }))
    }
}

#[async_trait]
impl MessageConsumer for Source {
    fn commit_requires_order(&self) -> bool {
        self.world.traits.ordered
    }

    fn receive_is_cancel_safe(&self) -> bool {
        self.world.traits.cancel_safe
    }

    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }

    async fn receive_batch(&mut self, max: usize) -> Result<ReceivedBatch, ConsumerError> {
        let world = Arc::clone(&self.world);
        loop {
            let _turn = match world.traits.one_connection {
                true => Some(world.lane.lock().await),
                false => None,
            };
            let wait = world.shared.lock().unwrap().rng.random_range(0..4);
            if wait > 0 {
                tokio::time::sleep(Duration::from_millis(wait - 1)).await;
            }
            if let Some(batch) = self.take(max)? {
                return Ok(batch);
            }
            // Reads that find nothing give up their turn, as a polling source does.
            drop(_turn);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn message(ids: &[u64], packed: bool) -> CanonicalMessage {
    let one = |id: &u64| {
        CanonicalMessage::new(
            json!({ "id": id, "keep": keep(*id) }).to_string().into_bytes(),
            Some(u128::from(*id) + 1),
        )
        .with_metadata_kv("group", (id % 4).to_string())
    };
    if !packed {
        return one(&ids[0]);
    }
    let messages: Vec<_> = ids.iter().map(one).collect();
    let payload = Packer::new(PackFormat::Mqb, true).pack(&messages);
    CanonicalMessage::new_bytes(payload, None)
}

type Worlds = Mutex<std::collections::HashMap<u64, Arc<World>>>;

pub(super) fn worlds() -> &'static Worlds {
    static WORLDS: OnceLock<Worlds> = OnceLock::new();
    WORLDS.get_or_init(Default::default)
}

#[derive(Debug)]
struct Factory;

#[async_trait]
impl CustomEndpointFactory for Factory {
    async fn create_consumer(&self, _: &str, config: &Value) -> anyhow::Result<Box<dyn MessageConsumer>> {
        let world = worlds().lock().unwrap()[&config["seed"].as_u64().unwrap()].clone();
        let mut shared = world.shared.lock().unwrap();
        shared.broken = false;
        shared.commit_failed = false;
        let connection = shared.connection;
        drop(shared);
        Ok(Box::new(Source {
            world,
            connection,
            exit_on_empty: false,
        }))
    }

    async fn create_publisher(&self, _: &str, _: &Value) -> anyhow::Result<Box<dyn MessagePublisher>> {
        anyhow::bail!("input only")
    }
}

/// Registers the source once for all tests that use it.
pub(super) fn register() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| register_endpoint_factory(FACTORY, Arc::new(Factory)).expect("register"));
}

/// A stack as in a route's `middlewares`: the last entry is the one next to the source.
pub(super) fn stack(rng: &mut StdRng, seed: u64, packed: bool) -> Vec<Value> {
    let stateless = [
        json!({ "id": "%{payload:id}" }),
        json!({ "metadata": { "set": { "tenant": "acme" } } }),
        json!({ "transform": { "expression": "{ id: id, keep: keep }" } }),
        json!({ "lookup": { "from": { "static": { "body": "{\"tier\":\"gold\"}", "raw": true } }, "into": "customer" } }),
    ];
    let holding = [
        json!({ "filter": "keep == true" }),
        json!({ "deduplication": { "store": format!("memory://random-{seed}"), "ttl_seconds": 3600, "key": "%{payload:id}" } }),
        json!({ "delay": { "delay_ms": 1 } }),
        json!({ "limiter": { "messages_per_second": 10000 } }),
        json!({ "aggregate": { "consistency": "single_writer", "key": "%{payload:keep}", "into": "n", "fields": { "count": "count" } } }),
    ];
    let mut pick = |from: &[Value], most: usize| -> Vec<Value> {
        let count = rng.random_range(0..=most);
        let mut left = from.to_vec();
        (0..count).map(|_| left.remove(rng.random_range(0..left.len()))).collect()
    };
    let mut stack = pick(&[json!({ "weak_join": { "group_by": "group", "expected_count": 2, "timeout_ms": 1 } })], 1);
    let parallel = pick(&[json!({ "parallel": { "max_in_flight": 3 } })], 1);
    if parallel.is_empty() {
        stack.extend(pick(&stateless, 1));
    } else {
        stack.retain(|_| false);
        stack.extend(pick(&stateless, 2));
        stack.extend(parallel);
    }
    stack.extend(pick(&holding, 3));
    if packed {
        stack.push(json!({ "unpack": {} }));
    } else if rng.random_bool(0.2) {
        stack.push(json!({ "buffer": { "max_messages": 6, "max_delay_ms": 3 } }));
    }
    stack
}

pub(super) fn ids(value: &Value, found: &mut Vec<u64>) {
    match value {
        Value::Array(values) => values.iter().for_each(|value| ids(value, found)),
        Value::Object(fields) => found.extend(fields.get("id").and_then(Value::as_u64)),
        _ => {}
    }
}

struct Open {
    ids: Vec<Vec<u64>>,
    commit: BatchCommitFunc,
}

struct Driver {
    world: Arc<World>,
    endpoint: Endpoint,
    rng: StdRng,
    joins: bool,
    parallel: bool,
    dedup: bool,
    last_id: Option<u64>,
}

impl Driver {
    async fn open(&mut self) -> anyhow::Result<Box<dyn MessageConsumer>> {
        self.last_id = None;
        let consumer = self.endpoint.create_consumer("random").await?;
        if let Some(hook) = consumer.on_connect_hook() {
            hook.await?;
        }
        Ok(consumer)
    }

    fn opened(&mut self, batch: ReceivedBatch) -> anyhow::Result<Open> {
        let mut all = Vec::new();
        for message in &batch.messages {
            let mut found = Vec::new();
            ids(&serde_json::from_slice(&message.payload)?, &mut found);
            anyhow::ensure!(!found.is_empty(), "a message without an id");
            all.push(found);
        }
        self.note(format!("  got {all:?}"));
        if self.world.traits.ordered && !self.joins {
            for id in all.iter().flatten().copied() {
                let last = self.last_id.replace(id);
                anyhow::ensure!(last < Some(id), "{id} arrived after {last:?}");
            }
        }
        Ok(Open {
            ids: all,
            commit: batch.commit,
        })
    }

    fn note(&self, line: String) {
        self.world.shared.lock().unwrap().trace.push(line);
    }

    /// Settles a batch; `false` when the connection has to be replaced.
    async fn commit(&mut self, open: Open, nacks: f64) -> anyhow::Result<bool> {
        let mut dispositions = Vec::new();
        for ids in &open.ids {
            // Nothing behind a nack is acked on an ordered source.
            let after_nack = self.world.traits.ordered && !dispositions.is_empty()
                && matches!(dispositions.last(), Some(MessageDisposition::Nack));
            if after_nack || self.rng.random_bool(nacks) {
                dispositions.push(MessageDisposition::Nack);
            } else {
                self.world.shared.lock().unwrap().acked.extend(ids);
                dispositions.push(MessageDisposition::Ack);
            }
        }
        self.note(format!("  commit {:?} {dispositions:?}", open.ids));
        let done = tokio::time::timeout(HANG, (open.commit)(dispositions)).await;
        let done = done.map_err(|_| anyhow::anyhow!("a commit hangs"))?;
        self.note(format!("  committed: {done:?}"));
        Ok(done.is_ok())
    }

    /// `false` when the source could not be told what to redeliver.
    async fn close(&mut self, consumer: &dyn MessageConsumer) -> anyhow::Result<bool> {
        let mut clean = true;
        if let Some(hook) = consumer.on_disconnect_hook() {
            let hook: BoxFuture<'_, _> = hook;
            let done = tokio::time::timeout(HANG, hook).await;
            let done = done.map_err(|_| anyhow::anyhow!("the disconnect hangs"))?;
            self.note(format!("  disconnected: {done:?}"));
            clean = done.is_ok();
        }
        Ok(clean)
    }

    /// What is still locked although nothing is left open and the source never failed.
    fn stranded(&self) -> BTreeSet<u64> {
        let shared = self.world.shared.lock().unwrap();
        if self.world.traits.ordered || shared.broken {
            return BTreeSet::new();
        }
        (shared.log.iter().filter(|(state, _)| *state == State::Locked))
            .flat_map(|(_, ids)| ids.clone())
            .collect()
    }

    async fn random_phase(&mut self) -> anyhow::Result<()> {
        for _ in 0..self.rng.random_range(1..5) {
            self.note("connect".to_string());
            let mut consumer = self.open().await?;
            let max = self.rng.random_range(1..12);
            let mut open: Vec<Open> = Vec::new();
            let mut clean = true;
            for _ in 0..self.rng.random_range(1..25) {
                if self.rng.random_bool(0.6) {
                    let wait = Duration::from_millis(self.rng.random_range(0..12));
                    match tokio::time::timeout(wait, consumer.receive_batch(max)).await {
                        Ok(Ok(batch)) if batch.messages.is_empty() => {}
                        Ok(Ok(batch)) => {
                            let batch = self.opened(batch)?;
                            open.push(batch);
                        }
                        Ok(Err(error)) => {
                            self.note(format!("  read failed: {error}"));
                            clean = false;
                            break;
                        }
                        Err(_) => {
                            self.note("  read cancelled".to_string());
                            // Cancelled while it waits for the claim of an earlier delivery,
                            // `deduplication` leaves its batch to the source's own timeout.
                            clean &= !self.dedup;
                            if !consumer.receive_is_cancel_safe() {
                                break;
                            }
                        }
                    }
                } else if !open.is_empty() {
                    let next = match self.world.traits.ordered {
                        true => 0,
                        false => self.rng.random_range(0..open.len()),
                    };
                    if !self.commit(open.remove(next), 0.1).await? {
                        clean = false;
                        break;
                    }
                }
            }
            // A route settles what it was handed; a crash or an abort drops it.
            clean = clean && self.rng.random_bool(0.7);
            for batch in open {
                clean = clean && self.commit(batch, 0.1).await?;
            }
            clean &= self.close(consumer.as_ref()).await?;
            // `weak_join` reads ahead, and closing it cancels that read as above.
            clean &= !(self.dedup && self.joins);
            let mut stranded = self.stranded();
            if self.joins && self.world.traits.filtered {
                // Nor does the ack of a filtered-out message always survive that.
                stranded.retain(|id| keep(*id));
            }
            anyhow::ensure!(
                !clean || self.parallel || stranded.is_empty(),
                "{stranded:?} stay locked after a clean stop"
            );
        }
        Ok(())
    }

    async fn drain(&mut self) -> anyhow::Result<()> {
        self.world.shared.lock().unwrap().faults = false;
        self.note("drain".to_string());
        let mut consumer = self.open().await?;
        consumer.set_exit_on_empty(true);
        let max = self.rng.random_range(1..12);
        loop {
            let read = tokio::time::timeout(HANG, consumer.receive_batch(max)).await;
            let batch = read.map_err(|_| anyhow::anyhow!("a read hangs"))??;
            if batch.messages.is_empty() {
                break;
            }
            let batch = self.opened(batch)?;
            anyhow::ensure!(self.commit(batch, 0.0).await?, "a commit failed");
        }
        self.close(consumer.as_ref()).await?;
        let shared = self.world.shared.lock().unwrap();
        let left: Vec<_> = (shared.log.iter())
            .filter(|(state, _)| *state != State::Acked)
            .collect();
        anyhow::ensure!(left.is_empty(), "not acked after the drain: {left:?}");
        Ok(())
    }
}

/// Runs one seed. An error carries what is needed to understand it.
async fn run(seed: u64) -> Result<(), (String, String)> {
    let mut rng = StdRng::seed_from_u64(seed);
    let packed = rng.random_bool(0.3);
    let stack = stack(&mut rng, seed, packed);
    let has = |name: &str| stack.iter().any(|entry| entry.get(name).is_some());
    let traits = Traits::random(&mut rng, &stack, packed);
    let trace = Trace::default();
    let world = World::random(&mut rng, traits, seed, &mut 0, trace.clone());
    worlds().lock().unwrap().insert(seed, world.clone());
    let endpoint = json!({
        "custom": { "name": FACTORY, "config": { "seed": seed } }, "middlewares": stack
    });
    let mut driver = Driver {
        endpoint: serde_json::from_value(endpoint).expect("a valid stack"),
        parallel: has("parallel"),
        joins: has("weak_join"),
        dedup: has("deduplication"),
        world: world.clone(),
        rng,
        last_id: None,
    };
    let mut result = driver.random_phase().await;
    if result.is_ok() {
        result = driver.drain().await;
    }
    worlds().lock().unwrap().remove(&seed);
    let mut problems = world.shared.lock().unwrap().violations.clone();
    problems.extend(result.err().map(|error| format!("{error:#}")));
    if problems.is_empty() {
        return Ok(());
    }
    let what = format!("seed {seed}: {}\n  {}\n  {traits:?}", problems.join("; "), json!(stack));
    Err((what, trace.text()))
}

#[test]
fn random_stacks_lose_nothing_and_never_hang() {
    register();
    run_seeds(SEEDS, run);
}

/// Runs `run` for each seed, or only for `MQB_RANDOM_SEED` (`17` or `5000..9000`), and shows
/// what failed.
pub(super) fn run_seeds<R>(count: u64, run: impl Fn(u64) -> R + Sync)
where
    R: Future<Output = Result<(), (String, String)>>,
{
    let number = |seed: &str| seed.parse::<u64>().expect("a number");
    let seeds = match std::env::var("MQB_RANDOM_SEED").ok() {
        Some(seeds) => match seeds.split_once("..") {
            Some((start, end)) => number(start)..number(end),
            None => number(&seeds)..number(&seeds) + 1,
        },
        None => 0..count,
    };
    let next = AtomicU64::new(seeds.start);
    let work = || {
        let mut failed = Vec::new();
        loop {
            let seed = next.fetch_add(1, Ordering::Relaxed);
            if seed >= seeds.end {
                return failed;
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("runtime");
            let result = runtime.block_on(run(seed));
            failed.extend(result.err().map(|(what, trace)| (seed, what, trace)));
        }
    };
    let mut failed = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4).map(|_| scope.spawn(work)).collect();
        let results = threads.into_iter().map(|thread| thread.join().unwrap());
        results.flatten().collect::<Vec<_>>()
    });
    failed.sort();
    let Some((_, _, trace)) = failed.first() else {
        return;
    };
    let shown: Vec<&str> = failed.iter().take(20).map(|(_, what, _)| what.as_str()).collect();
    panic!("{} seeds failed\n{}\n\nThe first:\n{trace}", failed.len(), shown.join("\n"));
}
