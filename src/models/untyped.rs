//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Consumers and publishers in a build without `config`. Every endpoint and middleware is
//! `custom` there: its factory is a registered one or comes from an installed plugin. A
//! middleware with no factory of its own name goes to the full plugin's `builtin_middleware`,
//! which applies built-in middlewares such as `retry` or `transform` from their JSON.

use super::MAX_ENDPOINT_DEPTH;
use super::{Endpoint, EndpointType, Middleware};
use crate::extensions::{
    custom_middleware_factory, endpoint_factory_or_plugin, find_middleware_factory,
    get_endpoint_factory,
};
use crate::publisher::null::NullPublisher;
use crate::traits::{
    BoxFuture, CustomEndpointFactory, CustomMiddlewareFactory, MessageConsumer, MessagePublisher,
};
use anyhow::{Context, Result, anyhow};
use std::sync::Arc;

/// The middleware name under which the `full` plugin applies a list of built-in middlewares.
const BUILTIN_MIDDLEWARE_PLUGIN: &str = "builtin_middleware";

pub(crate) async fn create_consumer(
    route_name: &str,
    endpoint: &Endpoint,
) -> Result<Box<dyn MessageConsumer>> {
    let endpoint = &crate::route::resolve_endpoint(endpoint, route_name)?;
    let consumer = match &endpoint.endpoint_type {
        EndpointType::Custom { name, config } => {
            factory(name, config, route_name)?
                .create_consumer(route_name, config)
                .await?
        }
        EndpointType::Ref(name) => {
            return Err(anyhow!(
                "[route:{route_name}] `ref: {name}` is not supported yet"
            ));
        }
        EndpointType::Null => {
            return Err(anyhow!("[route:{route_name}] `null` is an output only"));
        }
    };
    let mut consumer = consumer;
    for step in steps(&endpoint.middlewares)?.into_iter().rev() {
        consumer = step
            .factory
            .apply_consumer(consumer, route_name, &step.config)
            .await?;
    }
    Ok(consumer)
}

pub(crate) async fn create_publisher(
    route_name: &str,
    endpoint: &Endpoint,
) -> Result<Arc<dyn MessagePublisher>> {
    create_publisher_at(route_name.to_string(), endpoint.clone(), 0).await
}

fn create_publisher_at(
    route_name: String,
    endpoint: Endpoint,
    depth: usize,
) -> BoxFuture<'static, Result<Arc<dyn MessagePublisher>>> {
    Box::pin(async move {
        anyhow::ensure!(
            depth <= MAX_ENDPOINT_DEPTH,
            "Ref recursion depth exceeded limit of {MAX_ENDPOINT_DEPTH}"
        );
        let route_name = route_name.as_str();
        let base: Box<dyn MessagePublisher> = match &endpoint.endpoint_type {
            EndpointType::Custom { name, config } => {
                factory(name, config, route_name)?
                    .create_publisher(route_name, config)
                    .await?
            }
            EndpointType::Ref(name) => match crate::route::get_endpoint(name) {
                Some(mut merged) => {
                    // The ref's middlewares wrap the referenced ones.
                    merged.middlewares.extend(endpoint.middlewares);
                    if endpoint.handler.is_some() {
                        anyhow::ensure!(
                            merged.handler.is_none(),
                            "[route:{route_name}] Both ref endpoint and referenced endpoint '{name}' have handlers defined. This is ambiguous."
                        );
                        merged.handler = endpoint.handler;
                    }
                    return create_publisher_at(route_name.to_string(), merged, depth + 1).await;
                }
                None => match crate::publisher::get_publisher(name) {
                    Some(publisher) => Box::new(publisher.inner()),
                    None => {
                        return Err(anyhow!(
                            "[route:{route_name}] Referenced endpoint '{name}' not found"
                        ));
                    }
                },
            },
            EndpointType::Null => Box::new(NullPublisher),
        };
        // A registered publisher is gated where it was built, shared by every route.
        let mut publisher = if matches!(endpoint.endpoint_type, EndpointType::Ref(_)) {
            base
        } else {
            crate::support::send_limit::limit(base)
        };
        let mut dead_letters = false;
        for step in steps(&endpoint.middlewares)? {
            dead_letters |= step.factory.dead_letters(&step.config);
            publisher = step
                .factory
                .apply_publisher(publisher, route_name, &step.config)
                .await?;
        }
        let publisher: Arc<dyn MessagePublisher> = publisher.into();
        Ok(match &endpoint.handler {
            Some(handler) => Arc::new(
                crate::command_handler::CommandPublisher::new(publisher, handler.clone())
                    .with_rejects(
                        dead_letters.then_some(crate::command_handler::Rejects::Unclaimed),
                    ),
            ),
            None => publisher,
        })
    })
}

pub(crate) fn endpoint_label(endpoint: &Endpoint) -> String {
    match &endpoint.endpoint_type {
        EndpointType::Custom { name, .. } => name.clone(),
        EndpointType::Ref(name) => format!("ref:{name}"),
        EndpointType::Null => "null".to_string(),
    }
}

/// Whether the output's middlewares retry and dead-letter failed sends, as their factories say.
pub(crate) fn retries_and_dead_letters(
    route_name: &str,
    endpoint: &Endpoint,
) -> Result<(bool, bool)> {
    let endpoint = crate::route::resolve_output(endpoint, route_name)?;
    let steps = steps(&endpoint.middlewares)?;
    let any = |says: fn(&dyn CustomMiddlewareFactory, &serde_json::Value) -> bool| {
        steps
            .iter()
            .any(|step| says(step.factory.as_ref(), &step.config))
    };
    Ok((any(|f, c| f.retries(c)), any(|f, c| f.dead_letters(c))))
}

fn factory(
    name: &str,
    config: &serde_json::Value,
    route_name: &str,
) -> Result<Arc<dyn CustomEndpointFactory>> {
    let factory = endpoint_factory_or_plugin(name, get_endpoint_factory(name))?;
    crate::support::config_schema::check_endpoint_config(name, config)
        .with_context(|| format!("[route:{route_name}]"))?;
    Ok(factory)
}

/// One layer of middlewares: a factory and the config it gets.
struct Step {
    factory: Arc<dyn CustomMiddlewareFactory>,
    config: serde_json::Value,
}

/// The middlewares in config order. Consecutive ones without a factory of their own name
/// become one `builtin_middleware` step, with their list as its config.
fn steps(middlewares: &[Middleware]) -> Result<Vec<Step>> {
    let mut steps = Vec::with_capacity(middlewares.len());
    let mut builtin: Vec<serde_json::Value> = Vec::new();
    for middleware in middlewares {
        let Middleware::Custom { name, config } = middleware;
        match find_middleware_factory(name)? {
            Some(factory) => {
                flush_builtin(&mut steps, &mut builtin)?;
                steps.push(Step {
                    factory,
                    config: config.clone(),
                });
            }
            None => builtin.push(serde_json::json!({ name.as_str(): config })),
        }
    }
    flush_builtin(&mut steps, &mut builtin)?;
    Ok(steps)
}

fn flush_builtin(steps: &mut Vec<Step>, builtin: &mut Vec<serde_json::Value>) -> Result<()> {
    if builtin.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = builtin
        .iter()
        .filter_map(|entry| entry.as_object()?.keys().next().cloned())
        .collect();
    let factory = custom_middleware_factory(BUILTIN_MIDDLEWARE_PLUGIN).with_context(|| {
        format!(
            "no factory for the middlewares {}, and no plugin that applies built-in middlewares",
            names.join(", ")
        )
    })?;
    steps.push(Step {
        factory,
        config: serde_json::Value::Array(std::mem::take(builtin)),
    });
    Ok(())
}
