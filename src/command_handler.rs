//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::canonical_message::is_source_metadata_key;
use crate::traits::{Handled, HandlerError, Passthrough};
use crate::traits::{Handler, MessagePublisher};
use async_trait::async_trait;
use std::any::Any;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::traits::{PublisherError, Sent, SentBatch};

/// Keeps a correlation_id the response already has, else takes the inbound one, else
/// the original message id as 32 lowercase hex digits.
pub(crate) fn set_correlation_id<'a>(
    response: &mut CanonicalMessage,
    inbound: impl FnOnce() -> Option<&'a str>,
    original_id: u128,
) {
    if response.get_correlation_id().is_none() {
        match inbound() {
            Some(id) => response.set_correlation_id(id),
            None => {
                response.set_correlation_id(fast_uuid_v7::format_uuid_hex(original_id).as_str())
            }
        }
    }
}

fn source_metadata(message: &CanonicalMessage) -> Vec<(String, String)> {
    message
        .metadata_iter()
        .filter(|(key, _)| is_source_metadata_key(key))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// A response stands for the same source record, so it keeps the record's position
/// (`mqb.src.*`) for replay-safe sinks, unless the handler set one of its own.
fn keep_source_metadata(response: &mut CanonicalMessage, source: Vec<(String, String)>) {
    if !response
        .metadata_iter()
        .any(|(key, _)| is_source_metadata_key(key))
    {
        response.metadata.extend(source);
    }
}

#[async_trait]
impl<F, Fut> Handler for F
where
    F: Fn(CanonicalMessage) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Handled, HandlerError>> + Send,
{
    async fn handle(&self, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
        self(msg).await
    }
}

/// A publisher middleware that intercepts messages and passes them to a `Handler`.
/// If the handler returns a new message, it is passed to the inner publisher.
pub struct CommandPublisher {
    inner: Box<dyn MessagePublisher>,
    handler: Arc<dyn Handler>,
    rejects: Option<Rejects>,
    /// Set by a route whose callers wait for an answer; read only after a failure.
    serves_clients: AtomicBool,
}

/// Where a handler's permanent rejections go, on an output that dead-letters.
pub(crate) enum Rejects {
    /// To the dead-letter middleware that takes them.
    DeadLetter(HandlerRejects),
    /// Back to the route, marked [`Unclaimed`]: no dead-letter middleware takes them.
    Unclaimed,
}

/// Takes the messages the handler rejected permanently; returns those it could not take.
pub(crate) type HandlerRejects = Arc<
    dyn Fn(
            Vec<(CanonicalMessage, PublisherError)>,
        ) -> crate::traits::BoxFuture<
            'static,
            Result<Vec<(CanonicalMessage, PublisherError)>, PublisherError>,
        > + Send
        + Sync,
>;

/// A handler's permanent rejection that no dead-letter middleware took. The route drops it
/// even when the output dead-letters, instead of redelivering it forever.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub(crate) struct Unclaimed(anyhow::Error);

/// Whether `error` is a handler rejection no dead-letter middleware took.
pub(crate) fn is_unclaimed(error: &PublisherError) -> bool {
    matches!(error, PublisherError::NonRetryable(e) if e.is::<Unclaimed>())
}

fn unclaimed(error: PublisherError) -> PublisherError {
    match error {
        PublisherError::NonRetryable(e) => PublisherError::NonRetryable(Unclaimed(e).into()),
        other => other,
    }
}

impl CommandPublisher {
    pub fn new(inner: impl MessagePublisher, handler: impl Handler + 'static) -> Self {
        Self {
            inner: Box::new(inner),
            handler: Arc::new(handler),
            rejects: None,
            serves_clients: AtomicBool::new(false),
        }
    }

    /// Tells the handler of a route's output that nobody redelivers what fails: one failure
    /// doesn't abort the rest of the batch, and is no reason to reconnect the output.
    #[cfg_attr(not(feature = "config"), allow(dead_code))]
    pub(crate) fn serve_clients(output: &dyn MessagePublisher) {
        if let Some(handler) = output.as_any().downcast_ref::<Self>() {
            handler.serves_clients.store(true, Ordering::Relaxed);
        }
    }

    fn handler_failure(&self, error: PublisherError) -> PublisherError {
        match self.serves_clients.load(Ordering::Relaxed) {
            true => error.still_connected(),
            false => error,
        }
    }

    fn aborted_for_others(&self, result: &Result<Handled, HandlerError>) -> bool {
        matches!(result, Err(HandlerError::Retryable(e)) if e.is::<crate::errors::BatchAborted>())
            && self.serves_clients.load(Ordering::Relaxed)
    }

    /// Hands what the handler rejects with `NonRetryable` to `rejects` rather than the route.
    #[cfg_attr(not(feature = "config"), allow(dead_code))]
    pub(crate) fn with_rejects(mut self, rejects: Option<Rejects>) -> Self {
        self.rejects = rejects;
        self
    }

    /// Hands permanent rejections to where they go; returns the failures left for the route.
    async fn settle_rejects(
        &self,
        rejected: Vec<(CanonicalMessage, PublisherError)>,
    ) -> Result<Vec<(CanonicalMessage, PublisherError)>, PublisherError> {
        match &self.rejects {
            Some(Rejects::DeadLetter(rejects)) => rejects(rejected).await,
            Some(Rejects::Unclaimed) => Ok(rejected
                .into_iter()
                .map(|(message, error)| (message, unclaimed(error)))
                .collect()),
            None => Ok(rejected),
        }
    }
}

#[async_trait]
impl MessagePublisher for CommandPublisher {
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        match self.handler.observe(std::slice::from_ref(&message)) {
            Some(Passthrough::Forward) => return self.inner.send(message).await,
            Some(Passthrough::Ack) => return Ok(Sent::Ack),
            None => {}
        }
        let inbound_correlation_id = message.get_correlation_id().map(str::to_owned);
        let original_id = message.message_id;
        let source = source_metadata(&message);
        let original =
            matches!(self.rejects, Some(Rejects::DeadLetter(_))).then(|| message.clone());
        match self.handler.handle(message).await {
            Ok(Handled::Publish(mut response_msg)) => {
                // For internal correlation, set the response message's ID to the original.
                response_msg.message_id = original_id;
                keep_source_metadata(&mut response_msg, source);
                // For end-to-end tracing, propagate or create a correlation_id.
                set_correlation_id(
                    &mut response_msg,
                    || inbound_correlation_id.as_deref(),
                    original_id,
                );
                self.inner.send(response_msg).await
            }
            Ok(Handled::Ack) => Ok(Sent::Ack),
            Err(HandlerError::NonRetryable(err)) => match original {
                Some(message) => {
                    let rejected = vec![(message, PublisherError::NonRetryable(err))];
                    let mut left = self.settle_rejects(rejected).await?;
                    left.pop().map_or(Ok(Sent::Ack), |(_, err)| Err(err))
                }
                None if self.rejects.is_some() => Err(unclaimed(HandlerError::NonRetryable(err))),
                None => Err(HandlerError::NonRetryable(err)),
            },
            Err(e) => Err(self.handler_failure(e)),
        }
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        match self.handler.observe(&messages) {
            Some(Passthrough::Forward) => return self.inner.send_batch(messages).await,
            Some(Passthrough::Ack) => return Ok(SentBatch::Ack),
            None => {}
        }
        let handler_results = self.handler.handle_many(messages.clone()).await;

        if handler_results.len() != messages.len() {
            let err = anyhow::anyhow!(
                "handler returned {} results for {} messages",
                handler_results.len(),
                messages.len()
            );
            if self.rejects.is_none() {
                return Err(PublisherError::NonRetryable(err));
            }
            let rejected = messages
                .into_iter()
                .map(|m| (m, PublisherError::NonRetryable(anyhow::anyhow!("{err:#}"))))
                .collect();
            return Ok(SentBatch::from_failures(
                self.settle_rejects(rejected).await?,
            ));
        }

        // Sort handler output into messages to publish vs. already failed/ack'd, then hand
        // the publishable ones to the inner `send_batch` in one call. Per-message `send()`
        // here silently defeats batching on any handler route (mq-bridge-app attaches one to
        // every consumer route), turning a batch_size of 1024 into 1024 publish round trips.
        let mut to_publish = Vec::with_capacity(messages.len());
        let mut failed: Vec<(CanonicalMessage, PublisherError)> = Vec::new();

        for (message, result) in messages.into_iter().zip(handler_results) {
            let original_id = message.message_id;
            let result = match self.aborted_for_others(&result) {
                true => self.handler.handle(message.clone()).await,
                false => result,
            };
            match result {
                Ok(Handled::Ack) => {}
                Ok(Handled::Publish(mut response_msg)) => {
                    response_msg.message_id = original_id;
                    keep_source_metadata(&mut response_msg, source_metadata(&message));
                    set_correlation_id(
                        &mut response_msg,
                        || message.get_correlation_id(),
                        original_id,
                    );
                    to_publish.push(response_msg);
                }
                Err(HandlerError::NonRetryable(err)) => {
                    failed.push((message, PublisherError::NonRetryable(err)));
                }
                Err(err) => failed.push((message, self.handler_failure(err))),
            }
        }

        // Once the handler failed or dead-lettered a message, a failed send must not take it along.
        let handler_failed = !failed.is_empty();
        if self.rejects.is_some() {
            let (rejected, kept): (Vec<_>, Vec<_>) = failed
                .into_iter()
                .partition(|(_, e)| matches!(e, PublisherError::NonRetryable(_)));
            failed = kept;
            if !rejected.is_empty() {
                // A failed settlement fails only the rejected messages, not the handled ones.
                let kept: Vec<_> = rejected.iter().map(|(m, _)| m.clone()).collect();
                match self.settle_rejects(rejected).await {
                    Ok(left) => failed.extend(left),
                    Err(err) => failed.extend(kept.into_iter().map(|m| (m, same_kind(&err)))),
                }
            }
        }

        if to_publish.is_empty() {
            return Ok(SentBatch::from_failures(failed));
        }

        let submitted = handler_failed.then(|| to_publish.clone());
        match self.inner.send_batch(to_publish).await {
            Ok(SentBatch::Ack) => Ok(SentBatch::from_failures(failed)),
            Ok(SentBatch::Partial {
                responses,
                failed: inner_failed,
            }) => {
                failed.extend(inner_failed);
                Ok(SentBatch::Partial { responses, failed })
            }
            // An outright batch send failure is a batch-level error, unless the handler
            // already settled some messages: then it fails only those that were sent.
            Err(err) => match submitted {
                Some(submitted) => {
                    failed.extend(submitted.into_iter().map(|m| (m, same_kind(&err))));
                    Ok(SentBatch::Partial {
                        responses: None,
                        failed,
                    })
                }
                None => Err(err),
            },
        }
    }

    crate::traits::forward_publisher_meta!(inner);

    fn takes_publish_turn(&self) -> bool {
        self.inner.takes_publish_turn()
    }

    fn answers_requests(&self) -> bool {
        self.inner.answers_requests() && !self.handler.prefers_batches()
    }

    /// The handler is asked only once the sink accepts: an `Accept` from it means blocks come.
    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        match self.inner.accepts_packed(format) {
            crate::traits::PackSupport::Accept => self.handler.accepts_packed(format),
            declined => declined,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One message's share of a whole batch's failure.
pub(crate) fn same_kind(err: &PublisherError) -> PublisherError {
    match err {
        PublisherError::Retryable(e) => err.reworded(format!("{e:#}")),
        PublisherError::NonRetryable(e) => PublisherError::NonRetryable(anyhow::anyhow!("{e:#}")),
        PublisherError::Connection(e) => {
            let error = PublisherError::Connection(anyhow::anyhow!("{e:#}"));
            match err.is_still_connected() {
                true => error.still_connected(),
                false => error,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::endpoints::memory::MemoryPublisher;

    #[test]
    fn correlation_id_fallback_matches_lower_hex() {
        for id in [
            0u128,
            1,
            0xab,
            u128::MAX,
            0x01a16e51_2935_7512_a34d_b1c599c4a610,
        ] {
            let mut msg = CanonicalMessage::new(Vec::new(), None);
            set_correlation_id(&mut msg, || None, id);
            assert_eq!(msg.get_correlation_id().unwrap(), format!("{id:032x}"));
        }
        let mut msg = CanonicalMessage::new(Vec::new(), None);
        set_correlation_id(&mut msg, || Some("inbound"), 7);
        assert_eq!(msg.get_correlation_id().unwrap(), "inbound");
        set_correlation_id(&mut msg, || None, 8);
        assert_eq!(msg.get_correlation_id().unwrap(), "inbound");
    }

    #[test]
    fn a_share_of_a_failure_keeps_its_kind_and_connection() {
        let connection = || PublisherError::Connection(anyhow::anyhow!("down"));
        let share = same_kind(&connection());
        assert!(share.is_connection_error() && !share.is_still_connected());
        let share = same_kind(&connection().still_connected());
        assert!(share.is_connection_error() && share.is_still_connected());
    }

    #[tokio::test]
    async fn test_command_handler_produces_response() {
        let memory_publisher = MemoryPublisher::new_local("test_command_out_resp", 10);
        let channel = memory_publisher.channel();

        let handler = |msg: CanonicalMessage| async move {
            let response_payload = format!("response_to_{}", String::from_utf8_lossy(&msg.payload));
            Ok(Handled::Publish(response_payload.into()))
        };

        let publisher = CommandPublisher::new(memory_publisher, handler);

        publisher.send("command1".into()).await.unwrap();

        let received = channel.drain_messages();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].payload, "response_to_command1".as_bytes());
    }

    struct Observer(Passthrough);

    #[async_trait]
    impl Handler for Observer {
        async fn handle(&self, _msg: CanonicalMessage) -> Result<Handled, HandlerError> {
            unreachable!("observe short-circuits handle")
        }
        fn observe(&self, _msgs: &[CanonicalMessage]) -> Option<Passthrough> {
            Some(self.0)
        }
    }

    #[tokio::test]
    async fn observe_forwards_or_acks_without_handle() {
        let forward_out = MemoryPublisher::new_local("test_command_observe_fwd", 10);
        let forward_channel = forward_out.channel();
        let forward = CommandPublisher::new(forward_out, Observer(Passthrough::Forward));
        let sent = forward
            .send_batch(vec!["a".into(), "b".into()])
            .await
            .unwrap();
        assert!(matches!(sent, SentBatch::Ack));
        forward.send("c".into()).await.unwrap();
        let received = forward_channel.drain_messages();
        assert_eq!(received.len(), 3);
        assert!(received.iter().all(|m| m.get_correlation_id().is_none()));

        let ack_out = MemoryPublisher::new_local("test_command_observe_ack", 10);
        let ack_channel = ack_out.channel();
        let ack = CommandPublisher::new(ack_out, Observer(Passthrough::Ack));
        assert!(matches!(
            ack.send_batch(vec!["a".into()]).await.unwrap(),
            SentBatch::Ack
        ));
        assert!(matches!(ack.send("b".into()).await.unwrap(), Sent::Ack));
        assert!(ack_channel.drain_messages().is_empty());
    }

    #[tokio::test]
    async fn test_command_handler_acks() {
        let memory_publisher = MemoryPublisher::new_local("test_command_out_ack", 10);
        let channel = memory_publisher.channel();

        let handler = |_msg: CanonicalMessage| async move { Ok(Handled::Ack) };

        let publisher = CommandPublisher::new(memory_publisher, handler);

        let result = publisher.send("command1".into()).await.unwrap();

        assert!(matches!(result, Sent::Ack));
        let received = channel.drain_messages();
        assert_eq!(received.len(), 0);
    }

    #[tokio::test]
    async fn test_command_handler_retryable_error() {
        let memory_publisher = MemoryPublisher::new_local("test_command_out_err", 10);

        let handler = |_msg: CanonicalMessage| async move {
            Err(HandlerError::Retryable(anyhow::anyhow!("db is down")))
        };

        let publisher = CommandPublisher::new(memory_publisher, handler);
        let result = publisher.send("command1".into()).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        // The HandlerError is converted into a PublisherError
        assert!(matches!(err, PublisherError::Retryable(_)));
    }

    #[tokio::test]
    async fn test_command_handler_integration_with_memory_consumer() {
        use crate::endpoints::memory::MemoryConsumer;
        use crate::traits::MessageConsumer;

        let mut consumer = MemoryConsumer::new_local("cmd_input", 10);
        let input_channel = consumer.channel();

        // Setup Output (MemoryPublisher wrapped by CommandPublisher)
        let memory_publisher = MemoryPublisher::new_local("cmd_output", 10);
        let output_channel = memory_publisher.channel();

        // Create Publisher Middleware with inline handler
        let publisher =
            CommandPublisher::new(memory_publisher, |msg: CanonicalMessage| async move {
                let payload = String::from_utf8_lossy(&msg.payload);
                let response = format!("processed_{}", payload);
                Ok(Handled::Publish(response.into()))
            });

        input_channel
            .send_message("test_data".into())
            .await
            .unwrap();

        // Simulate Bridge Loop (Consume -> Publish)
        let received = consumer.receive().await.unwrap();
        let result = publisher.send(received.message).await.unwrap();

        assert!(matches!(result, Sent::Ack));

        let output_msgs = output_channel.drain_messages();
        assert_eq!(output_msgs.len(), 1);
        assert_eq!(output_msgs[0].payload.to_vec(), b"processed_test_data");

        let _ = (received.commit)(crate::traits::MessageDisposition::Ack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_command_handler_with_route_config() {
        use crate::models::{Endpoint, Route};

        let success = Arc::new(AtomicBool::new(false));
        let success_clone = success.clone();

        let handler = move |mut msg: CanonicalMessage| {
            success_clone.store(true, Ordering::SeqCst);
            msg.set_payload_str(format!("modified {}", msg.get_payload_str()));
            async move { Ok(Handled::Publish(msg)) }
        };
        let route = Route::new(
            Endpoint::new_memory("route_in", 100),
            Endpoint::new_memory("route_out", 100),
        )
        .with_handler(handler);

        route.deploy("command_handler_test_route").await.unwrap();

        let input_channel = route.input.channel().unwrap();
        input_channel.send_message("hello".into()).await.unwrap();

        let mut verifier = route.connect_to_output("verifier").await.unwrap();
        let received = verifier.receive().await.unwrap();
        assert_eq!(received.message.get_payload_str(), "modified hello");
        assert!(success.load(Ordering::SeqCst));
        Route::stop("command_handler_test_route").await;
    }

    #[tokio::test]
    async fn test_command_handler_inner_publisher_failure() {
        use crate::traits::MessagePublisher;

        struct FailPublisher;
        #[async_trait]
        impl MessagePublisher for FailPublisher {
            async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
                Err(PublisherError::NonRetryable(anyhow::anyhow!("inner fail")))
            }
            async fn send_batch(
                &self,
                _msgs: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Ok(SentBatch::Ack)
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let handler = |msg: CanonicalMessage| async move { Ok(Handled::Publish(msg)) };
        let publisher = CommandPublisher::new(FailPublisher, handler);
        let result = publisher.send("test".into()).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("inner fail"));
    }

    /// A failed sink send fails only what was sent: a message the handler rejected keeps
    /// its own error, and one it dead-lettered is not sent along to be redelivered.
    #[tokio::test]
    async fn a_failed_send_fails_only_the_messages_sent() {
        struct DownSink;
        #[async_trait]
        impl MessagePublisher for DownSink {
            async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
                Err(PublisherError::Retryable(anyhow::anyhow!("sink down")))
            }
            async fn send_batch(
                &self,
                _msgs: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Err(PublisherError::Retryable(anyhow::anyhow!("sink down")))
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        let handler = |msg: CanonicalMessage| async move {
            match msg.get_payload_str().as_ref() {
                "b" => Err(HandlerError::NonRetryable(anyhow::anyhow!("rejected"))),
                _ => Ok(Handled::Publish(msg)),
            }
        };
        let batch = || {
            vec![
                CanonicalMessage::new(b"a".to_vec(), Some(1)),
                CanonicalMessage::new(b"b".to_vec(), Some(2)),
            ]
        };
        let failures = |sent: SentBatch| match sent {
            SentBatch::Partial { failed, .. } => failed
                .iter()
                .map(|(m, e)| (m.message_id, matches!(e, PublisherError::Retryable(_))))
                .collect::<Vec<_>>(),
            SentBatch::Ack => Vec::new(),
        };

        let plain = CommandPublisher::new(DownSink, handler);
        let sent = plain.send_batch(batch()).await.unwrap();
        let mut failed = failures(sent);
        failed.sort();
        assert_eq!(failed, [(1, true), (2, false)]);

        let dead = Arc::new(std::sync::Mutex::new(Vec::new()));
        let taken = Arc::clone(&dead);
        let rejects: HandlerRejects =
            Arc::new(move |rejected: Vec<(CanonicalMessage, PublisherError)>| {
                taken
                    .lock()
                    .unwrap()
                    .extend(rejected.into_iter().map(|(m, _)| m.message_id));
                Box::pin(async { Ok(Vec::new()) })
            });
        let with_dlq = CommandPublisher::new(DownSink, handler)
            .with_rejects(Some(Rejects::DeadLetter(rejects)));
        let sent = with_dlq.send_batch(batch()).await.unwrap();
        assert_eq!(failures(sent), [(1, true)]);
        assert_eq!(*dead.lock().unwrap(), [2]);
    }

    /// A dead-letter target that is down fails only the rejected messages; the others are sent.
    #[tokio::test]
    async fn a_failed_settlement_keeps_the_handled_messages() {
        let handler = |msg: CanonicalMessage| async move {
            match msg.get_payload_str().as_ref() {
                "b" => Err(HandlerError::NonRetryable(anyhow::anyhow!("rejected"))),
                _ => Ok(Handled::Publish(msg)),
            }
        };
        let rejects: HandlerRejects = Arc::new(|_| {
            Box::pin(async { Err(PublisherError::Connection(anyhow::anyhow!("dlq down"))) })
        });
        let out = MemoryPublisher::new_local("test_command_settle_fails", 10);
        let channel = out.channel();
        let publisher =
            CommandPublisher::new(out, handler).with_rejects(Some(Rejects::DeadLetter(rejects)));
        let batch = vec![
            CanonicalMessage::new(b"a".to_vec(), Some(1)),
            CanonicalMessage::new(b"b".to_vec(), Some(2)),
        ];
        let SentBatch::Partial { failed, .. } = publisher.send_batch(batch).await.unwrap() else {
            panic!("the rejection was not reported");
        };
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.message_id, 2);
        assert!(matches!(failed[0].1, PublisherError::Connection(_)));
        assert_eq!(channel.drain_messages().len(), 1);
    }

    /// With a dead-letter middleware that cannot take them, a handler's rejections come back
    /// marked, so the route drops them instead of nacking them for redelivery forever.
    #[tokio::test]
    async fn unclaimed_handler_rejections_are_marked() {
        let handler = |msg: CanonicalMessage| async move {
            match msg.get_payload_str().as_ref() {
                "b" => Err(HandlerError::NonRetryable(anyhow::anyhow!("rejected"))),
                _ => Ok(Handled::Publish(msg)),
            }
        };
        let out = MemoryPublisher::new_local("test_command_unclaimed", 10);
        let publisher = CommandPublisher::new(out, handler).with_rejects(Some(Rejects::Unclaimed));
        let batch = vec![
            CanonicalMessage::new(b"a".to_vec(), Some(1)),
            CanonicalMessage::new(b"b".to_vec(), Some(2)),
        ];
        let SentBatch::Partial { failed, .. } = publisher.send_batch(batch).await.unwrap() else {
            panic!("the rejection was not reported");
        };
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.message_id, 2);
        assert!(is_unclaimed(&failed[0].1));
        assert!(failed[0].1.to_string().contains("rejected"));

        let single = publisher.send("b".into()).await.unwrap_err();
        assert!(is_unclaimed(&single));
    }

    /// A handler that loses results fails each message as a rejection, so an output that
    /// dead-letters does not nack the batch for redelivery forever.
    #[tokio::test]
    async fn a_short_handler_result_is_rejected_per_message() {
        struct Short;
        #[async_trait]
        impl Handler for Short {
            async fn handle(&self, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
                Ok(Handled::Publish(msg))
            }

            async fn handle_many(
                &self,
                _: Vec<CanonicalMessage>,
            ) -> Vec<Result<Handled, HandlerError>> {
                Vec::new()
            }
        }
        let out = MemoryPublisher::new_local("test_command_short", 10);
        let publisher = CommandPublisher::new(out, Short).with_rejects(Some(Rejects::Unclaimed));
        let batch = vec![
            CanonicalMessage::new(b"a".to_vec(), Some(1)),
            CanonicalMessage::new(b"b".to_vec(), Some(2)),
        ];
        let SentBatch::Partial { failed, .. } = publisher.send_batch(batch).await.unwrap() else {
            panic!("the lost results were not reported");
        };
        assert_eq!(failed.len(), 2);
        assert!(failed.iter().all(|(_, e)| is_unclaimed(e)));
    }

    // A handler must not hide an output `parallel` marker, or the route serializes the chain.
    #[tokio::test]
    async fn test_command_handler_forwards_the_publish_turn() {
        use crate::traits::MessagePublisher;

        struct TurnTaker;
        #[async_trait]
        impl MessagePublisher for TurnTaker {
            async fn send_batch(
                &self,
                _msgs: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                Ok(SentBatch::Ack)
            }
            fn takes_publish_turn(&self) -> bool {
                true
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let handler = |msg: CanonicalMessage| async move { Ok(Handled::Publish(msg)) };
        assert!(CommandPublisher::new(TurnTaker, handler).takes_publish_turn());
    }

    #[tokio::test]
    async fn test_command_handler_preserves_message_id() {
        let memory_publisher = MemoryPublisher::new_local("test_cmd_id_preservation", 10);
        let channel = memory_publisher.channel();

        let handler = |_msg: CanonicalMessage| async move {
            let new_msg = CanonicalMessage::new(b"response".to_vec(), None);
            Ok(Handled::Publish(new_msg))
        };

        let publisher = CommandPublisher::new(memory_publisher, handler);
        let original_id = 987654321u128;
        publisher
            .send(CanonicalMessage::new(b"req".to_vec(), Some(original_id)))
            .await
            .unwrap();

        let received = channel.drain_messages();
        assert_eq!(received[0].message_id, original_id);
    }

    #[tokio::test]
    async fn a_new_response_keeps_the_source_position_of_its_record() {
        let memory_publisher = MemoryPublisher::new_local("test_cmd_source_position", 10);
        let channel = memory_publisher.channel();
        let handler = |msg: CanonicalMessage| async move {
            let mut response = CanonicalMessage::new(b"response".to_vec(), None);
            if msg.payload.as_ref() == b"own" {
                response.set_metadata("mqb.src.file_record", "99");
            }
            Ok(Handled::Publish(response))
        };
        let publisher = CommandPublisher::new(memory_publisher, handler);
        let record = |payload: &[u8], n: &str| {
            let mut m = CanonicalMessage::new(payload.to_vec(), None);
            m.set_metadata("mqb.src.file_path", "/in.csv");
            m.set_metadata("mqb.src.file_record", n);
            m
        };

        publisher.send(record(b"a", "1")).await.unwrap();
        publisher
            .send_batch(vec![record(b"b", "2"), record(b"own", "3")])
            .await
            .unwrap();

        let received = channel.drain_messages();
        let field = |i: usize, key: &str| received[i].get_metadata(key).map(str::to_owned);
        assert_eq!(field(0, "mqb.src.file_record").as_deref(), Some("1"));
        assert_eq!(field(1, "mqb.src.file_path").as_deref(), Some("/in.csv"));
        assert_eq!(field(1, "mqb.src.file_record").as_deref(), Some("2"));
        assert_eq!(field(2, "mqb.src.file_record").as_deref(), Some("99"));
        assert_eq!(field(2, "mqb.src.file_path"), None);
    }

    #[tokio::test]
    async fn test_command_handler_send_batch_uses_handler_handle_many() {
        struct BatchAwareHandler {
            single_calls: AtomicUsize,
            batch_calls: AtomicUsize,
        }

        #[async_trait]
        impl Handler for BatchAwareHandler {
            async fn handle(&self, _msg: CanonicalMessage) -> Result<Handled, HandlerError> {
                self.single_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Handled::Ack)
            }

            async fn handle_many(
                &self,
                msgs: Vec<CanonicalMessage>,
            ) -> Vec<Result<Handled, HandlerError>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                msgs.into_iter()
                    .map(|mut msg| {
                        msg.set_payload_str(format!("batched {}", msg.get_payload_str()));
                        Ok(Handled::Publish(msg))
                    })
                    .collect()
            }
        }

        let memory_publisher = MemoryPublisher::new_local("test_cmd_batch_many", 10);
        let channel = memory_publisher.channel();
        let handler = Arc::new(BatchAwareHandler {
            single_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
        });
        let publisher = CommandPublisher::new(memory_publisher, handler.clone());

        let result = publisher
            .send_batch(vec!["one".into(), "two".into(), "three".into()])
            .await
            .unwrap();

        assert!(matches!(result, SentBatch::Ack));
        assert_eq!(handler.single_calls.load(Ordering::SeqCst), 0);
        assert_eq!(handler.batch_calls.load(Ordering::SeqCst), 1);

        let received = channel.drain_messages();
        assert_eq!(received.len(), 3);
        assert_eq!(received[0].get_payload_str(), "batched one");
        assert_eq!(received[1].get_payload_str(), "batched two");
        assert_eq!(received[2].get_payload_str(), "batched three");
    }

    #[tokio::test]
    async fn test_command_handler_send_batch_non_retryable_handler_error_continues() {
        struct PartiallyFailingHandler;

        #[async_trait]
        impl Handler for PartiallyFailingHandler {
            async fn handle(&self, _msg: CanonicalMessage) -> Result<Handled, HandlerError> {
                unreachable!("send_batch should use handle_many")
            }

            async fn handle_many(
                &self,
                msgs: Vec<CanonicalMessage>,
            ) -> Vec<Result<Handled, HandlerError>> {
                msgs.into_iter()
                    .map(|msg| {
                        if msg.get_payload_str() == "two" {
                            Err(HandlerError::NonRetryable(anyhow::anyhow!("bad message")))
                        } else {
                            Ok(Handled::Publish(msg))
                        }
                    })
                    .collect()
            }
        }

        let memory_publisher = MemoryPublisher::new_local("test_cmd_batch_non_retryable", 10);
        let channel = memory_publisher.channel();
        let publisher = CommandPublisher::new(memory_publisher, PartiallyFailingHandler);

        let result = publisher
            .send_batch(vec!["one".into(), "two".into(), "three".into()])
            .await
            .unwrap();

        match result {
            SentBatch::Partial { responses, failed } => {
                assert!(responses.is_none());
                assert_eq!(failed.len(), 1);
                assert_eq!(failed[0].0.get_payload_str(), "two");
                assert!(matches!(failed[0].1, PublisherError::NonRetryable(_)));
            }
            other => panic!("expected partial failure, got {other:?}"),
        }

        let received = channel.drain_messages();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].get_payload_str(), "one");
        assert_eq!(received[1].get_payload_str(), "three");
    }

    #[tokio::test]
    async fn test_command_handler_send_batch_batches_inner_publish_and_reports_per_message_failures()
     {
        struct PublishAllHandler;

        #[async_trait]
        impl Handler for PublishAllHandler {
            async fn handle(&self, _msg: CanonicalMessage) -> Result<Handled, HandlerError> {
                unreachable!("send_batch should use handle_many")
            }

            async fn handle_many(
                &self,
                msgs: Vec<CanonicalMessage>,
            ) -> Vec<Result<Handled, HandlerError>> {
                msgs.into_iter()
                    .map(|msg| Ok(Handled::Publish(msg)))
                    .collect()
            }
        }

        // Publish via a single inner `send_batch`, not per-message `send()`, which
        // silently defeats batching on any handler route.
        struct RetryableSecondMessagePublisher {
            batch_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl MessagePublisher for RetryableSecondMessagePublisher {
            async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
                unreachable!("command batch publishing should use a single inner send_batch call")
            }

            async fn send_batch(
                &self,
                msgs: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                let failed = msgs
                    .into_iter()
                    .filter(|msg| msg.get_payload_str() == "two")
                    .map(|msg| {
                        (
                            msg,
                            PublisherError::Retryable(anyhow::anyhow!("temporary failure")),
                        )
                    })
                    .collect();
                Ok(SentBatch::Partial {
                    responses: None,
                    failed,
                })
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let batch_calls = Arc::new(AtomicUsize::new(0));
        let publisher = CommandPublisher::new(
            RetryableSecondMessagePublisher {
                batch_calls: batch_calls.clone(),
            },
            PublishAllHandler,
        );

        let result = publisher
            .send_batch(vec!["one".into(), "two".into(), "three".into()])
            .await
            .unwrap();

        assert_eq!(
            batch_calls.load(Ordering::SeqCst),
            1,
            "the whole batch should be sent in a single inner send_batch call"
        );
        match result {
            SentBatch::Partial { responses, failed } => {
                assert!(responses.is_none());
                assert_eq!(failed.len(), 1);
                assert_eq!(failed[0].0.get_payload_str(), "two");
                assert!(matches!(failed[0].1, PublisherError::Retryable(_)));
            }
            other => panic!("expected partial failure, got {other:?}"),
        }
    }
}
