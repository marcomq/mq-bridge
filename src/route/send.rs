//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Sending one batch to the output and committing it, with the failure policy.

use super::*;
use crate::outcomes::failure_reply;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TransientPublishFailurePolicy {
    #[default]
    StopRoute,
    ReplyBadGateway,
    /// A memory input with `request_reply`: every failed message is answered with its
    /// error, and the route keeps running.
    ReplyError,
}

pub(super) struct BatchScratch {
    pub(super) message_ids: Vec<u128>,
    pub(super) request_ids: HashSet<u128>,
    /// Rows in the batch, which a packed block makes more than its messages.
    pub(super) rows: usize,
}

/// What the route's configuration says about its output.
#[derive(Clone, Copy, Default)]
pub(super) struct OutputPolicy {
    pub(super) has_retry_middleware: bool,
    pub(super) has_dlq_middleware: bool,
    pub(super) has_parallel_marker: bool,
    /// The disconnect hook commits what was loaded, as with `load_mode`.
    pub(super) commits_on_close: bool,
    pub(super) transient_failure_policy: TransientPublishFailurePolicy,
    /// The input is a server, whose clients resend: a refused message is nacked instead of
    /// acked, and a transient failure leaves the listener open.
    pub(super) serves_clients: bool,
}

/// Failed sends in a row after which a route that serves clients reconnects after all: some
/// outputs report a connection only a new publisher can replace as a retryable error.
const MAX_FAILED_ANSWERS: u32 = 10;

/// How long sends must have failed as well, so that a short outage under load, which fails many
/// requests within milliseconds, doesn't close the port.
const MAX_FAILING_TIME: std::time::Duration = std::time::Duration::from_secs(5);

impl OutputPolicy {
    /// Whether a failed send nacks its messages and the run goes on, expecting them back.
    pub(super) fn nacks_and_goes_on(&self) -> bool {
        self.has_retry_middleware
            || self.transient_failure_policy != TransientPublishFailurePolicy::StopRoute
    }
}

/// What a sequential send needs, owned so it can run in its own task.
pub(super) struct SendContext {
    pub(super) publisher: Arc<dyn MessagePublisher>,
    pub(super) policy: OutputPolicy,
    pub(super) err_tx: Sender<anyhow::Error>,
    pub(super) commit_semaphore: Option<Arc<tokio::sync::Semaphore>>,
    pub(super) drops: Option<Arc<RwLock<DropReport>>>,
    pub(super) sends: Option<Arc<PendingSends>>,
    /// Batches in a row that were nacked as a whole while the route kept running.
    pub(super) nacked_in_a_row: std::sync::atomic::AtomicU32,
    /// When the first of these failed, on a route that serves clients.
    pub(super) failing_since: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// Messages nacked for the source to deliver again while the run went on, until delivered.
    pub(super) awaiting_redelivery: std::sync::Mutex<Awaiting>,
    /// Whether `awaiting_redelivery` has any, so a send checks it without the lock.
    pub(super) any_awaiting_redelivery: std::sync::atomic::AtomicBool,
}

/// Ids of nacked messages not delivered since. Past `AWAITING_LIMIT` it only remembers that
/// some are, so a long-running route that nacks often doesn't grow without bound.
#[derive(Default)]
pub(super) struct Awaiting {
    ids: HashSet<u128>,
    overflowed: bool,
}

const AWAITING_LIMIT: usize = 65_536;

impl Awaiting {
    fn any(&self) -> bool {
        self.overflowed || !self.ids.is_empty()
    }
}

/// How long a send waits after its whole batch was nacked, so that an input that redelivers
/// at once can't spin: 10 ms, doubled each time up to 1 s. A stopping route waits for it.
fn nack_pause(nacked_in_a_row: u32) -> std::time::Duration {
    std::time::Duration::from_millis((10 << nacked_in_a_row.min(7)).min(1000))
}

/// Drained commit and worker tasks yield a `JoinError` only when the task panicked, which the
/// task's own error handling never sees. A panicked commit means a batch was never acked, so
/// these must not be dropped silently.
pub(super) fn report_join_result<T>(
    res: std::result::Result<T, tokio::task::JoinError>,
    what: &str,
) {
    if let Err(e) = res {
        if e.is_cancelled() {
            debug!("{} was cancelled before completing", what);
        } else {
            error!("{} panicked: {}", what, e);
        }
    }
}

pub(super) fn report_commit_failure(err_tx: &Sender<anyhow::Error>, err: anyhow::Error) {
    if err.is::<flush_gate::Unflushed>() {
        debug!("Commit skipped: {}", err);
        return;
    }
    error!("Commit failed: {}", err);
    #[cfg(feature = "test-utils")]
    let detail = err.to_string();
    report_route_error(err_tx, err, "Could not send commit error to main task");
    crate::support::probe::probe!("route.commit_failure_reported");
    #[cfg(feature = "test-utils")]
    crate::support::probe::note("route.commit_failure_reported", detail);
}

pub(super) fn report_route_error(
    err_tx: &Sender<anyhow::Error>,
    err: anyhow::Error,
    context: &str,
) {
    match err_tx.try_send(err) {
        Ok(_) => trace!("Reported error to main task"),
        // The route already stops for the first error; every caller logged this one.
        Err(async_channel::TrySendError::Full(err)) => {
            debug!("{context}: an earlier error is already reported: {err}")
        }
        Err(err_send) => warn!(
            error = ?err_send,
            "{}; main task might be down or busy.",
            context
        ),
    }
}

pub(super) fn bad_gateway_reply(message_id: u128) -> MessageDisposition {
    let mut response = crate::CanonicalMessage::new(b"Bad Gateway".to_vec(), Some(message_id));
    response.set_metadata("http_status_code", "502");
    response.set_metadata("content-type", "text/plain; charset=utf-8");
    MessageDisposition::Reply(response)
}

pub(super) fn apply_server_failure_policy(
    policy: TransientPublishFailurePolicy,
    message_ids: &[u128],
    dispositions: &mut [MessageDisposition],
) {
    if policy != TransientPublishFailurePolicy::ReplyBadGateway {
        return;
    }
    for (message_id, disposition) in message_ids.iter().zip(dispositions) {
        if matches!(disposition, MessageDisposition::Nack) {
            *disposition = bad_gateway_reply(*message_id);
        }
    }
}

/// Nacks the refused messages among `message_ids`, so their caller isn't told they arrived.
fn nack_refused(
    message_ids: &[u128],
    failed: &[(crate::CanonicalMessage, PublisherError)],
    dispositions: &mut [MessageDisposition],
) {
    let failed_ids: HashSet<u128> = failed.iter().map(|(m, _)| m.message_id).collect();
    // A single message fails as a whole, whatever ids its failures carry.
    let single = message_ids.len() == 1 && !failed.is_empty();
    for (id, disposition) in message_ids.iter().zip(dispositions) {
        if matches!(disposition, MessageDisposition::Ack) && (single || failed_ids.contains(id)) {
            *disposition = MessageDisposition::Nack;
        }
    }
}

fn acked_ids(message_ids: &[u128], dispositions: &[MessageDisposition]) -> HashSet<u128> {
    (message_ids.iter().zip(dispositions))
        .filter(|(_, d)| matches!(d, MessageDisposition::Ack))
        .map(|(id, _)| *id)
        .collect()
}

/// Records a batch the route discarded after a permanent sink rejection.
///
/// Dropping is deliberate — it is what stops a poison message from wedging the
/// route — but `err_tx` only carries route-*stopping* errors, so without this a
/// drop is invisible: the route resolves to [`RouteOutcome::Completed`] with
/// `error: None` and the caller cannot tell a clean run from one that threw data
/// away. [`OutcomeGuard`] publishes the tally when the route ends.
///
/// Only the first [`LOGGED_DROPS`] are logged one by one: a load with a bad column would
/// otherwise print a line per row. The rest are counted into the route's error.
///
/// `rows` is how many rows the dropped messages hold, which a packed block makes larger.
pub(super) fn record_dropped<'a>(
    drops: Option<&Arc<RwLock<DropReport>>>,
    dropped: impl Iterator<Item = (u128, &'a PublisherError)>,
    rows: usize,
) {
    let Some(drops) = drops else {
        dropped.for_each(|(id, cause)| log_drop(id, cause));
        return;
    };
    let mut report = recover_write_lock(drops, "route_drop_report");
    report.rows += rows as u64;
    for (id, cause) in dropped {
        if report.count < LOGGED_DROPS {
            log_drop(id, cause);
        } else if report.count == LOGGED_DROPS {
            error!(
                "Dropped {LOGGED_DROPS} messages; further drops are counted, not logged. \
                 The route's error reports the total and the causes"
            );
        }
        report.add(cause);
    }
}

/// `commit`, recording `dropped` once it went through: a batch whose commit failed or never
/// ran comes back, and counting its drops now would count them again then.
fn record_once_committed(
    commit: BatchCommitFunc,
    drops: Option<Arc<RwLock<DropReport>>>,
    dropped: Vec<(u128, PublisherError)>,
    rows: usize,
) -> BatchCommitFunc {
    if dropped.is_empty() {
        return commit;
    }
    Box::new(move |dispositions| {
        Box::pin(async move {
            commit(dispositions).await?;
            record_dropped(drops.as_ref(), dropped.iter().map(|(id, e)| (*id, e)), rows);
            Ok(())
        })
    })
}

/// Drops a route logs one by one before it only counts them.
const LOGGED_DROPS: u64 = 10;

fn log_drop(id: u128, cause: &PublisherError) {
    error!(
        "Dropping message (ID: {:032x}) due to non-retryable error: {}",
        id, cause
    );
}

impl BatchScratch {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        // Grows on demand: a large `batch_size` must not cost memory per worker up front.
        let capacity = capacity.min(32768);
        Self {
            message_ids: Vec::with_capacity(capacity),
            request_ids: HashSet::with_capacity(capacity),
            rows: 0,
        }
    }

    pub(super) fn fill_from(&mut self, messages: &[crate::CanonicalMessage]) {
        self.message_ids.clear();
        self.message_ids
            .extend(messages.iter().map(|m| m.message_id));
        self.request_ids.clear();
        self.request_ids.extend(
            messages
                .iter()
                .filter(|m| m.has_metadata("reply_to"))
                .map(|m| m.message_id),
        );
    }
}

/// Starts `commit` in its own task once a permit is free, so a slow commit holds back the
/// producer instead of queueing tasks without bound. Finished commits are reaped first.
async fn spawn_commit(
    context: &SendContext,
    commit_tasks: &mut JoinSet<()>,
    commit: BatchCommitFunc,
    dispositions: Vec<MessageDisposition>,
) {
    let permit = acquire_commit_permit(context.commit_semaphore.as_ref()).await;
    while let Some(res) = commit_tasks.try_join_next() {
        report_join_result(res, "Commit task");
    }
    let err_tx = context.err_tx.clone();
    let progress = context.unseen_progress();
    commit_tasks.spawn(async move {
        let _permit = permit;
        if let Err(e) = commit_noting_progress(progress, commit, dispositions).await {
            report_commit_failure(&err_tx, e);
        }
    });
}

/// Commits, and marks `sends` once a commit moved the source: a reconnect then starts the
/// failure count again.
async fn commit_noting_progress(
    sends: Option<Arc<PendingSends>>,
    commit: BatchCommitFunc,
    dispositions: Vec<MessageDisposition>,
) -> anyhow::Result<()> {
    let Some(sends) = sends else {
        return commit(dispositions).await;
    };
    let (result, moved) = crate::traits::commit_and_see_progress(commit, dispositions).await;
    if result.is_ok() && moved {
        sends.committed.store(true, Ordering::Relaxed);
    }
    result
}

/// Sends one batch and commits it; `slot` is the sender's index in the pending-sends report.
pub(super) async fn send_batch_and_commit(
    context: &SendContext,
    messages: Vec<crate::CanonicalMessage>,
    commit: BatchCommitFunc,
    commit_tasks: &mut JoinSet<()>,
    scratch: &mut BatchScratch,
    slot: usize,
    ticket: &mut Option<OrderTicket>,
) -> anyhow::Result<()> {
    let rows = crate::canonical_message::packed_rows(&messages);
    scratch.fill_from(&messages);
    scratch.rows = rows;
    let send_slot = context.sends.as_ref().map(|sends| (sends, slot));
    let sent = send_with_turn(context.publisher.as_ref(), messages, ticket, send_slot).await;
    let accepted = accepted(&sent, rows);
    context.note_delivered(&sent, &scratch.message_ids);
    if accepted {
        context.made_progress();
    }
    let policy = &context.policy;
    if policy.transient_failure_policy == TransientPublishFailurePolicy::ReplyError
        && send_failed(&sent)
    {
        commit(answer_with_errors(sent, scratch, policy.has_dlq_middleware)).await?;
        return Ok(());
    }
    match sent {
        Ok(SentBatch::Ack) => {
            if !scratch.request_ids.is_empty() {
                for id in scratch.message_ids.iter() {
                    if scratch.request_ids.contains(id) {
                        warn_reply_missing(*id);
                    }
                }
            }
            let dispositions = vec![MessageDisposition::Ack; scratch.message_ids.len()];
            spawn_commit(context, commit_tasks, commit, dispositions).await;
            Ok(())
        }
        Ok(SentBatch::Partial { responses, failed }) => {
            if let Some(err) = transient_error(&failed) {
                let ordered = ticket.is_some();
                return context
                    .after_transient_failure(
                        err, responses, failed, commit, scratch, ordered, accepted,
                    )
                    .await;
            }
            let drops = |e: &PublisherError| route_drops(e, policy.has_dlq_middleware);
            (failed.iter().filter(|(_, e)| !drops(e))).for_each(|(m, e)| log_drop(m.message_id, e));
            let mut dispositions =
                scratch.dispositions(responses, &failed, policy.has_dlq_middleware);
            // A refused message is nacked to its caller, not dropped.
            let acked = policy.serves_clients.then(|| {
                nack_refused(&scratch.message_ids, &failed, &mut dispositions);
                acked_ids(&scratch.message_ids, &dispositions)
            });
            let dropped_here = |m: &crate::CanonicalMessage, e: &PublisherError| {
                drops(e) && acked.as_ref().is_none_or(|a| a.contains(&m.message_id))
            };
            let rows = crate::canonical_message::packed_rows(
                failed
                    .iter()
                    .filter(|(m, e)| dropped_here(m, e))
                    .map(|(m, _)| m),
            );
            let dropped = (failed.into_iter())
                .filter(|(m, e)| dropped_here(m, e))
                .map(|(m, e)| (m.message_id, e))
                .collect();
            let commit = record_once_committed(commit, context.drops.clone(), dropped, rows);
            spawn_commit(context, commit_tasks, commit, dispositions).await;
            Ok(())
        }
        Err(e) => context.after_failed_send(e, commit, scratch).await,
    }
}

/// Accepted if any row got through; a block's rows may fail one by one under its id.
fn accepted(sent: &Result<SentBatch, PublisherError>, rows: usize) -> bool {
    match sent {
        Ok(SentBatch::Ack) => true,
        Ok(SentBatch::Partial { failed, .. }) => {
            crate::canonical_message::packed_rows(failed.iter().map(|(m, _)| m)) < rows
        }
        Err(_) => false,
    }
}

/// With `ReplyError`, every message that failed is answered with its error.
fn answer_with_errors(
    sent: Result<SentBatch, PublisherError>,
    scratch: &BatchScratch,
    has_dlq: bool,
) -> Vec<MessageDisposition> {
    match sent {
        Ok(SentBatch::Partial { responses, failed }) => {
            let mut dispositions = scratch.dispositions(responses, &failed, has_dlq);
            for (msg, e) in &failed {
                warn!(
                    "Answering request (ID: {:032x}) with its error: {}",
                    msg.message_id, e
                );
                if let Some(i) = scratch
                    .message_ids
                    .iter()
                    .position(|id| *id == msg.message_id)
                {
                    dispositions[i] = MessageDisposition::Reply(failure_reply(msg.message_id, e));
                }
            }
            dispositions
        }
        Err(e) => {
            let count = scratch.message_ids.len();
            warn!("Answering {} request(s) with their error: {}", count, e);
            scratch
                .message_ids
                .iter()
                .map(|id| MessageDisposition::Reply(failure_reply(*id, &e)))
                .collect()
        }
        Ok(SentBatch::Ack) => vec![MessageDisposition::Ack; scratch.message_ids.len()],
    }
}

/// The route's error for a partial send with a failure worth retrying.
fn transient_error(failed: &[(crate::CanonicalMessage, PublisherError)]) -> Option<anyhow::Error> {
    let (_, first_err) = failed.iter().find(|(_, e)| {
        matches!(
            e,
            PublisherError::Retryable(_) | PublisherError::Connection(_)
        )
    })?;
    Some(anyhow::anyhow!(
        "Transient error in batch send ({} messages failed). First error: {}",
        failed.len(),
        first_err
    ))
}

impl BatchScratch {
    fn dispositions(
        &self,
        responses: Option<Vec<crate::CanonicalMessage>>,
        failed: &[(crate::CanonicalMessage, PublisherError)],
        has_dlq: bool,
    ) -> Vec<MessageDisposition> {
        map_responses_to_dispositions(
            &self.message_ids,
            responses,
            failed,
            &self.request_ids,
            has_dlq,
        )
    }
}

impl SendContext {
    /// Read-mostly: written only on a change, so workers do not contend on them.
    /// Takes whether this pass left messages nacked and not delivered since.
    pub(super) fn take_awaiting_redelivery(&self) -> bool {
        if !self.any_awaiting_redelivery.load(Ordering::Relaxed) {
            return false;
        }
        let mut awaiting = self
            .awaiting_redelivery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pending = awaiting.any();
        *awaiting = Awaiting::default();
        self.any_awaiting_redelivery.store(false, Ordering::Relaxed);
        pending
    }

    fn note_awaiting_redelivery(&self, ids: impl IntoIterator<Item = u128>) {
        let mut awaiting = self
            .awaiting_redelivery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in ids {
            if awaiting.ids.len() >= AWAITING_LIMIT {
                awaiting.overflowed = true;
                break;
            }
            awaiting.ids.insert(id);
        }
        self.any_awaiting_redelivery
            .store(awaiting.any(), Ordering::Relaxed);
    }

    /// A message nacked earlier in the pass that has now gone through is no longer awaited.
    fn note_delivered(&self, sent: &Result<SentBatch, PublisherError>, ids: &[u128]) {
        if !self.any_awaiting_redelivery.load(Ordering::Relaxed) {
            return;
        }
        let failed: HashSet<u128> = match sent {
            Ok(SentBatch::Ack) => HashSet::new(),
            Ok(SentBatch::Partial { failed, .. }) => {
                failed.iter().map(|(msg, _)| msg.message_id).collect()
            }
            Err(_) => return,
        };
        let mut awaiting = self
            .awaiting_redelivery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in ids.iter().filter(|id| !failed.contains(id)) {
            awaiting.ids.remove(id);
        }
        self.any_awaiting_redelivery
            .store(awaiting.any(), Ordering::Relaxed);
    }

    fn made_progress(&self) {
        if let Some(sends) = self
            .sends
            .as_deref()
            .filter(|s| !s.delivered.load(Ordering::Relaxed))
        {
            sends.delivered.store(true, Ordering::Relaxed);
        }
        if self.nacked_in_a_row.load(Ordering::Relaxed) > 0 {
            self.nacked_in_a_row.store(0, Ordering::Relaxed);
        }
    }

    /// The pending-sends report until the first commit is seen: a set flag costs the batches
    /// after it nothing.
    fn unseen_progress(&self) -> Option<Arc<PendingSends>> {
        (self.sends.as_ref())
            .filter(|s| !s.committed.load(Ordering::Relaxed))
            .cloned()
    }

    /// Whether the route goes on after a transient failure. One that a new connection can't fix,
    /// with `still_connected`, doesn't count: clients must not be able to cause a reconnect.
    fn keeps_answering(&self, still_connected: bool) -> bool {
        if !self.policy.serves_clients || still_connected {
            return self.policy.serves_clients;
        }
        let failed_before = self.nacked_in_a_row.fetch_add(1, Ordering::Relaxed);
        let mut since = (self.failing_since.lock()).unwrap_or_else(|e| e.into_inner());
        if failed_before == 0 {
            *since = None;
        }
        let failing = since
            .get_or_insert_with(tokio::time::Instant::now)
            .elapsed();
        failed_before + 1 < MAX_FAILED_ANSWERS || failing < MAX_FAILING_TIME
    }

    /// Some messages failed, one of them transiently: commit the batch at once, then keep
    /// listening, stop the route, or let the failed ones be redelivered.
    #[allow(clippy::too_many_arguments)]
    async fn after_transient_failure(
        &self,
        err: anyhow::Error,
        responses: Option<Vec<crate::CanonicalMessage>>,
        failed: Vec<(crate::CanonicalMessage, PublisherError)>,
        commit: BatchCommitFunc,
        scratch: &BatchScratch,
        ordered: bool,
        accepted: bool,
    ) -> anyhow::Result<()> {
        let policy = &self.policy;
        let lost_connection = (failed.iter())
            .any(|(_, e)| matches!(e, PublisherError::Connection(_)) && !e.is_still_connected());
        let still_connected = (failed.iter())
            .all(|(_, e)| matches!(e, PublisherError::NonRetryable(_)) || e.is_still_connected());
        let mut dispositions = scratch.dispositions(responses, &failed, policy.has_dlq_middleware);
        apply_server_failure_policy(
            policy.transient_failure_policy,
            &scratch.message_ids,
            &mut dispositions,
        );
        let nacked: Vec<u128> = scratch
            .message_ids
            .iter()
            .zip(&dispositions)
            .filter(|(_, d)| matches!(d, MessageDisposition::Nack))
            .map(|(id, _)| *id)
            .collect();
        if policy.serves_clients {
            nack_refused(&scratch.message_ids, &failed, &mut dispositions);
        }
        let acked = acked_ids(&scratch.message_ids, &dispositions);
        // Non-retryable entries in a mixed batch are Ack'ed (dropped) below; counted once that
        // commit went through, unless their message is nacked, as a block with a transient row
        // or a refused request is.
        let permanent = || {
            failed.iter().filter(|(m, e)| {
                route_drops(e, policy.has_dlq_middleware) && acked.contains(&m.message_id)
            })
        };
        let commit_result =
            commit_noting_progress(self.unseen_progress(), commit, dispositions).await;
        match &commit_result {
            Ok(()) => record_dropped(
                self.drops.as_ref(),
                permanent().map(|(msg, e)| (msg.message_id, e)),
                crate::canonical_message::packed_rows(permanent().map(|(msg, _)| msg)),
            ),
            Err(commit_err) => warn!("Commit after transient failure also failed: {}", commit_err),
        }
        if policy.transient_failure_policy != TransientPublishFailurePolicy::StopRoute {
            warn!(
                "Transient publisher error returned to server request; keeping listener active: {}",
                err
            );
            return Ok(());
        }
        if !lost_connection && self.keeps_answering(still_connected) {
            warn!("Transient error, nothing is redelivered; keeping listener active: {err}");
            return Ok(());
        }
        // An ordered sink must not take later batches ahead of the redelivered ones, and a
        // lost connection reconnects as it does when the whole send fails.
        if !policy.has_retry_middleware || ordered || lost_connection {
            return Err(err);
        }
        // The source did not take the nack, so only a reconnect brings the messages back.
        commit_result?;
        warn!(
            "Transient error in batch, message(s) Nack'ed for re-delivery: {}",
            err
        );
        self.note_awaiting_redelivery(nacked);
        if !accepted {
            let nacked = self.nacked_in_a_row.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(nack_pause(nacked)).await;
        }
        Ok(())
    }

    /// The whole send failed: commit the batch at once (dropped or redelivered), then keep
    /// listening, record the drop, or stop the route.
    async fn after_failed_send(
        &self,
        e: PublisherError,
        commit: BatchCommitFunc,
        scratch: &BatchScratch,
    ) -> anyhow::Result<()> {
        let policy = &self.policy;
        let dropped = route_drops(&e, policy.has_dlq_middleware);
        let transient = matches!(
            e,
            PublisherError::Retryable(_) | PublisherError::Connection(_)
        );
        let disposition = if policy.serves_clients {
            MessageDisposition::Nack
        } else {
            failure_disposition(&e, policy.has_dlq_middleware)
        };
        let mut dispositions = vec![disposition; scratch.message_ids.len()];
        if transient {
            apply_server_failure_policy(
                policy.transient_failure_policy,
                &scratch.message_ids,
                &mut dispositions,
            );
        }
        let commit_result = commit(dispositions).await;
        if let Err(commit_err) = &commit_result {
            warn!("Commit after a failed send also failed: {}", commit_err);
        }
        if transient && policy.transient_failure_policy != TransientPublishFailurePolicy::StopRoute
        {
            commit_result?;
            warn!(
                "Transient publisher error returned to server request; keeping listener active: {}",
                e
            );
            return Ok(());
        }
        if dropped {
            commit_result?;
            // Nacked to its callers, nothing was dropped.
            if policy.serves_clients {
                return Ok(());
            }
            // Acking a permanently-rejected batch keeps the route from
            // re-reading the same poison messages forever, but the data is
            // gone. Record it: a drop that leaves no trace is how a route
            // reports a clean success while having discarded messages.
            record_dropped(
                self.drops.as_ref(),
                scratch.message_ids.iter().map(|id| (*id, &e)),
                scratch.rows,
            );
            Ok(())
        } else if (matches!(e, PublisherError::Retryable(_)) || e.is_still_connected())
            && self.keeps_answering(e.is_still_connected())
        {
            commit_result?;
            warn!("Transient error, nothing is redelivered; keeping listener active: {e}");
            Ok(())
        } else {
            Err(e.into())
        }
    }
}
