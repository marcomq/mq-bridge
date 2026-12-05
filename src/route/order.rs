//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Publishing in source order for a sink that needs it: one [`OrderTicket`] per batch.

use super::*;
use std::cell::Cell;

/// Hands the right to call `send_batch` from one batch to the next when the sink
/// declares [`MessagePublisher::requires_ordered_publish`]. `prev` resolves once the
/// preceding batch's send returned (or its worker went away); dropping `_release` lets
/// the batch behind it in. The `send_batch` call, output middlewares included, is serialised
/// unless a `parallel` output marker waits in its place; per-batch prep, disposition mapping
/// and commits still run concurrently across the worker pool.
pub(crate) struct OrderTicket {
    pub(crate) prev: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(crate) _release: tokio::sync::oneshot::Sender<()>,
    /// Set once a batch stopped the route: the batches behind it are not sent any more.
    pub(crate) failed: Arc<std::sync::atomic::AtomicBool>,
}

/// An [`OrderTicket`] handed to the output marker. `waiting` and `reached` signal when the
/// marker starts and stops waiting, so the route can leave the queued time out of its stall check.
pub(crate) struct PublishTurn {
    pub(crate) ticket: OrderTicket,
    pub(crate) waiting: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) reached: Option<tokio::sync::oneshot::Sender<()>>,
}

tokio::task_local! {
    pub(crate) static TURN: Cell<Option<PublishTurn>>;
}

/// Runs `send` with `turn` handed to the output marker inside it. The turn always comes back,
/// so the caller decides from the outer result when the next batch may go: a middleware above
/// the marker can still fail a batch the sink accepted.
pub(crate) async fn with_publish_turn<F: Future>(
    turn: PublishTurn,
    send: F,
) -> (F::Output, Option<PublishTurn>) {
    TURN.scope(Cell::new(Some(turn)), async {
        let sent = send.await;
        let mut turn = TURN.with(Cell::take);
        // A batch that never reached the marker hasn't waited yet; its release must not
        // let the next batch overtake one that is still sending. Queued, it isn't sending.
        if let Some(turn) = turn.as_mut()
            && let Some(prev) = turn.ticket.prev.take()
        {
            if let Some(waiting) = turn.waiting.take() {
                let _ = waiting.send(());
            }
            let _ = prev.await;
        }
        (sent, turn)
    })
    .await
}

/// Whether a send left messages unsent.
pub(crate) fn send_failed(sent: &Result<SentBatch, PublisherError>) -> bool {
    match sent {
        Ok(SentBatch::Ack) => false,
        Ok(SentBatch::Partial { failed, .. }) => !failed.is_empty(),
        Err(_) => true,
    }
}

/// Sends `messages`, unless an earlier batch already stopped the route.
pub(crate) async fn send_in_turn(
    ticket: Option<&OrderTicket>,
    publisher: &dyn MessagePublisher,
    messages: Vec<crate::CanonicalMessage>,
) -> Result<SentBatch, PublisherError> {
    if ticket.is_some_and(|ticket| ticket.failed.load(Ordering::Relaxed)) {
        return Err(PublisherError::Retryable(anyhow::anyhow!(
            "An earlier batch failed; this one is not sent, to keep the output in source order"
        )));
    }
    publisher.send_batch(messages).await
}

/// Sends `messages` in the batch's turn when the sink is ordered. A failed send keeps the
/// ticket, so the batch behind it waits until the caller has marked the route as stopped.
pub(super) async fn send_with_turn(
    publisher: &dyn MessagePublisher,
    messages: Vec<crate::CanonicalMessage>,
    ticket: &mut Option<OrderTicket>,
    send_slot: Option<(&PendingSends, usize)>,
) -> Result<SentBatch, PublisherError> {
    // The wait wraps the whole output chain, unless a `parallel` marker in it waits in its place.
    match ticket.take() {
        Some(owned) if publisher.takes_publish_turn() => {
            let (waiting, mut waiting_rx) = tokio::sync::oneshot::channel();
            let (reached, mut reached_rx) = tokio::sync::oneshot::channel();
            let turn = PublishTurn {
                ticket: owned,
                waiting: Some(waiting),
                reached: Some(reached),
            };
            let send = with_publish_turn(turn, publisher.send_batch(messages));
            tokio::pin!(send);
            // Pending while working, not while queued for the turn.
            let mut _pending = send_slot.and_then(|(sends, index)| sends.begin(index));
            let (mut waited, mut reached_turn) = (false, false);
            let (sent, kept) = loop {
                tokio::select! {
                    biased;
                    sent = &mut send => break sent,
                    signal = &mut waiting_rx, if !waited => {
                        waited = true;
                        if signal.is_ok() {
                            _pending = None;
                        }
                    }
                    signal = &mut reached_rx, if !reached_turn => {
                        reached_turn = true;
                        if signal.is_ok() {
                            // Dropping a guard clears the slot, so drop the old one first.
                            _pending = None;
                            _pending = send_slot.and_then(|(sends, index)| sends.begin(index));
                        }
                    }
                }
            };
            let kept = kept.filter(|_| send_failed(&sent));
            *ticket = kept.map(|turn| turn.ticket);
            sent
        }
        mut turn => {
            if let Some(prev) = turn.as_mut().and_then(|turn| turn.prev.take()) {
                let _ = prev.await;
            }
            let _pending = send_slot.and_then(|(sends, index)| sends.begin(index));
            let sent = send_in_turn(turn.as_ref(), publisher, messages).await;
            if send_failed(&sent) {
                *ticket = turn;
            }
            sent
        }
    }
}
