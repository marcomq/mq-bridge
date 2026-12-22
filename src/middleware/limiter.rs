use super::ongoing_read::{nack_at_stop, split};
use crate::CanonicalMessage;
use crate::models::LimiterMiddleware;
use crate::traits::{
    BoxFuture, ConsumerError, MessageConsumer, MessagePublisher, PublisherError, ReceivedBatch,
    Sent, SentBatch,
};
use async_trait::async_trait;
use std::any::Any;
use std::sync::{Mutex, PoisonError};
use tokio::time::{Duration, Instant};

const MAX_DELAY: Duration = Duration::from_secs(3600);

#[derive(Debug)]
struct RateState {
    next_allowed_at: Instant,
}

impl RateState {
    fn new() -> Self {
        Self {
            next_allowed_at: Instant::now(),
        }
    }

    /// Returns how long to wait before releasing `count` messages. The wait covers the whole
    /// window those messages occupy, not just the queue ahead of them: releasing a batch the
    /// moment its slot opens let a single `send_batch` of N pass instantly, however large N
    /// was, and only charged the next batch for it.
    fn reserve(&mut self, count: usize, per_message: Duration) -> Duration {
        if count == 0 {
            return Duration::ZERO;
        }

        let now = Instant::now();
        let start_at = self.next_allowed_at.max(now);
        let additional = Duration::try_from_secs_f64(per_message.as_secs_f64() * count as f64)
            .map_or(MAX_DELAY, |d| d.min(MAX_DELAY));
        self.next_allowed_at = start_at
            .checked_add(additional)
            .unwrap_or_else(|| start_at + MAX_DELAY);
        self.next_allowed_at.saturating_duration_since(now)
    }
}

/// Clamped so a tiny rate cannot overflow `Duration` and panic.
fn per_message(messages_per_second: f64) -> Duration {
    Duration::try_from_secs_f64(1.0 / messages_per_second).map_or(MAX_DELAY, |d| d.min(MAX_DELAY))
}

pub struct LimiterConsumer {
    inner: Box<dyn MessageConsumer>,
    per_message: Duration,
    state: RateState,
    /// The batch waiting for its release, and when that is. Kept here so that a read cancelled
    /// during the wait does not lose it. The lock is never contended.
    waiting: Mutex<Option<(ReceivedBatch, Instant)>>,
}

impl LimiterConsumer {
    pub fn new(
        inner: Box<dyn MessageConsumer>,
        config: &LimiterMiddleware,
    ) -> anyhow::Result<Self> {
        if !(config.messages_per_second.is_finite() && config.messages_per_second > 0.0) {
            return Err(anyhow::anyhow!(
                "Limiter messages_per_second must be a finite value greater than zero"
            ));
        }
        Ok(Self {
            inner,
            per_message: per_message(config.messages_per_second),
            state: RateState::new(),
            waiting: Mutex::new(None),
        })
    }
}

#[async_trait]
impl MessageConsumer for LimiterConsumer {
    crate::traits::forward_consumer_meta!(flags; inner);

    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_connect_hook()
    }

    /// Hands back a batch whose release a stop did not wait for.
    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        let mut waiting = (self.waiting.lock()).unwrap_or_else(PoisonError::into_inner);
        let Some((batch, _)) = waiting.take() else {
            return self.inner.on_disconnect_hook();
        };
        Some(Box::pin(async move {
            let nacked = nack_at_stop(self.commit_requires_order(), Some(batch)).await;
            if let Some(hook) = self.inner.on_disconnect_hook() {
                hook.await?;
            }
            nacked
        }))
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let waiting = (self.waiting.get_mut()).unwrap_or_else(PoisonError::into_inner);
        if waiting.is_none() {
            let batch = self.inner.receive_batch(max_messages).await?;
            if batch.messages.is_empty() {
                return Ok(batch);
            }
            let wait = (self.state).reserve(batch.messages.len(), self.per_message);
            if wait.is_zero() {
                return Ok(batch);
            }
            *waiting = Some((batch, Instant::now() + wait));
        }
        if let Some((_, release_at)) = waiting {
            tokio::time::sleep_until(*release_at).await;
        }
        let Some((batch, release_at)) = waiting.take() else {
            return Ok(ReceivedBatch::empty());
        };
        // Only after a cancelled read that had asked for more.
        if batch.messages.len() > max_messages {
            let (first, rest) = split(batch, max_messages);
            *waiting = Some((rest, release_at));
            return Ok(first);
        }
        Ok(batch)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub struct LimiterPublisher {
    inner: Box<dyn MessagePublisher>,
    per_message: Duration,
    state: Mutex<RateState>,
}

impl LimiterPublisher {
    pub fn new(
        inner: Box<dyn MessagePublisher>,
        config: &LimiterMiddleware,
    ) -> anyhow::Result<Self> {
        if !(config.messages_per_second.is_finite() && config.messages_per_second > 0.0) {
            return Err(anyhow::anyhow!(
                "Limiter messages_per_second must be a finite value greater than zero"
            ));
        }
        Ok(Self {
            inner,
            per_message: per_message(config.messages_per_second),
            state: Mutex::new(RateState::new()),
        })
    }

    async fn wait_for(&self, count: usize) {
        let delay = self
            .state
            .lock()
            .expect("Limiter mutex poisoned")
            .reserve(count, self.per_message);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

#[async_trait]
impl MessagePublisher for LimiterPublisher {
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        self.wait_for(1).await;
        self.inner.send(message).await
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        self.wait_for(crate::support::pack::rows(&messages)).await;
        self.inner.send_batch(messages).await
    }

    crate::traits::forward_publisher_meta!(inner);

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
    use crate::traits::{MessageDisposition, MessagePublisher};
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex};

    struct MockConsumer {
        batches: VecDeque<Vec<CanonicalMessage>>,
    }

    #[async_trait]
    impl MessageConsumer for MockConsumer {
        async fn receive_batch(
            &mut self,
            _max_messages: usize,
        ) -> Result<ReceivedBatch, ConsumerError> {
            Ok(ReceivedBatch {
                messages: self.batches.pop_front().expect("batch already consumed"),
                commit: ack_commit(),
            })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Clone)]
    struct MockPublisher {
        sent: Arc<StdMutex<Vec<CanonicalMessage>>>,
    }

    #[async_trait]
    impl MessagePublisher for MockPublisher {
        async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
            self.sent.lock().unwrap().push(message);
            Ok(Sent::Ack)
        }

        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            self.sent.lock().unwrap().extend(messages);
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn ack_commit() -> crate::traits::BatchCommitFunc {
        Box::new(|_| Box::pin(async { Ok(()) }))
    }

    #[tokio::test]
    async fn test_limiter_consumer_delays_batch_by_message_count() {
        let config = LimiterMiddleware {
            messages_per_second: 20.0,
        };
        let mut consumer = LimiterConsumer::new(
            Box::new(MockConsumer {
                batches: VecDeque::from([
                    vec![CanonicalMessage::from("one"), CanonicalMessage::from("two")],
                    vec![
                        CanonicalMessage::from("three"),
                        CanonicalMessage::from("four"),
                    ],
                ]),
            }),
            &config,
        )
        .unwrap();

        let first = consumer.receive_batch(10).await.unwrap();
        let start = Instant::now();
        let second = consumer.receive_batch(10).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(first.messages.len(), 2);
        assert_eq!(second.messages.len(), 2);
        assert!(elapsed >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn test_limiter_publisher_delays_consecutive_sends() {
        let config = LimiterMiddleware {
            messages_per_second: 20.0,
        };
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let publisher =
            LimiterPublisher::new(Box::new(MockPublisher { sent: sent.clone() }), &config).unwrap();

        let start = Instant::now();
        publisher.send(CanonicalMessage::from("one")).await.unwrap();
        publisher.send(CanonicalMessage::from("two")).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(sent.lock().unwrap().len(), 2);
        assert!(elapsed >= Duration::from_millis(45));
    }

    /// A single `send_batch` must be paced by its own message count. It used to pass straight
    /// through and only charge the *next* call, so a route that read everything in one poll
    /// ignored the limit entirely.
    #[tokio::test]
    async fn test_limiter_publisher_paces_a_single_large_batch() {
        let config = LimiterMiddleware {
            messages_per_second: 20.0,
        };
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let publisher =
            LimiterPublisher::new(Box::new(MockPublisher { sent: sent.clone() }), &config).unwrap();

        let messages: Vec<CanonicalMessage> = (0..10)
            .map(|i| CanonicalMessage::from(&*i.to_string()))
            .collect();
        let start = Instant::now();
        publisher.send_batch(messages).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(sent.lock().unwrap().len(), 10);
        assert!(
            elapsed >= Duration::from_millis(450),
            "10 messages at 20/s should take ~500ms, took {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_waiting_for_its_release_survives_a_cancelled_read_and_a_stop() {
        let commits = Arc::new(StdMutex::new(Vec::new()));
        let batch = |texts: &[&str]| {
            let commits = commits.clone();
            ReceivedBatch {
                messages: texts.iter().map(|text| CanonicalMessage::from(*text)).collect(),
                commit: Box::new(move |dispositions| {
                    commits.lock().unwrap().push(dispositions);
                    Box::pin(async { Ok(()) })
                }),
            }
        };
        struct Batches(StdMutex<VecDeque<ReceivedBatch>>);
        #[async_trait]
        impl MessageConsumer for Batches {
            fn commit_requires_order(&self) -> bool {
                false
            }
            async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
                Ok(self.0.get_mut().unwrap().pop_front().expect("a batch"))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let source = Batches(StdMutex::new([batch(&["1", "2"]), batch(&["3"])].into()));
        let config = LimiterMiddleware {
            messages_per_second: 1.0,
        };
        let mut limiter = LimiterConsumer::new(Box::new(source), &config).unwrap();

        let stop = Duration::from_millis(10);
        let cancelled = tokio::time::timeout(stop, limiter.receive_batch(10)).await;
        assert!(cancelled.is_err());
        for expected in ["1", "2"] {
            let one = limiter.receive_batch(1).await.unwrap();
            assert_eq!(one.messages[0].get_payload_str(), expected);
            (one.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        }
        let cancelled = tokio::time::timeout(stop, limiter.receive_batch(10)).await;
        assert!(cancelled.is_err());
        limiter.on_disconnect_hook().unwrap().await.unwrap();
        let commits = commits.lock().unwrap();
        assert!(matches!(commits[0][..], [MessageDisposition::Ack, MessageDisposition::Ack]));
        assert!(matches!(commits[1][..], [MessageDisposition::Nack]));
    }
}
