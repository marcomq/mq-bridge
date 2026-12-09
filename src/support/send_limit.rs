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
use crate::traits::{MessagePublisher, PackSupport, PublisherError, Sent, SentBatch};
use async_trait::async_trait;
use std::any::Any;
use tokio::sync::Semaphore;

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
            true => Some(self.permits.acquire().await.expect("never closed")),
            false => None,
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
        let _permit = self.permits.acquire().await.expect("never closed");
        self.inner.lookup_batch(requests).await
    }

    async fn lookup_each(
        &self,
        requests: &[CanonicalMessage],
    ) -> Option<Vec<Result<Option<serde_json::Value>, PublisherError>>> {
        let _permit = self.permits.acquire().await.expect("never closed");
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
                    true => drop(publisher.lookup_batch(&[]).await),
                    false => drop(publisher.send_batch(Vec::new()).await.unwrap()),
                }
            })
        });
        futures::future::join_all(calls).await;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_sink_that_waits_for_its_turn_still_caps_lookups() {
        assert_eq!(peak_of(NonZeroUsize::new(1), true, true).await, 1);
    }
}
