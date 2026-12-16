//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The run loop: read a batch, hand it to the senders, stop.
//!
//! ```text
//! loop select! (biased) {
//!     route error or failed sender => stop with the error
//!     shutdown signal              => stop
//!     pause after an empty batch   (while idle)
//!     batch = reader.next()        => senders.send(batch), or stop at the end of the input
//! }
//! senders.close(); setup.finish()
//! ```
//!
//! | Part | Why | Where |
//! |---|---|---|
//! | read permit, numbered commits | cumulative-ack sources commit in order without a deadlock | `Reader::next`, `CommitRouter` |
//! | flush gate | a sink that defers commits until its flush | `Reader::next` (`hold`), `RunSetup::close_gate` |
//! | read ahead, worker pool, order tickets | sends overlap reads, and each other at `concurrency > 1` | `senders.rs` |
//! | error channel, sender failure | a send or commit that fails stops the loop at once | `err_rx`, `Senders::failed` |
//! | empty-batch pause | an idle source isn't polled in a busy loop | `idle` and `pause_after_empty_batch` |
//! | cooperative yield | a hot route doesn't starve other tasks | `Cooperative` |

use super::reconnect::DRAIN_MAX_RECONNECT_ATTEMPTS;
use super::*;
use crate::traits::{PackSupport, Sent};
use std::ops::ControlFlow;

/// How a run stopped reading without an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunEnd {
    /// The source is drained or at its end.
    Drained,
    /// A shutdown signal, or the senders are gone.
    Stopped,
}

/// How a run is stopped, and where it reports to.
pub(super) struct RunSignals {
    pub(super) shutdown_rx: async_channel::Receiver<()>,
    pub(super) ready_tx: Option<Sender<()>>,
    /// `None` for a caller that drives a route directly, without a [`RouteHandle`]. With one, a
    /// permanent sink rejection stays visible after the route completes.
    pub(super) drops: Option<Arc<RwLock<DropReport>>>,
    pub(super) sends: Option<Arc<PendingSends>>,
    /// Takes the input when only the output of a route that serves clients failed.
    pub(super) listener: Option<Arc<KeptListener>>,
}

/// What a run needs besides its options, so the loops don't read the configuration.
pub(super) struct RouteParts {
    pub(super) publisher: Arc<dyn MessagePublisher>,
    pub(super) consumer: Box<dyn MessageConsumer>,
    pub(super) policy: OutputPolicy,
    /// The consumer comes from [`KeptListener`], already connected.
    pub(super) kept_listener: bool,
}

impl RouteParts {
    /// Runs the connect hooks, then reads, sends and commits until the run ends.
    pub(super) async fn run(
        mut self,
        name: &str,
        options: &RouteOptions,
        mut signals: RunSignals,
    ) -> anyhow::Result<bool> {
        self.consumer.set_exit_on_empty(options.exit_on_empty);
        self.consumer
            .set_redelivery_needed(self.policy.nacks_and_goes_on());
        negotiate_packing(name, self.consumer.as_mut(), &self.publisher);
        if let Err(err) = self.connect(name).await {
            if let Some(listener) = signals.listener.filter(|_| self.kept_listener) {
                listener.keep(self.consumer).await;
            }
            return Err(err);
        }
        if options.are_default() && self.publisher.answers_requests() && self.offer_direct(&signals)
        {
            return self.serve_direct(name, signals).await;
        }
        let ordered_commits = self.consumer.commit_requires_order();
        let holding = Senders::holding(options);
        let setup = RunSetup::new(
            self.publisher,
            ordered_commits,
            self.policy,
            options,
            holding,
            &mut signals,
        )
        .await;
        let context = &setup.send_context;
        let mut consumer = self.consumer;
        let serves_clients = context.policy.serves_clients;
        let mut input_failed = false;
        let mut seq = 0;
        let mut passes = 0;
        // A drained source is read again for the messages nacked for redelivery meanwhile.
        // The flush gate stays closing after the first pass, so a later pass flushes each batch.
        let result = loop {
            let mut senders = Senders::start(&setup, name, options);
            let mut reader = Reader::new(&mut *consumer, name, options, &setup);
            reader.seq = seq;
            let mut idle = false;
            let stopped = loop {
                select! {
                    biased;
                    Ok(err) = setup.err_rx.recv() => break Err(err),
                    err = senders.failed() => break Err(err),
                    _ = signals.shutdown_rx.recv() => {
                        let name = route_display_name(name);
                        info!("Shutdown signal received in the run loop of route '{name}'.");
                        break Ok(RunEnd::Stopped);
                    }
                    _ = pause_after_empty_batch(options.empty_batch_delay_ms), if idle => idle = false,
                    read = reader.next(), if !idle => match read {
                        Read::Batch(messages, commit) => {
                            if let ControlFlow::Break(end) = senders.send(messages, commit).await {
                                break end;
                            }
                        }
                        Read::Idle => idle = true,
                        Read::End(end) => {
                            input_failed = end.is_err();
                            break end;
                        }
                    },
                }
            };
            // The next pass numbers its commits on from here, for the ordered commits.
            seq = reader.seq;
            drop(reader);
            let result = senders.close(stopped, &signals.shutdown_rx).await;
            let nacked = context.take_awaiting_redelivery();
            if !nacked || !matches!(result, Ok(RunEnd::Drained)) {
                break result;
            }
            let shown = route_display_name(name);
            passes += 1;
            if passes == DRAIN_MAX_RECONNECT_ATTEMPTS {
                break Err(anyhow::anyhow!(
                    "Route '{shown}' drained its source, but messages it nacked for redelivery are still unsent"
                ));
            }
            info!(
                "Route '{shown}' drained its source; reading it again for the messages it nacked for redelivery."
            );
        };
        // The reconnect loop and `run_until_err` take `true` for a stopped run.
        let keeps = serves_clients && !input_failed && result.is_err();
        let end = match signals.listener.filter(|_| keeps) {
            Some(listener) => {
                listener.keep(consumer).await;
                setup.finish(name, None, result).await
            }
            None => setup.finish(name, Some(&*consumer), result).await,
        };
        end.map(|end| end == RunEnd::Stopped)
    }

    /// Offers the output to the consumer, with its sends tracked for [`RouteHandle::status`].
    fn offer_direct(&mut self, signals: &RunSignals) -> bool {
        match &signals.sends {
            Some(sends) => {
                let output: Arc<dyn MessagePublisher> = Arc::new(TrackedOutput {
                    inner: self.publisher.clone(),
                    sends: sends.clone(),
                });
                self.consumer.offer_direct(&output)
            }
            None => self.consumer.offer_direct(&self.publisher),
        }
    }

    /// Waits for the stop signal while the consumer answers its requests itself.
    async fn serve_direct(self, name: &str, signals: RunSignals) -> anyhow::Result<bool> {
        info!(
            "Requests of route '{}' go straight to its output.",
            route_display_name(name)
        );
        if let Some(tx) = signals.ready_tx {
            let _ = tx.send(()).await;
        }
        let _ = signals.shutdown_rx.recv().await;
        run_consumer_disconnect_hook(name, &*self.consumer).await;
        drop(self.consumer);
        let end = self
            .policy
            .close_publisher(name, &self.publisher, Ok(RunEnd::Stopped))
            .await;
        end.map(|end| end == RunEnd::Stopped)
    }

    /// Runs both connect hooks. When one fails, the disconnect hooks of both run. A kept
    /// consumer is connected and stays so.
    async fn connect(&self, name: &str) -> anyhow::Result<()> {
        let (publisher, consumer) = (&self.publisher, self.consumer.as_ref());
        if let Err(err) = run_publisher_connect_hook(name, publisher).await {
            run_publisher_disconnect_hook(name, publisher, DisconnectOutcome::Failed).await;
            return Err(err);
        }
        if self.kept_listener {
            return Ok(());
        }
        if let Err(err) = run_consumer_connect_hook(name, consumer).await {
            run_consumer_disconnect_hook(name, consumer).await;
            run_publisher_disconnect_hook(name, publisher, DisconnectOutcome::Failed).await;
            return Err(err);
        }
        Ok(())
    }
}

/// The output as a source of requests gets it: each send that has to wait counts as pending.
struct TrackedOutput {
    inner: Arc<dyn MessagePublisher>,
    sends: Arc<PendingSends>,
}

impl TrackedOutput {
    /// A send that is done at once is never recorded.
    async fn track<F: Future + Unpin>(&self, mut send: F) -> F::Output {
        if let std::task::Poll::Ready(sent) = futures::poll!(&mut send) {
            return sent;
        }
        let _pending = self.sends.begin_direct();
        send.await
    }
}

#[async_trait::async_trait]
impl MessagePublisher for TrackedOutput {
    async fn send(&self, message: crate::CanonicalMessage) -> Result<Sent, PublisherError> {
        self.track(self.inner.send(message)).await
    }

    async fn send_batch(
        &self,
        messages: Vec<crate::CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        self.track(self.inner.send_batch(messages)).await
    }

    async fn lookup_batch(
        &self,
        requests: &[crate::CanonicalMessage],
    ) -> Option<Result<Vec<Option<serde_json::Value>>, PublisherError>> {
        self.inner.lookup_batch(requests).await
    }

    async fn lookup_each(
        &self,
        requests: &[crate::CanonicalMessage],
    ) -> Option<Vec<Result<Option<serde_json::Value>, PublisherError>>> {
        self.inner.lookup_each(requests).await
    }

    crate::traits::forward_publisher_meta!(inner);

    fn max_concurrent_sends(&self) -> Option<std::num::NonZeroUsize> {
        self.inner.max_concurrent_sends()
    }

    fn accepts_packed(&self, format: &str) -> PackSupport {
        self.inner.accepts_packed(format)
    }

    fn takes_publish_turn(&self) -> bool {
        self.inner.takes_publish_turn()
    }

    fn answers_requests(&self) -> bool {
        self.inner.answers_requests()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self.inner.as_any()
    }
}

/// Lets a source that can pack records ask whether the sink takes them packed.
fn negotiate_packing(
    name: &str,
    consumer: &mut dyn MessageConsumer,
    publisher: &Arc<dyn MessagePublisher>,
) {
    // The answer the source got; an `Accept` to any format it asked for stays.
    let answer = std::cell::RefCell::new(None);
    consumer.offer_packed(&|format| {
        let support = publisher.accepts_packed(format);
        let mut answer = answer.borrow_mut();
        if !answer.as_ref().is_some_and(PackSupport::is_accept) {
            *answer = Some(support.clone());
        }
        support
    });
    // Only a source that wanted to pack asked; a decline it can fix is worth an info line.
    match answer.into_inner() {
        Some(PackSupport::Disabled(why)) => {
            tracing::info!(route = %name, "Route reads one message per record: {why}")
        }
        Some(PackSupport::Unsupported(why)) => {
            tracing::debug!(route = %name, "Route reads one message per record: {why}")
        }
        _ => {}
    }
}

/// What the run loop and its senders share.
pub(super) struct RunSetup {
    /// Route-stopping errors from sends, commits and the flush gate.
    pub(super) err_rx: async_channel::Receiver<anyhow::Error>,
    pub(super) commit_router: CommitRouter,
    read_semaphore: Option<Arc<tokio::sync::Semaphore>>,
    flush_gate: Option<FlushGate>,
    pub(super) send_context: Arc<SendContext>,
}

impl RunSetup {
    /// Sets up commits and sends, then reports the run ready; reading stays in the loops.
    /// `sending` is how many batches the loop holds before their commit is queued.
    async fn new(
        publisher: Arc<dyn MessagePublisher>,
        ordered_commits: bool,
        policy: OutputPolicy,
        options: &RouteOptions,
        sending: usize,
        signals: &mut RunSignals,
    ) -> Self {
        let (err_tx, err_rx) = bounded(1);
        // Cumulative-ack sources commit in order through one sequencer; the others commit
        // concurrently, bounded by `commit_concurrency_limit` across all senders.
        let commit_router =
            CommitRouter::new(ordered_commits, options.commit_concurrency_limit, sending);
        let flush_gate = commit_router.flush_gate(&publisher, &err_tx);
        let send_context = Arc::new(SendContext {
            publisher,
            policy,
            err_tx,
            commit_semaphore: commit_router.dispatch_semaphore(),
            drops: signals.drops.take(),
            sends: signals.sends.take(),
            nacked_in_a_row: Default::default(),
            failing_since: Default::default(),
            awaiting_redelivery: Default::default(),
            any_awaiting_redelivery: Default::default(),
        });
        if let Some(tx) = signals.ready_tx.take() {
            let _ = tx.send(()).await;
        }
        RunSetup {
            err_rx,
            read_semaphore: commit_router.read_semaphore(),
            commit_router,
            flush_gate,
            send_context,
        }
    }

    /// After a clean end the gate flushes and commits what it holds; after a failed one, nothing more.
    pub(super) fn close_gate(&self, clean: bool) {
        match &self.flush_gate {
            Some(gate) if clean => gate.close(),
            Some(gate) => gate.abandon(),
            None => {}
        }
    }

    /// Stops the gate and the sequencer once every commit has run, then runs both disconnect
    /// hooks; without a `consumer`, only the publisher's.
    async fn finish(
        self,
        name: &str,
        consumer: Option<&dyn MessageConsumer>,
        result: anyhow::Result<RunEnd>,
    ) -> anyhow::Result<RunEnd> {
        drop(self.err_rx);
        if let Some(gate) = self.flush_gate {
            gate.shutdown().await;
        }
        self.commit_router.shutdown().await;
        let closed = match consumer {
            Some(consumer) => consumer_disconnect_result(name, consumer).await,
            None => Ok(()),
        };
        // Before the publisher closes, so it doesn't commit a load of a failed pass. Permanent
        // only: every message was sent, so a reconnect must not drain again.
        let result = match (result, closed) {
            (Ok(RunEnd::Drained), Err(err))
                if matches!(err.downcast_ref(), Some(ConsumerError::Permanent(_))) =>
            {
                Err(err)
            }
            (result, _) => result,
        };
        let context = self.send_context;
        context
            .policy
            .close_publisher(name, &context.publisher, result)
            .await
    }
}

/// What a read gave the run loop.
enum Read {
    /// A batch with its commit, ready to send.
    Batch(Vec<crate::CanonicalMessage>, BatchCommitFunc),
    /// Nothing to read right now.
    Idle,
    /// Reading is over: drained or at the end of the stream, or `Err` for the reconnect loop.
    /// A `Permanent` error keeps its type, so it isn't retried.
    End(anyhow::Result<RunEnd>),
}

/// Reads batches for the run loop. Each commit is numbered for the commit router, which keeps
/// cumulative-ack sources in order, and held at the flush gate when the sink defers commits.
struct Reader<'a> {
    consumer: &'a mut dyn MessageConsumer,
    name: &'a str,
    batch_size: usize,
    exit_on_empty: bool,
    run: &'a RunSetup,
    /// Room to commit the next batch, taken before it is read when commits are ordered.
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    seq: u64,
}

impl<'a> Reader<'a> {
    fn new(
        consumer: &'a mut dyn MessageConsumer,
        name: &'a str,
        options: &RouteOptions,
        run: &'a RunSetup,
    ) -> Self {
        Reader {
            consumer,
            name,
            batch_size: options.batch_size,
            exit_on_empty: options.exit_on_empty,
            run,
            permit: None,
            seq: 0,
        }
    }

    /// Cancel-safe once the consumer's read returned: the rest doesn't wait.
    async fn next(&mut self) -> Read {
        let gate = self.run.flush_gate.as_ref();
        let read = receive_with_permit(
            self.consumer,
            self.batch_size,
            self.run.read_semaphore.as_ref(),
            &mut self.permit,
            gate,
        )
        .await;
        let name = route_display_name(self.name);
        let batch = match read {
            Ok(batch) => batch,
            Err(ConsumerError::EndOfStream) => {
                info!("Consumer for route '{name}' reached end of stream. Shutting down.");
                return Read::End(Ok(RunEnd::Drained));
            }
            Err(ConsumerError::Connection(e)) => return Read::End(Err(e)),
            Err(other) => return Read::End(Err(other.into())),
        };
        if batch.messages.is_empty() {
            if self.exit_on_empty {
                info!(
                    "Consumer for route '{name}' drained (empty batch, exit_on_empty). Shutting down."
                );
                return Read::End(Ok(RunEnd::Drained));
            }
            if let Some(gate) = gate {
                gate.nudge();
            }
            return Read::Idle;
        }
        debug!("Received a batch of {} messages", batch.messages.len());
        let commit = self
            .run
            .commit_router
            .wrap(batch.commit, self.seq, self.permit.take());
        self.seq += 1;
        let commit = match gate {
            Some(gate) => gate.hold(commit),
            None => commit,
        };
        Read::Batch(batch.messages, commit)
    }
}

impl OutputPolicy {
    /// Runs the publisher's disconnect hook. For a `load_mode` output that hook commits the
    /// load, so its failure turns a completed run into a failed one.
    async fn close_publisher(
        &self,
        name: &str,
        publisher: &Arc<dyn MessagePublisher>,
        result: anyhow::Result<RunEnd>,
    ) -> anyhow::Result<RunEnd> {
        let closed =
            publisher_disconnect_result(name, publisher, disconnect_outcome(&result)).await;
        match (result, closed) {
            (Ok(RunEnd::Drained), Err(err)) if self.commits_on_close => Err(anyhow::anyhow!(
                "Route '{name}' drained, but its `load_mode` load was not committed: {err:#}"
            )),
            (result, _) => result,
        }
    }
}

/// Reads the next batch, first waiting for room to commit it when commits are ordered.
/// A permit left in `permit` by a cancelled or empty read is reused.
async fn receive_with_permit(
    consumer: &mut dyn MessageConsumer,
    batch_size: usize,
    semaphore: Option<&Arc<tokio::sync::Semaphore>>,
    permit: &mut Option<tokio::sync::OwnedSemaphorePermit>,
    flush_gate: Option<&FlushGate>,
) -> Result<crate::traits::ReceivedBatch, ConsumerError> {
    if permit.is_none() {
        if let Some(sem) = semaphore {
            *permit = Arc::clone(sem).try_acquire_owned().ok();
            if permit.is_none() {
                // Out of room: what is held at the gate may be what the reader waits on.
                if let Some(gate) = flush_gate {
                    gate.nudge();
                }
                *permit = acquire_commit_permit(semaphore).await;
            }
        }
    }
    consumer.receive_batch(batch_size).await
}

async fn pause_after_empty_batch(delay_ms: u64) {
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    } else {
        tokio::task::yield_now().await;
    }
}
