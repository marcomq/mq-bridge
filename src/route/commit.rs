//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Committing: sequencer for source order, commit router, response mapping.

use super::*;

/// The notice carries whether the commit moved the source, which the waiting task reports
/// in its own scope: the commit runs in the sequencer's.
pub(super) type SequencerItem = (
    Vec<MessageDisposition>,
    BatchCommitFunc,
    tokio::sync::oneshot::Sender<(anyhow::Result<()>, bool)>,
);

/// Routes batch commits either through the ordered sequencer (cumulative-ack
/// transports) or concurrently under a semaphore (individual-ack transports),
/// chosen once per route from the consumer's `commit_requires_order()`.
pub(super) enum CommitRouter {
    Ordered {
        seq_tx: Sender<(u64, SequencerItem)>,
        handle: JoinHandle<()>,
        /// Batches read but not yet committed. See [`CommitRouter::read_semaphore`].
        in_flight: Arc<tokio::sync::Semaphore>,
        capacity: usize,
    },
    Unordered {
        semaphore: Arc<tokio::sync::Semaphore>,
        capacity: usize,
    },
}

pub(super) fn spawn_sequencer(
    buffer_size: usize,
) -> (Sender<(u64, SequencerItem)>, JoinHandle<()>) {
    let (seq_tx, seq_rx) = bounded::<(u64, SequencerItem)>(buffer_size);
    let sequencer_handle = tokio::spawn(async move {
        let mut buffer: BTreeMap<u64, SequencerItem> = BTreeMap::new();
        let mut next_seq = 0u64;
        // An ack settles everything before it, so none may follow a commit that failed. Nor may
        // a nack: a middleware below may run held acks with it.
        let mut failed = false;

        loop {
            // If we have the next item in sequence, execute its commit directly.
            // Using a plain await (no select!) here is essential: if we raced a recv
            // against the commit future, a recv win would drop the commit future and
            // the notify sender, leaving the caller permanently blocked while next_seq
            // stays unadvanced — a deadlock.
            if let Some((dispositions, commit_func, notify)) = buffer.remove(&next_seq) {
                let result = if failed {
                    let error = "an earlier commit failed, so this one is held back";
                    (Err(anyhow::anyhow!(error)), false)
                } else {
                    crate::traits::commit_and_see_progress(commit_func, dispositions).await
                };
                failed |= result.0.is_err();
                let _ = notify.send(result);
                next_seq += 1;
                // Yield to allow other tasks to run, preventing busy-loop when buffer has many messages
                tokio::task::yield_now().await;
                continue;
            }

            // Wait for the next item from any worker.
            match seq_rx.recv().await {
                Ok((seq, item)) => {
                    if seq < next_seq {
                        let (_, _, notify) = item;
                        trace!(
                            seq,
                            next_seq, "Sequencer received late item (seq < next_seq)"
                        );
                        let _ = notify.send((
                            Err(anyhow::anyhow!(
                                "Sequencer received late item (seq {} < next_seq {})",
                                seq,
                                next_seq
                            )),
                            false,
                        ));
                    } else {
                        buffer.insert(seq, item);
                    }
                }
                Err(_) => {
                    // seq_tx was dropped — drain and notify any remaining buffered commits.
                    for (_, (_, _, notify)) in buffer {
                        let error = anyhow::anyhow!("Sequencer is shutting down");
                        let _ = notify.send((Err(error), false));
                    }
                    break;
                }
            }
        }
    });
    (seq_tx, sequencer_handle)
}

pub(super) fn wrap_commit(
    commit: BatchCommitFunc,
    seq: u64,
    seq_tx: Sender<(u64, SequencerItem)>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> BatchCommitFunc {
    Box::new(move |dispositions| {
        Box::pin(async move {
            // Held until the commit has run, or released when it is dropped unrun.
            let _permit = permit;
            let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
            if seq_tx
                .send((seq, (dispositions, commit, notify_tx)))
                .await
                .is_ok()
            {
                match notify_rx.await {
                    Ok((res, moved)) => {
                        if !moved {
                            crate::traits::commit_moved_nothing();
                        }
                        res
                    }
                    Err(_) => Err(anyhow::anyhow!(
                        "Sequencer dropped the commit channel unexpectedly"
                    )),
                }
            } else {
                Err(anyhow::anyhow!(
                    "Failed to send commit to sequencer, route is likely shutting down"
                ))
            }
        })
    })
}

impl CommitRouter {
    /// `sending` is how many batches the runner can hold before their commit is queued.
    pub(super) fn new(ordered: bool, commit_concurrency_limit: usize, sending: usize) -> Self {
        let commit_concurrency_limit = commit_concurrency_limit.max(1);
        if ordered {
            let (seq_tx, handle) = spawn_sequencer(commit_concurrency_limit);
            let in_flight = commit_concurrency_limit.saturating_add(sending);
            CommitRouter::Ordered {
                seq_tx,
                handle,
                in_flight: Arc::new(tokio::sync::Semaphore::new(in_flight)),
                capacity: in_flight,
            }
        } else {
            CommitRouter::Unordered {
                semaphore: Arc::new(tokio::sync::Semaphore::new(commit_concurrency_limit)),
                capacity: commit_concurrency_limit,
            }
        }
    }

    /// Starts a [`FlushGate`] when the publisher defers its commits to a flush. It flushes
    /// once half the commit slots are held, well before the reader would block on them.
    pub(super) fn flush_gate(
        &self,
        publisher: &Arc<dyn MessagePublisher>,
        err_tx: &Sender<anyhow::Error>,
    ) -> Option<FlushGate> {
        let interval = publisher.deferred_commit_interval()?;
        let (capacity, sequencer, read_permits) = match self {
            CommitRouter::Ordered {
                seq_tx,
                capacity,
                in_flight,
                ..
            } => (*capacity, Some(seq_tx.clone()), Some(Arc::clone(in_flight))),
            CommitRouter::Unordered { capacity, .. } => (*capacity, None, None),
        };
        Some(FlushGate::spawn(
            Arc::clone(publisher),
            interval,
            capacity / 2,
            sequencer,
            read_permits,
            err_tx.clone(),
        ))
    }

    /// Wraps a batch commit for its dispatch mode. `seq` and `permit` are only used by
    /// the ordered path; they are ignored when commits run concurrently.
    pub(super) fn wrap(
        &self,
        commit: BatchCommitFunc,
        seq: u64,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> BatchCommitFunc {
        match self {
            CommitRouter::Ordered { seq_tx, .. } => {
                wrap_commit(commit, seq, seq_tx.clone(), permit)
            }
            // Unordered commits need no wrapping: the dispatcher acquires a
            // `commit_concurrency_limit` permit *before* spawning each commit
            // (see `dispatch_semaphore`), so backpressure applies at queue time
            // instead of letting blocked commit tasks pile up unbounded.
            CommitRouter::Unordered { .. } => commit,
        }
    }

    /// Semaphore that bounds how many unordered commits may be queued/in-flight at
    /// once. The dispatcher acquires a permit before spawning a commit task and
    /// holds it for the task's lifetime. `None` for the ordered path, which is
    /// bounded where batches are read (see `read_semaphore`).
    pub(super) fn dispatch_semaphore(&self) -> Option<Arc<tokio::sync::Semaphore>> {
        match self {
            CommitRouter::Ordered { .. } => None,
            CommitRouter::Unordered { semaphore, .. } => Some(Arc::clone(semaphore)),
        }
    }

    /// Semaphore the runner takes a permit from before it reads a batch whose commit is
    /// ordered; the permit travels with the commit. Taking it after the send instead could
    /// deadlock: later batches would hold every permit while waiting for an earlier one.
    pub(super) fn read_semaphore(&self) -> Option<Arc<tokio::sync::Semaphore>> {
        match self {
            CommitRouter::Ordered { in_flight, .. } => Some(Arc::clone(in_flight)),
            CommitRouter::Unordered { .. } => None,
        }
    }

    /// Gives up on the commit sequence after a gap: the sequencer still commits what is in
    /// order, then fails every commit behind the gap instead of waiting on it.
    pub(super) fn abandon(&self) {
        if let CommitRouter::Ordered { seq_tx, .. } = self {
            seq_tx.close();
        }
    }

    /// Tears down the sequencer (if any). Call only after all workers and their
    /// in-flight commit tasks have drained, so the sequencer's senders are gone.
    pub(super) async fn shutdown(self) {
        if let CommitRouter::Ordered { seq_tx, handle, .. } = self {
            drop(seq_tx);
            let _ = handle.await;
        }
    }
}

/// Acquires a commit-dispatch permit before a commit task is spawned, so the
/// caller blocks (applies backpressure) once `commit_concurrency_limit` commits
/// are already queued rather than spawning unbounded tasks. The returned permit is
/// held for the spawned task's lifetime. `None` (no semaphore, or a closed one
/// during shutdown) means the commit runs unbounded.
pub(super) async fn acquire_commit_permit(
    semaphore: Option<&Arc<tokio::sync::Semaphore>>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match semaphore {
        Some(sem) => Arc::clone(sem).acquire_owned().await.ok(),
        None => None,
    }
}

pub(super) fn warn_reply_missing(id: u128) {
    warn!(
        "Message {id:032x} expected a reply (reply_to set), but the output only acknowledged it. Committing it without a reply."
    );
}

/// Whether the route drops a failed message: a final refusal no `dlq` can take.
pub(super) fn route_drops(error: &PublisherError, has_dlq: bool) -> bool {
    matches!(error, PublisherError::NonRetryable(_))
        && (!has_dlq || crate::command_handler::is_unclaimed(error))
}

/// A message the sink refused is acked (dropped) when the refusal is final and no `dlq` takes
/// it, and nacked for redelivery otherwise.
pub(super) fn failure_disposition(error: &PublisherError, has_dlq: bool) -> MessageDisposition {
    if route_drops(error, has_dlq) {
        MessageDisposition::Ack
    } else {
        MessageDisposition::Nack
    }
}

/// Answers each message: `Reply` with its response, `Nack` or `Ack` when it failed, `Ack` otherwise.
pub(super) fn map_responses_to_dispositions(
    message_ids: &[u128],
    responses: Option<Vec<crate::CanonicalMessage>>,
    failed: &[(crate::CanonicalMessage, PublisherError)],
    request_ids: &std::collections::HashSet<u128>,
    has_dlq_middleware: bool,
) -> Vec<MessageDisposition> {
    let len = message_ids.len();
    if responses.is_none() && failed.is_empty() && (len == 0 || request_ids.is_empty()) {
        return vec![MessageDisposition::Ack; len];
    }
    let redeliver = |error| {
        let disposition = failure_disposition(error, has_dlq_middleware);
        matches!(disposition, MessageDisposition::Nack)
    };
    // A single message fails as a whole, whatever ids its failures carry.
    if len == 1 && !failed.is_empty() {
        let any = failed.iter().any(|(_, error)| redeliver(error));
        return vec![if any {
            MessageDisposition::Nack
        } else {
            MessageDisposition::Ack
        }];
    }
    // A block's rows fail one by one under its id: one that needs redelivery decides.
    let mut failed_ids = HashMap::with_capacity(failed.len());
    for (message, error) in failed {
        *failed_ids.entry(message.message_id).or_insert(false) |= redeliver(error);
    }
    let mut responses = responses.unwrap_or_default();
    // A single message is answered by its batch's last response, whatever id that carries.
    if len == 1
        && let Some(response) = responses.pop()
    {
        return vec![MessageDisposition::Reply(response)];
    }
    // Responses usually come in message order; only others are looked up by id.
    let aligned = responses.len() == len
        && (responses.iter().zip(message_ids)).all(|(r, id)| r.message_id == *id);
    let (mut in_order, mut by_id) = if aligned {
        (responses.into_iter(), HashMap::new())
    } else {
        let by_id = responses.into_iter().map(|r| (r.message_id, r)).collect();
        (Vec::new().into_iter(), by_id)
    };
    let mut dispositions = Vec::with_capacity(len);
    for id in message_ids {
        let response = in_order.next();
        dispositions.push(match failed_ids.get(id) {
            Some(true) => MessageDisposition::Nack,
            Some(false) => MessageDisposition::Ack,
            None => match response.or_else(|| by_id.remove(id)) {
                Some(response) => MessageDisposition::Reply(response),
                // The sink accepted it. A nack would redeliver a request it would only ack again.
                None => {
                    if request_ids.contains(id) {
                        warn_reply_missing(*id);
                    }
                    MessageDisposition::Ack
                }
            },
        });
    }
    dispositions
}

#[cfg(test)]
pub(super) fn test_map_responses_to_dispositions_logic() {
    use crate::{CanonicalMessage, traits::PublisherError};
    use anyhow::anyhow;

    let ids = vec![1, 2, 3, 4];

    let mut resp1 = CanonicalMessage::from("resp1");
    resp1.message_id = 1;
    let mut resp4 = CanonicalMessage::from("resp4");
    resp4.message_id = 4;

    let responses = Some(vec![
        resp1, // Corresponds to id 1
        resp4, // Corresponds to id 4
    ]);

    let mut msg2 = CanonicalMessage::from("msg2");
    msg2.message_id = 2;
    let failed = vec![(msg2, PublisherError::NonRetryable(anyhow!("failed")))];

    let mut request_ids = std::collections::HashSet::new();
    request_ids.insert(3); // id 3 expects a reply but won't get one
    let dispositions = map_responses_to_dispositions(&ids, responses, &failed, &request_ids, false);

    assert_eq!(dispositions.len(), 4);
    assert!(matches!(dispositions[0], MessageDisposition::Reply(_))); // from responses
    assert!(matches!(dispositions[1], MessageDisposition::Ack)); // permanent failure dropped
    assert!(matches!(dispositions[2], MessageDisposition::Ack)); // accepted, no reply
    assert!(matches!(dispositions[3], MessageDisposition::Reply(_))); // from responses

    let mut dlq_msg = CanonicalMessage::from("msg2");
    dlq_msg.message_id = 2;
    let dlq_failed = vec![(
        dlq_msg,
        PublisherError::NonRetryable(anyhow!("DLQ send failed")),
    )];
    let dlq_dispositions =
        map_responses_to_dispositions(&ids, None, &dlq_failed, &request_ids, true);
    assert!(matches!(dlq_dispositions[1], MessageDisposition::Nack));

    // A handler may answer a single request with a message of its own id.
    let mut answer = CanonicalMessage::from("answer");
    answer.message_id = 99;
    let single = map_responses_to_dispositions(&[1], Some(vec![answer]), &[], &request_ids, false);
    assert!(matches!(&single[0], MessageDisposition::Reply(r) if r.message_id == 99));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// A batch commit that records `seq` when it runs.
    fn recording(seq: u64, ran: &Arc<Mutex<Vec<u64>>>) -> BatchCommitFunc {
        let ran = Arc::clone(ran);
        Box::new(move |_| {
            Box::pin(async move {
                ran.lock().unwrap().push(seq);
                Ok(())
            })
        })
    }

    #[tokio::test]
    async fn nothing_commits_behind_a_failed_ordered_commit() {
        let router = CommitRouter::new(true, 4, 4);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let failing: BatchCommitFunc = Box::new(|_| Box::pin(async { anyhow::bail!("lost") }));
        let commits = [
            (recording(0, &ran), MessageDisposition::Ack),
            (failing, MessageDisposition::Ack),
            (recording(2, &ran), MessageDisposition::Ack),
            (recording(3, &ran), MessageDisposition::Nack),
        ];
        let mut done = Vec::new();
        for (seq, (commit, disposition)) in commits.into_iter().enumerate() {
            let commit = router.wrap(commit, seq as u64, None);
            done.push(commit(vec![disposition]).await.is_ok());
        }
        assert_eq!(done, [true, false, false, false]);
        assert_eq!(*ran.lock().unwrap(), [0]);
        router.shutdown().await;
    }

    #[tokio::test]
    async fn ordered_commits_run_in_sequence_whatever_order_they_arrive() {
        let router = CommitRouter::new(true, 4, 4);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let commits: Vec<_> = [3, 1, 0, 2]
            .into_iter()
            .map(|seq| tokio::spawn(router.wrap(recording(seq, &ran), seq, None)(Vec::new())))
            .collect();
        for commit in commits {
            commit.await.unwrap().unwrap();
        }
        assert_eq!(*ran.lock().unwrap(), [0, 1, 2, 3]);
        router.shutdown().await;
    }

    #[tokio::test]
    async fn abandoning_the_sequence_fails_the_commits_behind_a_gap_instead_of_waiting() {
        let router = CommitRouter::new(true, 4, 4);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let behind_gap = tokio::spawn(router.wrap(recording(1, &ran), 1, None)(Vec::new()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!behind_gap.is_finished(), "committed past a missing batch");
        router.abandon();
        let result = tokio::time::timeout(Duration::from_secs(5), behind_gap)
            .await
            .expect("a commit behind the gap waited forever")
            .unwrap();
        assert!(result.is_err());
        assert!(
            ran.lock().unwrap().is_empty(),
            "committed past a missing batch"
        );
        router.shutdown().await;
    }

    #[tokio::test]
    async fn a_commit_arriving_after_its_turn_has_passed_fails() {
        let router = CommitRouter::new(true, 4, 4);
        let ran = Arc::new(Mutex::new(Vec::new()));
        router.wrap(recording(0, &ran), 0, None)(Vec::new())
            .await
            .unwrap();
        let late = router.wrap(recording(0, &ran), 0, None)(Vec::new()).await;
        assert!(late.is_err());
        assert_eq!(*ran.lock().unwrap(), [0]);
        router.shutdown().await;
    }

    #[test]
    fn only_a_final_refusal_without_a_dlq_is_acked_as_dropped() {
        let refused = || PublisherError::NonRetryable(anyhow::anyhow!("refused"));
        let retry = || PublisherError::Retryable(anyhow::anyhow!("busy"));
        assert!(matches!(
            failure_disposition(&refused(), false),
            MessageDisposition::Ack
        ));
        assert!(matches!(
            failure_disposition(&refused(), true),
            MessageDisposition::Nack
        ));
        assert!(matches!(
            failure_disposition(&retry(), false),
            MessageDisposition::Nack
        ));
        assert!(matches!(
            failure_disposition(&retry(), true),
            MessageDisposition::Nack
        ));
    }
}
