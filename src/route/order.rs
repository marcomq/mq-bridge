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
    /// Set while its send runs: dropped then, its worker went away mid-send (a panic).
    pub(crate) sending: bool,
}

impl OrderTicket {
    fn sending(mut self, sending: bool) -> Self {
        self.sending = sending;
        self
    }
}

impl Drop for OrderTicket {
    /// Runs before `_release` is dropped, so the batch behind sees the failure once let in.
    fn drop(&mut self) {
        if self.sending {
            self.failed.store(true, Ordering::Relaxed);
        }
    }
}

/// An [`OrderTicket`] handed to the output marker. `waiting` and `reached` signal when the
/// marker starts and stops waiting, so the route can leave the queued time out of its stall check.
pub(crate) struct PublishTurn {
    pub(crate) ticket: OrderTicket,
    pub(crate) waiting: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) reached: Option<tokio::sync::oneshot::Sender<()>>,
}

/// A turn lent across a plugin boundary: this side waits for it through the other's callbacks.
pub(crate) trait LentTurn: Send {
    /// Resolves once the batches before this one were sent.
    fn wait(&mut self) -> crate::traits::BoxFuture<'_, ()>;
    /// Whether an earlier batch stopped the route.
    fn failed(&self) -> bool;
}

/// The turn a send carries: the route's own, or one lent from the other side of a plugin.
pub(crate) enum Turn {
    Own(PublishTurn),
    #[cfg_attr(not(feature = "plugin-host"), allow(dead_code))]
    Lent(Box<dyn LentTurn>),
}

impl Turn {
    /// Waits for the turn, telling the route when the wait starts and ends.
    pub(crate) async fn wait(&mut self) {
        match self {
            Turn::Own(turn) => {
                if let Some(prev) = turn.ticket.prev.take() {
                    turn.waiting.take().map(|tx| tx.send(()));
                    let _ = prev.await;
                    turn.reached.take().map(|tx| tx.send(()));
                }
            }
            Turn::Lent(turn) => turn.wait().await,
        }
    }

    /// Whether the wait is over already, so [`Turn::wait`] returns at once.
    #[cfg_attr(not(feature = "plugin-host"), allow(dead_code))]
    pub(crate) fn ready(&self) -> bool {
        match self {
            Turn::Own(turn) => turn.ticket.prev.is_none(),
            Turn::Lent(_) => false,
        }
    }

    pub(crate) fn failed(&self) -> bool {
        match self {
            Turn::Own(turn) => turn.ticket.failed.load(Ordering::Relaxed),
            Turn::Lent(turn) => turn.failed(),
        }
    }
}

tokio::task_local! {
    pub(crate) static TURN: Cell<Option<Turn>>;
}

/// Runs `send` with `turn` handed to the output marker inside it. The turn always comes back,
/// so the caller decides from the outer result when the next batch may go: a middleware above
/// the marker can still fail a batch the sink accepted.
pub(crate) async fn with_publish_turn<F: Future>(
    turn: PublishTurn,
    send: F,
) -> (F::Output, Option<PublishTurn>) {
    TURN.scope(Cell::new(Some(Turn::Own(turn))), async {
        let sent = send.await;
        let mut turn = match TURN.with(Cell::take) {
            Some(Turn::Own(turn)) => Some(turn),
            _ => None,
        };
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
    earlier_failed: bool,
    publisher: &dyn MessagePublisher,
    messages: Vec<crate::CanonicalMessage>,
) -> Result<SentBatch, PublisherError> {
    if earlier_failed {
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
    send_slot: Option<(&Arc<PendingSends>, usize)>,
) -> Result<SentBatch, PublisherError> {
    // The wait wraps the whole output chain, unless a `parallel` marker in it waits in its place.
    match ticket.take() {
        Some(owned) if publisher.takes_publish_turn() => {
            let (waiting, mut waiting_rx) = tokio::sync::oneshot::channel();
            let (reached, mut reached_rx) = tokio::sync::oneshot::channel();
            let turn = PublishTurn {
                ticket: owned.sending(true),
                waiting: Some(waiting),
                reached: Some(reached),
            };
            let send = with_publish_turn(
                turn,
                crate::support::send_limit::track(send_slot, publisher.send_batch(messages)),
            );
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
            let kept = kept.map(|turn| turn.ticket.sending(false));
            *ticket = kept.filter(|_| send_failed(&sent));
            sent
        }
        turn => {
            let mut turn = turn.map(|turn| turn.sending(true));
            if let Some(prev) = turn.as_mut().and_then(|turn| turn.prev.take()) {
                let _ = prev.await;
            }
            let _pending = send_slot.and_then(|(sends, index)| sends.begin(index));
            let failed = turn
                .as_ref()
                .is_some_and(|turn| turn.failed.load(Ordering::Relaxed));
            let sent = crate::support::send_limit::track(
                send_slot,
                send_in_turn(failed, publisher, messages),
            )
            .await;
            let turn = turn.map(|turn| turn.sending(false));
            if send_failed(&sent) {
                *ticket = turn;
            }
            sent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Records the batches it sent by their first byte. Earlier batches take longer, so a
    /// batch that did not wait for its turn finishes first. When `takes_turn`, it waits for
    /// the turn inside the send, as a `parallel` output marker does.
    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<u8>>,
        fail: Option<u8>,
        panic: Option<u8>,
        takes_turn: bool,
    }

    #[async_trait::async_trait]
    impl MessagePublisher for Recorder {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            if self.takes_turn {
                let mut turn = TURN.with(Cell::take).expect("the send carries its turn");
                turn.wait().await;
                let failed = turn.failed();
                TURN.with(|cell| cell.set(Some(turn)));
                if failed {
                    return send_in_turn(true, self, messages).await;
                }
            }
            let id = messages[0].payload[0];
            assert_ne!(self.panic, Some(id), "send {id} panicked");
            tokio::time::sleep(Duration::from_millis(u64::from(10 - id.min(10)))).await;
            self.sent.lock().unwrap().push(id);
            match self.fail == Some(id) {
                true => Err(PublisherError::Retryable(anyhow::anyhow!("refused {id}"))),
                false => Ok(SentBatch::Ack),
            }
        }

        fn takes_publish_turn(&self) -> bool {
            self.takes_turn
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn batch(id: u8) -> Vec<CanonicalMessage> {
        vec![CanonicalMessage::new(vec![id], None)]
    }

    /// One ticket per batch, each waiting for the one before.
    fn tickets(count: usize) -> Vec<OrderTicket> {
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut prev = None;
        (0..count)
            .map(|_| {
                let (release, next) = tokio::sync::oneshot::channel();
                OrderTicket {
                    prev: prev.replace(next),
                    _release: release,
                    failed: failed.clone(),
                    sending: false,
                }
            })
            .collect()
    }

    async fn send_all_in_reverse(publisher: Arc<Recorder>) -> Vec<u8> {
        let sends: Vec<_> = (tickets(5).into_iter().enumerate())
            .rev()
            .map(|(id, ticket)| {
                let publisher = publisher.clone();
                tokio::spawn(async move {
                    let mut ticket = Some(ticket);
                    send_with_turn(&*publisher, batch(id as u8), &mut ticket, None).await
                })
            })
            .collect();
        for send in sends {
            send.await.unwrap().unwrap();
        }
        publisher.sent.lock().unwrap().clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ordered_batches_are_sent_in_ticket_order_however_they_were_started() {
        let sent = send_all_in_reverse(Arc::new(Recorder::default())).await;
        assert_eq!(sent, [0, 1, 2, 3, 4]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sink_that_waits_for_its_turn_itself_still_sends_in_ticket_order() {
        let publisher = Recorder {
            takes_turn: true,
            ..Recorder::default()
        };
        let sent = send_all_in_reverse(Arc::new(publisher)).await;
        assert_eq!(sent, [0, 1, 2, 3, 4]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_batch_behind_a_panicked_send_is_not_sent() {
        for takes_turn in [false, true] {
            let publisher = Arc::new(Recorder {
                panic: Some(0),
                takes_turn,
                ..Recorder::default()
            });
            let sends: Vec<_> = (tickets(2).into_iter().enumerate())
                .map(|(id, ticket)| {
                    let publisher = publisher.clone();
                    tokio::spawn(async move {
                        let mut ticket = Some(ticket);
                        send_with_turn(&*publisher, batch(id as u8), &mut ticket, None).await
                    })
                })
                .collect();
            let [first, second] = <[_; 2]>::try_from(sends).ok().unwrap();
            assert!(first.await.unwrap_err().is_panic());
            assert!(second.await.unwrap().is_err(), "takes_turn: {takes_turn}");
            assert!(publisher.sent.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_failed_batch_keeps_its_ticket_and_holds_the_next_one() {
        let publisher = Arc::new(Recorder {
            fail: Some(0),
            ..Recorder::default()
        });
        let mut tickets = tickets(2).into_iter();
        let mut first = tickets.next();
        let failed = first.as_ref().unwrap().failed.clone();
        assert!(
            send_with_turn(&*publisher, batch(0), &mut first, None)
                .await
                .is_err()
        );
        assert!(first.is_some(), "a failed send gave up its ticket");

        let next = {
            let (publisher, ticket) = (publisher.clone(), tickets.next());
            tokio::spawn(async move {
                let mut ticket = ticket;
                send_with_turn(&*publisher, batch(1), &mut ticket, None).await
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!next.is_finished(), "the next batch went past a failed one");

        failed.store(true, Ordering::Relaxed);
        drop(first);
        assert!(next.await.unwrap().is_err());
        assert_eq!(
            *publisher.sent.lock().unwrap(),
            [0],
            "sent past a failed batch"
        );
    }

    #[tokio::test]
    async fn a_send_that_never_reaches_the_marker_still_waits_for_the_batch_before() {
        let mut tickets = tickets(2).into_iter();
        let first = tickets.next();
        let turn = PublishTurn {
            ticket: tickets.next().unwrap(),
            waiting: None,
            reached: None,
        };
        let mut send = std::pin::pin!(with_publish_turn(turn, async {}));
        let early = tokio::time::timeout(Duration::from_millis(20), &mut send).await;
        assert!(
            early.is_err(),
            "released its turn before the batch before it was sent"
        );
        drop(first);
        let ((), kept) = send.await;
        assert!(kept.is_some(), "the turn did not come back");
    }

    #[tokio::test]
    async fn a_sink_queued_for_its_turn_is_not_a_pending_send() {
        let publisher = Recorder {
            takes_turn: true,
            ..Recorder::default()
        };
        let mut tickets = tickets(2).into_iter();
        let first = tickets.next();
        let sends = Arc::new(PendingSends::new(1));
        let send = {
            let (sends, ticket) = (sends.clone(), tickets.next());
            tokio::spawn(async move {
                let mut ticket = ticket;
                send_with_turn(&publisher, batch(1), &mut ticket, Some((&sends, 0))).await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sends.oldest().is_none(), "queued for the turn, not sending");
        drop(first);
        send.await.unwrap().unwrap();
        assert!(
            sends.oldest().is_none(),
            "the finished send is still pending"
        );
    }
}
