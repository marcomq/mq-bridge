//! Routes in a build without `config`: every endpoint and middleware is `custom`, served by a
//! factory registered in this process.

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mq_bridge::anyhow;
use mq_bridge::extensions::{register_endpoint_factory, register_middleware_factory};
use mq_bridge::models::{Endpoint, EndpointType};
use mq_bridge::traits::{
    ConsumerError, CustomEndpointFactory, CustomMiddlewareFactory, MessageConsumer,
    MessageDisposition, MessagePublisher, PublisherError,
};
use mq_bridge::{CanonicalMessage, ReceivedBatch, Route, SentBatch, register_endpoint};
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<String>>>;

/// Hands out the strings in `messages`, then empty batches.
struct Source(Vec<CanonicalMessage>);

#[async_trait]
impl MessageConsumer for Source {
    async fn receive_batch(&mut self, max: usize) -> Result<ReceivedBatch, ConsumerError> {
        if self.0.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
            return Ok(ReceivedBatch::empty());
        }
        let take = max.min(self.0.len());
        Ok(ReceivedBatch {
            messages: self.0.drain(..take).collect(),
            commit: Box::new(|_| Box::pin(async { Ok(()) })),
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Records each payload, through `map` if there is one.
struct Sink {
    seen: Seen,
    map: fn(&str) -> String,
}

#[async_trait]
impl MessagePublisher for Sink {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let mut seen = self.seen.lock().unwrap();
        for message in messages {
            seen.push((self.map)(&message.get_payload_str()));
        }
        Ok(SentBatch::Ack)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A source from `{"messages": [..]}` and a sink that records into `seen`. With `fail_once`,
/// the first consumer it is asked for fails.
#[derive(Debug, Default)]
struct Factory {
    seen: Seen,
    fail_once: AtomicBool,
}

#[async_trait]
impl CustomEndpointFactory for Factory {
    async fn create_consumer(
        &self,
        _route_name: &str,
        config: &Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        if self.fail_once.swap(false, Ordering::SeqCst) {
            anyhow::bail!("connection refused");
        }
        let messages = config["messages"].as_array().cloned().unwrap_or_default();
        let messages = messages
            .iter()
            .map(|text| CanonicalMessage::from(text.as_str().unwrap()))
            .collect();
        Ok(Box::new(Source(messages)))
    }

    async fn create_publisher(
        &self,
        _route_name: &str,
        _config: &Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(Sink {
            seen: Arc::clone(&self.seen),
            map: str::to_string,
        }))
    }
}

fn register(name: &str) -> Arc<Factory> {
    let factory = Arc::new(Factory::default());
    register_endpoint_factory(name, factory.clone()).unwrap();
    factory
}

fn endpoint(value: Value) -> Endpoint {
    Endpoint::from_json(value).unwrap()
}

fn seen(factory: &Factory) -> Vec<String> {
    factory.seen.lock().unwrap().clone()
}

#[tokio::test]
async fn a_route_drains_a_source_into_a_sink_from_factories() {
    let factory = register("core_drain");
    let input = endpoint(json!({ "core_drain": { "messages": ["a", "b", "c"] } }));
    let output = endpoint(json!({ "core_drain": {} }));

    let route = Route::new(input, output).with_exit_on_empty(true);
    route.run("core_drain").await.unwrap().join().await.unwrap();

    assert_eq!(seen(&factory), ["a", "b", "c"]);
}

#[tokio::test]
async fn a_built_in_name_is_served_by_a_factory_of_that_name() {
    let factory = register("kafka");
    let input = endpoint(json!({ "kafka": { "messages": ["k"] } }));
    assert!(
        matches!(&input.endpoint_type, EndpointType::Custom { name, .. } if name == "kafka"),
        "{:?}",
        input.endpoint_type
    );

    let route = Route::new(input, endpoint(json!({ "kafka": {} }))).with_exit_on_empty(true);
    route.run("core_kafka").await.unwrap().join().await.unwrap();

    assert_eq!(seen(&factory), ["k"]);
}

#[tokio::test]
async fn a_failed_connection_reconnects() {
    let factory = register("core_reconnect");
    factory.fail_once.store(true, Ordering::SeqCst);
    let input = endpoint(json!({ "core_reconnect": { "messages": ["late"] } }));
    let output = endpoint(json!({ "core_reconnect": {} }));

    let route = Route::new(input, output).with_reconnect_interval_ms(10);
    let handle = route.run("core_reconnect").await.unwrap();
    for _ in 0..200 {
        if !seen(&factory).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    handle.stop().await;
    handle.join().await.unwrap();

    assert_eq!(seen(&factory), ["late"]);
}

#[derive(Debug)]
struct Upper;

#[async_trait]
impl CustomMiddlewareFactory for Upper {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        _config: &Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        let sink = publisher.as_any().downcast_ref::<Sink>().unwrap();
        Ok(Box::new(Sink {
            seen: Arc::clone(&sink.seen),
            map: str::to_uppercase,
        }))
    }
}

#[tokio::test]
async fn a_middleware_from_a_factory_wraps_the_output() {
    let factory = register("core_middleware");
    register_middleware_factory("core_upper", Arc::new(Upper)).unwrap();
    let input = endpoint(json!({ "core_middleware": { "messages": ["shout"] } }));
    let output = endpoint(json!({
        "core_middleware": {},
        "middlewares": [{ "core_upper": {} }]
    }));

    let route = Route::new(input, output).with_exit_on_empty(true);
    route
        .run("core_middleware")
        .await
        .unwrap()
        .join()
        .await
        .unwrap();

    assert_eq!(seen(&factory), ["SHOUT"]);
}

/// Stands in for the full plugin's `builtin_middleware` and keeps the list it was given.
#[derive(Debug, Default)]
struct Builtin(Mutex<Vec<Value>>);

#[async_trait]
impl CustomMiddlewareFactory for Builtin {
    async fn apply_publisher(
        &self,
        publisher: Box<dyn MessagePublisher>,
        _route_name: &str,
        config: &Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        self.0.lock().unwrap().push(config.clone());
        Ok(publisher)
    }
}

#[tokio::test]
async fn middlewares_without_a_factory_go_to_builtin_middleware_as_one_list() {
    let factory = register("core_builtin");
    let builtin = Arc::new(Builtin::default());
    register_middleware_factory("builtin_middleware", builtin.clone()).unwrap();
    let input = endpoint(json!({ "core_builtin": { "messages": ["x"] } }));
    let output = endpoint(json!({
        "core_builtin": {},
        "middlewares": [
            { "retry": { "max_attempts": 3 } },
            { "transform": { "mapping": { "y": "x" } } }
        ]
    }));

    let route = Route::new(input, output).with_exit_on_empty(true);
    route
        .run("core_builtin")
        .await
        .unwrap()
        .join()
        .await
        .unwrap();

    assert_eq!(seen(&factory), ["x"]);
    assert_eq!(
        *builtin.0.lock().unwrap(),
        [json!([
            { "retry": { "max_attempts": 3 } },
            { "transform": { "mapping": { "y": "x" } } }
        ])]
    );
}

#[tokio::test]
async fn a_ref_names_a_registered_endpoint() {
    let factory = register("core_ref");
    register_endpoint("core_named_sink", endpoint(json!({ "core_ref": {} })));
    let input = endpoint(json!({ "core_ref": { "messages": ["r"] } }));
    let output = endpoint(json!({ "ref": "core_named_sink" }));

    let route = Route::new(input, output).with_exit_on_empty(true);
    route.run("core_ref").await.unwrap().join().await.unwrap();

    assert_eq!(seen(&factory), ["r"]);
}

/// Hands out one message once and records how the route answered it.
struct Answered(
    Option<CanonicalMessage>,
    Arc<Mutex<Vec<MessageDisposition>>>,
);

#[async_trait]
impl MessageConsumer for Answered {
    async fn receive_batch(&mut self, _max: usize) -> Result<ReceivedBatch, ConsumerError> {
        let Some(message) = self.0.take() else {
            tokio::time::sleep(Duration::from_millis(5)).await;
            return Ok(ReceivedBatch::empty());
        };
        let answers = Arc::clone(&self.1);
        Ok(ReceivedBatch {
            messages: vec![message],
            commit: Box::new(move |dispositions| {
                answers.lock().unwrap().extend(dispositions);
                Box::pin(async { Ok(()) })
            }),
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Rejects every batch for good.
struct Rejects;

#[async_trait]
impl MessagePublisher for Rejects {
    async fn send_batch(&self, _: Vec<CanonicalMessage>) -> Result<SentBatch, PublisherError> {
        Err(PublisherError::NonRetryable(anyhow::anyhow!("bad row")))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Default)]
struct RejectingFactory(Arc<Mutex<Vec<MessageDisposition>>>);

#[async_trait]
impl CustomEndpointFactory for RejectingFactory {
    async fn create_consumer(
        &self,
        _: &str,
        _: &Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        let message = CanonicalMessage::from("row");
        Ok(Box::new(Answered(Some(message), Arc::clone(&self.0))))
    }

    async fn create_publisher(
        &self,
        _: &str,
        _: &Value,
    ) -> anyhow::Result<Box<dyn MessagePublisher>> {
        Ok(Box::new(Rejects))
    }
}

/// Passes everything through, but says it dead-letters, as the full plugin's `dlq` does.
#[derive(Debug)]
struct DeadLetters;

#[async_trait]
impl CustomMiddlewareFactory for DeadLetters {
    fn dead_letters(&self, _config: &Value) -> bool {
        true
    }
}

/// How the route answers a message its sink rejects for good, with `middlewares` on the output.
async fn answer_to_a_rejected_message(name: &str, middlewares: Value) -> MessageDisposition {
    let factory = Arc::new(RejectingFactory::default());
    register_endpoint_factory(name, factory.clone()).unwrap();
    let input = endpoint(json!({ name: {} }));
    let output = endpoint(json!({ name: {}, "middlewares": middlewares }));
    let handle = Route::new(input, output).run(name).await.unwrap();
    for _ in 0..400 {
        let answer = factory.0.lock().unwrap().first().cloned();
        if let Some(answer) = answer {
            handle.stop().await;
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the route never answered the message");
}

#[tokio::test]
async fn a_middleware_that_dead_letters_keeps_a_rejected_message() {
    register_middleware_factory("dead_letters", Arc::new(DeadLetters)).unwrap();
    let kept = answer_to_a_rejected_message("rejects_dlq", json!([{ "dead_letters": {} }])).await;
    assert!(matches!(kept, MessageDisposition::Nack), "{kept:?}");
    let dropped = answer_to_a_rejected_message("rejects_plain", json!([])).await;
    assert!(matches!(dropped, MessageDisposition::Ack), "{dropped:?}");
}
