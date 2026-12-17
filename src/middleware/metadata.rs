//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::canonical_message::is_source_metadata_key;
use crate::command_handler::same_kind;
use crate::models::{MetadataMiddleware, decode_sensitive_map_key};
use crate::support::interpolation::CompiledTemplate;
use crate::traits::{
    ConsumerError, MessageConsumer, MessageDisposition, MessagePublisher, PackSupport,
    PublisherError, Received, ReceivedBatch, Sent, SentBatch,
};
use anyhow::{Context, bail};
use async_trait::async_trait;
use bytes::Bytes;
use std::any::Any;
use std::collections::{BTreeMap, VecDeque};

/// The compiled `set` and `remove` of a `metadata` middleware.
struct Edits {
    set: Vec<(String, CompiledTemplate)>,
    remove: Vec<String>,
}

/// What a message carried under the edited keys before the edit, to put it back on failure.
struct Undo {
    message_id: u128,
    payload: Bytes,
    values: Vec<Option<String>>,
}

/// A secret in `set` comes back from the environment under an encoded name.
fn set_name(key: &str) -> String {
    decode_sensitive_map_key(key).unwrap_or_else(|| key.to_owned())
}

impl MetadataMiddleware {
    /// The metadata keys that `set` writes.
    #[cfg(feature = "http")]
    pub(crate) fn set_names(&self) -> impl Iterator<Item = String> {
        self.set.keys().map(|key| set_name(key))
    }
}

impl Edits {
    fn new(config: &MetadataMiddleware) -> anyhow::Result<Self> {
        if config.set.is_empty() && config.remove.is_empty() {
            bail!("`metadata` middleware needs at least one entry in `set` or `remove`");
        }
        let set: BTreeMap<String, &String> = (config.set.iter())
            .map(|(key, value)| (set_name(key), value))
            .collect();
        for key in set.keys().chain(&config.remove) {
            if key.is_empty() {
                bail!("`metadata` middleware: a key must not be empty");
            }
            // Sinks read the replay position and the block layout from these.
            if is_source_metadata_key(key) || key.starts_with("mqb.pack.") {
                bail!("`metadata` middleware: `{key}` is reserved and can't be changed");
            }
        }
        if let Some(key) = config.remove.iter().find(|k| set.contains_key(*k)) {
            bail!("`metadata` middleware: `{key}` is in both `set` and `remove`");
        }
        let set = (set.into_iter())
            .map(|(key, value)| {
                let template = super::lookup::metadata_template(&key, value)
                    .with_context(|| format!("invalid `metadata` template for `{key}`"))?;
                Ok((key, template))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            set,
            remove: config.remove.clone(),
        })
    }

    /// Every template reads the message as it arrived, so the order of `set` doesn't matter.
    /// An error leaves the message as it is.
    fn apply(&self, message: &mut CanonicalMessage) -> Result<(), PublisherError> {
        let rendered = (self.set.iter())
            .map(|(key, template)| {
                let Some(value) = template.render_resolved(Some(message)) else {
                    return Ok(None);
                };
                let value = String::from_utf8(value)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                super::lookup::check_metadata(key, template, &value)?;
                Ok(Some(value))
            })
            .collect::<Result<Vec<_>, PublisherError>>()?;
        for ((key, _), value) in self.set.iter().zip(rendered) {
            match value {
                Some(value) => message.set_metadata(key, value),
                None => message.remove_metadata(key),
            };
        }
        for key in &self.remove {
            message.remove_metadata(key);
        }
        Ok(())
    }

    fn keys(&self) -> impl Iterator<Item = &String> {
        self.set.iter().map(|(key, _)| key).chain(&self.remove)
    }

    fn undo(&self, message: &CanonicalMessage) -> Undo {
        Undo {
            message_id: message.message_id,
            payload: message.payload.clone(),
            values: (self.keys())
                .map(|key| message.get_metadata(key).map(str::to_owned))
                .collect(),
        }
    }

    fn restore(&self, message: &mut CanonicalMessage, undo: Undo) {
        for (key, value) in self.keys().zip(undo.values) {
            match value {
                Some(value) => message.set_metadata(key, value),
                None => message.remove_metadata(key),
            };
        }
    }
}

/// Takes the undo of `message`. Messages sharing an id are told apart by their payload's place
/// in memory, then by its bytes, then by their order.
fn take_undo(undos: &mut VecDeque<Undo>, message: &CanonicalMessage) -> Option<Undo> {
    let same_id = |undo: &Undo| undo.message_id == message.message_id;
    let same_buffer = |undo: &Undo| undo.payload.as_ptr() == message.payload.as_ptr();
    let at = (undos.iter())
        .position(|undo| same_id(undo) && same_buffer(undo) && undo.payload == message.payload)
        .or_else(|| {
            (undos.iter()).position(|undo| same_id(undo) && undo.payload == message.payload)
        })
        .or_else(|| undos.iter().position(same_id))?;
    undos.remove(at)
}

/// Moves the messages at the `refused` places, which are in order, out of `messages`.
fn take_refused(
    messages: &mut Vec<CanonicalMessage>,
    refused: Vec<(usize, PublisherError)>,
) -> Vec<(CanonicalMessage, PublisherError)> {
    let mut failed = Vec::with_capacity(refused.len());
    let mut refused = refused.into_iter().peekable();
    for (at, message) in std::mem::take(messages).into_iter().enumerate() {
        match refused.next_if(|(i, _)| *i == at) {
            Some((_, e)) => failed.push((message, e)),
            None => messages.push(message),
        }
    }
    failed
}

fn log_dropped(message: &CanonicalMessage, error: &PublisherError) {
    tracing::error!(
        message_id = format_args!("{:032x}", message.message_id),
        "metadata: dropping input message: {error:#}"
    );
}

/// Sets and removes metadata on each received message. One it can't edit is acked and dropped,
/// as in `lookup` and `transform`.
pub struct MetadataConsumer {
    inner: Box<dyn MessageConsumer>,
    edits: Edits,
}

impl MetadataConsumer {
    pub fn new(
        inner: Box<dyn MessageConsumer>,
        config: &MetadataMiddleware,
    ) -> anyhow::Result<Self> {
        let edits = Edits::new(config)?;
        Ok(Self { inner, edits })
    }
}

#[async_trait]
impl MessageConsumer for MetadataConsumer {
    crate::traits::forward_consumer_meta!(inner);

    async fn receive(&mut self) -> Result<Received, ConsumerError> {
        loop {
            let mut received = self.inner.receive().await?;
            let Err(e) = self.edits.apply(&mut received.message) else {
                return Ok(received);
            };
            log_dropped(&received.message, &e);
            (received.commit)(MessageDisposition::Ack)
                .await
                .map_err(ConsumerError::Connection)?;
        }
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        loop {
            let mut batch = self.inner.receive_batch(max_messages).await?;
            let mut refused = Vec::new();
            for (at, message) in batch.messages.iter_mut().enumerate() {
                if let Err(e) = self.edits.apply(message) {
                    refused.push((at, e));
                }
            }
            if refused.is_empty() {
                return Ok(batch);
            }
            let len = batch.messages.len();
            let mut is_dropped = vec![false; len];
            refused.iter().for_each(|(at, _)| is_dropped[*at] = true);
            for (message, e) in take_refused(&mut batch.messages, refused) {
                log_dropped(&message, &e);
            }
            let commit = batch.commit;
            if batch.messages.is_empty() {
                commit(vec![MessageDisposition::Ack; len])
                    .await
                    .map_err(ConsumerError::Connection)?;
                continue;
            }
            return Ok(ReceivedBatch {
                messages: batch.messages,
                commit: Box::new(move |dispositions| {
                    let mut kept = dispositions.into_iter();
                    let all = (is_dropped.into_iter())
                        .map(|dropped| match dropped {
                            true => MessageDisposition::Ack,
                            false => kept.next().unwrap_or(MessageDisposition::Ack),
                        })
                        .collect();
                    commit(all)
                }),
            });
        }
    }

    async fn status(&self) -> crate::traits::EndpointStatus {
        self.inner.status().await
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        self.inner.close().await
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Sets and removes metadata on each message before it is sent.
pub struct MetadataPublisher {
    inner: Box<dyn MessagePublisher>,
    edits: Edits,
}

impl MetadataPublisher {
    pub fn new(
        inner: Box<dyn MessagePublisher>,
        config: &MetadataMiddleware,
    ) -> anyhow::Result<Self> {
        let edits = Edits::new(config)?;
        Ok(Self { inner, edits })
    }
}

#[async_trait]
impl MessagePublisher for MetadataPublisher {
    async fn send(&self, mut message: CanonicalMessage) -> Result<Sent, PublisherError> {
        self.edits.apply(&mut message)?;
        self.inner.send(message).await
    }

    async fn send_batch(
        &self,
        mut messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let mut undos = VecDeque::with_capacity(messages.len());
        let mut refused = Vec::new();
        for (at, message) in messages.iter_mut().enumerate() {
            let undo = self.edits.undo(message);
            match self.edits.apply(message) {
                Ok(()) => undos.push_back(undo),
                Err(e) => refused.push((at, e)),
            }
        }
        let mut refused = match refused.is_empty() {
            true => Vec::new(),
            false => take_refused(&mut messages, refused),
        };
        if messages.is_empty() && !refused.is_empty() {
            return Ok(SentBatch::from_failures(refused));
        }
        // Kept only next to a refused message, which must not take the error of the others.
        let submitted = match refused.is_empty() {
            true => Vec::new(),
            false => messages.clone(),
        };
        let mut sent = match self.inner.send_batch(messages).await {
            Ok(sent) => sent,
            Err(e) if refused.is_empty() => return Err(e),
            Err(e) => {
                let unsent = submitted.into_iter().zip(undos);
                refused.extend(unsent.map(|(mut message, undo)| {
                    self.edits.restore(&mut message, undo);
                    (message, same_kind(&e))
                }));
                return Ok(SentBatch::from_failures(refused));
            }
        };
        // A `retry` sends these through here again, and a `dlq` keeps the original.
        if let SentBatch::Partial { failed, .. } = &mut sent {
            for (message, _) in failed {
                if let Some(undo) = take_undo(&mut undos, message) {
                    self.edits.restore(message, undo);
                }
            }
        }
        if refused.is_empty() {
            return Ok(sent);
        }
        Ok(match sent {
            SentBatch::Ack => SentBatch::from_failures(refused),
            SentBatch::Partial {
                responses,
                mut failed,
            } => {
                failed.extend(refused);
                SentBatch::Partial { responses, failed }
            }
        })
    }

    crate::traits::forward_publisher_meta!(inner);

    fn takes_publish_turn(&self) -> bool {
        self.inner.takes_publish_turn()
    }

    /// Fixed values are the same for every record of a block; a template may differ per record.
    fn accepts_packed(&self, format: &str) -> PackSupport {
        let inner = self.inner.accepts_packed(format);
        if self.edits.set.iter().any(|(_, value)| value.is_dynamic()) {
            return PackSupport::Disabled("metadata renders a template per message".into())
                .and(inner);
        }
        inner
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Endpoint, EndpointType, Middleware};
    use std::sync::Mutex;

    fn config(yaml: &str) -> MetadataMiddleware {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    fn edited(yaml: &str, mut message: CanonicalMessage) -> CanonicalMessage {
        let edits = Edits::new(&config(yaml)).unwrap();
        edits.apply(&mut message).unwrap();
        message
    }

    /// Records what it gets and fails every message.
    #[derive(Default)]
    struct FailingSink(Mutex<Vec<CanonicalMessage>>);

    #[async_trait]
    impl MessagePublisher for std::sync::Arc<FailingSink> {
        async fn send_batch(
            &self,
            messages: Vec<CanonicalMessage>,
        ) -> Result<SentBatch, PublisherError> {
            self.0.lock().unwrap().extend(messages.iter().cloned());
            let failed = (messages.into_iter())
                .map(|m| (m, PublisherError::Retryable(anyhow::anyhow!("down"))))
                .collect();
            Ok(SentBatch::from_failures(failed))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn a_value_cannot_change_the_url_of_an_http_sink() {
        let message = CanonicalMessage::from(r#"{"id":"1/admin?x=1"}"#);
        let message = edited(
            "{ set: { http_path: '/users/%{payload:id}', http_query: 'id=%{payload:id}', other: '%{payload:id}' } }",
            message,
        );
        assert_eq!(
            message.get_metadata("http_path"),
            Some("/users/1%2Fadmin%3Fx%3D1")
        );
        assert_eq!(
            message.get_metadata("http_query"),
            Some("id=1%2Fadmin%3Fx%3D1")
        );
        assert_eq!(message.get_metadata("other"), Some("1/admin?x=1"));
    }

    const DOT_EDITS: &str = "{ set: { http_path: '/u/%{payload:id}/orders' }, remove: [gone] }";

    fn with_ids(ids: &[&str]) -> Vec<CanonicalMessage> {
        let message = |id| CanonicalMessage::from(format!(r#"{{"id":"{id}"}}"#));
        (ids.iter())
            .map(|id| message(id).with_metadata_kv("gone", "g"))
            .collect()
    }

    #[tokio::test]
    async fn a_dot_segment_on_an_output_fails_only_its_message() {
        let sink = crate::endpoints::memory::MemoryPublisher::new_local("metadata_dot_out", 8);
        let channel = sink.channel();
        let publisher = MetadataPublisher::new(Box::new(sink), &config(DOT_EDITS)).unwrap();
        let sent = publisher.send_batch(with_ids(&["1", "..", "2"])).await;
        let SentBatch::Partial { failed, .. } = sent.unwrap() else {
            panic!("`..` is refused");
        };
        let [(message, PublisherError::NonRetryable(_))] = failed.as_slice() else {
            panic!("one permanent failure: {failed:?}");
        };
        assert_eq!(message.get_metadata("gone"), Some("g"));
        assert!(!message.has_metadata("http_path"));
        let paths: Vec<_> = (channel.drain_messages().iter())
            .map(|m| m.get_metadata("http_path").unwrap().to_owned())
            .collect();
        assert_eq!(paths, ["/u/1/orders", "/u/2/orders"]);

        assert!(publisher.send(with_ids(&[".."]).remove(0)).await.is_err());
        let sent = publisher.send_batch(with_ids(&[".", ".."])).await.unwrap();
        assert!(matches!(sent, SentBatch::Partial { failed, .. } if failed.len() == 2));
        assert!(channel.drain_messages().is_empty());
    }

    /// Fails every batch as a whole.
    struct DownSink;

    #[async_trait]
    impl MessagePublisher for DownSink {
        async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
            Err(PublisherError::Retryable(anyhow::anyhow!("down")))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_refused_message_keeps_its_error_when_the_batch_fails() {
        let publisher = MetadataPublisher::new(Box::new(DownSink), &config(DOT_EDITS)).unwrap();
        let sent = publisher.send_batch(with_ids(&["1", "..", "2"])).await;
        let SentBatch::Partial { failed, .. } = sent.unwrap() else {
            panic!("every message failed");
        };
        assert_eq!(failed.len(), 3);
        for (message, error) in &failed {
            let refused = message.payload == r#"{"id":".."}"#;
            assert_eq!(matches!(error, PublisherError::NonRetryable(_)), refused);
            assert_eq!(error.to_string().contains("down"), !refused, "{error}");
            assert_eq!(message.get_metadata("gone"), Some("g"));
            assert!(!message.has_metadata("http_path"));
        }
        assert!(publisher.send_batch(with_ids(&["1", "2"])).await.is_err());
    }

    /// Hands out its batches and records how each is settled.
    struct Batches(
        VecDeque<Vec<CanonicalMessage>>,
        std::sync::Arc<Mutex<Vec<Vec<MessageDisposition>>>>,
    );

    #[async_trait]
    impl MessageConsumer for Batches {
        async fn receive_batch(&mut self, _: usize) -> Result<ReceivedBatch, ConsumerError> {
            let messages = self.0.pop_front().ok_or(ConsumerError::EndOfStream)?;
            let settled = self.1.clone();
            let commit = Box::new(move |dispositions| {
                settled.lock().unwrap().push(dispositions);
                Box::pin(async { Ok(()) }) as crate::traits::BoxFuture<'static, _>
            });
            Ok(ReceivedBatch { messages, commit })
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn a_dot_segment_on_an_input_drops_only_its_message() {
        use MessageDisposition::{Ack, Nack};
        let settled = std::sync::Arc::new(Mutex::new(Vec::new()));
        let batches = [with_ids(&[".", ".."]), with_ids(&["1", "..", "2"])];
        let source = Batches(batches.into(), settled.clone());
        let mut consumer = MetadataConsumer::new(Box::new(source), &config(DOT_EDITS)).unwrap();
        let batch = consumer.receive_batch(8).await.unwrap();
        assert_eq!(batch.messages.len(), 2);
        assert_eq!(
            batch.messages[1].get_metadata("http_path"),
            Some("/u/2/orders")
        );
        (batch.commit)(vec![Ack, Nack]).await.unwrap();
        let settled = settled.lock().unwrap();
        assert!(matches!(settled[0][..], [Ack, Ack]));
        assert!(matches!(settled[1][..], [Ack, Ack, Nack]));
    }

    #[test]
    fn sets_renames_and_removes() {
        let message = CanonicalMessage::from(r#"{"id":7}"#)
            .with_metadata_kv("correlation_id", "c1")
            .with_metadata_kv("old", "v")
            .with_metadata_kv("kept", "k");
        let message = edited(
            "{ set: { tenant: acme, order: 'o-%{payload:id}', new: '%{metadata:old}' }, remove: [correlation_id, old, absent] }",
            message,
        );
        assert_eq!(message.get_metadata("tenant"), Some("acme"));
        assert_eq!(message.get_metadata("order"), Some("o-7"));
        assert_eq!(message.get_metadata("new"), Some("v"));
        assert_eq!(message.get_metadata("kept"), Some("k"));
        assert!(!message.has_metadata("correlation_id"));
        assert!(!message.has_metadata("old"));
    }

    #[test]
    fn templates_read_the_message_as_it_arrived() {
        let message = CanonicalMessage::from("x")
            .with_metadata_kv("a", "1")
            .with_metadata_kv("b", "2");
        let message = edited(
            "{ set: { a: '%{metadata:b}', b: '%{metadata:a}' } }",
            message,
        );
        assert_eq!(message.get_metadata("a"), Some("2"));
        assert_eq!(message.get_metadata("b"), Some("1"));
    }

    /// Otherwise a value the sender chose would pass as the one the route derived.
    #[test]
    fn an_unresolved_template_clears_the_key() {
        let message = CanonicalMessage::from("{}").with_metadata_kv("order", "from-client");
        let message = edited("{ set: { order: '%{payload:id}' } }", message);
        assert!(!message.has_metadata("order"));
    }

    #[test]
    fn unusable_configs_fail_at_startup() {
        for (yaml, expected) in [
            ("{}", "at least one"),
            ("{ remove: [''] }", "empty"),
            ("{ remove: [mqb.src.file_path] }", "reserved"),
            ("{ set: { mqb.pack.count: '1' } }", "reserved"),
            ("{ set: { a: x }, remove: [a] }", "both"),
            ("{ set: { a: '%{gen:nope}' } }", "template"),
        ] {
            let error = Edits::new(&config(yaml)).err().expect(yaml);
            assert!(error.to_string().contains(expected), "{yaml}: {error}");
        }
    }

    #[test]
    fn an_extracted_secret_is_set_under_its_name() {
        use crate::models::SecretExtractor;

        let mut middleware = Middleware::Metadata(config("{ set: { authorization: Bearer t } }"));
        let mut secrets = std::collections::HashMap::new();
        middleware.extract_secrets("M", &mut secrets);
        let (name, value) = secrets.into_iter().next().unwrap();
        let key = name.strip_prefix("M__METADATA__SET__").unwrap();

        let mut reloaded = MetadataMiddleware::default();
        reloaded.set.insert(key.to_lowercase(), value);
        let mut message = CanonicalMessage::from("x");
        Edits::new(&reloaded).unwrap().apply(&mut message).unwrap();
        assert_eq!(message.get_metadata("authorization"), Some("Bearer t"));
    }

    #[tokio::test]
    async fn a_failed_message_comes_back_unchanged() {
        let sink = std::sync::Arc::new(FailingSink::default());
        let edits = config("{ set: { n: '%{metadata:n}+' }, remove: [gone] }");
        let publisher = MetadataPublisher::new(Box::new(sink.clone()), &edits).unwrap();
        let message = |payload: &str, n: &str| {
            let mut message = CanonicalMessage::from(payload)
                .with_metadata_kv("n", n)
                .with_metadata_kv("gone", "g");
            message.message_id = 1;
            message
        };
        let batch = vec![message("a", "1"), message("b", "2")];
        let SentBatch::Partial { failed, .. } = publisher.send_batch(batch).await.unwrap() else {
            panic!("the sink fails every message");
        };
        let sent = sink.0.lock().unwrap();
        for (at, n) in ["1", "2"].into_iter().enumerate() {
            assert_eq!(sent[at].get_metadata("n"), Some(format!("{n}+").as_str()));
            assert!(!sent[at].has_metadata("gone"));
            assert_eq!(failed[at].0.get_metadata("n"), Some(n));
            assert_eq!(failed[at].0.get_metadata("gone"), Some("g"));
        }
    }

    #[test]
    fn equal_messages_get_their_own_metadata_back() {
        let edits = Edits::new(&config("{ remove: [n] }")).unwrap();
        let mut messages: Vec<_> = (0..4)
            .map(|n: usize| {
                let mut message =
                    CanonicalMessage::from("same").with_metadata_kv("n", n.to_string());
                message.message_id = 1;
                message
            })
            .collect();
        let mut undos: VecDeque<_> = messages.iter().map(|m| edits.undo(m)).collect();
        for at in [2, 0, 3, 1] {
            let message = &mut messages[at];
            edits.apply(message).unwrap();
            let undo = take_undo(&mut undos, message).unwrap();
            edits.restore(message, undo);
            assert_eq!(message.get_metadata("n"), Some(at.to_string().as_str()));
        }
    }

    #[tokio::test]
    async fn removes_the_correlation_id_a_handler_response_gets() {
        let mut endpoint = Endpoint::new(EndpointType::Response(Default::default()));
        endpoint.middlewares = vec![Middleware::Metadata(config("{ remove: [correlation_id] }"))];
        endpoint.handler = Some(std::sync::Arc::new(|m: CanonicalMessage| async move {
            Ok(crate::Handled::Publish(m))
        }));
        let publisher = crate::endpoints::create_publisher_from_route("md", &endpoint)
            .await
            .unwrap();
        let Sent::Response(reply) = publisher.send("hi".into()).await.unwrap() else {
            panic!("`response` answers");
        };
        assert!(!reply.has_metadata("correlation_id"));
    }
}
