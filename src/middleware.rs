//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

pub use crate::canonical_message::MessageView;
use crate::errors::InvalidConfig;
use crate::models::{Endpoint, Middleware, ParallelMiddleware};
use crate::traits::{MessageConsumer, MessagePublisher};
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static REJECTED_INPUT_MESSAGES: AtomicU64 = AtomicU64::new(0);

/// Input messages a middleware could not decode and acked (`on_error: drop`), process-wide.
/// A one-shot job reads it to tell a lossy run from a clean one.
pub fn rejected_input_messages() -> u64 {
    REJECTED_INPUT_MESSAGES.load(Ordering::Relaxed)
}

static DEAD_LETTERED_MESSAGES: AtomicU64 = AtomicU64::new(0);

/// Messages a `dlq` middleware delivered to its dead-letter target, process-wide.
pub fn dead_lettered_messages() -> u64 {
    DEAD_LETTERED_MESSAGES.load(Ordering::Relaxed)
}

pub(crate) fn note_dead_lettered(count: usize) {
    DEAD_LETTERED_MESSAGES.fetch_add(count as u64, Ordering::Relaxed);
}

#[allow(dead_code)]
pub(crate) fn note_rejected_input_message() {
    REJECTED_INPUT_MESSAGES.fetch_add(1, Ordering::Relaxed);
}

#[cfg(feature = "aggregate")]
pub(crate) mod aggregate;
pub(crate) mod buffer;
#[cfg(feature = "compression")]
pub(crate) mod compression;
mod cookie_jar;
#[cfg(feature = "dedup")]
pub(crate) mod deduplication;
mod delay;
mod dlq;
#[cfg(feature = "encryption")]
pub(crate) mod encryption;
#[cfg(feature = "filter")]
pub(crate) mod filter;
#[cfg(feature = "filter")]
mod held_read;
mod id;
mod limiter;
pub(crate) mod lookup;
mod metadata;
#[cfg(feature = "metrics")]
mod metrics;
mod ongoing_read;
#[cfg(feature = "otel")]
mod otel;
mod pack;
mod parallel;
mod plugin_fallback;
#[cfg(all(test, feature = "full"))]
mod random_output_tests;
mod random_panic;
#[cfg(all(test, feature = "full"))]
mod random_route_tests;
#[cfg(all(test, feature = "full"))]
mod random_tests;
mod raw_json;
mod retry;
mod timeout;
pub(crate) mod transform;
mod weak_join;

use buffer::{BufferConsumer, BufferPublisher};
#[cfg(feature = "compression")]
use compression::{CompressionConsumer, CompressionPublisher};
use cookie_jar::{CookieJarConsumer, CookieJarPublisher};
#[cfg(feature = "dedup")]
use deduplication::DeduplicationConsumer;
use delay::{DelayConsumer, DelayPublisher};
use dlq::DlqPublisher;
#[cfg(feature = "encryption")]
use encryption::{EncryptionConsumer, EncryptionPublisher};
#[cfg(feature = "filter")]
use filter::{FilterConsumer, FilterPublisher};
use id::IdConsumer;
use limiter::{LimiterConsumer, LimiterPublisher};
use metadata::{MetadataConsumer, MetadataPublisher};
#[cfg(feature = "metrics")]
use metrics::{MetricsConsumer, MetricsPublisher};
use pack::{PackPublisher, UnpackConsumer};
pub use plugin_fallback::{
    BUILTIN_MAP_MIDDLEWARE_PLUGIN, BUILTIN_MIDDLEWARE_PLUGIN, Filters, runs_as_map,
};
use plugin_fallback::{Step, custom_middleware_factory, missing_feature, plugin_fallback, steps};
use random_panic::{RandomPanicConsumer, RandomPanicPublisher};
use retry::RetryPublisher;
use timeout::TimeoutPublisher;
use transform::{TransformConsumer, TransformPublisher};
use weak_join::WeakJoinConsumer;

/// Leaves the consumer unwrapped unless the host installed a tracer provider, so an unused
/// `otel` middleware costs nothing per message.
fn otel_consumer(
    consumer: Box<dyn MessageConsumer>,
    route_name: &str,
) -> Result<Box<dyn MessageConsumer>> {
    #[cfg(feature = "otel")]
    if otel::tracer_installed() {
        return Ok(Box::new(otel::OtelConsumer::new(consumer, route_name)));
    }
    otel_inactive(route_name)?;
    Ok(consumer)
}

fn otel_publisher(
    publisher: Box<dyn MessagePublisher>,
    route_name: &str,
) -> Result<Box<dyn MessagePublisher>> {
    #[cfg(feature = "otel")]
    if otel::tracer_installed() {
        return Ok(Box::new(otel::OtelPublisher::new(publisher, route_name)));
    }
    otel_inactive(route_name)?;
    Ok(publisher)
}

fn otel_inactive(route_name: &str) -> Result<()> {
    if cfg!(feature = "otel") {
        tracing::debug!(
            "[middleware:{route_name}] no OpenTelemetry tracer installed; otel middleware inactive"
        );
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "[middleware:{route_name}] the otel middleware requires the 'otel' feature"
        ))
    }
}

/// A middleware config that cannot work stops the route instead of reconnecting.
fn invalid<T>(result: Result<T>) -> Result<T> {
    result.map_err(|e| InvalidConfig(e).into())
}

/// Wraps a `MessageConsumer` with the middlewares specified in the endpoint configuration.
///
/// Middlewares are applied in reverse order of the configuration list.
/// This means the first middleware in the config is the outermost layer: a received message
/// passes the last entry first and the first entry last.
///
/// A `parallel` entry splits the list: the entries below it wrap the consumer as usual, and
/// each of its lanes gets its own copy of the entries above it.
pub async fn apply_middlewares_to_consumer(
    consumer: Box<dyn MessageConsumer>,
    endpoint: &Endpoint,
    route_name: &str,
) -> Result<Box<dyn MessageConsumer>> {
    let middlewares = &endpoint.middlewares;
    let Some((above, config, below)) = split_at_parallel(middlewares) else {
        return wrap_consumer(consumer, middlewares, route_name).await;
    };
    let count = parallel::lane_count(config, above, route_name)?;
    let source = wrap_consumer(consumer, below, route_name).await?;
    let ordered = source.commit_requires_order();
    let mut lanes = Vec::with_capacity(count);
    for _ in 0..count {
        let (feed, slot) = parallel::Feed::new(ordered);
        let chain = wrap_consumer(Box::new(feed), above, route_name).await?;
        lanes.push(parallel::Lane::new(chain, slot));
    }
    Ok(Box::new(parallel::ParallelConsumer::new(source, lanes)))
}

/// The entries above an endpoint's `parallel` marker, the marker, and the entries below it.
fn split_at_parallel(
    middlewares: &[Middleware],
) -> Option<(&[Middleware], &ParallelMiddleware, &[Middleware])> {
    let (at, config) = middlewares.iter().enumerate().find_map(|(at, m)| match m {
        Middleware::Parallel(config) => Some((at, config)),
        _ => None,
    })?;
    Some((&middlewares[..at], config, &middlewares[at + 1..]))
}

/// Why a middleware does nothing on this side of the route, if it doesn't.
fn wrong_side(middleware: &Middleware, input: bool) -> Option<&'static str> {
    Some(match middleware {
        // Output-only. Accepting them on the input used to warn and do nothing, which left a
        // route without the retries or dead-lettering its config asked for.
        Middleware::Dlq(_) if input => {
            "`dlq` is an output-only middleware and does nothing on an input endpoint. Move it to the route's output endpoint."
        }
        Middleware::Retry(_) if input => {
            "`retry` is an output-only middleware and does nothing on an input endpoint. Move it to the route's output endpoint."
        }
        // Packing is what a transport writes, not what it reads.
        Middleware::Pack(_) if input => {
            "`pack` is an output-only middleware. Put `pack` on the route's output endpoint and `unpack` on its input."
        }
        Middleware::Timeout(_) if input => {
            "`timeout` bounds sends and is output-only. Move it to the route's output endpoint."
        }
        Middleware::Parallel(_) if input => "an endpoint takes one `parallel` marker",
        // Identity is derived where a record enters the pipeline, so that everything
        // downstream — dedup, sink keying, handlers — sees the same value.
        Middleware::Id(_) if !input => {
            "`id` is a consumer-only middleware and does nothing on an output endpoint. Move it to the route's input endpoint."
        }
        // Accepting it on the output used to warn and do nothing, which silently left a route
        // un-deduplicated.
        Middleware::Deduplication(_) if !input => {
            "deduplication is a consumer-only middleware and does nothing on an output endpoint. Move it to the route's input endpoint."
        }
        Middleware::Unpack(_) if !input => {
            "`unpack` is an input-only middleware. Put `unpack` on the route's input endpoint and `pack` on its output."
        }
        Middleware::Parallel(_) => "an endpoint takes one `parallel` marker.",
        _ => return None,
    })
}

fn misplaced(route_name: &str, problem: &str) -> anyhow::Error {
    InvalidConfig(anyhow::anyhow!("[middleware:{route_name}] {problem}")).into()
}

async fn wrap_consumer(
    mut consumer: Box<dyn MessageConsumer>,
    middlewares: &[Middleware],
    route_name: &str,
) -> Result<Box<dyn MessageConsumer>> {
    for step in steps(middlewares).into_iter().rev() {
        let middleware = match step {
            Step::One(middleware) => middleware,
            Step::Plugin(run) => {
                let (factory, config) = plugin_fallback(run, route_name, "consumer")?;
                consumer = factory
                    .apply_consumer(consumer, route_name, &config)
                    .await?;
                continue;
            }
        };
        if let Some(problem) = wrong_side(middleware, true) {
            return Err(misplaced(route_name, problem));
        }
        consumer = match middleware {
            Middleware::Id(template) => Box::new(invalid(IdConsumer::new(consumer, template))?),
            #[cfg(feature = "dedup")]
            Middleware::Deduplication(cfg) => {
                Box::new(DeduplicationConsumer::new(consumer, cfg, route_name).await?)
            }
            #[cfg(feature = "metrics")]
            Middleware::Metrics(cfg) => {
                Box::new(MetricsConsumer::new(consumer, cfg, route_name, "input"))
            }
            Middleware::Otel(_) => otel_consumer(consumer, route_name)?,
            Middleware::Delay(cfg) => Box::new(DelayConsumer::new(consumer, cfg)),
            Middleware::RandomPanic(cfg) => Box::new(RandomPanicConsumer::new(consumer, cfg)),
            Middleware::WeakJoin(cfg) => Box::new(WeakJoinConsumer::new(consumer, cfg)),
            Middleware::Limiter(cfg) => Box::new(invalid(LimiterConsumer::new(consumer, cfg))?),
            Middleware::Buffer(cfg) => Box::new(invalid(BufferConsumer::new(consumer, cfg))?),
            Middleware::CookieJar(cfg) => Box::new(CookieJarConsumer::new(consumer, cfg)),
            Middleware::Metadata(cfg) => Box::new(invalid(MetadataConsumer::new(consumer, cfg))?),
            Middleware::Transform(cfg) => Box::new(invalid(TransformConsumer::new(consumer, cfg))?),
            #[cfg(feature = "encryption")]
            Middleware::Encryption(cfg) => {
                Box::new(invalid(EncryptionConsumer::new(consumer, cfg))?)
            }
            #[cfg(feature = "compression")]
            Middleware::Compression(cfg) => Box::new(CompressionConsumer::new(consumer, cfg)),
            Middleware::Unpack(cfg) => Box::new(UnpackConsumer::new(consumer, cfg)),
            Middleware::Lookup(cfg) => {
                Box::new(lookup::LookupConsumer::new(consumer, cfg, route_name).await?)
            }
            #[cfg(feature = "aggregate")]
            Middleware::Aggregate(cfg) => {
                Box::new(aggregate::AggregateConsumer::new(consumer, cfg, route_name).await?)
            }
            #[cfg(feature = "filter")]
            Middleware::Filter(cfg) => Box::new(
                invalid(FilterConsumer::new(consumer, &cfg.expression))?
                    .with_on_error(cfg.on_error),
            ),
            Middleware::Custom { name, config } => {
                let factory = custom_middleware_factory(name)?;
                factory.apply_consumer(consumer, route_name, config).await?
            }
            #[allow(unreachable_patterns)]
            other => {
                return Err(InvalidConfig(anyhow::anyhow!(
                    "[middleware:{}] Unsupported consumer middleware: {}",
                    route_name,
                    missing_feature(other)
                ))
                .into());
            }
        };
    }
    Ok(consumer)
}

/// Wraps a `MessagePublisher` with the middlewares specified in the endpoint configuration.
///
/// The list is walked front to back, each entry wrapping the publisher built so far. This
/// means the **last** middleware in the config is the outermost layer and runs first on an
/// outgoing message — the opposite of [`apply_middlewares_to_consumer`], which iterates in
/// reverse so its *first* entry is outermost.
///
/// Practically: a middleware must be listed **after** the ones whose failures it should see.
/// `retry` then `dlq` gives "retry the send, dead-letter it once attempts are exhausted":
///
/// ```yaml
/// middlewares:
///   - retry: { max_attempts: 3 }
///   - dlq: { endpoint: { file: { path: "failed.jsonl" } } }
/// ```
///
/// Reversing those two would put `retry` outside `dlq`, so the DLQ would never see an
/// exhausted-retry failure. See `docs/REFERENCE.md` for the full ordering rules.
///
/// A route handler is wrapped *around* the result of this function (see `wrap_handler` in
/// `endpoints.rs`), so it runs once per message and nothing here re-invokes it.
pub async fn apply_middlewares_to_publisher(
    publisher: Box<dyn MessagePublisher>,
    endpoint: &Endpoint,
    route_name: &str,
) -> Result<Arc<dyn MessagePublisher>> {
    Ok(wrap_publisher_chain(publisher, endpoint, route_name).await?.0)
}

/// As [`apply_middlewares_to_publisher`], also returning where the handler's permanent
/// rejections go: the target of a `dlq` that sets `handler_errors`.
pub(crate) async fn wrap_publisher_chain(
    publisher: Box<dyn MessagePublisher>,
    endpoint: &Endpoint,
    route_name: &str,
) -> Result<(
    Arc<dyn MessagePublisher>,
    Option<crate::command_handler::Rejects>,
)> {
    let middlewares = &endpoint.middlewares;
    let mut rejects = None;
    let Some((above, config, below)) = split_at_parallel(middlewares) else {
        let publisher = wrap_publisher(publisher, middlewares, route_name, &mut rejects).await?;
        return Ok((publisher.into(), claim_rejects(rejects, middlewares)));
    };
    parallel::check_output(config, above, route_name)?;
    let sink_side = wrap_publisher(publisher, below, route_name, &mut rejects).await?;
    let marker = Box::new(parallel::TurnPublisher::new(sink_side));
    let publisher = wrap_publisher(marker, above, route_name, &mut rejects).await?;
    Ok((publisher.into(), claim_rejects(rejects, middlewares)))
}

/// Handler rejections no `dlq` with `handler_errors` takes are dropped by the route, rather
/// than nacked as if a dead-letter middleware had failed to take them.
fn claim_rejects(
    rejects: Option<crate::command_handler::HandlerRejects>,
    middlewares: &[Middleware],
) -> Option<crate::command_handler::Rejects> {
    use crate::command_handler::Rejects;
    if let Some(rejects) = rejects {
        return Some(Rejects::DeadLetter(rejects));
    }
    let dead_letters = middlewares.iter().any(|m| match m {
        Middleware::Dlq(_) => true,
        Middleware::Custom { name, config } => {
            custom_middleware_factory(name).is_ok_and(|factory| factory.dead_letters(config))
        }
        _ => false,
    });
    dead_letters.then_some(Rejects::Unclaimed)
}

async fn wrap_publisher(
    mut publisher: Box<dyn MessagePublisher>,
    middlewares: &[Middleware],
    route_name: &str,
    rejects: &mut Option<crate::command_handler::HandlerRejects>,
) -> Result<Box<dyn MessagePublisher>> {
    for step in steps(middlewares) {
        let middleware = match step {
            Step::One(middleware) => middleware,
            Step::Plugin(run) => {
                let (factory, config) = plugin_fallback(run, route_name, "publisher")?;
                publisher = factory
                    .apply_publisher(publisher, route_name, &config)
                    .await?;
                continue;
            }
        };
        if let Some(problem) = wrong_side(middleware, false) {
            return Err(misplaced(route_name, problem));
        }
        publisher = match middleware {
            Middleware::Dlq(cfg) => {
                let dlq = DlqPublisher::new(publisher, cfg, route_name).await?;
                if cfg.handler_errors && rejects.is_none() {
                    *rejects = Some(dlq.handler_rejects());
                }
                Box::new(dlq)
            }
            Middleware::Otel(_) => otel_publisher(publisher, route_name)?,
            Middleware::Lookup(cfg) => {
                Box::new(lookup::LookupPublisher::new(publisher, cfg, route_name).await?)
            }
            #[cfg(feature = "aggregate")]
            Middleware::Aggregate(cfg) => {
                Box::new(aggregate::AggregatePublisher::new(publisher, cfg, route_name).await?)
            }
            #[cfg(feature = "metrics")]
            Middleware::Metrics(cfg) => {
                Box::new(MetricsPublisher::new(publisher, cfg, route_name, "output"))
            }
            Middleware::Retry(cfg) => Box::new(RetryPublisher::new(publisher, cfg.clone())),
            Middleware::Delay(cfg) => Box::new(DelayPublisher::new(publisher, cfg)),
            Middleware::Timeout(cfg) => Box::new(TimeoutPublisher::new(publisher, cfg)),
            Middleware::RandomPanic(cfg) => Box::new(RandomPanicPublisher::new(publisher, cfg)),
            Middleware::Limiter(cfg) => Box::new(invalid(LimiterPublisher::new(publisher, cfg))?),
            Middleware::Buffer(cfg) => Box::new(invalid(BufferPublisher::new(publisher, cfg))?),
            Middleware::CookieJar(cfg) => Box::new(CookieJarPublisher::new(publisher, cfg)),
            Middleware::Metadata(cfg) => Box::new(invalid(MetadataPublisher::new(publisher, cfg))?),
            Middleware::Transform(cfg) => {
                Box::new(invalid(TransformPublisher::new(publisher, cfg))?)
            }
            #[cfg(feature = "encryption")]
            Middleware::Encryption(cfg) => {
                Box::new(invalid(EncryptionPublisher::new(publisher, cfg))?)
            }
            #[cfg(feature = "compression")]
            Middleware::Compression(cfg) => Box::new(CompressionPublisher::new(publisher, cfg)),
            Middleware::Pack(cfg) => Box::new(invalid(PackPublisher::new(publisher, cfg))?),
            #[cfg(feature = "filter")]
            Middleware::Filter(cfg) => Box::new(
                invalid(FilterPublisher::new(publisher, &cfg.expression))?
                    .with_on_error(cfg.on_error),
            ),
            Middleware::Custom { name, config } => {
                let factory = custom_middleware_factory(name)?;
                factory
                    .apply_publisher(publisher, route_name, config)
                    .await?
            }
            #[allow(unreachable_patterns)]
            other => {
                return Err(InvalidConfig(anyhow::anyhow!(
                    "[middleware:{}] Unsupported publisher middleware: {}",
                    route_name,
                    missing_feature(other)
                ))
                .into());
            }
        };
    }
    Ok(publisher)
}

/// Puts the original payload back into each failed message. `originals` holds
/// `(message_id, original, rewritten)` per sent message; messages sharing an id are told
/// apart by the rewritten payload's place in memory, then by its bytes, then by their order.
pub(crate) fn restore_payloads(
    originals: Vec<(u128, bytes::Bytes, bytes::Bytes)>,
    failed: &mut [(crate::CanonicalMessage, crate::traits::PublisherError)],
) {
    let mut by_id: std::collections::HashMap<u128, Vec<(bytes::Bytes, bytes::Bytes)>> =
        std::collections::HashMap::with_capacity(originals.len());
    for (id, original, rewritten) in originals {
        by_id.entry(id).or_default().push((original, rewritten));
    }
    for (message, _) in failed {
        let Some(candidates) = by_id.get_mut(&message.message_id) else {
            continue;
        };
        let sent = &message.payload;
        let found = (candidates.iter())
            .position(|(_, r)| r.as_ptr() == sent.as_ptr() && r.len() == sent.len())
            .or_else(|| {
                (candidates.iter()).position(|(_, r)| candidates.len() == 1 || r == sent)
            });
        if let Some(at) = found {
            message.payload = candidates.remove(at).0;
        }
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;
    use crate::endpoints::memory::{MemoryConsumer, MemoryPublisher};
    use crate::models::EndpointType;

    fn endpoint_with(middleware: serde_json::Value) -> Endpoint {
        let mut endpoint = Endpoint::new(EndpointType::Null);
        endpoint.middlewares = vec![serde_json::from_value(middleware).unwrap()];
        endpoint
    }

    async fn consumer_error(middleware: serde_json::Value) -> anyhow::Error {
        let consumer = Box::new(MemoryConsumer::new_local("placement_in", 1));
        apply_middlewares_to_consumer(consumer, &endpoint_with(middleware), "placement")
            .await
            .err()
            .expect("an output-only middleware on an input must be refused")
    }

    async fn publisher_error(middleware: serde_json::Value) -> anyhow::Error {
        let publisher = Box::new(MemoryPublisher::new_local("placement_out", 1));
        apply_middlewares_to_publisher(publisher, &endpoint_with(middleware), "placement")
            .await
            .err()
            .expect("an input-only middleware on an output must be refused")
    }

    #[tokio::test]
    async fn output_only_middleware_on_an_input_is_an_invalid_config() {
        for (middleware, hint) in [
            (serde_json::json!({"pack": {}}), "output-only"),
            (
                serde_json::json!({"timeout": {"timeout_ms": 5}}),
                "output-only",
            ),
            (
                serde_json::json!({"retry": {"max_attempts": 3}}),
                "output-only",
            ),
            (
                serde_json::json!({"dlq": {"endpoint": {"null": null}}}),
                "output-only",
            ),
        ] {
            let err = consumer_error(middleware).await;
            assert!(err.downcast_ref::<InvalidConfig>().is_some(), "{err}");
            assert!(err.to_string().contains(hint), "{err}");
        }
    }

    #[tokio::test]
    async fn input_only_middleware_on_an_output_is_an_invalid_config() {
        for (middleware, hint) in [
            (serde_json::json!({"unpack": {}}), "input-only"),
            (
                serde_json::json!({"parallel": {"max_in_flight": 2}}),
                "input-only",
            ),
            (
                serde_json::json!({"id": "${payload:order_id}"}),
                "consumer-only",
            ),
        ] {
            let err = publisher_error(middleware).await;
            assert!(err.downcast_ref::<InvalidConfig>().is_some(), "{err}");
            assert!(err.to_string().contains(hint), "{err}");
        }
    }

    /// Middlewares that sit on either side and leave the payload as it is.
    fn pass_through() -> Vec<Middleware> {
        let mut list = vec![
            serde_json::json!({"delay": {"delay_ms": 1}}),
            serde_json::json!({"random_panic": {"enabled": false}}),
            serde_json::json!({"limiter": {"messages_per_second": 100000.0}}),
            serde_json::json!({"cookie_jar": {}}),
        ];
        if cfg!(feature = "otel") {
            list.push(serde_json::json!({"otel": {}}));
        }
        if cfg!(feature = "metrics") {
            list.push(serde_json::json!({"metrics": {}}));
        }
        list.into_iter()
            .map(|middleware| serde_json::from_value(middleware).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_message_passes_every_two_sided_middleware_on_both_sides() {
        let mut endpoint = Endpoint::new(EndpointType::Null);
        endpoint.middlewares = pass_through();

        let inner = MemoryConsumer::new_local("wiring_in", 4);
        inner
            .channel()
            .send_message(crate::CanonicalMessage::from("in"))
            .await
            .unwrap();
        let mut consumer = apply_middlewares_to_consumer(Box::new(inner), &endpoint, "wiring")
            .await
            .unwrap();
        assert_eq!(
            &consumer.receive().await.unwrap().message.payload[..],
            b"in"
        );

        endpoint.middlewares.extend([
            serde_json::from_value(serde_json::json!({"retry": {"max_attempts": 2}})).unwrap(),
            serde_json::from_value(serde_json::json!({"timeout": {"timeout_ms": 5000}})).unwrap(),
        ]);
        let inner = MemoryPublisher::new_local("wiring_out", 4);
        let channel = inner.channel();
        let publisher = apply_middlewares_to_publisher(Box::new(inner), &endpoint, "wiring")
            .await
            .unwrap();
        publisher
            .send(crate::CanonicalMessage::from("out"))
            .await
            .unwrap();
        let sent = channel.drain_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(&sent[0].payload[..], b"out");
    }

    #[tokio::test]
    async fn otel_without_the_feature_is_refused_by_name() {
        if cfg!(feature = "otel") {
            return;
        }
        let err = publisher_error(serde_json::json!({"otel": {}})).await;
        assert!(
            err.to_string().contains("requires the 'otel' feature"),
            "{err}"
        );
        let err = consumer_error(serde_json::json!({"otel": {}})).await;
        assert!(
            err.to_string().contains("requires the 'otel' feature"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_unknown_custom_middleware_is_named_on_both_sides() {
        let custom = serde_json::json!({"custom": {"name": "no_such_middleware", "config": {}}});
        for err in [
            consumer_error(custom.clone()).await,
            publisher_error(custom).await,
        ] {
            let text = err.to_string();
            assert!(text.contains("'no_such_middleware' not found"), "{text}");
        }
    }
}

#[cfg(all(test, feature = "dedup"))]
mod tests {
    use super::*;
    use crate::models::{DeduplicationMiddleware, EndpointType};

    /// Deduplication cannot work on the publish side. It used to warn and no-op, which left a
    /// route running with no deduplication at all and no way to notice.
    #[tokio::test]
    async fn deduplication_on_an_output_endpoint_fails_fast() {
        let mut endpoint = Endpoint::new(EndpointType::Null);
        endpoint.middlewares = vec![Middleware::Deduplication(DeduplicationMiddleware {
            store: None,
            sled_path: None,
            ttl_seconds: 60,
            key: None,
            replay_response: false,
        })];

        let result = apply_middlewares_to_publisher(
            Box::new(crate::endpoints::structural::null::NullPublisher),
            &endpoint,
            "dedup_output",
        )
        .await;
        let err = match result {
            Ok(_) => panic!("deduplication on an output must not be silently accepted"),
            Err(err) => err,
        };

        assert!(
            err.to_string().contains("consumer-only"),
            "error should say why, got {err}"
        );
    }
}
