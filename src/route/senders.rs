//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Who sends the batches the run loop reads: [`Inline`] at `concurrency: 1`, [`Pool`] above.

use super::*;
use std::ops::ControlFlow;

/// How many messages a runner may process before it must cooperatively yield.
///
/// The route loops drive `async-channel` recv/send, which complete synchronously
/// on a hot in-memory pipeline and don't count against tokio's cooperative
/// budget. Without an explicit yield a busy route can starve other tasks (other
/// routes, the drain side, shutdown) — but yielding every batch costs a full
/// scheduler round-trip per iteration, which dominates throughput at small batch
/// sizes. Amortizing the yield over this many processed messages keeps the time
/// between yields bounded while making the cost negligible.
///
/// Set to 128 to match tokio's automatic cooperative-scheduling budget, so this
/// manual yield fires at the same cadence tokio uses for its own resources. Only
/// affects `batch_size` smaller than this (larger batches already exceed it in a
/// single iteration and yield once per batch regardless).
const YIELD_EVERY_MSGS: usize = 128;

type SendTaskOutput = (anyhow::Result<()>, CommitTasks, BatchScratch);

/// The commits in flight of a sender. If it panics they run on instead of being aborted: the
/// sequencer commits their batches either way, and they count what those dropped.
#[derive(Default)]
struct CommitTasks(JoinSet<()>);

impl Drop for CommitTasks {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.detach_all();
        }
    }
}

/// Closes the work channel when its worker exits, however it exits.
struct CloseOnDrop<T>(async_channel::Receiver<T>);

impl<T> Drop for CloseOnDrop<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

type Work = (
    Vec<crate::CanonicalMessage>,
    BatchCommitFunc,
    Option<OrderTicket>,
);

/// Who sends the batches the run loop reads.
pub(super) enum Senders<'a> {
    Inline(Inline<'a>),
    Pool(Pool<'a>),
}

/// `concurrency: 1`: one send at a time in its own task, while the next batch is read. No
/// channel sits between reading and sending; sends never overlap, so they stay in source order.
pub(super) struct Inline<'a> {
    run: &'a RunSetup,
    sending: Option<JoinHandle<SendTaskOutput>>,
    /// Handed to each send and back, so commit tasks and scratch outlive it.
    parts: Option<(CommitTasks, BatchScratch)>,
    /// Counts when a send starts and yields once it is collected.
    cooperative: Cooperative,
}

/// `concurrency > 1`: workers take batches from a channel and send them concurrently. An
/// ordered sink gets an [`OrderTicket`] per batch that sequences the whole output chain; a
/// `parallel` marker on the output takes over that wait, so the entries above it overlap.
pub(super) struct Pool<'a> {
    run: &'a RunSetup,
    work_tx: async_channel::Sender<Work>,
    work_rx: async_channel::Receiver<Work>,
    workers: JoinSet<()>,
    ordered: bool,
    /// What the next batch's ticket waits on.
    prev_publish: Option<tokio::sync::oneshot::Receiver<()>>,
    order_failed: Arc<std::sync::atomic::AtomicBool>,
    /// A batch read after the workers were gone; nacked after the ones queued ahead of it.
    leftover: Option<Work>,
    /// A panicked worker never commits its batch, which leaves a gap in the commit sequence.
    panicked: bool,
    cooperative: Cooperative,
}

impl<'a> Senders<'a> {
    /// How many batches the senders hold before their commit is queued.
    pub(super) fn holding(options: &RouteOptions) -> usize {
        match options.concurrency {
            // The batch being sent and the one read ahead.
            1 => 2,
            // One per worker, a full work queue, and the one being enqueued.
            n => 2 * n + 1,
        }
    }

    pub(super) fn start(run: &'a RunSetup, name: &str, options: &RouteOptions) -> Self {
        match options.concurrency {
            1 => Senders::Inline(Inline::new(run, options)),
            _ => Senders::Pool(Pool::start(run, name, options)),
        }
    }

    /// Hands a batch to a sender, waiting while all are busy. `Break` ends the run with it.
    pub(super) async fn send(
        &mut self,
        messages: Vec<crate::CanonicalMessage>,
        commit: BatchCommitFunc,
    ) -> ControlFlow<anyhow::Result<RunEnd>> {
        match self {
            Senders::Inline(inline) => inline.send(messages, commit).await,
            Senders::Pool(pool) => pool.send(messages, commit).await,
        }
    }

    /// Resolves only when a sender failed; a send that succeeds keeps it waiting, so a
    /// read in progress isn't cancelled (many sources' reads aren't cancel-safe).
    pub(super) async fn failed(&mut self) -> anyhow::Error {
        match self {
            Senders::Inline(inline) => inline.failed().await,
            Senders::Pool(pool) => pool.failed().await,
        }
    }

    /// Lets the sends in flight finish and their commits run, nacks what wasn't sent, and
    /// returns how the run ended.
    pub(super) async fn close(
        self,
        stopped: anyhow::Result<RunEnd>,
        shutdown_rx: &async_channel::Receiver<()>,
    ) -> anyhow::Result<RunEnd> {
        match self {
            Senders::Inline(inline) => inline.close(stopped).await,
            Senders::Pool(pool) => pool.close(stopped, shutdown_rx).await,
        }
    }
}

impl<'a> Inline<'a> {
    fn new(run: &'a RunSetup, options: &RouteOptions) -> Self {
        let scratch = BatchScratch::with_capacity(options.batch_size);
        Inline {
            run,
            sending: None,
            parts: Some((CommitTasks::default(), scratch)),
            cooperative: Cooperative::default(),
        }
    }

    /// Waits for the send ahead, then starts this one.
    async fn send(
        &mut self,
        messages: Vec<crate::CanonicalMessage>,
        commit: BatchCommitFunc,
    ) -> ControlFlow<anyhow::Result<RunEnd>> {
        if let Some(mut task) = self.sending.take() {
            // A route error while the send ahead runs still lets it finish.
            let mut ending = Ok(());
            let joined = select! {
                // An error queued before the send resumes is taken before the next send starts.
                biased;
                Ok(err) = self.run.err_rx.recv() => {
                    ending = Err(err);
                    task.await
                }
                joined = &mut task => joined,
            };
            let settled = self.settle(joined, ending);
            self.cooperative.yield_if_due().await;
            if let Err(err) = settled {
                // Read but not sent: it goes back.
                let _ = commit(vec![MessageDisposition::Nack; messages.len()]).await;
                return ControlFlow::Break(Err(err));
            }
        }
        let (tasks, scratch) = self.parts.take().expect("returned by the last send");
        self.cooperative.count(messages.len());
        let context = &self.run.send_context;
        self.sending = Some(spawn_send(context, messages, commit, tasks, scratch));
        ControlFlow::Continue(())
    }

    async fn failed(&mut self) -> anyhow::Error {
        loop {
            let Some(task) = self.sending.as_mut() else {
                return std::future::pending().await;
            };
            let joined = task.await;
            self.sending = None;
            // Settled before the yield: cancelling this future must not lose a failure.
            if let Err(err) = self.settle(joined, Ok(())) {
                return err;
            }
            self.cooperative.yield_if_due().await;
        }
    }

    /// Takes a finished send into how the run ends: the first error wins, except a send task
    /// that died, whose batch is never committed.
    fn settle<T>(
        &mut self,
        joined: Result<SendTaskOutput, tokio::task::JoinError>,
        ending: anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        match joined {
            Ok((sent, tasks, scratch)) => {
                self.parts = Some((tasks, scratch));
                match (ending, sent) {
                    (Ok(_), Err(err)) => Err(err),
                    (ending, _) => ending,
                }
            }
            Err(join_error) => {
                // Ordered commits behind its batch must not wait for it.
                self.run.commit_router.abandon();
                Err(anyhow::anyhow!(
                    "The send task failed; its batch was never committed: {join_error}"
                ))
            }
        }
    }

    async fn close(mut self, mut result: anyhow::Result<RunEnd>) -> anyhow::Result<RunEnd> {
        if let Some(task) = self.sending.take() {
            result = self.settle(task.await, result);
        }
        self.run.close_gate(result.is_ok());
        // A panicked send task left its commit tasks to run on their own.
        let mut commit_tasks = self.parts.map(|(tasks, _)| tasks).unwrap_or_default();
        // Drain errors while waiting for tasks to finish to prevent deadlocks and lost errors.
        loop {
            select! {
                biased;
                res = self.run.err_rx.recv() => {
                    if let Ok(err) = res {
                        error!("Error reported during shutdown: {}", err);
                        if matches!(&result, Ok(RunEnd::Drained)) {
                            result = Err(err);
                        }
                    }
                }
                res = commit_tasks.0.join_next() => match res {
                    Some(res) => report_join_result(res, "Commit task"),
                    None => break,
                },
            }
        }
        result
    }
}

impl<'a> Pool<'a> {
    fn start(run: &'a RunSetup, name: &str, options: &RouteOptions) -> Self {
        let context = &run.send_context;
        let ordered = context.publisher.requires_ordered_publish();
        if ordered {
            debug!("Route '{name}' publishes to an order-sensitive sink: sends are sequenced.");
        } else if context.policy.has_parallel_marker {
            warn!(
                "Route '{name}' has `parallel` on its output, but its sink accepts batches in any \
                 order, so the marker has no effect; `concurrency` already overlaps the sends."
            );
        }
        let (work_tx, work_rx) = bounded::<Work>(options.concurrency);
        let order_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut workers = JoinSet::new();
        for slot in 0..options.concurrency {
            workers.spawn(worker(
                CloseOnDrop(work_rx.clone()),
                Arc::clone(context),
                Arc::clone(&order_failed),
                slot,
                options.batch_size,
            ));
        }
        Pool {
            run,
            work_tx,
            work_rx,
            workers,
            ordered,
            prev_publish: None,
            order_failed,
            leftover: None,
            panicked: false,
            cooperative: Cooperative::default(),
        }
    }

    /// Queues the batch, with an order ticket for an ordered sink.
    async fn send(
        &mut self,
        messages: Vec<crate::CanonicalMessage>,
        commit: BatchCommitFunc,
    ) -> ControlFlow<anyhow::Result<RunEnd>> {
        let ticket = self.ordered.then(|| {
            let (release, next_prev) = tokio::sync::oneshot::channel();
            let prev = self.prev_publish.replace(next_prev);
            let failed = Arc::clone(&self.order_failed);
            OrderTicket {
                prev,
                _release: release,
                failed,
                sending: false,
            }
        });
        let count = messages.len();
        if let Err(closed) = self.work_tx.send((messages, commit, ticket)).await {
            warn!("Work channel closed, cannot process more messages concurrently. Shutting down.");
            // Nacked in `close`, after the batches queued ahead of it.
            self.leftover = Some(closed.into_inner());
            return ControlFlow::Break(Ok(RunEnd::Stopped));
        }
        self.cooperative.after(count).await;
        ControlFlow::Continue(())
    }

    async fn failed(&mut self) -> anyhow::Error {
        match self.workers.join_next().await {
            Some(Ok(())) => {
                error!("A worker task finished unexpectedly. Shutting down route.");
                anyhow::anyhow!("Worker task finished unexpectedly")
            }
            Some(Err(e)) => {
                self.panicked |= e.is_panic();
                error!("A worker task panicked: {}. Shutting down route.", e);
                e.into()
            }
            None => std::future::pending().await,
        }
    }

    async fn close(
        mut self,
        stopped: anyhow::Result<RunEnd>,
        shutdown_rx: &async_channel::Receiver<()>,
    ) -> anyhow::Result<RunEnd> {
        let run = self.run;
        // Workers finish the batch they hold, then leave; commits in flight aren't cut off.
        drop(self.work_tx);
        run.close_gate(stopped.is_ok() && !self.panicked);
        // Ordered commits behind a panicked worker's gap would wait forever: they fail at
        // once and stay uncommitted for redelivery.
        if self.panicked {
            run.commit_router.abandon();
        }
        while let Some(res) = self.workers.join_next().await {
            if matches!(&res, Err(e) if e.is_panic()) {
                self.panicked = true;
                run.commit_router.abandon();
                run.close_gate(false);
            }
            report_join_result(res, "Worker task");
        }
        // Batches no worker picked up are nacked for redelivery. After a panic an ordered
        // nack fails on the abandoned sequencer, which leaves the batch uncommitted.
        let unprocessed = std::iter::from_fn(|| self.work_rx.try_recv().ok()).chain(self.leftover);
        for (messages, commit, _) in unprocessed {
            let _ = commit(vec![MessageDisposition::Nack; messages.len()]).await;
        }
        // `Stopped` after a shutdown signal (consumed or closed) or when the workers went away.
        match stopped {
            Err(err) => Err(err),
            Ok(_) if self.panicked => Err(anyhow::anyhow!(
                "A worker task panicked; its batch was never committed"
            )),
            Ok(end) => match run.err_rx.try_recv() {
                Ok(err) => Err(err),
                Err(_) if end == RunEnd::Stopped && shutdown_rx.is_empty() => Ok(RunEnd::Stopped),
                Err(_) => Ok(RunEnd::Drained),
            },
        }
    }
}

/// Sends the batches it takes from `work` until the channel closes or a send fails, then
/// lets its commits finish.
async fn worker(
    work: CloseOnDrop<Work>,
    context: Arc<SendContext>,
    order_failed: Arc<std::sync::atomic::AtomicBool>,
    slot: usize,
    batch_size: usize,
) {
    let mut commit_tasks = CommitTasks::default();
    let mut scratch = BatchScratch::with_capacity(batch_size);
    let mut cooperative = Cooperative::default();
    // A worker only leaves this loop when the route is going down; `work` closes the
    // channel on the way out (panic included), which unblocks a producer on a full one.
    while let Ok((messages, commit, mut ticket)) = work.0.recv().await {
        let count = messages.len();
        let sent = send_batch_and_commit(
            &context,
            messages,
            commit,
            &mut commit_tasks.0,
            &mut scratch,
            slot,
            &mut ticket,
        )
        .await;
        if let Err(err) = sent {
            // Before the ticket is dropped, which lets the next batch in.
            order_failed.store(true, Ordering::Relaxed);
            error!("Worker failed to process message batch: {}", err);
            report_route_error(&context.err_tx, err, "Could not send error to main task");
            break;
        }
        cooperative.after(count).await;
    }
    drop(work);
    while let Some(res) = commit_tasks.0.join_next().await {
        report_join_result(res, "Commit task");
    }
}

/// Yields to other tasks once every [`YIELD_EVERY_MSGS`] messages.
#[derive(Default)]
struct Cooperative(usize);

impl Cooperative {
    fn count(&mut self, messages: usize) {
        self.0 += messages;
    }

    async fn yield_if_due(&mut self) {
        if self.0 >= YIELD_EVERY_MSGS {
            self.0 = 0;
            tokio::task::yield_now().await;
        }
    }

    async fn after(&mut self, messages: usize) {
        self.count(messages);
        self.yield_if_due().await;
    }
}

/// Sends one batch in its own task and hands the commit tasks and scratch back.
fn spawn_send(
    context: &Arc<SendContext>,
    messages: Vec<crate::CanonicalMessage>,
    commit: BatchCommitFunc,
    mut commit_tasks: CommitTasks,
    mut scratch: BatchScratch,
) -> JoinHandle<SendTaskOutput> {
    let context = Arc::clone(context);
    tokio::spawn(async move {
        // Sends never overlap, so no ticket is needed.
        let result = send_batch_and_commit(
            &context,
            messages,
            commit,
            &mut commit_tasks.0,
            &mut scratch,
            0,
            &mut None,
        )
        .await;
        (result, commit_tasks, scratch)
    })
}
