//! Random stacks of output middlewares over a sink and a dead-letter target that fail whole
//! batches, single messages, or only the answer. Whatever a stack reports, the route acts on
//! it, so a message it does not name as failed must have arrived. Runs in virtual time:
//! `MQB_RANDOM_SEED=17 cargo test --lib --features full random_outputs`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};
use serde_json::{Value, json};

use super::retry::RETRY_ATTEMPT_KEY;
use crate::CanonicalMessage;
use crate::endpoints::create_publisher_from_route;
use crate::extensions::register_endpoint_factory;
use crate::models::{Endpoint, PackFormat};
use crate::support::pack::{PACK_COUNT_KEY, UnpackLimits, unpack};
use crate::traits::{
    CustomEndpointFactory, MessageConsumer, MessagePublisher, PublisherError, SentBatch,
};

const FACTORY: &str = "random_output_sink";
const SEEDS: u64 = 3000;
const HANG: Duration = Duration::from_secs(600);

/// The sink refuses these for good.
fn poison(id: u64) -> bool {
    id % 7 == 5
}

fn keep(id: u64) -> bool {
    !id.is_multiple_of(3)
}

#[derive(Default)]
struct Seen {
    arrived: BTreeMap<u64, usize>,
    dead: BTreeSet<u64>,
    /// Refused for good, itself or in one envelope with a poisonous one.
    refused: BTreeSet<u64>,
    /// How often the sink failed a message that it could have taken.
    failed: BTreeMap<u64, usize>,
    violations: Vec<String>,
    trace: Vec<String>,
}

struct World {
    seen: Mutex<Seen>,
    rng: Mutex<StdRng>,
    faults: Mutex<bool>,
    /// `transform` entries, each of which must have been applied, and only a `retry` may do so again.
    transforms: u64,
    retry: bool,
    readable: bool,
    replies: bool,
}

impl World {
    fn note(&self, line: String) {
        self.seen.lock().unwrap().trace.push(line);
    }
}

struct Sink {
    world: Arc<World>,
    dead_letters: bool,
}

impl Sink {
    /// The messages inside one that the transport carries.
    fn logical(&self, message: &CanonicalMessage) -> Vec<(u64, Option<u64>)> {
        let field = |payload: &[u8], name: &str| {
            let value = serde_json::from_slice::<Value>(payload).ok()?;
            value.get(name)?.as_u64()
        };
        if message.get_metadata(PACK_COUNT_KEY).is_some() {
            let messages = unpack(PackFormat::Mqb, &message.payload, &UnpackLimits { max_messages: None }).expect("a packed batch");
            let one = |m: &CanonicalMessage| (field(&m.payload, "id").expect("id"), field(&m.payload, "n"));
            return messages.iter().map(one).collect();
        }
        vec![(message.message_id as u64 - 1, field(&message.payload, "n"))]
    }

    fn take(&self, messages: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
        let world = &self.world;
        let faults = *world.faults.lock().unwrap();
        let mut rng = world.rng.lock().unwrap();
        let mut seen = world.seen.lock().unwrap();
        let whole = if faults { rng.random_range(0..12) } else { 12 };
        let (mut failed, mut responses, mut line) = (Vec::new(), Vec::new(), String::new());
        for message in messages {
            let ids = self.logical(&message);
            line += &format!(" {:?}", ids.iter().map(|(id, _)| *id).collect::<Vec<_>>());
            let mut error = None;
            if !self.dead_letters && ids.iter().any(|(id, _)| poison(*id)) {
                error = Some(PublisherError::NonRetryable(anyhow!("refused")));
            } else if faults && (whole < 2 && rng.random_bool(0.7) || rng.random_bool(0.15)) {
                error = Some(match rng.random_range(0..6) {
                    0 => PublisherError::Connection(anyhow!("one lost its connection")),
                    1 if self.dead_letters => PublisherError::NonRetryable(anyhow!("no")),
                    _ => PublisherError::Retryable(anyhow!("busy")),
                });
            }
            line += match &error {
                None => "",
                Some(PublisherError::NonRetryable(_)) => "!refused",
                Some(PublisherError::Retryable(_)) => "!busy",
                Some(PublisherError::Connection(_)) => "!lost",
            };
            for (id, n) in &ids {
                if matches!(error, Some(PublisherError::NonRetryable(_))) {
                    seen.refused.insert(*id);
                }
                if error.is_some() || whole < 2 {
                    *seen.failed.entry(*id).or_default() += 1;
                }
                if error.is_some() {
                    continue;
                }
                if self.dead_letters {
                    seen.dead.insert(*id);
                } else {
                    *seen.arrived.entry(*id).or_default() += 1;
                    let again = world.retry && *n > Some(world.transforms);
                    if world.readable && !again && *n != Some(world.transforms) {
                        let what = format!("{id} transformed to {n:?} by {}", world.transforms);
                        seen.violations.push(what);
                    }
                }
            }
            match error {
                Some(error) => failed.push((message, error)),
                None if world.replies && rng.random_bool(0.5) => {
                    let body = format!("re:{}", ids[0].0);
                    responses.push(CanonicalMessage::new(body.into_bytes(), Some(message.message_id)));
                }
                None => {}
            }
        }
        let name = if self.dead_letters { "dlq" } else { "sink" };
        let whole = match whole {
            0 => " then Err(Connection)",
            1 => " then Err(Retryable)",
            _ => "",
        };
        seen.trace.push(format!("    {name}:{line}{whole}"));
        match whole {
            " then Err(Connection)" => Err(PublisherError::Connection(anyhow!("lost"))),
            " then Err(Retryable)" => Err(PublisherError::Retryable(anyhow!("busy"))),
            _ if failed.is_empty() && responses.is_empty() => Ok(SentBatch::Ack),
            _ => Ok(SentBatch::Partial {
                responses: (!responses.is_empty()).then_some(responses),
                failed,
            }),
        }
    }
}

#[async_trait]
impl MessagePublisher for Sink {
    async fn send_batch(&self, messages: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
        let pause = |world: &World| world.rng.lock().unwrap().random_range(0..6);
        tokio::time::sleep(Duration::from_millis(pause(&self.world))).await;
        let sent = self.take(messages);
        tokio::time::sleep(Duration::from_millis(pause(&self.world))).await;
        sent
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn worlds() -> &'static Mutex<HashMap<u64, Arc<World>>> {
    static WORLDS: OnceLock<Mutex<HashMap<u64, Arc<World>>>> = OnceLock::new();
    WORLDS.get_or_init(Default::default)
}

#[derive(Debug)]
struct Factory;

#[async_trait]
impl CustomEndpointFactory for Factory {
    async fn create_consumer(&self, _: &str, _: &Value) -> anyhow::Result<Box<dyn MessageConsumer>> {
        anyhow::bail!("output only")
    }

    async fn create_publisher(&self, _: &str, config: &Value) -> anyhow::Result<Box<dyn MessagePublisher>> {
        let world = worlds().lock().unwrap()[&config["seed"].as_u64().unwrap()].clone();
        let dead_letters = config["dlq"] == true;
        Ok(Box::new(Sink { world, dead_letters }))
    }
}

/// A stack as in a route's `middlewares`: the first entry is the one next to the sink.
fn stack(rng: &mut StdRng, seed: u64) -> Vec<Value> {
    let key = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
    let dlq = json!({ "custom": { "name": FACTORY, "config": { "seed": seed, "dlq": true } } });
    let retry = json!({ "retry": {
        "max_attempts": rng.random_range(1..5), "initial_interval_ms": 1, "max_interval_ms": 5 } });
    let around = [
        retry,
        json!({ "dlq": { "endpoint": dlq } }),
        json!({ "buffer": { "max_messages": rng.random_range(1..9), "max_delay_ms": rng.random_range(0..4) } }),
        json!({ "timeout": { "timeout_ms": rng.random_range(100..400) } }),
        json!({ "delay": { "delay_ms": 1 } }),
        json!({ "limiter": { "messages_per_second": 10000 } }),
    ];
    let content = [
        json!({ "transform": { "expression": "{ id: id, keep: keep, was: n, n: n + 1 }" } }),
        json!({ "transform": { "mapping": { "id": { "path": "id", "required": true }, "keep": "keep", "n": "n" } } }),
        json!({ "filter": "keep == true" }),
        json!({ "metadata": { "set": { "tenant": "acme" }, "remove": ["color"] } }),
        json!({ "lookup": { "from": { "static": { "body": "{\"tier\":\"gold\"}", "raw": true } }, "into": "customer" } }),
        json!({ "aggregate": { "consistency": "single_writer", "key": "%{payload:keep}", "into": "count", "fields": { "count": "count" } } }),
    ];
    let unreadable = [
        json!({ "compression": { "algorithm": "lz4" } }),
        json!({ "encryption": { "key": key } }),
    ];
    let mut pick = |from: &[Value], most: usize| -> Vec<Value> {
        let mut from = from.to_vec();
        from.shuffle(rng);
        from.truncate(rng.random_range(0..=most));
        from
    };
    let (near, far) = (pick(&around, 3), pick(&around, 4));
    let mut content = pick(&content, 3);
    match pick(&[json!(0), json!(1), json!(2)], 1).first().and_then(Value::as_u64) {
        Some(0) => content.insert(0, json!({ "pack": { "max_messages": 3 } })),
        Some(1) => content.splice(0..0, unreadable).for_each(drop),
        _ => {}
    }
    let mut stack = near;
    for entry in content {
        stack.push(entry);
    }
    stack.extend(far);
    // `around` entries may also stand between two others.
    if pick(&[json!(0)], 1).is_empty() && !stack.iter().any(|entry| entry.get("pack").is_some()) {
        let readers = ["transform", "filter", "lookup", "aggregate"];
        let sealed = |entry: &Value| ["compression", "encryption"].iter().any(|name| entry.get(name).is_some());
        if !stack.iter().any(sealed) {
            stack.shuffle(rng);
        } else {
            stack.retain(|entry| !readers.iter().any(|name| entry.get(name).is_some()));
        }
    }
    stack
}

struct Driver {
    world: Arc<World>,
    publisher: Arc<dyn MessagePublisher>,
    dlq: bool,
    retry: bool,
    filter: bool,
    aggregate: bool,
}

impl Driver {
    fn message(id: u64) -> CanonicalMessage {
        let payload = json!({ "id": id, "keep": keep(id), "n": 0 }).to_string();
        CanonicalMessage::new(payload.into_bytes(), Some(u128::from(id) + 1))
            .with_metadata_kv("color", "red")
    }

    /// Checks one answer as the route reads it, and returns what the route would redeliver.
    fn judge(&self, ids: &[u64], sent: Result<SentBatch, PublisherError>) -> Vec<u64> {
        let mut seen = self.world.seen.lock().unwrap();
        let mut violations = Vec::new();
        let (mut responses, mut whole) = (Vec::new(), None);
        let mut failed: BTreeMap<u64, bool> = BTreeMap::new();
        let mut shown = "all acked".to_string();
        match sent {
            Ok(SentBatch::Ack) => {}
            Ok(SentBatch::Partial { responses: replies, failed: refused }) => {
                responses = replies.unwrap_or_default();
                shown = format!("{} replies, failed:", responses.len());
                for (mut message, error) in refused {
                    let id = (message.message_id as u64).wrapping_sub(1);
                    shown += &format!(" {id} ({error})");
                    if !ids.contains(&id) {
                        violations.push(format!("{id} failed, but was not in {ids:?}"));
                        continue;
                    }
                    let last = matches!(error, PublisherError::NonRetryable(_));
                    if failed.insert(id, last).is_some() {
                        violations.push(format!("{id} failed twice in one answer"));
                    }
                    message.remove_metadata(RETRY_ATTEMPT_KEY);
                    // Both are documented; a second pass overwrites them.
                    message.remove_metadata("lookup.found");
                    message.remove_metadata("lookup.customer.found");
                    if self.aggregate || self.world.transforms > 0 {
                        let mut payload: Value = serde_json::from_slice(&message.payload).unwrap();
                        let fields = payload.as_object_mut().unwrap();
                        fields.remove("count");
                        // What the sink refuses comes back as `transform` left it.
                        fields.remove("was");
                        fields.insert("n".into(), json!(0));
                        message.payload = payload.to_string().into();
                    }
                    let original = Self::message(id);
                    let parsed = |m: &CanonicalMessage| serde_json::from_slice::<Value>(&m.payload).ok();
                    if parsed(&message) != parsed(&original) || message.metadata != original.metadata {
                        let text = String::from_utf8_lossy(&message.payload).into_owned();
                        violations.push(format!("{id} came back changed: {text} {:?}", message.metadata));
                    }
                }
            }
            Err(error) => {
                shown = format!("Err({error})");
                whole = Some(matches!(error, PublisherError::NonRetryable(_)));
            }
        }
        seen.trace.push(format!("  {ids:?}: {shown}"));
        for reply in responses {
            let id = (reply.message_id as u64).wrapping_sub(1);
            if !ids.contains(&id) || reply.payload != format!("re:{id}").as_bytes() {
                violations.push(format!("{id} got the reply {:?}", reply.payload));
            }
        }
        let mut again = Vec::new();
        for &id in ids {
            let filtered = self.filter && !keep(id);
            match whole.or_else(|| failed.get(&id).copied()) {
                // The route drops what is refused for good when no `dlq` can take it.
                Some(true) if !self.dlq => {
                    if !seen.refused.contains(&id) {
                        violations.push(format!("{id} is dropped, though the sink never refused it"));
                    }
                }
                Some(_) => again.push(id),
                None if filtered || seen.arrived.contains_key(&id) || seen.dead.contains(&id) => {}
                None => violations.push(format!("{id} is acked, but arrived nowhere")),
            }
            let gave_up = seen.refused.contains(&id) || self.retry && seen.failed.contains_key(&id);
            // A batch refused as a whole is dead-lettered as `dlq` got it, `filter` or not.
            if seen.dead.contains(&id) && !gave_up && !filtered {
                violations.push(format!("{id} is dead-lettered without a final failure"));
            }
        }
        seen.violations.extend(violations);
        again
    }

    async fn deliver(&self, mut ids: Vec<u64>, seed: u64) -> anyhow::Result<()> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut attempts = 0;
        while !ids.is_empty() {
            attempts += 1;
            if attempts == 30 {
                *self.world.faults.lock().unwrap() = false;
            }
            anyhow::ensure!(attempts < 60, "{ids:?} are refused forever");
            let messages = ids.iter().copied().map(Self::message).collect();
            let send = self.publisher.send_batch(messages);
            if rng.random_bool(0.05) {
                // A route that is aborted drops its send; the source delivers it again.
                let wait = Duration::from_millis(rng.random_range(0..10));
                if let Ok(sent) = tokio::time::timeout(wait, send).await {
                    ids = self.judge(&ids, sent);
                }
                continue;
            }
            let sent = tokio::time::timeout(HANG, send).await;
            let sent = sent.map_err(|_| anyhow!("sending {ids:?} hangs"))?;
            ids = self.judge(&ids, sent);
        }
        Ok(())
    }

    async fn run(self: Arc<Self>, rng: &mut StdRng) -> anyhow::Result<()> {
        let mut tasks = tokio::task::JoinSet::new();
        let mut next = 0;
        for _ in 0..rng.random_range(1..5) {
            let batches: Vec<Vec<u64>> = (0..rng.random_range(1..5))
                .map(|_| {
                    let first = next;
                    next += rng.random_range(1..9);
                    (first..next).collect()
                })
                .collect();
            let (driver, seed) = (Arc::clone(&self), rng.random());
            tasks.spawn(async move {
                for ids in batches {
                    driver.deliver(ids, seed).await?;
                }
                anyhow::Ok(())
            });
        }
        while let Some(done) = tasks.join_next().await {
            done??;
        }
        self.world.note("flush".into());
        let flushed = tokio::time::timeout(HANG, self.publisher.flush()).await;
        flushed.map_err(|_| anyhow!("the flush hangs"))?
    }
}

/// Runs one seed. An error carries what is needed to understand it.
async fn run(seed: u64) -> Result<(), (String, String)> {
    let mut rng = StdRng::seed_from_u64(seed);
    let stack = stack(&mut rng, seed);
    let has = |name: &str| stack.iter().any(|entry| entry.get(name).is_some());
    let world = Arc::new(World {
        seen: Default::default(),
        rng: Mutex::new(StdRng::seed_from_u64(!seed)),
        faults: Mutex::new(rng.random_bool(0.9)),
        transforms: (stack.iter())
            .filter(|entry| entry["transform"].get("expression").is_some())
            .count() as u64,
        retry: has("retry"),
        readable: !has("compression") && !has("encryption"),
        replies: !has("pack") && rng.random_bool(0.5),
    });
    worlds().lock().unwrap().insert(seed, world.clone());
    let endpoint = json!({
        "custom": { "name": FACTORY, "config": { "seed": seed } }, "middlewares": stack
    });
    let endpoint: Endpoint = serde_json::from_value(endpoint).expect("a valid stack");
    let publisher = create_publisher_from_route("random", &endpoint).await.expect("a publisher");
    let driver = Arc::new(Driver {
        world: world.clone(),
        publisher,
        dlq: has("dlq"),
        retry: has("retry"),
        filter: has("filter"),
        aggregate: has("aggregate"),
    });
    let result = driver.run(&mut rng).await;
    worlds().lock().unwrap().remove(&seed);
    let seen = world.seen.lock().unwrap();
    let mut problems = seen.violations.clone();
    problems.extend(result.err().map(|error| format!("{error:#}")));
    if problems.is_empty() {
        return Ok(());
    }
    let what = format!("seed {seed}: {}\n  {}", problems.join("; "), json!(stack));
    Err((what, seen.trace.join("\n")))
}

#[test]
fn random_outputs_name_every_message_that_did_not_arrive() {
    register_endpoint_factory(FACTORY, Arc::new(Factory)).expect("register");
    super::random_tests::run_seeds(SEEDS, run);
}
