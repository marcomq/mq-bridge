//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The `parallel` marker. On an input, the middlewares listed above it run on several batches
//! at once, each lane on a task of its own. Batches leave in the order they were read, so the
//! route sees and commits them exactly as it would without the marker. On an output, the
//! middlewares above it run on every route worker at once; an ordered sink still gets its
//! batches in source order, because the order is enforced at the marker instead of the route.

use super::buffer::merge_commits;
use super::ongoing_read::{OngoingRead, SharedSource, split};
use super::plugin_fallback::served_by_plugin;
use crate::CanonicalMessage;
use crate::errors::InvalidConfig;
use crate::extensions::get_middleware_factory;
use crate::models::{Middleware, ParallelMiddleware};
use crate::route::{TURN, Turn, send_in_turn};
use crate::support::deferred_commit::{DeferredCommits, run_all, run_all_keeping_nacks};
use crate::support::interpolation::CompiledTemplate;
use crate::traits::{
    BatchCommitFunc, BoxFuture, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, Sent, SentBatch,
};
use async_trait::async_trait;
use std::any::Any;
use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::task::JoinHandle;
use tracing::Instrument;

type Slot = Arc<Mutex<Option<ReceivedBatch>>>;
type LaneOutput = (Lane, Result<ReceivedBatch, ConsumerError>);
type Recorded = Arc<Mutex<Option<Vec<MessageDisposition>>>>;

/// Lanes for `config`, after checking that every middleware above the marker is stateless.
pub(super) fn lane_count(
    config: &ParallelMiddleware,
    above: &[Middleware],
    route_name: &str,
) -> anyhow::Result<usize> {
    check_above(above, route_name, "first")?;
    match config.max_in_flight {
        Some(0) => Err(InvalidConfig(anyhow::anyhow!(
            "[middleware:{route_name}] `parallel.max_in_flight` must be at least 1"
        ))
        .into()),
        Some(n) => Ok(n),
        None => Ok(std::thread::available_parallelism().map_or(4, |n| n.get())),
    }
}

fn why_serial(middleware: &Middleware) -> Option<&'static str> {
    match middleware {
        _ if served_by_plugin(middleware) => {
            Some("this build runs it in the `builtin_middleware` plugin")
        }
        Middleware::Transform(_)
        | Middleware::Lookup(_)
        | Middleware::Id(_)
        | Middleware::Compression(_)
        | Middleware::Encryption(_) => None,
        // Each lane has its own counter, so numbers would repeat.
        Middleware::Metadata(config) => (config.set.values())
            // A template that doesn't compile fails when the middleware is built.
            .any(|value| {
                CompiledTemplate::compile(value, None).is_ok_and(|value| value.has_counter())
            })
            .then_some("it uses `%{gen:counter}`"),
        Middleware::Custom { name, config } => {
            let factory = get_middleware_factory(name);
            let allowed = factory.is_some_and(|factory| factory.can_run_in_parallel(config));
            (!allowed).then_some("its factory doesn't allow it (`can_run_in_parallel`)")
        }
        Middleware::Parallel(_) => Some("an endpoint takes one `parallel` marker"),
        _ => Some("it keeps state across batches"),
    }
}

fn name_of(middleware: &Middleware) -> String {
    serde_json::to_value(middleware)
        .ok()
        .and_then(|value| value.as_object()?.keys().next().cloned())
        .unwrap_or_else(|| "custom".to_string())
}

/// The source of one lane: the batch it was handed, then an empty one.
pub(super) struct Feed {
    slot: Slot,
    ordered: bool,
}

impl Feed {
    pub(super) fn new(ordered: bool) -> (Self, Slot) {
        let slot = Slot::default();
        (
            Self {
                slot: slot.clone(),
                ordered,
            },
            slot,
        )
    }
}

#[async_trait]
impl MessageConsumer for Feed {
    fn commit_requires_order(&self) -> bool {
        self.ordered
    }

    async fn receive_batch(
        &mut self,
        _max_messages: usize,
    ) -> Result<ReceivedBatch, ConsumerError> {
        let next = self.slot.lock().expect("parallel slot poisoned").take();
        Ok(next.unwrap_or_else(ReceivedBatch::empty))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One copy of the middlewares above the marker, fed by its own [`Feed`].
pub(super) struct Lane {
    chain: Box<dyn MessageConsumer>,
    slot: Slot,
}

impl Lane {
    pub(super) fn new(chain: Box<dyn MessageConsumer>, slot: Slot) -> Self {
        Self { chain, slot }
    }

    /// The lane's chain sees a commit that only records; the source's own commit is returned.
    fn start(mut self, batch: ReceivedBatch, max_messages: usize) -> (Running, SourceCommit) {
        let ReceivedBatch { messages, commit } = batch;
        let recorded = Recorded::default();
        let record = recorded.clone();
        let batch = ReceivedBatch {
            messages,
            commit: Box::new(move |dispositions| {
                *record.lock().expect("parallel record poisoned") = Some(dispositions);
                Box::pin(async { Ok(()) })
            }),
        };
        *self.slot.lock().expect("parallel slot poisoned") = Some(batch);
        let running = Running(tokio::spawn(
            async move {
                let result = self.chain.receive_batch(max_messages).await;
                (self, result)
            }
            .in_current_span(),
        ));
        (running, SourceCommit { commit, recorded })
    }
}

/// The source's commit for a batch in a lane, run in read order rather than from inside the
/// lane: a batch the lane rejected whole would otherwise be acked ahead of earlier ones.
struct SourceCommit {
    commit: BatchCommitFunc,
    recorded: Recorded,
}

impl SourceCommit {
    fn recorded(&self) -> Option<Vec<MessageDisposition>> {
        self.recorded
            .lock()
            .expect("parallel record poisoned")
            .take()
    }

    /// Commits the source when the route commits `batch`, after the commits held before it.
    fn hand_out(self, batch: ReceivedBatch, deferred: &mut DeferredCommits) -> ReceivedBatch {
        let in_flight = deferred.track();
        let held = deferred.take();
        let ReceivedBatch { messages, commit } = batch;
        ReceivedBatch {
            messages,
            commit: Box::new(move |dispositions| {
                Box::pin(async move {
                    commit(dispositions).await?;
                    run_all(held).await?;
                    if let Some(dispositions) = self.recorded() {
                        (self.commit)(dispositions).await?;
                    }
                    in_flight.settled();
                    Ok(())
                })
            }),
        }
    }
}

/// A lane at work; dropping it stops the task.
struct Running(JoinHandle<LaneOutput>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Future for Running {
    type Output = Result<LaneOutput, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

enum Item {
    Ready(Result<ReceivedBatch, ConsumerError>),
    Running(Running, SourceCommit),
}

struct State {
    idle: Vec<Lane>,
    queue: VecDeque<Item>,
    reading: Option<OngoingRead>,
    /// A read failed or found nothing; no more is read until that result has been handed out.
    stopped: bool,
    /// Commits of batches a lane rejected whole, held behind batches the route has not committed.
    deferred: DeferredCommits,
    /// The latest read, while too small to be worth a lane of its own (see [`worth_a_lane`]).
    held: Option<ReceivedBatch>,
    /// The largest maximum asked for so far, which batches read ahead may have.
    read_max: usize,
}

impl State {
    fn start(&mut self, batch: ReceivedBatch, max_messages: usize) {
        let lane = self
            .idle
            .pop()
            .expect("a batch starts only with a free lane");
        let (running, source) = lane.start(batch, max_messages);
        self.queue.push_back(Item::Running(running, source));
    }

    fn start_held(&mut self, max_messages: usize) {
        if let Some(batch) = self.held.take() {
            self.start(batch, max_messages);
        }
    }

    /// Keeps what is beyond a maximum that is smaller than the one the batch was read with.
    fn up_to(&mut self, batch: ReceivedBatch, max_messages: usize) -> ReceivedBatch {
        if max_messages >= self.read_max || batch.messages.len() <= max_messages {
            return batch;
        }
        let (first, rest) = split(batch, max_messages);
        self.queue.push_front(Item::Ready(Ok(rest)));
        first
    }

    fn busy(&self) -> bool {
        self.queue
            .iter()
            .any(|item| matches!(item, Item::Running(..)))
    }
}

/// While another lane is busy, a smaller batch keeps collecting until it fills to this or a
/// lane finishes: many small queries cost the backend more than a few full ones.
fn worth_a_lane(len: usize, max_messages: usize) -> bool {
    len >= (max_messages / 4).max(1)
}

fn merged(ordered: bool, first: ReceivedBatch, then: ReceivedBatch) -> ReceivedBatch {
    let commit = merge_commits(
        ordered,
        vec![
            (first.messages.len(), first.commit),
            (then.messages.len(), then.commit),
        ],
    );
    let mut messages = first.messages;
    messages.extend(then.messages);
    ReceivedBatch { messages, commit }
}

/// Reads batches one at a time and runs each through a free lane, handing results out in
/// read order. All state lives in `self`, so a cancelled `receive_batch` loses nothing.
pub(super) struct ParallelConsumer {
    source: SharedSource,
    ordered: bool,
    lanes: usize,
    state: Mutex<State>,
}

impl ParallelConsumer {
    pub(super) fn new(source: Box<dyn MessageConsumer>, lanes: Vec<Lane>) -> Self {
        Self {
            ordered: source.commit_requires_order(),
            source: Arc::new(tokio::sync::Mutex::new(source)),
            lanes: lanes.len(),
            state: Mutex::new(State {
                idle: lanes,
                queue: VecDeque::new(),
                reading: None,
                stopped: false,
                deferred: DeferredCommits::new(),
                held: None,
                read_max: 0,
            }),
        }
    }
}

async fn front_lane(queue: &mut VecDeque<Item>) -> Result<LaneOutput, tokio::task::JoinError> {
    match queue.front_mut() {
        Some(Item::Running(running, _)) => running.await,
        _ => std::future::pending().await,
    }
}

async fn pending_read(
    reading: &mut Option<OngoingRead>,
) -> Result<ReceivedBatch, ConsumerError> {
    match reading {
        Some(read) => read.finish().await,
        None => std::future::pending().await,
    }
}

#[async_trait]
impl MessageConsumer for ParallelConsumer {
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        if let Ok(mut source) = self.source.try_lock() {
            source.set_exit_on_empty(exit_on_empty);
        }
    }

    /// Not passed on: a lane's middlewares may nack on their own, so the source must redeliver.
    fn set_redelivery_needed(&mut self, _needed: bool) {}

    fn commit_requires_order(&self) -> bool {
        self.ordered
    }

    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            let source = self.source.lock().await;
            match source.on_connect_hook() {
                Some(hook) => hook.await,
                None => Ok(()),
            }
        }))
    }

    /// Nacks every finished batch the route has not been handed. Lanes still at work are
    /// stopped; their batches stay uncommitted, as a cancelled read leaves them.
    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            let (mut queue, mut held, in_flight, reading) = {
                let mut state = self.state.lock().expect("parallel state poisoned");
                state.stopped = false;
                let in_flight = state.deferred.has_in_flight();
                if let Some(batch) = state.held.take() {
                    state.queue.push_back(Item::Ready(Ok(batch)));
                }
                (
                    std::mem::take(&mut state.queue),
                    state.deferred.take(),
                    in_flight,
                    state.reading.take(),
                )
            };
            if let Some(reading) = reading {
                queue.extend(reading.stop().await.map(|batch| Item::Ready(Ok(batch))));
            }
            // An ack now would move an ordered source past a batch the route has not committed.
            if in_flight {
                held.retain(|(_, emptied)| emptied.all_nacks());
            }
            // Nor may a nack, see `ongoing_read::nack_at_stop`.
            if self.ordered {
                queue.clear();
            }
            let mut first_error = run_all_keeping_nacks(held).await.err();
            let mut failed = first_error.is_some() || in_flight;
            for item in queue {
                let (batch, source) = match item {
                    Item::Ready(Ok(batch)) => (batch, None),
                    Item::Running(running, source) if running.0.is_finished() => {
                        match running.await {
                            Ok((_, Ok(batch))) => (batch, Some(source)),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                let count = batch.messages.len();
                if count == 0 {
                    continue;
                }
                let mut nacked = (batch.commit)(vec![MessageDisposition::Nack; count]).await;
                if let Some(dispositions) = source.as_ref().and_then(SourceCommit::recorded) {
                    // After a failed commit, an ack here could move an ordered source past it.
                    let all_nacks = dispositions
                        .iter()
                        .all(|d| matches!(d, MessageDisposition::Nack));
                    if !self.ordered || !failed || all_nacks {
                        nacked =
                            nacked.and((source.expect("just read").commit)(dispositions).await);
                    }
                }
                if let Err(error) = nacked {
                    failed = true;
                    tracing::warn!("parallel: failed to nack an undelivered batch: {error:#}");
                }
            }
            let source = self.source.lock().await;
            if let Some(hook) = source.on_disconnect_hook() {
                if let Err(error) = hook.await {
                    first_error.get_or_insert(error);
                }
            }
            first_error.map_or(Ok(()), Err)
        }))
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let state = self.state.get_mut().expect("parallel state poisoned");
        state.read_max = state.read_max.max(max_messages);
        loop {
            if matches!(state.queue.front(), Some(Item::Ready(_))) {
                let Some(Item::Ready(result)) = state.queue.pop_front() else {
                    unreachable!("front was just checked")
                };
                if !matches!(&result, Ok(batch) if !batch.messages.is_empty()) {
                    state.stopped = false;
                }
                return result.map(|batch| state.up_to(batch, max_messages));
            }
            if state.reading.is_none()
                && !state.stopped
                && !state.idle.is_empty()
                && state.queue.len() < self.lanes
            {
                let held = state.held.as_ref().map_or(0, |b| b.messages.len());
                let room = max_messages.saturating_sub(held).max(1);
                state.reading = Some(OngoingRead::new(&self.source, room));
            }
            if state.reading.is_none() && state.queue.is_empty() {
                return Err(ConsumerError::Connection(anyhow::anyhow!(
                    "parallel: every lane failed"
                )));
            }

            let queue = &mut state.queue;
            let reading = &mut state.reading;
            let held_are_due = state.deferred.held_are_due();
            tokio::select! {
                biased;
                done = front_lane(queue) => {
                    let Some(Item::Running(_, source)) = state.queue.pop_front() else {
                        unreachable!("the front lane just finished")
                    };
                    let (lane, result) = done.map_err(|error| {
                        ConsumerError::Connection(anyhow::anyhow!("parallel lane failed: {error}"))
                    })?;
                    state.idle.push(lane);
                    state.start_held(max_messages);
                    let result = match result {
                        Ok(batch) if !batch.messages.is_empty() => {
                            let batch = source.hand_out(batch, &mut state.deferred);
                            return Ok(state.up_to(batch, max_messages));
                        }
                        result => result,
                    };
                    // A failed lane may have recorded nacks before failing; settle them in order.
                    let settled = match source.recorded() {
                        Some(dispositions) => {
                            state
                                .deferred
                                .settle_emptied(self.ordered, source.commit, dispositions)
                                .await
                        }
                        None => Ok(()),
                    };
                    if let Err(error) = result {
                        if let Err(commit_error) = settled {
                            tracing::warn!("parallel: failed to settle a failed lane's batch: {commit_error:#}");
                        }
                        return Err(error);
                    }
                    settled.map_err(ConsumerError::Connection)?;
                }
                // The source may wait for these commits before it returns anything.
                () = held_are_due => {
                    let committed = state.deferred.run_held().await;
                    committed.map_err(ConsumerError::Connection)?;
                }
                read = pending_read(reading) => {
                    state.reading = None;
                    match read {
                        Ok(batch) if !batch.messages.is_empty() => {
                            let batch = match state.held.take() {
                                Some(held) => merged(self.ordered, held, batch),
                                None => batch,
                            };
                            if state.busy() && !worth_a_lane(batch.messages.len(), max_messages) {
                                state.held = Some(batch);
                            } else {
                                state.start(batch, max_messages);
                            }
                        }
                        Ok(empty) => {
                            state.start_held(max_messages);
                            state.stopped = true;
                            state.queue.push_back(Item::Ready(Ok(empty)));
                        }
                        Err(error) => {
                            state.start_held(max_messages);
                            state.stopped = true;
                            state.queue.push_back(Item::Ready(Err(error)));
                        }
                    }
                }
            }
        }
    }

    /// A retained read holds the source; waiting on it here could block forever.
    async fn status(&self) -> EndpointStatus {
        match self.source.try_lock() {
            Ok(source) => source.status().await,
            Err(_) => EndpointStatus::default(),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Checks the entries above an output's marker; on an output, `concurrency` sets the overlap.
pub(super) fn check_output(
    config: &ParallelMiddleware,
    above: &[Middleware],
    route_name: &str,
) -> anyhow::Result<()> {
    if config.max_in_flight.is_some() {
        return Err(InvalidConfig(anyhow::anyhow!(
            "[middleware:{route_name}] `parallel.max_in_flight` is input-only. On an output, the route's `concurrency` sets how many batches run at once."
        ))
        .into());
    }
    check_above(above, route_name, "next to the sink")
}

fn check_above(above: &[Middleware], route_name: &str, below_runs: &str) -> anyhow::Result<()> {
    for middleware in above {
        if let Some(reason) = why_serial(middleware) {
            return Err(InvalidConfig(anyhow::anyhow!(
                "[middleware:{route_name}] `{}` cannot run above `parallel`: {reason}. List it below `parallel`, so it runs {below_runs}, one batch at a time.",
                name_of(middleware)
            ))
            .into());
        }
    }
    Ok(())
}

/// The `parallel` output marker: waits for the batch's turn, then hands it to the entries
/// below the marker and the sink.
pub(super) struct TurnPublisher {
    inner: Box<dyn MessagePublisher>,
}

impl TurnPublisher {
    pub(super) fn new(inner: Box<dyn MessagePublisher>) -> Self {
        Self { inner }
    }
}

async fn wait_for_turn() -> Option<Turn> {
    let mut turn = TURN.try_with(Cell::take).ok().flatten()?;
    turn.wait().await;
    Some(turn)
}

fn keep_turn(turn: Option<Turn>) {
    if turn.is_some() {
        let _ = TURN.try_with(|cell| cell.set(turn));
    }
}

#[async_trait]
impl MessagePublisher for TurnPublisher {
    /// A wrapper above the marker may split its batch into single sends, so the turn goes
    /// back after each one and is only released when the outer `send_batch` returns.
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        let turn = wait_for_turn().await;
        let failed = turn.as_ref().is_some_and(Turn::failed);
        let sent = match failed {
            true => Err(PublisherError::Retryable(anyhow::anyhow!(
                "An earlier batch failed; this message is not sent, to keep the output in source order"
            ))),
            false => self.inner.send(message).await,
        };
        keep_turn(turn);
        sent
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let turn = wait_for_turn().await;
        let failed = turn.as_ref().is_some_and(Turn::failed);
        let sent = send_in_turn(failed, self.inner.as_ref(), messages).await;
        keep_turn(turn);
        sent
    }

    async fn lookup_batch(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Result<Vec<Option<serde_json::Value>>, PublisherError>> {
        self.inner.lookup_batch(requests).await
    }

    async fn lookup_each(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Vec<Result<Option<serde_json::Value>, PublisherError>>> {
        self.inner.lookup_each(requests).await
    }

    crate::traits::forward_publisher_meta!(inner);

    fn takes_publish_turn(&self) -> bool {
        true
    }

    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        self.inner.accepts_packed(format)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use crate::route::{OrderTicket, PublishTurn, with_publish_turn};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    type Commits = Arc<Mutex<Vec<(usize, Vec<MessageDisposition>)>>>;

    /// Batches of `size` numbered messages, then the end of the stream.
    struct Numbered {
        next: usize,
        total: usize,
        size: usize,
        commits: Commits,
    }

    #[async_trait]
    impl MessageConsumer for Numbered {
        fn commit_requires_order(&self) -> bool {
            true
        }

        async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
            if self.next >= self.total {
                return Err(ConsumerError::EndOfStream);
            }
            let first = self.next;
            let end = (first + self.size).min(self.total);
            self.next = end;
            let messages = (first..end)
                .map(|n| CanonicalMessage::new(n.to_string().into_bytes(), None))
                .collect();
            let commits = self.commits.clone();
            Ok(ReceivedBatch {
                messages,
                commit: Box::new(move |dispositions| {
                    commits.lock().unwrap().push((first, dispositions));
                    Box::pin(async { Ok(()) })
                }),
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Takes longer for earlier batches, so later lanes finish first.
    struct Slow {
        inner: Box<dyn MessageConsumer>,
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MessageConsumer for Slow {
        async fn receive_batch(&mut self, max: usize) -> Result<ReceivedBatch, ConsumerError> {
            let batch = self.inner.receive_batch(max).await?;
            let first: u64 = std::str::from_utf8(&batch.messages[0].payload)
                .unwrap()
                .parse()
                .unwrap();
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(8 - first % 8)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(batch)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn parallel(
        total: usize,
        size: usize,
        lanes: usize,
    ) -> (ParallelConsumer, Commits, Arc<AtomicUsize>) {
        let commits = Commits::default();
        let source = Numbered {
            next: 0,
            total,
            size,
            commits: commits.clone(),
        };
        let (active, peak) = (Arc::default(), Arc::<AtomicUsize>::default());
        let lanes = (0..lanes)
            .map(|_| {
                let (feed, slot) = Feed::new(true);
                let chain = Slow {
                    inner: Box::new(feed),
                    active: Arc::clone(&active),
                    peak: Arc::clone(&peak),
                };
                Lane::new(Box::new(chain), slot)
            })
            .collect();
        (
            ParallelConsumer::new(Box::new(source), lanes),
            commits,
            peak,
        )
    }

    /// Acks the batch starting at `reject` inside the lane, never finishes the one at `stall`,
    /// and nacks then fails the one at `fail`, as a retryable lookup error does.
    struct Scripted {
        inner: Box<dyn MessageConsumer>,
        reject: usize,
        stall: usize,
        fail: usize,
    }

    #[async_trait]
    impl MessageConsumer for Scripted {
        async fn receive_batch(&mut self, max: usize) -> Result<ReceivedBatch, ConsumerError> {
            let batch = self.inner.receive_batch(max).await?;
            match numbers(&batch).first() {
                Some(&n) if n == self.reject => {
                    (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
                    self.inner.receive_batch(max).await
                }
                Some(&n) if n == self.stall => std::future::pending().await,
                Some(&n) if n == self.fail => {
                    (batch.commit)(vec![MessageDisposition::Nack])
                        .await
                        .unwrap();
                    Err(ConsumerError::Connection(anyhow::anyhow!("lookup failed")))
                }
                _ => Ok(batch),
            }
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn scripted(
        total: usize,
        reject: usize,
        stall: usize,
        fail: usize,
    ) -> (ParallelConsumer, Commits) {
        let commits = Commits::default();
        let source = Numbered {
            next: 0,
            total,
            size: 1,
            commits: commits.clone(),
        };
        let lanes = (0..4)
            .map(|_| {
                let (feed, slot) = Feed::new(true);
                let chain = Scripted {
                    inner: Box::new(feed),
                    reject,
                    stall,
                    fail,
                };
                Lane::new(Box::new(chain), slot)
            })
            .collect();
        (ParallelConsumer::new(Box::new(source), lanes), commits)
    }

    fn committed(commits: &Commits) -> Vec<usize> {
        commits
            .lock()
            .unwrap()
            .iter()
            .map(|(first, _)| *first)
            .collect()
    }

    fn numbers(batch: &ReceivedBatch) -> Vec<usize> {
        batch
            .messages
            .iter()
            .map(|m| std::str::from_utf8(&m.payload).unwrap().parse().unwrap())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batches_leave_in_read_order_while_lanes_overlap() {
        let (mut consumer, _, peak) = parallel(64, 1, 4);
        let mut seen = Vec::new();
        loop {
            match consumer.receive_batch(1).await {
                Ok(batch) => seen.extend(numbers(&batch)),
                Err(ConsumerError::EndOfStream) => break,
                Err(other) => panic!("{other}"),
            }
        }
        assert_eq!(seen, (0..64).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) > 1, "lanes never overlapped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn small_reads_wait_for_a_busy_lane_as_one_batch() {
        let (mut consumer, commits, _) = parallel(16, 1, 4);
        let (mut seen, mut largest) = (Vec::new(), 0);
        loop {
            match consumer.receive_batch(8).await {
                Ok(batch) => {
                    largest = largest.max(batch.messages.len());
                    seen.extend(numbers(&batch));
                    let acks = vec![MessageDisposition::Ack; batch.messages.len()];
                    (batch.commit)(acks).await.unwrap();
                }
                Err(ConsumerError::EndOfStream) => break,
                Err(other) => panic!("{other}"),
            }
        }
        assert_eq!(seen, (0..16).collect::<Vec<_>>());
        assert!(largest > 1, "every read got a lane of its own");
        assert_eq!(committed(&commits), (0..16).collect::<Vec<_>>());
    }

    /// Hands out one message, then empty reads until it is nacked and due again.
    struct Redelivering(Arc<Mutex<bool>>);

    #[async_trait]
    impl MessageConsumer for Redelivering {
        async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
            if !std::mem::take(&mut *self.0.lock().unwrap()) {
                return Ok(ReceivedBatch::empty());
            }
            let due = Arc::clone(&self.0);
            Ok(ReceivedBatch {
                messages: vec![CanonicalMessage::new(b"0".to_vec(), None)],
                commit: Box::new(move |dispositions| {
                    *due.lock().unwrap() = matches!(dispositions[0], MessageDisposition::Nack);
                    Box::pin(async { Ok(()) })
                }),
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn an_empty_read_does_not_hide_a_later_redelivery() {
        let lanes = (0..4)
            .map(|_| {
                let (feed, slot) = Feed::new(false);
                Lane::new(Box::new(feed), slot)
            })
            .collect();
        let source = Redelivering(Arc::new(Mutex::new(true)));
        let mut consumer = ParallelConsumer::new(Box::new(source), lanes);

        let first = consumer.receive_batch(1).await.unwrap();
        assert!(consumer.receive_batch(1).await.unwrap().messages.is_empty());
        (first.commit)(vec![MessageDisposition::Nack])
            .await
            .unwrap();
        let again = consumer.receive_batch(1).await.unwrap();
        assert_eq!(numbers(&again), [0]);
    }

    #[tokio::test]
    async fn disconnect_nacks_what_the_route_was_not_handed() {
        // An ordered source reads again from its last commit and gets no nack.
        let (mut consumer, commits, _) = parallel(12, 2, 4);
        let _first = consumer.receive_batch(2).await.unwrap();
        consumer.on_disconnect_hook().unwrap().await.unwrap();
        assert!(commits.lock().unwrap().is_empty());

        let (mut consumer, commits, _) = parallel(12, 2, 4);
        consumer.ordered = false;
        let first = consumer.receive_batch(2).await.unwrap();
        assert_eq!(numbers(&first), [0, 1]);

        consumer.on_disconnect_hook().unwrap().await.unwrap();
        let commits = commits.lock().unwrap().clone();
        assert!(!commits.is_empty(), "nothing read ahead");
        for (first, dispositions) in commits {
            assert!(first > 0, "the handed-out batch belongs to the route");
            assert!(
                dispositions
                    .iter()
                    .all(|d| matches!(d, MessageDisposition::Nack))
            );
        }
    }

    #[tokio::test]
    async fn a_batch_read_ahead_respects_a_smaller_maximum() {
        let (mut consumer, commits, _) = parallel(8, 4, 2);
        assert_eq!(numbers(&consumer.receive_batch(4).await.unwrap()), [0, 1, 2, 3]);
        let first = consumer.receive_batch(3).await.unwrap();
        let rest = consumer.receive_batch(3).await.unwrap();
        assert_eq!((numbers(&first), numbers(&rest)), (vec![4, 5, 6], vec![7]));

        (first.commit)(vec![MessageDisposition::Ack; 3]).await.unwrap();
        assert!(committed(&commits).is_empty(), "the rest is still open");
        (rest.commit)(vec![MessageDisposition::Nack]).await.unwrap();
        let commits = commits.lock().unwrap();
        let (first, dispositions) = &commits[0];
        assert_eq!((*first, dispositions.len()), (4, 4));
        assert!(matches!(dispositions[3], MessageDisposition::Nack));
    }

    #[tokio::test]
    async fn an_unfinished_read_does_not_block_the_commit() {
        use crate::middleware::ongoing_read::tests::OneConnection;
        let (source, commits) = OneConnection::new(Duration::from_millis(50));
        let (feed, slot) = Feed::new(false);
        let (spare, spare_slot) = Feed::new(false);
        let lanes = vec![
            Lane::new(Box::new(feed), slot),
            Lane::new(Box::new(spare), spare_slot),
        ];
        let mut consumer = ParallelConsumer::new(Box::new(source), lanes);

        let first = consumer.receive_batch(1).await.unwrap();
        let commit = (first.commit)(vec![MessageDisposition::Ack]);
        tokio::time::timeout(Duration::from_secs(2), commit)
            .await
            .expect("the read kept the connection")
            .unwrap();
        assert_eq!(commits.lock().unwrap().len(), 1);

        // The read has ended by now, and the route never saw its batch.
        consumer.on_disconnect_hook().unwrap().await.unwrap();
        let commits = commits.lock().unwrap();
        assert!(matches!(commits[1][..], [MessageDisposition::Nack]));
    }

    /// Ends only once all its batches are committed, as an object-store drain does.
    struct EndsWhenCommitted(Numbered);

    #[async_trait]
    impl MessageConsumer for EndsWhenCommitted {
        async fn receive_batch(&mut self, max: usize) -> Result<ReceivedBatch, ConsumerError> {
            while self.0.next >= self.0.total && self.0.commits.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            self.0.receive_batch(max).await
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_source_that_waits_for_a_rejected_batch_does_not_block() {
        let commits = Commits::default();
        let source = Numbered {
            next: 0,
            total: 2,
            size: 1,
            commits: commits.clone(),
        };
        let (feed, slot) = Feed::new(true);
        let chain = Scripted {
            inner: Box::new(feed),
            reject: 1,
            stall: usize::MAX,
            fail: usize::MAX,
        };
        let lanes = vec![Lane::new(Box::new(chain), slot)];
        let mut consumer = ParallelConsumer::new(Box::new(EndsWhenCommitted(source)), lanes);

        let first = consumer.receive_batch(1).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(2), consumer.receive_batch(1));
        let (end, ()) = tokio::join!(end, async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            (first.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        });
        let end = end.expect("the read waits for the held ack");
        assert!(matches!(end, Err(ConsumerError::EndOfStream)));
        assert_eq!(committed(&commits), [0, 1]);
    }

    #[tokio::test]
    async fn a_batch_rejected_in_a_lane_is_acked_only_after_the_batches_before_it() {
        let (mut consumer, commits) = scripted(3, 1, usize::MAX, usize::MAX);
        let first = consumer.receive_batch(1).await.unwrap();
        let third = consumer.receive_batch(1).await.unwrap();
        assert_eq!((numbers(&first), numbers(&third)), (vec![0], vec![2]));
        assert!(committed(&commits).is_empty(), "acked ahead of batch 0");

        (first.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        assert_eq!(committed(&commits), [0]);
        (third.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        assert_eq!(committed(&commits), [0, 1, 2]);
    }

    #[tokio::test]
    async fn a_failed_lane_nacks_its_batch_in_read_order() {
        let (mut consumer, commits) = scripted(2, usize::MAX, usize::MAX, 0);
        assert!(consumer.receive_batch(1).await.is_err());
        assert_eq!(committed(&commits), [0]);
        assert!(nacked(&commits, 0));

        let (mut consumer, commits) = scripted(3, usize::MAX, usize::MAX, 1);
        let first = consumer.receive_batch(1).await.unwrap();
        assert_eq!(numbers(&first), [0]);
        assert!(consumer.receive_batch(1).await.is_err());
        assert!(committed(&commits).is_empty(), "nacked ahead of batch 0");

        consumer.on_disconnect_hook().unwrap().await.unwrap();
        assert!(nacked(&commits, 1), "{:?}", committed(&commits));
        assert!(
            !committed(&commits).contains(&0),
            "batch 0 belongs to the route"
        );
    }

    fn nacked(commits: &Commits, first: usize) -> bool {
        commits.lock().unwrap().iter().any(|(n, dispositions)| {
            *n == first
                && dispositions
                    .iter()
                    .all(|d| matches!(d, MessageDisposition::Nack))
        })
    }

    #[tokio::test]
    async fn disconnect_does_not_wait_for_a_stalled_lane() {
        let (mut consumer, commits) = scripted(4, usize::MAX, 1, usize::MAX);
        let first = consumer.receive_batch(1).await.unwrap();
        assert_eq!(numbers(&first), [0]);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let hook = consumer.on_disconnect_hook().unwrap();
        tokio::time::timeout(Duration::from_secs(1), hook)
            .await
            .expect("waited for the stalled lane")
            .unwrap();
        assert!(
            !committed(&commits).contains(&1),
            "the stalled batch stays uncommitted"
        );
    }

    #[tokio::test]
    async fn a_stateful_middleware_above_the_marker_is_refused() {
        let config = ParallelMiddleware::default();
        let above: Vec<Middleware> = serde_json::from_value(
            serde_json::json!([{"buffer": {"max_messages": 2, "max_delay_ms": 5}}]),
        )
        .unwrap();
        let err = lane_count(&config, &above, "r").unwrap_err();
        assert!(err.downcast_ref::<InvalidConfig>().is_some(), "{err}");
        assert!(
            err.to_string().contains("`buffer` cannot run above"),
            "{err}"
        );

        let zero = ParallelMiddleware {
            max_in_flight: Some(0),
        };
        assert!(lane_count(&zero, &[], "r").is_err());

        let err = check_output(&config, &above, "r").unwrap_err();
        assert!(err.to_string().contains("next to the sink"), "{err}");
        let sized = ParallelMiddleware {
            max_in_flight: Some(4),
        };
        assert!(check_output(&sized, &[], "r").is_err());
    }

    #[test]
    fn a_metadata_counter_is_refused_above_the_marker_but_not_its_text() {
        let allowed = |value: &str| {
            let above: Vec<Middleware> =
                serde_json::from_value(serde_json::json!([{"metadata": {"set": {"n": value}}}]))
                    .unwrap();
            lane_count(&ParallelMiddleware::default(), &above, "r").is_ok()
        };
        for counter in [
            "%{gen:counter}",
            "a-%{ gen : counter | raw }",
            "${gen: counter}",
        ] {
            assert!(!allowed(counter), "{counter}");
        }
        for text in ["gen:counter", "%%{gen:counter}", "%{gen:uuid}"] {
            assert!(allowed(text), "{text}");
        }
    }

    #[derive(Debug)]
    struct CustomFactory;

    impl crate::traits::CustomMiddlewareFactory for CustomFactory {
        fn can_run_in_parallel(&self, config: &serde_json::Value) -> bool {
            config["stateless"] == true
        }
    }

    #[test]
    fn a_custom_middleware_may_sit_above_the_marker_if_its_factory_allows_it() {
        let name = "parallel_custom";
        crate::extensions::register_middleware_factory(name, Arc::new(CustomFactory)).unwrap();
        let above = |stateless: bool| {
            let config = serde_json::json!({ "stateless": stateless });
            let name = name.into();
            [Middleware::Custom { name, config }]
        };
        let config = ParallelMiddleware::default();
        assert!(lane_count(&config, &above(true), "r").is_ok());
        assert!(check_output(&config, &above(true), "r").is_ok());

        assert!(lane_count(&config, &above(false), "r").is_err());
        let err = check_output(&config, &above(false), "r").unwrap_err();
        assert!(err.to_string().contains("can_run_in_parallel"), "{err}");
    }

    #[derive(Debug)]
    struct DeclaringFactory;

    impl crate::traits::CustomMiddlewareFactory for DeclaringFactory {
        fn config_schema(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({ "type": "object", "x-mqb-parallel": true }))
        }
    }

    #[test]
    fn a_middleware_declares_it_in_its_schema_as_a_plugin_would() {
        let name = "parallel_declared";
        crate::extensions::register_middleware_factory(name, Arc::new(DeclaringFactory)).unwrap();
        let above = [Middleware::Custom {
            name: name.into(),
            config: serde_json::json!({}),
        }];
        assert!(lane_count(&ParallelMiddleware::default(), &above, "r").is_ok());
    }

    #[derive(Default)]
    struct Stats {
        arrived: Mutex<Vec<u64>>,
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    /// Slows early batches down, records what reached it, then forwards to `inner` if any.
    struct Probe {
        inner: Option<Box<dyn MessagePublisher>>,
        stats: Arc<Stats>,
    }

    #[async_trait]
    impl MessagePublisher for Probe {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let seq: u64 = messages[0].get_payload_str().parse().unwrap();
            let active = self.stats.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.stats.peak.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(10 * (6 - seq))).await;
            self.stats.arrived.lock().unwrap().push(seq);
            self.stats.active.fetch_sub(1, Ordering::SeqCst);
            match &self.inner {
                Some(inner) => inner.send_batch(messages).await,
                None => Ok(SentBatch::Ack),
            }
        }

        fn requires_ordered_publish(&self) -> bool {
            self.inner
                .as_ref()
                .is_none_or(|inner| inner.requires_ordered_publish())
        }

        fn takes_publish_turn(&self) -> bool {
            self.inner
                .as_ref()
                .is_some_and(|inner| inner.takes_publish_turn())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Above the marker, sends each message of its batch on its own, slower for early batches.
    struct Splitter(Box<dyn MessagePublisher>);

    #[async_trait]
    impl MessagePublisher for Splitter {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            for message in messages {
                let n: u64 = message.get_payload_str().parse().unwrap();
                tokio::time::sleep(Duration::from_millis(12 - n)).await;
                self.0.send(message).await?;
            }
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// An ordered sink that records every message number in arrival order.
    struct Recorder(Arc<Stats>);

    #[async_trait]
    impl MessagePublisher for Recorder {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let numbers = messages
                .iter()
                .map(|m| m.get_payload_str().parse::<u64>().unwrap());
            self.0.arrived.lock().unwrap().extend(numbers);
            Ok(SentBatch::Ack)
        }

        fn requires_ordered_publish(&self) -> bool {
            true
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// The turn must cover the whole outer batch, also when a wrapper splits it into sends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_sends_above_the_marker_keep_the_turn_for_the_whole_batch() {
        let sink = Arc::new(Stats::default());
        let recorder = Box::new(Recorder(sink.clone()));
        let chain: Arc<dyn MessagePublisher> =
            Arc::new(Splitter(Box::new(TurnPublisher::new(recorder))));
        let mut prev = None;
        let mut sends = tokio::task::JoinSet::new();
        for seq in 0..6u64 {
            let (release, next) = tokio::sync::oneshot::channel();
            let turn = PublishTurn {
                ticket: OrderTicket {
                    prev: prev.replace(next),
                    _release: release,
                    failed: Default::default(),
                    sending: false,
                },
                waiting: None,
                reached: None,
            };
            let chain = chain.clone();
            let batch = [2 * seq, 2 * seq + 1].map(|n| CanonicalMessage::from(n.to_string()));
            sends.spawn(with_publish_turn(turn, async move {
                chain.send_batch(batch.to_vec()).await
            }));
        }
        while let Some(sent) = sends.join_next().await {
            sent.unwrap().0.unwrap();
        }
        assert_eq!(*sink.arrived.lock().unwrap(), (0..12).collect::<Vec<_>>());
    }

    /// A batch that skips the marker waits for its predecessor after its send; that wait is
    /// reported as queued, so the stall check leaves it out.
    #[tokio::test]
    async fn a_batch_that_skips_the_marker_reports_its_wait_as_queued() {
        let (_release_prev, prev) = tokio::sync::oneshot::channel();
        let (release, _next) = tokio::sync::oneshot::channel();
        let (waiting, waiting_rx) = tokio::sync::oneshot::channel();
        let turn = PublishTurn {
            ticket: OrderTicket {
                prev: Some(prev),
                _release: release,
                failed: Default::default(),
                sending: false,
            },
            waiting: Some(waiting),
            reached: None,
        };
        let send = tokio::spawn(with_publish_turn(turn, async {}));
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting_rx)
            .await
            .expect("the wait for the predecessor is reported")
            .unwrap();
        assert!(!send.is_finished(), "it still waits for its predecessor");
        send.abort();
    }

    /// Above the marker, answers batch 1 without sending it on, as a handler that only acks.
    struct SkipOne(Box<dyn MessagePublisher>);

    #[async_trait]
    impl MessagePublisher for SkipOne {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            match messages[0].get_payload_str().as_ref() {
                "1" => Ok(SentBatch::Ack),
                _ => self.0.send_batch(messages).await,
            }
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// An ordered sink that is slow for batch 0.
    struct SlowFirst(Arc<Stats>);

    #[async_trait]
    impl MessagePublisher for SlowFirst {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let seq: u64 = messages[0].get_payload_str().parse().unwrap();
            if seq == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            self.0.arrived.lock().unwrap().push(seq);
            Ok(SentBatch::Ack)
        }

        fn requires_ordered_publish(&self) -> bool {
            true
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// A batch that never reaches the marker must still pass its turn on in order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_batch_that_skips_the_marker_keeps_the_order() {
        let sink = Arc::new(Stats::default());
        let chain: Arc<dyn MessagePublisher> = Arc::new(SkipOne(Box::new(TurnPublisher::new(
            Box::new(SlowFirst(sink.clone())),
        ))));
        let mut prev = None;
        let mut sends = tokio::task::JoinSet::new();
        for seq in 0..3u64 {
            let (release, next) = tokio::sync::oneshot::channel();
            let turn = PublishTurn {
                ticket: OrderTicket {
                    prev: prev.replace(next),
                    _release: release,
                    failed: Default::default(),
                    sending: false,
                },
                waiting: None,
                reached: None,
            };
            let chain = chain.clone();
            sends.spawn(with_publish_turn(turn, async move {
                chain
                    .send_batch(vec![CanonicalMessage::from(seq.to_string())])
                    .await
            }));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while let Some(sent) = sends.join_next().await {
            sent.unwrap().0.unwrap();
        }
        assert_eq!(*sink.arrived.lock().unwrap(), vec![0, 2]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_output_marker_overlaps_above_and_orders_below() {
        let (above, sink) = (Arc::new(Stats::default()), Arc::new(Stats::default()));
        let chain: Arc<dyn MessagePublisher> = Arc::new(Probe {
            inner: Some(Box::new(TurnPublisher::new(Box::new(Probe {
                inner: None,
                stats: sink.clone(),
            })))),
            stats: above.clone(),
        });
        assert!(chain.takes_publish_turn() && chain.requires_ordered_publish());

        let mut prev = None;
        let mut sends = tokio::task::JoinSet::new();
        for seq in 0..6u64 {
            let (release, next) = tokio::sync::oneshot::channel();
            let turn = PublishTurn {
                ticket: OrderTicket {
                    prev: prev.replace(next),
                    _release: release,
                    failed: Default::default(),
                    sending: false,
                },
                waiting: None,
                reached: None,
            };
            let chain = chain.clone();
            sends.spawn(with_publish_turn(turn, async move {
                chain
                    .send_batch(vec![CanonicalMessage::from(seq.to_string())])
                    .await
            }));
        }
        while let Some(sent) = sends.join_next().await {
            sent.unwrap().0.unwrap();
        }

        assert!(
            above.peak.load(Ordering::SeqCst) > 1,
            "the entries above overlap"
        );
        assert_eq!(*sink.arrived.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(sink.peak.load(Ordering::SeqCst), 1);
    }

    /// A memory route keeps every message, with a transform in the lanes. Output workers
    /// publish concurrently, so source order is only checked at concurrency 1.
    #[cfg(feature = "zen")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_route_keeps_every_message_in_read_order() {
        use crate::models::{Endpoint, Route};
        const TOTAL: usize = 10_000;
        for concurrency in [1, 8] {
            let middlewares: Vec<Middleware> = serde_json::from_value(serde_json::json!([
                {"transform": {"mapping": {"n": "$.n", "tag": {"path": "$.tag", "default": "x"}}}},
                {"parallel": {"max_in_flight": 4}},
            ]))
            .unwrap();
            let name = format!("parallel_order_{concurrency}");
            let mut input = Endpoint::new_memory(&format!("{name}_in"), TOTAL);
            for middleware in middlewares {
                input = input.add_middleware(middleware);
            }
            let output = Endpoint::new_memory(&format!("{name}_out"), TOTAL);
            let channel = input.channel().unwrap();
            let messages = (0..TOTAL)
                .map(|n| CanonicalMessage::new(format!(r#"{{"n":{n}}}"#).into_bytes(), None))
                .collect();
            channel.fill_messages(messages).await.unwrap();
            channel.close();
            let out = output.channel().unwrap();

            Route::new(input, output)
                .with_concurrency(concurrency)
                .with_batch_size(16)
                .run_until_err(&name, None, None)
                .await
                .unwrap();

            let mut got: Vec<u64> = out
                .drain_messages()
                .iter()
                .map(|m| {
                    let doc: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
                    doc["n"].as_u64().unwrap()
                })
                .collect();
            if concurrency > 1 {
                got.sort_unstable();
            }
            assert_eq!(
                got,
                (0..TOTAL as u64).collect::<Vec<_>>(),
                "concurrency {concurrency}"
            );
        }
    }
}
