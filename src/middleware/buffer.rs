use crate::CanonicalMessage;
use crate::models::BufferMiddleware;
use crate::traits::{
    BatchCommitFunc, BoxFuture, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, Received, ReceivedBatch, Sent, SentBatch,
};
use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Duration, Instant, timeout_at};

struct PendingEntry {
    message: CanonicalMessage,
    result_tx: oneshot::Sender<Result<Sent, PublisherError>>,
}

struct InFlightEntry {
    message_id: u128,
    result_tx: oneshot::Sender<Result<Sent, PublisherError>>,
}

struct PendingBatch {
    entries: Vec<InFlightEntry>,
    messages: Vec<CanonicalMessage>,
}

#[derive(Default)]
struct BufferState {
    pending: VecDeque<PendingEntry>,
    flush_in_progress: bool,
    timer_generation: u64,
    flush_waiters: Vec<oneshot::Sender<()>>,
}

struct BufferCore {
    inner: Arc<dyn MessagePublisher>,
    max_messages: usize,
    max_delay: Duration,
    state: Mutex<BufferState>,
}

impl BufferCore {
    fn spawn_timer(self: &Arc<Self>, generation: u64) {
        let delay = self.max_delay;
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if let Some(core) = weak.upgrade() {
                core.on_timer(generation).await;
            }
        });
    }

    fn try_start_flush(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            if let Some(core) = weak.upgrade() {
                core.maybe_flush().await;
            }
        });
    }

    async fn on_timer(self: Arc<Self>, generation: u64) {
        let should_flush = {
            let state = self.state.lock().await;
            state.timer_generation == generation
                && !state.flush_in_progress
                && !state.pending.is_empty()
        };
        if should_flush {
            self.maybe_flush().await;
        }
    }

    async fn maybe_flush(self: Arc<Self>) {
        let (batch, waiters) = {
            let mut state = self.state.lock().await;
            if state.flush_in_progress || state.pending.is_empty() {
                return;
            }
            let batch = take_batch(&mut state.pending, self.max_messages);
            if batch.entries.is_empty() {
                (None, std::mem::take(&mut state.flush_waiters))
            } else {
                state.flush_in_progress = true;
                state.timer_generation = state.timer_generation.wrapping_add(1);
                (Some(batch), Vec::new())
            }
        };

        for waiter in waiters {
            let _ = waiter.send(());
        }
        if let Some(batch) = batch {
            self.process_batch(batch).await;
        }
    }

    async fn process_batch(self: Arc<Self>, batch: PendingBatch) {
        // A panic must not skip the reset below, or every later send waits forever.
        let send_result = AssertUnwindSafe(self.inner.send_batch(batch.messages))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                Err(PublisherError::Connection(anyhow!(
                    "Buffered send panicked"
                )))
            });
        distribute_batch_results(batch.entries, send_result);

        let (waiters, next_timer, should_flush_again) = {
            let mut state = self.state.lock().await;
            state.flush_in_progress = false;

            let waiters = if state.pending.is_empty() {
                std::mem::take(&mut state.flush_waiters)
            } else {
                Vec::new()
            };

            if state.pending.is_empty() {
                (waiters, None, false)
            } else if state.pending.len() >= self.max_messages || !state.flush_waiters.is_empty() {
                (waiters, None, true)
            } else {
                state.timer_generation = state.timer_generation.wrapping_add(1);
                (waiters, Some(state.timer_generation), false)
            }
        };

        for waiter in waiters {
            let _ = waiter.send(());
        }

        if let Some(generation) = next_timer {
            self.spawn_timer(generation);
        }
        if should_flush_again {
            self.try_start_flush();
        }
    }
}

/// Drops sends whose caller gave up, and ends the batch at a repeated message id,
/// since results are matched back to callers by id.
fn take_batch(pending: &mut VecDeque<PendingEntry>, max_messages: usize) -> PendingBatch {
    let count = pending.len().min(max_messages);
    let mut entries = Vec::with_capacity(count);
    let mut messages = Vec::with_capacity(count);
    let mut ids = HashSet::with_capacity(count);

    while entries.len() < max_messages {
        let Some(front) = pending.front() else {
            break;
        };
        if front.result_tx.is_closed() {
            pending.pop_front();
            continue;
        }
        if !ids.insert(front.message.message_id) {
            break;
        }
        let entry = pending.pop_front().expect("front entry checked above");
        entries.push(InFlightEntry {
            message_id: entry.message.message_id,
            result_tx: entry.result_tx,
        });
        messages.push(entry.message);
    }

    PendingBatch { entries, messages }
}

fn distribute_batch_results(
    entries: Vec<InFlightEntry>,
    send_result: Result<SentBatch, PublisherError>,
) {
    match send_result {
        Ok(SentBatch::Ack) => {
            for entry in entries {
                let _ = entry.result_tx.send(Ok(Sent::Ack));
            }
        }
        Ok(SentBatch::Partial { responses, failed }) => {
            let mut response_map: HashMap<u128, CanonicalMessage> = responses
                .unwrap_or_default()
                .into_iter()
                .map(|response| (response.message_id, response))
                .collect();
            let mut failed_map: HashMap<u128, PublisherError> = failed
                .into_iter()
                .map(|(message, error)| (message.message_id, error))
                .collect();

            for entry in entries {
                // Entries sharing an id cannot be told apart, so a failure fails them all.
                let result = if let Some(error) = failed_map.get_mut(&entry.message_id) {
                    let copy = rebuild_error(error, &error.to_string());
                    Err(std::mem::replace(error, copy))
                } else if let Some(response) = response_map.remove(&entry.message_id) {
                    Ok(Sent::Response(response))
                } else {
                    Ok(Sent::Ack)
                };
                let _ = entry.result_tx.send(result);
            }
        }
        Err(error) => {
            let message = error.to_string();
            for entry in entries {
                let _ = entry.result_tx.send(Err(rebuild_error(&error, &message)));
            }
        }
    }
}

pub(super) fn rebuild_error(error: &PublisherError, message: &str) -> PublisherError {
    match error {
        PublisherError::Retryable(_) => PublisherError::Retryable(anyhow!(message.to_string())),
        PublisherError::NonRetryable(_) => {
            PublisherError::NonRetryable(anyhow!(message.to_string()))
        }
        PublisherError::Connection(_) => PublisherError::Connection(anyhow!(message.to_string())),
    }
}

async fn await_send_result(
    receiver: oneshot::Receiver<Result<Sent, PublisherError>>,
) -> Result<Sent, PublisherError> {
    match receiver.await {
        Ok(result) => result,
        Err(_) => Err(PublisherError::Connection(anyhow!(
            "Buffer middleware dropped a pending send result unexpectedly"
        ))),
    }
}

pub struct BufferPublisher {
    core: Arc<BufferCore>,
}

impl BufferPublisher {
    pub fn new(
        inner: Box<dyn MessagePublisher>,
        config: &BufferMiddleware,
    ) -> anyhow::Result<Self> {
        if config.max_messages == 0 {
            return Err(anyhow!("Buffer max_messages must be greater than zero"));
        }

        Ok(Self {
            core: Arc::new(BufferCore {
                inner: inner.into(),
                max_messages: config.max_messages,
                max_delay: Duration::from_millis(config.max_delay_ms),
                state: Mutex::new(BufferState::default()),
            }),
        })
    }

    async fn enqueue_messages(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Vec<oneshot::Receiver<Result<Sent, PublisherError>>> {
        if messages.is_empty() {
            return Vec::new();
        }

        let mut state = self.core.state.lock().await;
        let was_empty = state.pending.is_empty();
        let mut receivers = Vec::with_capacity(messages.len());

        for message in messages {
            let (result_tx, result_rx) = oneshot::channel();
            state.pending.push_back(PendingEntry { message, result_tx });
            receivers.push(result_rx);
        }

        let should_flush_now = state.pending.len() >= self.core.max_messages;
        let next_timer = if !should_flush_now && was_empty && !state.flush_in_progress {
            state.timer_generation = state.timer_generation.wrapping_add(1);
            Some(state.timer_generation)
        } else {
            None
        };

        drop(state);

        if let Some(generation) = next_timer {
            self.core.spawn_timer(generation);
        }
        if should_flush_now {
            self.core.try_start_flush();
        }

        receivers
    }
}

#[async_trait]
impl MessagePublisher for BufferPublisher {
    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        self.core.inner.on_connect_hook()
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            self.flush().await?;
            if let Some(hook) = self.core.inner.on_disconnect_hook() {
                hook.await?;
            }
            Ok(())
        }))
    }

    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        let mut receivers = self.enqueue_messages(vec![message]).await;
        await_send_result(receivers.pop().expect("single message receiver missing")).await
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if messages.is_empty() {
            return Ok(SentBatch::Ack);
        }

        let receivers = self.enqueue_messages(messages.clone()).await;
        let mut responses = Vec::new();
        let mut failed = Vec::new();

        for (message, receiver) in messages.into_iter().zip(receivers) {
            match await_send_result(receiver).await {
                Ok(Sent::Ack) => {}
                Ok(Sent::Response(response)) => responses.push(response),
                Err(error) => failed.push((message, error)),
            }
        }

        if failed.is_empty() && responses.is_empty() {
            Ok(SentBatch::Ack)
        } else {
            Ok(SentBatch::Partial {
                responses: if responses.is_empty() {
                    None
                } else {
                    Some(responses)
                },
                failed,
            })
        }
    }

    async fn flush(&self) -> anyhow::Result<()> {
        loop {
            let flush_waiter = {
                let mut state = self.core.state.lock().await;
                if state.pending.is_empty() && !state.flush_in_progress {
                    None
                } else {
                    let (tx, rx) = oneshot::channel();
                    state.flush_waiters.push(tx);
                    Some(rx)
                }
            };

            let Some(flush_waiter) = flush_waiter else {
                break;
            };

            self.core.try_start_flush();
            flush_waiter
                .await
                .map_err(|_| anyhow!("Buffer flush waiter dropped unexpectedly"))?;
        }

        self.core.inner.flush().await
    }

    async fn status(&self) -> crate::traits::EndpointStatus {
        self.core.inner.status().await
    }

    crate::traits::forward_publisher_meta!(flags; core.inner);

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Linger for `receive_batch`: coalesces trickling reads into real batches, up to
/// `max_messages` or `max_delay`. Needs `batch_size` >= the desired buffer.
///
/// Only for consumers with [`receive_is_cancel_safe`](MessageConsumer::receive_is_cancel_safe),
/// directly above the source: the linger may cancel an in-flight inner `receive_batch`.
pub struct BufferConsumer {
    inner: Box<dyn MessageConsumer>,
    max_messages: usize,
    max_delay: Duration,
    // Partial batch of a linger; kept here so a cancelled `receive_batch` loses nothing.
    held: Vec<CanonicalMessage>,
    // Mutex only for `Sync` (commit closures are `Send` only); reached through `get_mut`.
    held_commits: Mutex<Vec<(usize, BatchCommitFunc)>>,
    deadline: Instant,
}

impl BufferConsumer {
    pub fn new(inner: Box<dyn MessageConsumer>, config: &BufferMiddleware) -> anyhow::Result<Self> {
        if !inner.receive_is_cancel_safe() {
            return Err(anyhow!(
                "Buffer middleware requires a cancel-safe input consumer (such as memory, HTTP, WebSocket or gRPC server) \
                 placed directly above the source endpoint; its linger may cancel an in-flight \
                 inner receive_batch, which would corrupt delivery on other transports"
            ));
        }
        Self::new_unchecked(inner, config)
    }

    /// Builds a `BufferConsumer` without the cancel-safety check. Callers must
    /// guarantee `inner` is cancel-safe; used by tests with controlled mocks.
    pub(crate) fn new_unchecked(
        inner: Box<dyn MessageConsumer>,
        config: &BufferMiddleware,
    ) -> anyhow::Result<Self> {
        if config.max_messages == 0 {
            return Err(anyhow!("Buffer max_messages must be greater than zero"));
        }

        Ok(Self {
            inner,
            max_messages: config.max_messages,
            max_delay: Duration::from_millis(config.max_delay_ms),
            held: Vec::new(),
            held_commits: Mutex::new(Vec::new()),
            deadline: Instant::now(),
        })
    }
}

/// Splits the merged disposition vec back to each sub-batch's original commit, in order.
/// After a failed commit an `ordered` source gets no later one, which would move it past the
/// failed batch; any other source still has the rest settled.
pub(super) fn merge_commits(
    ordered: bool,
    commits: Vec<(usize, BatchCommitFunc)>,
) -> BatchCommitFunc {
    Box::new(move |dispositions: Vec<MessageDisposition>| {
        Box::pin(async move {
            let mut dispositions = dispositions.into_iter();
            let mut first_error = None;
            for (count, commit) in commits {
                let slice = dispositions.by_ref().take(count).collect();
                if let Err(e) = commit(slice).await {
                    first_error.get_or_insert(e);
                    if ordered {
                        break;
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })
    })
}

#[async_trait]
impl MessageConsumer for BufferConsumer {
    crate::traits::forward_consumer_meta!(flags; inner);

    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_connect_hook()
    }

    /// Nacks the partial batch of a cancelled linger.
    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        // Never contended: no read runs during a disconnect.
        let held = self.held_commits.try_lock();
        let held = held.map(|mut held| std::mem::take(&mut *held)).unwrap_or_default();
        // An ordered source gets no nack, see `ongoing_read::nack_at_stop`.
        if held.is_empty() || self.commit_requires_order() {
            return self.inner.on_disconnect_hook();
        }
        Some(Box::pin(async move {
            let count = held.iter().map(|(count, _)| count).sum();
            let nacked = merge_commits(false, held)(vec![MessageDisposition::Nack; count]).await;
            if let Some(hook) = self.inner.on_disconnect_hook() {
                hook.await?;
            }
            nacked
        }))
    }

    async fn receive(&mut self) -> Result<Received, ConsumerError> {
        self.inner.receive().await
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let target = max_messages.min(self.max_messages).max(1);

        // A cancelled call left a partial batch: resume its linger instead of reading anew.
        if self.held_commits.get_mut().is_empty() {
            // Block for the first read; first-read errors propagate as-is.
            let first = self.inner.receive_batch(target).await?;

            // Nothing to coalesce.
            if first.messages.is_empty()
                || first.messages.len() >= target
                || self.max_delay.is_zero()
            {
                return Ok(first);
            }

            self.held_commits
                .get_mut()
                .push((first.messages.len(), first.commit));
            self.held = first.messages;
            self.deadline = Instant::now() + self.max_delay;
        }

        // Fill until target or window close.
        while self.held.len() < target {
            let remaining = target - self.held.len();
            match timeout_at(self.deadline, self.inner.receive_batch(remaining)).await {
                Ok(Ok(batch)) if !batch.messages.is_empty() => {
                    self.held_commits
                        .get_mut()
                        .push((batch.messages.len(), batch.commit));
                    self.held.extend(batch.messages);
                }
                // Empty/expired/error: flush what we hold; an inner error recurs next call.
                _ => break,
            }
        }

        let ordered = self.commit_requires_order();
        Ok(ReceivedBatch {
            messages: std::mem::take(&mut self.held),
            commit: merge_commits(ordered, std::mem::take(self.held_commits.get_mut())),
        })
    }

    async fn status(&self) -> EndpointStatus {
        self.inner.status().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::sync::Notify;
    use tokio::time::{Instant, timeout};

    #[derive(Clone)]
    struct BlockingPublisher {
        batches: Arc<StdMutex<Vec<Vec<CanonicalMessage>>>>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl MessagePublisher for BlockingPublisher {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            self.batches.lock().unwrap().push(messages);
            self.release.notified().await;
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Clone)]
    struct PartialPublisher;

    #[async_trait]
    impl MessagePublisher for PartialPublisher {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let mut response = CanonicalMessage::from("ok");
            response.message_id = messages[0].message_id;
            Ok(SentBatch::Partial {
                responses: Some(vec![response]),
                failed: vec![(
                    messages[1].clone(),
                    PublisherError::NonRetryable(anyhow!("boom")),
                )],
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Clone)]
    struct RecordingPublisher {
        batches: Arc<StdMutex<Vec<Vec<CanonicalMessage>>>>,
    }

    #[async_trait]
    impl MessagePublisher for RecordingPublisher {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            self.batches.lock().unwrap().push(messages);
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn test_buffer_merges_single_sends_without_acknowledging_early() {
        let batches = Arc::new(StdMutex::new(Vec::new()));
        let release = Arc::new(Notify::new());
        let publisher = Arc::new(
            BufferPublisher::new(
                Box::new(BlockingPublisher {
                    batches: batches.clone(),
                    release: release.clone(),
                }),
                &BufferMiddleware {
                    max_messages: 8,
                    max_delay_ms: 25,
                },
            )
            .unwrap(),
        );

        let first = {
            let publisher = Arc::clone(&publisher);
            tokio::spawn(async move { publisher.send(CanonicalMessage::from("one")).await })
        };
        let second = {
            let publisher = Arc::clone(&publisher);
            tokio::spawn(async move { publisher.send(CanonicalMessage::from("two")).await })
        };

        let started = Instant::now();
        loop {
            if batches.lock().unwrap().len() == 1 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(1));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert_eq!(batches.lock().unwrap()[0].len(), 2);
        assert!(!first.is_finished());
        assert!(!second.is_finished());

        release.notify_waiters();

        assert!(matches!(first.await.unwrap().unwrap(), Sent::Ack));
        assert!(matches!(second.await.unwrap().unwrap(), Sent::Ack));
    }

    /// Panics on the first batch, then delivers.
    struct PanicOncePublisher(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl MessagePublisher for PanicOncePublisher {
        async fn send_batch(
            &self,
            _messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                panic!("sink panicked");
            }
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_panicking_send_fails_its_batch_and_leaves_the_buffer_usable() {
        let publisher = BufferPublisher::new(
            Box::new(PanicOncePublisher(Default::default())),
            &BufferMiddleware {
                max_messages: 8,
                max_delay_ms: 1,
            },
        )
        .unwrap();

        let first = publisher.send(CanonicalMessage::from("one")).await;
        assert!(matches!(first, Err(PublisherError::Connection(_))));
        let second = timeout(
            Duration::from_secs(1),
            publisher.send(CanonicalMessage::from("two")),
        )
        .await
        .expect("the buffer must flush again after a panic");
        assert!(matches!(second, Ok(Sent::Ack)));
    }

    async fn wait_for_batches(batches: &Arc<StdMutex<Vec<Vec<CanonicalMessage>>>>, count: usize) {
        let started = Instant::now();
        while batches.lock().unwrap().len() < count {
            assert!(started.elapsed() < Duration::from_secs(1));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test]
    async fn test_buffer_zero_delay_batches_sends_arriving_during_a_flush() {
        let batches = Arc::new(StdMutex::new(Vec::new()));
        let release = Arc::new(Notify::new());
        let publisher = Arc::new(
            BufferPublisher::new(
                Box::new(BlockingPublisher {
                    batches: batches.clone(),
                    release: release.clone(),
                }),
                &BufferMiddleware {
                    max_messages: 8,
                    max_delay_ms: 0,
                },
            )
            .unwrap(),
        );
        let spawn_send = |body: &'static str| {
            let publisher = Arc::clone(&publisher);
            tokio::spawn(async move { publisher.send(CanonicalMessage::from(body)).await })
        };

        // A lone send goes out at once, as a batch of one.
        let first = spawn_send("one");
        wait_for_batches(&batches, 1).await;
        assert_eq!(batches.lock().unwrap()[0].len(), 1);

        // Sends arriving while that batch is in flight wait for it.
        let later = [spawn_send("two"), spawn_send("three"), spawn_send("four")];
        let started = Instant::now();
        while publisher.core.state.lock().await.pending.len() < 3 {
            assert!(started.elapsed() < Duration::from_secs(1));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(batches.lock().unwrap().len(), 1);

        release.notify_waiters();
        assert!(matches!(first.await.unwrap().unwrap(), Sent::Ack));

        // They leave together as the next batch.
        wait_for_batches(&batches, 2).await;
        assert_eq!(batches.lock().unwrap()[1].len(), 3);
        release.notify_waiters();
        for send in later {
            assert!(matches!(send.await.unwrap().unwrap(), Sent::Ack));
        }
        assert_eq!(batches.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_buffer_maps_partial_batch_results_back_to_callers() {
        let publisher = BufferPublisher::new(
            Box::new(PartialPublisher),
            &BufferMiddleware {
                max_messages: 8,
                max_delay_ms: 0,
            },
        )
        .unwrap();

        let first = CanonicalMessage::from("one");
        let second = CanonicalMessage::from("two");
        let result = publisher
            .send_batch(vec![first.clone(), second.clone()])
            .await
            .unwrap();

        match result {
            SentBatch::Partial { responses, failed } => {
                assert_eq!(responses.unwrap().len(), 1);
                assert_eq!(failed.len(), 1);
                assert_eq!(failed[0].0.message_id, second.message_id);
            }
            SentBatch::Ack => panic!("expected partial batch result"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_does_not_wait_out_the_delay_for_sends_queued_behind_a_running_one() {
        let release = Arc::new(Notify::new());
        let publisher = Arc::new(
            BufferPublisher::new(
                Box::new(BlockingPublisher {
                    batches: Arc::default(),
                    release: release.clone(),
                }),
                &BufferMiddleware {
                    max_messages: 8,
                    max_delay_ms: 60_000,
                },
            )
            .unwrap(),
        );
        let started = Instant::now();
        let send = |payload: &'static str| {
            let publisher = publisher.clone();
            tokio::spawn(async move { publisher.send(CanonicalMessage::from(payload)).await })
        };
        let first = send("one");
        tokio::time::sleep(Duration::from_millis(1)).await;
        let flush = tokio::spawn({
            let publisher = publisher.clone();
            async move { publisher.flush().await }
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        let second = send("two");
        tokio::time::sleep(Duration::from_millis(1)).await;
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(1)).await;
        release.notify_one();
        flush.await.unwrap().unwrap();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn test_buffer_flush_forces_pending_messages_out_before_timeout() {
        let batches = Arc::new(StdMutex::new(Vec::new()));
        let publisher = Arc::new(
            BufferPublisher::new(
                Box::new(RecordingPublisher {
                    batches: batches.clone(),
                }),
                &BufferMiddleware {
                    max_messages: 16,
                    max_delay_ms: 1_000,
                },
            )
            .unwrap(),
        );

        let send_task = {
            let publisher = Arc::clone(&publisher);
            tokio::spawn(async move { publisher.send(CanonicalMessage::from("one")).await })
        };

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(batches.lock().unwrap().is_empty());

        publisher.flush().await.unwrap();
        timeout(Duration::from_secs(1), send_task)
            .await
            .expect("send task did not complete after flush")
            .unwrap()
            .unwrap();

        assert_eq!(batches.lock().unwrap().len(), 1);
        assert_eq!(batches.lock().unwrap()[0].len(), 1);
    }

    #[tokio::test]
    async fn test_buffer_skips_cancelled_sends_and_splits_repeated_ids() {
        let batches = Arc::new(StdMutex::new(Vec::new()));
        let publisher = BufferPublisher::new(
            Box::new(RecordingPublisher {
                batches: batches.clone(),
            }),
            &BufferMiddleware {
                max_messages: 16,
                max_delay_ms: 1_000,
            },
        )
        .unwrap();

        let cancelled = publisher
            .enqueue_messages(vec![CanonicalMessage::from("gone")])
            .await;
        drop(cancelled);
        let first = CanonicalMessage::from("a");
        let mut repeat = CanonicalMessage::from("b");
        repeat.message_id = first.message_id;
        let receivers = publisher.enqueue_messages(vec![first, repeat]).await;

        publisher.flush().await.unwrap();
        for receiver in receivers {
            assert!(matches!(await_send_result(receiver).await, Ok(Sent::Ack)));
        }
        let bodies: Vec<Vec<String>> = batches
            .lock()
            .unwrap()
            .iter()
            .map(|batch| batch.iter().map(|m| m.get_payload_str().into()).collect())
            .collect();
        assert_eq!(bodies, vec![vec!["a".to_string()], vec!["b".to_string()]]);
    }

    /// Yields one message per call (ids ascending), recording each commit's disposition.
    /// After `limit`, ends the stream or blocks per `block_when_empty`.
    #[derive(Clone)]
    struct TrickleConsumer {
        next_id: Arc<StdMutex<u128>>,
        limit: u128,
        block_when_empty: bool,
        committed: Arc<StdMutex<Vec<(u128, bool)>>>,
    }

    #[async_trait]
    impl MessageConsumer for TrickleConsumer {
        async fn receive_batch(
            &mut self,
            _max_messages: usize,
        ) -> Result<ReceivedBatch, ConsumerError> {
            // Release the lock before any await.
            let next_id = {
                let mut n = self.next_id.lock().unwrap();
                if *n >= self.limit {
                    None
                } else {
                    let id = *n;
                    *n += 1;
                    Some(id)
                }
            };
            let id = match next_id {
                Some(id) => id,
                None if self.block_when_empty => {
                    // Never resolves; linger deadline must cancel it.
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    unreachable!();
                }
                None => return Err(ConsumerError::EndOfStream),
            };

            let mut message = CanonicalMessage::from("m");
            message.message_id = id;

            let committed = self.committed.clone();
            let commit: BatchCommitFunc = Box::new(move |dispositions: Vec<MessageDisposition>| {
                Box::pin(async move {
                    for disposition in dispositions {
                        committed
                            .lock()
                            .unwrap()
                            .push((id, matches!(disposition, MessageDisposition::Ack)));
                    }
                    Ok(())
                })
            });

            Ok(ReceivedBatch {
                messages: vec![message],
                commit,
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn an_ordered_source_gets_no_commit_behind_a_failed_one() {
        for ordered in [true, false] {
            let ran = Arc::new(StdMutex::new(Vec::new()));
            let commits = (0..3).map(|id| {
                let ran = ran.clone();
                let commit: BatchCommitFunc = Box::new(move |_| {
                    Box::pin(async move {
                        ran.lock().unwrap().push(id);
                        anyhow::ensure!(id != 1, "commit failed");
                        Ok(())
                    })
                });
                (1, commit)
            });
            let merged = merge_commits(ordered, commits.collect());
            assert!(merged(vec![MessageDisposition::Ack; 3]).await.is_err());
            let expected = if ordered { vec![0, 1] } else { vec![0, 1, 2] };
            assert_eq!(*ran.lock().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn test_buffer_consumer_coalesces_trickling_reads_and_routes_commits() {
        let committed = Arc::new(StdMutex::new(Vec::new()));
        let mut consumer = BufferConsumer::new_unchecked(
            Box::new(TrickleConsumer {
                next_id: Arc::new(StdMutex::new(0)),
                limit: 8,
                block_when_empty: false,
                committed: committed.clone(),
            }),
            &BufferMiddleware {
                max_messages: 8,
                max_delay_ms: 50,
            },
        )
        .unwrap();

        // Caller asks 64; buffer caps at max_messages = 8.
        let batch = consumer.receive_batch(64).await.unwrap();
        assert_eq!(batch.messages.len(), 8);
        let ids: Vec<u128> = batch.messages.iter().map(|m| m.message_id).collect();
        assert_eq!(ids, (0..8).collect::<Vec<u128>>());

        let dispositions: Vec<MessageDisposition> = (0..8)
            .map(|i| {
                if i % 2 == 0 {
                    MessageDisposition::Ack
                } else {
                    MessageDisposition::Nack
                }
            })
            .collect();
        (batch.commit)(dispositions).await.unwrap();

        let recorded = committed.lock().unwrap().clone();
        assert_eq!(recorded.len(), 8);
        for (i, (id, is_ack)) in recorded.iter().enumerate() {
            assert_eq!(*id, i as u128);
            assert_eq!(*is_ack, i % 2 == 0);
        }
    }

    #[tokio::test]
    async fn test_buffer_consumer_flushes_on_linger_deadline() {
        let committed = Arc::new(StdMutex::new(Vec::new()));
        let mut consumer = BufferConsumer::new_unchecked(
            Box::new(TrickleConsumer {
                next_id: Arc::new(StdMutex::new(0)),
                limit: 2,
                block_when_empty: true,
                committed,
            }),
            &BufferMiddleware {
                max_messages: 8,
                max_delay_ms: 30,
            },
        )
        .unwrap();

        // 2 messages available, then blocks: deadline must flush the partial batch.
        let started = Instant::now();
        let batch = consumer.receive_batch(64).await.unwrap();
        assert_eq!(batch.messages.len(), 2);
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    #[tokio::test]
    async fn test_buffer_consumer_keeps_held_messages_when_cancelled_mid_linger() {
        let mut consumer = BufferConsumer::new_unchecked(
            Box::new(TrickleConsumer {
                next_id: Arc::new(StdMutex::new(0)),
                limit: 2,
                block_when_empty: true,
                committed: Arc::new(StdMutex::new(Vec::new())),
            }),
            &BufferMiddleware {
                max_messages: 8,
                max_delay_ms: 200,
            },
        )
        .unwrap();

        // A caller-side timeout (a binding's poll) drops the future during the linger.
        let cancelled = timeout(Duration::from_millis(20), consumer.receive_batch(64)).await;
        assert!(cancelled.is_err());

        let batch = timeout(Duration::from_secs(1), consumer.receive_batch(64))
            .await
            .expect("held messages were lost with the cancelled receive")
            .unwrap();
        let ids: Vec<u128> = batch.messages.iter().map(|m| m.message_id).collect();
        assert_eq!(ids, vec![0, 1]);
    }

    struct CancelSafe(bool);

    #[async_trait]
    impl MessageConsumer for CancelSafe {
        fn receive_is_cancel_safe(&self) -> bool {
            self.0
        }
        async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
            std::future::pending().await
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn test_buffer_new_asks_any_consumer_if_it_is_cancel_safe() {
        let config = BufferMiddleware {
            max_messages: 8,
            max_delay_ms: 30,
        };
        assert!(BufferConsumer::new(Box::new(CancelSafe(true)), &config).is_ok());
        let rejected = BufferConsumer::new(Box::new(CancelSafe(false)), &config);
        let err = rejected.err().expect("the linger could cancel its read");
        assert!(
            err.to_string().contains("cancel-safe"),
            "unexpected error: {err}"
        );
    }
}
