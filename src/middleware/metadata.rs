//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::canonical_message::is_source_metadata_key;
use crate::models::{MetadataMiddleware, decode_sensitive_map_key};
use crate::support::interpolation::CompiledTemplate;
use crate::traits::{
    ConsumerError, MessageConsumer, MessagePublisher, PackSupport, PublisherError, Received,
    ReceivedBatch, Sent, SentBatch,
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
    fn apply(&self, message: &mut CanonicalMessage) {
        let rendered: Vec<_> = (self.set.iter())
            .map(|(_, template)| template.render_resolved(Some(message)))
            .collect();
        for ((key, _), value) in self.set.iter().zip(rendered) {
            match value {
                Some(value) => message.set_metadata(key, String::from_utf8_lossy(&value)),
                None => message.remove_metadata(key),
            };
        }
        for key in &self.remove {
            message.remove_metadata(key);
        }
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

/// Sets and removes metadata on each received message.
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
        let mut received = self.inner.receive().await?;
        self.edits.apply(&mut received.message);
        Ok(received)
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut batch = self.inner.receive_batch(max_messages).await?;
        for message in &mut batch.messages {
            self.edits.apply(message);
        }
        Ok(batch)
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
        self.edits.apply(&mut message);
        self.inner.send(message).await
    }

    async fn send_batch(
        &self,
        mut messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let mut undos = VecDeque::with_capacity(messages.len());
        for message in &mut messages {
            undos.push_back(self.edits.undo(message));
            self.edits.apply(message);
        }
        let mut sent = self.inner.send_batch(messages).await?;
        // A `retry` sends these through here again, and a `dlq` keeps the original.
        if let SentBatch::Partial { failed, .. } = &mut sent {
            for (message, _) in failed {
                if let Some(undo) = take_undo(&mut undos, message) {
                    self.edits.restore(message, undo);
                }
            }
        }
        Ok(sent)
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
        Edits::new(&config(yaml)).unwrap().apply(&mut message);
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
        let message = CanonicalMessage::from(r#"{"id":"1/../admin?x=1"}"#);
        let message = edited(
            "{ set: { http_path: '/users/%{payload:id}', http_query: 'id=%{payload:id}', other: '%{payload:id}' } }",
            message,
        );
        assert_eq!(
            message.get_metadata("http_path"),
            Some("/users/1%2F..%2Fadmin%3Fx%3D1")
        );
        assert_eq!(
            message.get_metadata("http_query"),
            Some("id=1%2F..%2Fadmin%3Fx%3D1")
        );
        assert_eq!(message.get_metadata("other"), Some("1/../admin?x=1"));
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
        Edits::new(&reloaded).unwrap().apply(&mut message);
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
            edits.apply(message);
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
