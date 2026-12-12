//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Holds a sink to the concurrent sends and lookups it declares in
//! [`MessagePublisher::max_concurrent_sends`].
//!
//! Both publisher builders put it right around the endpoint, before its middlewares and
//! handler: those keep the route's full `concurrency`, and only the calls into the sink
//! wait for a free slot. Works the same for built-in, custom and plugin endpoints.

use crate::CanonicalMessage;
use crate::route::PendingSends;
use crate::traits::{MessagePublisher, PackSupport, PublisherError, Sent, SentBatch};
use async_trait::async_trait;
use std::any::Any;
use std::sync::Arc;
use tokio::sync::Semaphore;

tokio::task_local! {
    /// The route's pending-send slot of the call running here, so a wait for a permit
    /// reads as queued rather than as a stalled send.
    static PENDING: (Arc<PendingSends>, usize);
}

/// Runs `send` with the route's pending-send slot visible to a [`SendLimit`] inside it.
pub(crate) async fn track<F: Future>(
    slot: Option<(&Arc<PendingSends>, usize)>,
    send: F,
) -> F::Output {
    match slot {
        Some((sends, index)) => PENDING.scope((sends.clone(), index), send).await,
        None => send.await,
    }
}

/// Runs `send`, one of several concurrent sends on the same pending-send slot, with that slot
/// hidden from a [`SendLimit`] inside it: one queued for a permit must not clear the start of
/// another that is stuck sending. Queued, it then counts as pending.
pub(crate) async fn shared<F: Future>(send: F) -> F::Output {
    match PENDING.try_with(|(sends, _)| sends.clone()) {
        Ok(sends) => PENDING.scope((sends, usize::MAX), send).await,
        Err(_) => send.await,
    }
}

/// `publisher` as is when it declares no limit, otherwise behind a [`SendLimit`].
///
/// The sends of a publisher that waits for its batch's turn itself are not gated: they
/// already go one at a time, and a held slot whose turn has not come would block the batch
/// whose has. Its lookups take no turn, so they are gated all the same.
pub(crate) fn limit(publisher: Box<dyn MessagePublisher>) -> Box<dyn MessagePublisher> {
    match publisher.max_concurrent_sends() {
        Some(max) => Box::new(SendLimit {
            permits: Semaphore::new(max.get().min(Semaphore::MAX_PERMITS)),
            gate_sends: !publisher.takes_publish_turn(),
            inner: publisher,
        }),
        None => publisher,
    }
}

struct SendLimit {
    inner: Box<dyn MessagePublisher>,
    permits: Semaphore,
    gate_sends: bool,
}

impl SendLimit {
    async fn send_slot(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        match self.gate_sends {
            true => Some(self.acquire().await),
            false => None,
        }
    }

    /// A permit; while it waits for one, the route's stall check counts the call as queued.
    async fn acquire(&self) -> tokio::sync::SemaphorePermit<'_> {
        if let Ok(permit) = self.permits.try_acquire() {
            return permit;
        }
        let _queued = Queued(
            PENDING
                .try_with(|(sends, index)| (sends.clone(), *index))
                .ok()
                .filter(|(sends, index)| sends.pause(*index)),
        );
        self.permits.acquire().await.expect("never closed")
    }
}

/// A paused pending-send slot, resumed on drop: also when the wait is cancelled, so a retry
/// of the same send still counts as pending.
struct Queued(Option<(Arc<PendingSends>, usize)>);

impl Drop for Queued {
    fn drop(&mut self) {
        if let Some((sends, index)) = self.0.take() {
            sends.resume(index);
        }
    }
}

#[async_trait]
impl MessagePublisher for SendLimit {
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        let _permit = self.send_slot().await;
        self.inner.send(message).await
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let _permit = self.send_slot().await;
        self.inner.send_batch(messages).await
    }

    async fn lookup_batch(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Result<Vec<Option<serde_json::Value>>, PublisherError>> {
        let _permit = self.acquire().await;
        self.inner.lookup_batch(requests).await
    }

    async fn lookup_each(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Vec<Result<Option<serde_json::Value>, PublisherError>>> {
        let _permit = self.acquire().await;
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

    fn as_any(&self) -> &dyn Any {
        self.inner.as_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Records the most calls it saw at once.
    struct Probe {
        limit: Option<NonZeroUsize>,
        turn: bool,
        running: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Probe {
        async fn call(&self) {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl MessagePublisher for Probe {
        async fn lookup_batch(
            &self,
            _requests: &[CanonicalMessage],
        ) -> Option<Result<Vec<Option<serde_json::Value>>, PublisherError>> {
            self.call().await;
            Some(Ok(Vec::new()))
        }

        async fn send_batch(
            &self,
            _messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            self.call().await;
            Ok(SentBatch::Ack)
        }

        fn max_concurrent_sends(&self) -> Option<NonZeroUsize> {
            self.limit
        }

        fn takes_publish_turn(&self) -> bool {
            self.turn
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    async fn peak_with(limit: Option<NonZeroUsize>, turn: bool) -> usize {
        peak_of(limit, turn, false).await
    }

    async fn peak_of(limit: Option<NonZeroUsize>, turn: bool, lookups: bool) -> usize {
        let probe = Probe {
            limit,
            turn,
            running: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        };
        let publisher: std::sync::Arc<dyn MessagePublisher> = limit_boxed(probe).into();
        let calls = (0..16).map(|_| {
            let publisher = publisher.clone();
            tokio::spawn(async move {
                match lookups {
                    true => assert!(matches!(publisher.lookup_batch(&[]).await, Some(Ok(_)))),
                    false => drop(publisher.send_batch(Vec::new()).await.unwrap()),
                }
            })
        });
        for call in futures::future::join_all(calls).await {
            call.unwrap();
        }
        let probe = publisher.as_any().downcast_ref::<Probe>().unwrap();
        probe.peak.load(Ordering::SeqCst)
    }

    fn limit_boxed(probe: Probe) -> Box<dyn MessagePublisher> {
        limit(Box::new(probe))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_declared_limit_caps_concurrent_sends() {
        assert_eq!(peak_with(NonZeroUsize::new(2), false).await, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_declared_limit_leaves_sends_concurrent() {
        assert!(peak_with(None, false).await > 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sink_that_waits_for_its_turn_keeps_no_slot() {
        assert!(peak_with(NonZeroUsize::new(1), true).await > 1);
    }

    #[tokio::test]
    async fn a_send_queued_for_a_slot_is_not_pending() {
        let limited = std::sync::Arc::new(SendLimit {
            inner: Box::new(Probe {
                limit: NonZeroUsize::new(1),
                turn: false,
                running: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            }),
            permits: Semaphore::new(0),
            gate_sends: true,
        });
        let sends = Arc::new(PendingSends::new(1));
        let _sending = sends.begin(0);
        let send = {
            let (limited, sends) = (limited.clone(), sends.clone());
            tokio::spawn(
                async move { track(Some((&sends, 0)), limited.send_batch(Vec::new())).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sends.oldest().is_none(), "queued, not sending");
        limited.permits.add_permits(1);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(sends.oldest().is_some(), "sending once it holds a slot");
        send.await.unwrap().unwrap();
    }

    /// A limit with no free slot, its sink allowing one send at a time.
    fn full_limit() -> std::sync::Arc<SendLimit> {
        std::sync::Arc::new(SendLimit {
            inner: Box::new(Probe {
                limit: NonZeroUsize::new(1),
                turn: false,
                running: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            }),
            permits: Semaphore::new(0),
            gate_sends: true,
        })
    }

    #[tokio::test]
    async fn a_send_that_gives_up_waiting_for_a_slot_counts_as_pending_again() {
        let limited = full_limit();
        let sends = Arc::new(PendingSends::new(1));
        let _sending = sends.begin(0);
        let send = {
            let (limited, sends) = (limited.clone(), sends.clone());
            tokio::spawn(
                async move { track(Some((&sends, 0)), limited.send_batch(Vec::new())).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sends.oldest().is_none(), "queued, not sending");
        send.abort();
        let _ = send.await;
        assert!(
            sends.oldest().is_some(),
            "a cancelled wait must leave the send pending, as a retry of it still is"
        );
    }

    #[tokio::test]
    async fn a_shared_send_queued_for_a_slot_leaves_the_slot_pending() {
        let limited = full_limit();
        let sends = Arc::new(PendingSends::new(1));
        let _sending = sends.begin(0);
        let send = {
            let (limited, sends) = (limited.clone(), sends.clone());
            tokio::spawn(async move {
                track(Some((&sends, 0)), shared(limited.send_batch(Vec::new()))).await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            sends.oldest().is_some(),
            "one of several sends on a slot must not clear the start of another"
        );
        limited.permits.add_permits(1);
        send.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sink_that_waits_for_its_turn_still_caps_lookups() {
        assert_eq!(peak_of(NonZeroUsize::new(1), true, true).await, 1);
    }
}
