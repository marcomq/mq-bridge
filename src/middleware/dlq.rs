//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::endpoints::create_publisher_from_route;
use crate::models::DeadLetterQueueMiddleware;
use crate::traits::{BoxFuture, MessagePublisher, PublisherError, Sent, SentBatch};
use async_trait::async_trait;
use std::any::Any;
use std::sync::Arc;
use tracing::{debug, error, info};

/// Metadata key holding why a message was dead-lettered.
pub const DLQ_ERROR_KEY: &str = "mq_bridge.dlq.error";
/// Metadata key holding the route that dead-lettered the message.
pub const DLQ_ROUTE_KEY: &str = "mq_bridge.dlq.route";
/// Metadata key holding when the message was dead-lettered, as Unix epoch milliseconds.
pub const DLQ_TIMESTAMP_KEY: &str = "mq_bridge.dlq.timestamp_ms";

pub struct DlqPublisher {
    inner: Box<dyn MessagePublisher>,
    dlq_publisher: Arc<dyn MessagePublisher>,
    route_name: String,
}

/// Stamp the cause onto a message on its way to the DLQ. Without it a dead-lettered
/// record is indistinguishable from a good one and carries no clue why it failed.
fn tag_dlq_failure(message: &mut CanonicalMessage, error: &str, route_name: &str) {
    tag_dlq_failure_at(message, error, route_name, &now_ms());
}

/// One batch is one dead-lettering event, so every message in it must carry the same
/// timestamp — taking `now()` per message would spread them across the loop.
fn tag_dlq_failure_at(message: &mut CanonicalMessage, error: &str, route_name: &str, now_ms: &str) {
    message.set_metadata(DLQ_ERROR_KEY, error);
    message.set_metadata(DLQ_ROUTE_KEY, route_name);
    message.set_metadata(DLQ_TIMESTAMP_KEY, now_ms);
}

/// A message the DLQ did not take goes back untagged, as a `retry` may still deliver it.
fn untag(mut failed: Vec<(CanonicalMessage, PublisherError)>) -> Vec<(CanonicalMessage, PublisherError)> {
    for (message, _) in &mut failed {
        for key in [DLQ_ERROR_KEY, DLQ_ROUTE_KEY, DLQ_TIMESTAMP_KEY] {
            message.remove_metadata(key);
        }
    }
    failed
}

fn now_ms() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

impl DlqPublisher {
    pub async fn new(
        inner: Box<dyn MessagePublisher>,
        config: &DeadLetterQueueMiddleware,
        route_name: &str,
    ) -> anyhow::Result<Self> {
        let shown = crate::route::route_display_name(route_name);
        info!("DLQ Middleware enabled for route '{}'", shown);
        // Box::pin is used here to break the recursive async type definition.
        // create_publisher -> apply_middlewares -> DlqPublisher::new -> create_publisher
        let dlq_publisher =
            Box::pin(create_publisher_from_route(route_name, &config.endpoint)).await?;
        Ok(Self {
            inner,
            dlq_publisher,
            route_name: shown,
        })
    }
}

impl DlqPublisher {
    /// Dead-letters what a handler rejects into this middleware's own target, so the
    /// destination is opened, connected and closed once.
    pub(crate) fn handler_rejects(&self) -> crate::command_handler::HandlerRejects {
        let target = Arc::clone(&self.dlq_publisher);
        let route_name = self.route_name.clone();
        Arc::new(move |rejected: Vec<(CanonicalMessage, PublisherError)>| {
            let target = Arc::clone(&target);
            let route_name = route_name.clone();
            Box::pin(async move { dead_letter(target.as_ref(), &route_name, rejected).await })
        })
    }
}

/// Whether a failure goes to the DLQ: a refusal, or one the `retry` middleware gave up on.
/// Anything else, a lost connection included, stays with the route for redelivery.
fn is_final(error: &PublisherError) -> bool {
    match error {
        PublisherError::NonRetryable(_) => true,
        PublisherError::Retryable(err) => err.to_string().contains("Retries exhausted"),
        PublisherError::Connection(_) => false,
    }
}

/// Sends each message with its own error to the DLQ; returns those it could not take.
async fn dead_letter(
    target: &dyn MessagePublisher,
    route_name: &str,
    rejected: Vec<(CanonicalMessage, PublisherError)>,
) -> Result<Vec<(CanonicalMessage, PublisherError)>, PublisherError> {
    error!(
        "{} messages rejected by the handler. Sending to DLQ.",
        rejected.len()
    );
    let now = now_ms();
    let tagged: Vec<CanonicalMessage> = rejected
        .iter()
        .map(|(msg, err)| {
            let mut msg = msg.clone();
            tag_dlq_failure_at(&mut msg, &err.to_string(), route_name, &now);
            msg
        })
        .collect();
    let count = tagged.len();
    match target.send_batch(tagged).await {
        Ok(SentBatch::Ack) => {
            super::note_dead_lettered(count);
            Ok(Vec::new())
        }
        Ok(SentBatch::Partial { failed, .. }) => {
            super::note_dead_lettered(count.saturating_sub(failed.len()));
            Ok(untag(failed))
        }
        Err(dlq_error @ PublisherError::Connection(_)) => Err(dlq_error),
        Err(dlq_error) => Ok(rejected
            .into_iter()
            .map(|(msg, err)| {
                let failed = anyhow::anyhow!(
                    "Handler rejected the message: '{err}'. DLQ send also failed: {dlq_error}"
                );
                (msg, PublisherError::NonRetryable(failed))
            })
            .collect()),
    }
}

#[async_trait]
impl MessagePublisher for DlqPublisher {
    fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        let inner_hook = self.inner.on_connect_hook();
        let dlq_hook = self.dlq_publisher.on_connect_hook();
        if inner_hook.is_none() && dlq_hook.is_none() {
            return None;
        }

        Some(Box::pin(async move {
            if let Some(hook) = inner_hook {
                hook.await?;
            }
            if let Some(hook) = dlq_hook {
                hook.await?;
            }
            Ok(())
        }))
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        let inner_hook = self.inner.on_disconnect_hook();
        let dlq_hook = self.dlq_publisher.on_disconnect_hook();
        if inner_hook.is_none() && dlq_hook.is_none() {
            return None;
        }

        Some(Box::pin(async move {
            let mut first_error = None;
            if let Some(hook) = inner_hook {
                if let Err(err) = hook.await {
                    first_error = Some(err);
                }
            }
            if let Some(hook) = dlq_hook {
                if let Err(err) = hook.await {
                    first_error.get_or_insert(err);
                }
            }
            match first_error {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }))
    }

    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        match self.inner.send(message.clone()).await {
            Ok(response) => Ok(response),
            Err(e) => {
                if !is_final(&e) {
                    return Err(e);
                }

                let error_msg = e.to_string();
                error!(
                    "Message send failed permanently, sending to DLQ: {}",
                    error_msg
                );
                let mut message = message;
                tag_dlq_failure(&mut message, &error_msg, &self.route_name);
                match self.dlq_publisher.send(message).await {
                    Ok(_) => {
                        super::note_dead_lettered(1);
                        Ok(Sent::Ack)
                    }
                    Err(dlq_error) => {
                        // If the DLQ itself has a connection error, we must propagate it to trigger a route restart.
                        // Otherwise, the message would be lost.
                        if let PublisherError::Connection(_) = &dlq_error {
                            return Err(dlq_error);
                        }
                        Err(PublisherError::NonRetryable(anyhow::anyhow!(
                            "Primary send failed: '{}'. DLQ send also failed: {}",
                            error_msg,
                            dlq_error
                        )))
                    }
                }
            }
        }
    }

    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        match self.inner.send_batch(messages.clone()).await {
            Ok(SentBatch::Ack) => Ok(SentBatch::Ack),
            Ok(SentBatch::Partial { responses, failed }) => {
                if failed.is_empty() {
                    return Ok(SentBatch::Partial { responses, failed });
                }

                let (rejected, mut final_failed): (Vec<_>, Vec<_>) =
                    failed.into_iter().partition(|(_, e)| is_final(e));

                if rejected.is_empty() {
                    return Ok(SentBatch::Partial {
                        responses,
                        failed: final_failed,
                    });
                }

                error!(
                    "{} messages failed with non-retryable errors. Sending to DLQ.",
                    rejected.len()
                );

                // Each message keeps its own failure, not a shared summary.
                let now = now_ms();
                let messages_to_dlq: Vec<CanonicalMessage> = rejected
                    .iter()
                    .map(|(msg, err)| {
                        let mut msg = msg.clone();
                        tag_dlq_failure_at(&mut msg, &err.to_string(), &self.route_name, &now);
                        msg
                    })
                    .collect();

                let dlq_len = messages_to_dlq.len();
                match self.dlq_publisher.send_batch(messages_to_dlq).await {
                    Ok(SentBatch::Ack) => {
                        super::note_dead_lettered(dlq_len);
                        Ok(SentBatch::Partial {
                            responses,
                            failed: final_failed,
                        })
                    }
                    Ok(SentBatch::Partial {
                        failed: dlq_failed, ..
                    }) => {
                        super::note_dead_lettered(dlq_len.saturating_sub(dlq_failed.len()));
                        error!(
                            "DLQ bulk send partially failed. {} messages could not be sent to DLQ.",
                            dlq_failed.len()
                        );
                        final_failed.extend(untag(dlq_failed));
                        Ok(SentBatch::Partial {
                            responses,
                            failed: final_failed,
                        })
                    }
                    Err(dlq_error) => {
                        // If the DLQ itself has a connection error, propagate it to restart the route.
                        if let PublisherError::Connection(_) = &dlq_error {
                            return Err(dlq_error);
                        }
                        error!(
                            "DLQ send failed: {}. Propagating original errors.",
                            dlq_error
                        );
                        // Only these are redelivered; the rest of the batch arrived.
                        final_failed.extend(rejected.into_iter().map(|(msg, err)| {
                            let error = anyhow::anyhow!(
                                "Primary send failed: '{err}'. DLQ send also failed: {dlq_error}"
                            );
                            (msg, PublisherError::Retryable(error))
                        }));
                        Ok(SentBatch::Partial {
                            responses,
                            failed: final_failed,
                        })
                    }
                }
            }
            Err(e) => {
                if !is_final(&e) {
                    return Err(e);
                }

                let error_msg = e.to_string();
                error!(
                    "Batch send failed permanently ({} messages). Attempting to send all to DLQ. Error: {}",
                    messages.len(),
                    error_msg
                );

                // We attempt to send the original batch to the DLQ.
                let mut messages = messages;
                let now = now_ms();
                for msg in &mut messages {
                    tag_dlq_failure_at(msg, &error_msg, &self.route_name, &now);
                }
                let dlq_len = messages.len();
                match self.dlq_publisher.send_batch(messages).await {
                    Ok(SentBatch::Ack) => {
                        super::note_dead_lettered(dlq_len);
                        debug!("Batch successfully sent to DLQ after complete primary failure.");
                        Ok(SentBatch::Ack)
                    }
                    Ok(SentBatch::Partial {
                        failed: dlq_failed, ..
                    }) => {
                        super::note_dead_lettered(dlq_len.saturating_sub(dlq_failed.len()));
                        error!(
                            "DLQ bulk send partially failed. {} messages could not be sent to DLQ.",
                            dlq_failed.len()
                        );
                        Ok(SentBatch::Partial {
                            responses: None,
                            failed: untag(dlq_failed),
                        })
                    }
                    Err(dlq_error) => {
                        // If the DLQ itself has a connection error, propagate it to restart the route.
                        if let PublisherError::Connection(_) = &dlq_error {
                            return Err(dlq_error);
                        }
                        error!(
                            "DLQ send failed: {}. Propagating original error.",
                            dlq_error
                        );
                        // The original error `e` is what caused the DLQ attempt. We wrap it to indicate the DLQ also failed.
                        Err(PublisherError::NonRetryable(anyhow::anyhow!(
                            "Primary send failed: '{}'. DLQ send also failed: {}",
                            e,
                            dlq_error
                        )))
                    }
                }
            }
        }
    }

    /// Deliberately follows `inner` only, not the DLQ. An order-sensitive DLQ behind an
    /// unordered sink would sequence *every* batch — paying the primary sink's whole
    /// concurrency factor — to order a sparse, failure-only side channel. When the gate
    /// is on, the DLQ send is inside this `send_batch` and is sequenced with it anyway.
    fn requires_ordered_publish(&self) -> bool {
        self.inner.requires_ordered_publish()
    }

    /// Dead-lettered messages are committed too, so a buffering DLQ defers commits as well.
    fn deferred_commit_interval(&self) -> Option<std::time::Duration> {
        [
            self.inner.deferred_commit_interval(),
            self.dlq_publisher.deferred_commit_interval(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.inner.flush().await?;
        self.dlq_publisher.flush().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use crate::middleware::retry::RetryPublisher;
    use crate::models::RetryMiddleware;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct MockNonRetryablePublisher {
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl MessagePublisher for MockNonRetryablePublisher {
        async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
            *self.calls.lock().unwrap() += 1;
            Err(PublisherError::NonRetryable(anyhow::anyhow!(
                "Always fails non-retryable"
            )))
        }
        async fn send_batch(
            &self,
            _messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            Ok(SentBatch::Ack)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Clone)]
    struct MockFailingPublisher {
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl MessagePublisher for MockFailingPublisher {
        async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
            *self.calls.lock().unwrap() += 1;
            Err(PublisherError::Retryable(anyhow::anyhow!("Always fails")))
        }

        async fn send_batch(
            &self,
            _messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Clone)]
    struct MockSuccessPublisher {
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl MessagePublisher for MockSuccessPublisher {
        async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            Ok(Sent::Ack)
        }

        async fn send_batch(
            &self,
            _messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let mut calls = self.calls.lock().unwrap();
            *calls += _messages.len();
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct HookPublisher {
        name: &'static str,
        fail: bool,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl HookPublisher {
        fn record(&self, hook: &'static str) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async move {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("{}:{hook}", self.name));
                if self.fail {
                    anyhow::bail!("{} {hook} failed", self.name);
                }
                Ok(())
            })
        }
    }

    #[async_trait]
    impl MessagePublisher for HookPublisher {
        fn on_connect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
            Some(self.record("connect"))
        }
        fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
            Some(self.record("disconnect"))
        }
        async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            Ok(SentBatch::Ack)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn hooked_dlq(inner_fails: bool, dlq_fails: bool) -> (DlqPublisher, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let publisher = DlqPublisher {
            inner: Box::new(HookPublisher {
                name: "inner",
                fail: inner_fails,
                log: log.clone(),
            }),
            dlq_publisher: Arc::new(HookPublisher {
                name: "dlq",
                fail: dlq_fails,
                log: log.clone(),
            }),
            route_name: "hooks".to_string(),
        };
        (publisher, log)
    }

    #[tokio::test]
    async fn connect_runs_the_inner_hook_then_the_dlq_hook() {
        let (publisher, log) = hooked_dlq(false, false);

        publisher.on_connect_hook().unwrap().await.unwrap();

        assert_eq!(*log.lock().unwrap(), ["inner:connect", "dlq:connect"]);
    }

    #[tokio::test]
    async fn a_failed_dlq_connect_fails_the_connect() {
        let (publisher, _log) = hooked_dlq(false, true);

        let error = publisher.on_connect_hook().unwrap().await.unwrap_err();

        assert!(error.to_string().contains("dlq connect failed"), "{error}");
    }

    /// A failing inner disconnect must not leave the DLQ endpoint connected.
    #[tokio::test]
    async fn disconnect_runs_both_hooks_and_reports_the_first_error() {
        let (publisher, log) = hooked_dlq(true, true);

        let error = publisher.on_disconnect_hook().unwrap().await.unwrap_err();

        assert_eq!(*log.lock().unwrap(), ["inner:disconnect", "dlq:disconnect"]);
        assert!(
            error.to_string().contains("inner disconnect failed"),
            "{error}"
        );
    }

    /// The DLQ endpoint has no hook here; the inner one must still run.
    #[tokio::test]
    async fn a_hook_on_one_side_only_still_runs() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let publisher = DlqPublisher {
            inner: Box::new(HookPublisher {
                name: "inner",
                fail: false,
                log: log.clone(),
            }),
            dlq_publisher: Arc::new(crate::endpoints::structural::null::NullPublisher),
            route_name: "hooks".to_string(),
        };

        publisher.on_connect_hook().unwrap().await.unwrap();
        publisher.on_disconnect_hook().unwrap().await.unwrap();

        assert_eq!(*log.lock().unwrap(), ["inner:connect", "inner:disconnect"]);
        assert!(!publisher.requires_ordered_publish());
    }

    #[tokio::test]
    async fn test_retry_before_dlq() {
        let target_calls = Arc::new(Mutex::new(0));
        let failing_target = MockFailingPublisher {
            calls: target_calls.clone(),
        };

        // Retry wrapper: max_attempts 4 means it tries 4 times total
        let retry_config = RetryMiddleware {
            max_attempts: 4,
            initial_interval_ms: 1,
            max_interval_ms: 10,
            multiplier: 1.0,
        };
        let retry_publisher = RetryPublisher::new(Box::new(failing_target), retry_config);

        let dlq_calls = Arc::new(Mutex::new(0));
        let dlq_target = MockSuccessPublisher {
            calls: dlq_calls.clone(),
        };

        // DLQ wrapper: wraps the retry publisher
        let dlq_middleware = DlqPublisher {
            inner: Box::new(retry_publisher),
            dlq_publisher: Arc::new(dlq_target),
            route_name: "test-route".to_string(),
        };

        let msg = CanonicalMessage::new(b"test".to_vec(), None);

        // Execute
        let result = dlq_middleware.send(msg).await;

        // Assertions
        assert!(result.is_ok(), "DLQ should handle the failure");
        assert_eq!(
            *target_calls.lock().unwrap(),
            4,
            "Target should be called 4 times (max_attempts)"
        );
        assert_eq!(
            *dlq_calls.lock().unwrap(),
            1,
            "DLQ should be called exactly once after retries fail"
        );
    }

    #[tokio::test]
    async fn test_dlq_integration_with_memory() {
        use crate::endpoints::memory::MemoryPublisher;

        let dlq_topic = "dlq_topic";
        let dlq_publisher = MemoryPublisher::new_local(dlq_topic, 10);
        let dlq_channel = dlq_publisher.channel();

        let target_calls = Arc::new(Mutex::new(0));
        let failing_target = MockFailingPublisher {
            calls: target_calls.clone(),
        };

        let retry_config = RetryMiddleware {
            max_attempts: 3,
            initial_interval_ms: 1,
            max_interval_ms: 10,
            multiplier: 1.0,
        };
        let retry_publisher = RetryPublisher::new(Box::new(failing_target), retry_config);

        let dlq_middleware = DlqPublisher {
            inner: Box::new(retry_publisher),
            dlq_publisher: Arc::new(dlq_publisher),
            route_name: "test-route".to_string(),
        };

        let msg_payload = b"failed_message";
        let msg = CanonicalMessage::new(msg_payload.to_vec(), None);

        let result = dlq_middleware.send(msg).await;

        assert!(result.is_ok(), "Send should succeed (handled by DLQ)");

        // Check retries happened
        assert_eq!(*target_calls.lock().unwrap(), 3); // max_attempts

        // Check message is in DLQ memory channel
        let dlq_msgs = dlq_channel.drain_messages();
        assert_eq!(dlq_msgs.len(), 1);
        assert_eq!(dlq_msgs[0].payload, msg_payload.as_slice());

        // A dead-lettered record must say why it was dead-lettered.
        let meta = &dlq_msgs[0].metadata;
        assert!(
            meta.get(DLQ_ERROR_KEY)
                .is_some_and(|e| e.contains("Always fails")),
            "DLQ record must carry the failure reason, got {meta:?}"
        );
        assert_eq!(meta.get(DLQ_ROUTE_KEY), Some("test-route"));
        assert!(
            meta.get(DLQ_TIMESTAMP_KEY)
                .is_some_and(|t| t.parse::<u64>().is_ok_and(|ms| ms > 0)),
            "DLQ record must carry an epoch-ms timestamp, got {meta:?}"
        );
    }

    #[derive(Clone)]
    struct MockFailingBatchPublisher {
        calls: Arc<Mutex<usize>>,
        fail_on_call: usize,
        partial_fail: bool,
    }

    #[async_trait]
    impl MessagePublisher for MockFailingBatchPublisher {
        async fn send(&self, _msg: CanonicalMessage) -> Result<Sent, PublisherError> {
            unimplemented!()
        }

        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            if *calls == self.fail_on_call {
                if self.partial_fail {
                    // Fail one message in the batch
                    let (head, _) = messages.split_at(1);
                    return Ok(SentBatch::Partial {
                        responses: None,
                        failed: vec![(
                            head[0].clone(),
                            PublisherError::NonRetryable(anyhow::anyhow!("Partial batch fail")),
                        )],
                    });
                } else {
                    // Fail the whole batch
                    return Err(PublisherError::NonRetryable(anyhow::anyhow!(
                        "Batch send failed"
                    )));
                }
            }
            // Succeed
            Ok(SentBatch::Ack)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn test_dlq_send_batch_full_failure() {
        let target_calls = Arc::new(Mutex::new(0));
        // This publisher will fail the first time send_batch is called
        let failing_target = MockFailingBatchPublisher {
            calls: target_calls.clone(),
            fail_on_call: 1,
            partial_fail: false,
        };

        let dlq_calls = Arc::new(Mutex::new(0));
        let dlq_target = MockSuccessPublisher {
            calls: dlq_calls.clone(),
        };

        let dlq_middleware = DlqPublisher {
            inner: Box::new(failing_target),
            dlq_publisher: Arc::new(dlq_target),
            route_name: "test-route".to_string(),
        };

        let messages = vec![CanonicalMessage::from("1"), CanonicalMessage::from("2")];

        // Execute
        let result = dlq_middleware.send_batch(messages).await;

        // Assertions
        assert!(result.is_ok(), "DLQ should handle the batch failure");
        assert_eq!(
            *target_calls.lock().unwrap(),
            1,
            "Target should be called once"
        );
        // The successful DLQ publisher's `send` will be called for each message in the failed batch
        assert_eq!(
            *dlq_calls.lock().unwrap(),
            2,
            "DLQ should be called for each message in the failed batch"
        );
    }

    /// One batch is one dead-lettering event: every message must carry the same
    /// `timestamp_ms`, not one clock read per message.
    #[tokio::test]
    async fn batch_dlq_records_share_one_timestamp() {
        struct CapturingPublisher {
            seen: Arc<Mutex<Vec<CanonicalMessage>>>,
        }

        #[async_trait]
        impl MessagePublisher for CapturingPublisher {
            async fn send(&self, msg: CanonicalMessage) -> Result<Sent, PublisherError> {
                self.seen.lock().unwrap().push(msg);
                Ok(Sent::Ack)
            }

            async fn send_batch(
                &self,
                messages: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                self.seen.lock().unwrap().extend(messages);
                Ok(SentBatch::Ack)
            }

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let dlq_middleware = DlqPublisher {
            inner: Box::new(MockFailingBatchPublisher {
                calls: Arc::new(Mutex::new(0)),
                fail_on_call: 1,
                partial_fail: false,
            }),
            dlq_publisher: Arc::new(CapturingPublisher { seen: seen.clone() }),
            route_name: "test-route".to_string(),
        };

        dlq_middleware
            .send_batch(vec![
                CanonicalMessage::from("1"),
                CanonicalMessage::from("2"),
                CanonicalMessage::from("3"),
            ])
            .await
            .unwrap();

        let stamps: Vec<Option<String>> = {
            let seen = seen.lock().unwrap();
            seen.iter()
                .map(|m| m.get_metadata(DLQ_TIMESTAMP_KEY).map(str::to_owned))
                .collect()
        };
        assert_eq!(stamps.len(), 3, "every message must reach the DLQ");
        assert!(
            stamps.iter().all(Option::is_some),
            "every DLQ record must be stamped, got {stamps:?}"
        );
        assert!(
            stamps.iter().all(|s| *s == stamps[0]),
            "one batch is one event, but got {stamps:?}"
        );
    }

    #[tokio::test]
    async fn test_dlq_send_batch_partial_failure() {
        let target_calls = Arc::new(Mutex::new(0));
        let failing_target = MockFailingBatchPublisher {
            calls: target_calls.clone(),
            fail_on_call: 1,
            partial_fail: true,
        };

        let dlq_calls = Arc::new(Mutex::new(0));
        let dlq_target = MockSuccessPublisher {
            calls: dlq_calls.clone(),
        };

        let dlq_middleware = DlqPublisher {
            inner: Box::new(failing_target),
            dlq_publisher: Arc::new(dlq_target),
            route_name: "test-route".to_string(),
        };

        let messages = vec![CanonicalMessage::from("1"), CanonicalMessage::from("2")];
        let result = dlq_middleware.send_batch(messages).await;

        assert!(result.is_ok());
        if let Ok(SentBatch::Partial { failed, .. }) = result {
            assert!(
                failed.is_empty(),
                "DLQ should have handled the failed message"
            );
        } else {
            panic!("Expected partial success");
        }

        assert_eq!(*target_calls.lock().unwrap(), 1);
        // Only the one failed message should go to DLQ
        assert_eq!(*dlq_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_failed_dlq_send_fails_only_the_rejected_messages() {
        let failing = |partial_fail| MockFailingBatchPublisher {
            calls: Arc::default(),
            fail_on_call: 1,
            partial_fail,
        };
        let publisher = DlqPublisher {
            inner: Box::new(failing(true)),
            dlq_publisher: Arc::new(failing(false)),
            route_name: "test-route".to_string(),
        };
        let messages = vec![CanonicalMessage::from("1"), CanonicalMessage::from("2")];
        let rejected = messages[0].message_id;
        let Ok(SentBatch::Partial { failed, .. }) = publisher.send_batch(messages).await else {
            panic!("the delivered message must not be reported as failed");
        };
        let [(message, error)] = failed.as_slice() else {
            panic!("expected one failure, got {}", failed.len());
        };
        assert_eq!(message.message_id, rejected);
        assert!(!message.has_metadata(DLQ_ERROR_KEY));
        assert!(matches!(error, PublisherError::Retryable(_)));
        let error = error.to_string();
        assert!(error.contains("Partial batch fail") && error.contains("Batch send failed"));
    }

    #[tokio::test]
    async fn a_message_the_dlq_did_not_take_comes_back_untagged() {
        struct Rejecting(PublisherErrorKind);
        type PublisherErrorKind = fn(anyhow::Error) -> PublisherError;

        #[async_trait]
        impl MessagePublisher for Rejecting {
            async fn send_batch(
                &self,
                messages: Vec<CanonicalMessage>,
            ) -> Result<SentBatch, PublisherError> {
                let failed = messages
                    .into_iter()
                    .map(|message| (message, (self.0)(anyhow::anyhow!("no"))))
                    .collect();
                Ok(SentBatch::from_failures(failed))
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let publisher = DlqPublisher {
            inner: Box::new(Rejecting(PublisherError::NonRetryable)),
            dlq_publisher: Arc::new(Rejecting(PublisherError::Retryable)),
            route_name: "test-route".to_string(),
        };
        let message = CanonicalMessage::from("1");
        let Ok(SentBatch::Partial { failed, .. }) =
            publisher.send_batch(vec![message.clone()]).await
        else {
            panic!("the message arrived nowhere");
        };
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.metadata, message.metadata);
    }

    #[tokio::test]
    async fn test_dlq_failure_propagates_error() {
        let failing_target = MockNonRetryablePublisher {
            calls: Arc::new(Mutex::new(0)),
        };
        let failing_dlq = MockFailingPublisher {
            calls: Arc::new(Mutex::new(0)),
        };
        let dlq_middleware = DlqPublisher {
            inner: Box::new(failing_target.clone()),
            dlq_publisher: Arc::new(failing_dlq),
            route_name: "test-route".to_string(),
        };
        let result = dlq_middleware.send("test".into()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, PublisherError::NonRetryable(_)));
        assert!(err.to_string().contains("DLQ send also failed"));
        assert_eq!(*failing_target.calls.lock().unwrap(), 1);
    }
}
