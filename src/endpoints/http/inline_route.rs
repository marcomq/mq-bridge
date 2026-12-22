//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Runs an `http` route whose output answers at once, without the route's workers.

use crate::endpoints::{create_publisher_from_route, handler_prefers_batches};
use crate::models::Middleware;
use crate::traits::MessagePublisher;
use std::sync::Arc;

pub(crate) async fn run_http_inline_response_fast_path(
    route: &crate::models::Route,
    name: &str,
    shutdown_rx: async_channel::Receiver<()>,
    ready_tx: Option<async_channel::Sender<()>>,
    http_config: crate::models::HttpConfig,
) -> anyhow::Result<bool> {
    let publisher = create_publisher_from_route(name, &route.output).await?;
    // A batching handler gets the requests that arrive while a batch is in flight as its next batch.
    let publisher: Arc<dyn MessagePublisher> = if handler_prefers_batches(&route.output) {
        let config = crate::models::BufferMiddleware::new(route.options.batch_size, 0);
        Arc::new(crate::middleware::buffer::BufferPublisher::new(
            Box::new(publisher),
            &config,
        )?)
    } else {
        publisher
    };
    let route_headers = (route.output.middlewares.iter())
        .filter_map(|middleware| match middleware {
            Middleware::Metadata(config) => Some(config.set_names()),
            _ => None,
        })
        .flatten()
        .collect();
    let consumer =
        super::HttpConsumer::new_inline(&http_config, Some(publisher.clone()), route_headers)
            .await?;

    if let Err(err) = crate::route::run_publisher_connect_hook(name, &publisher).await {
        crate::route::run_publisher_disconnect_hook(
            name,
            &publisher,
            crate::traits::DisconnectOutcome::Failed,
        )
        .await;
        return Err(err);
    }
    if let Err(err) = crate::route::run_consumer_connect_hook(name, &consumer).await {
        crate::route::run_consumer_disconnect_hook(name, &consumer).await;
        crate::route::run_publisher_disconnect_hook(
            name,
            &publisher,
            crate::traits::DisconnectOutcome::Failed,
        )
        .await;
        return Err(err);
    }

    tracing::info!(
        route = name,
        has_output_handler = route.output.handler.is_some(),
        output_middlewares = route.output.middlewares.len(),
        "Running HTTP inline response fast path; bypassing the normal route consumer/worker/disposition pipeline while keeping the output publisher chain active"
    );
    tracing::debug!(
        route = name,
        "HTTP inline response fast path differences: no input middlewares, no fire-and-forget, only buffer/delay/limiter/metadata/metrics output middlewares allowed, and unchanged request metadata is not echoed back as response headers"
    );
    if let Some(tx) = ready_tx {
        let _ = tx.send(()).await;
    }

    let stopped = shutdown_rx.recv().await.is_ok();
    if stopped {
        tracing::info!(
            "Shutdown signal received in HTTP inline response runner for route '{}'.",
            name
        );
    }
    crate::route::run_consumer_disconnect_hook(name, &consumer).await;
    // This runner only ever ends on shutdown: an HTTP listener has no natural end.
    crate::route::run_publisher_disconnect_hook(
        name,
        &publisher,
        crate::traits::DisconnectOutcome::Stopped,
    )
    .await;
    Ok(true)
}

pub(crate) fn output_middlewares_allow_http_inline_fast_path(middlewares: &[Middleware]) -> bool {
    middlewares.iter().all(|middleware| {
        matches!(
            middleware,
            Middleware::Buffer(_)
                | Middleware::Delay(_)
                | Middleware::Limiter(_)
                | Middleware::Metadata(_)
                | Middleware::Metrics(_)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_http_inline_fast_path_allows_simple_output_publisher_middlewares() {
        assert!(output_middlewares_allow_http_inline_fast_path(&[
            Middleware::Buffer(crate::models::BufferMiddleware {
                max_messages: 16,
                max_delay_ms: 0,
            }),
            Middleware::Delay(crate::models::DelayMiddleware { delay_ms: 0 }),
            Middleware::Limiter(crate::models::LimiterMiddleware {
                messages_per_second: 1_000_000.0,
            }),
            Middleware::Metadata(Default::default()),
        ]));

        assert!(!output_middlewares_allow_http_inline_fast_path(&[
            Middleware::Retry(crate::models::RetryMiddleware::default()),
        ]));
        assert!(!output_middlewares_allow_http_inline_fast_path(&[
            Middleware::Dlq(Box::default()),
        ]));
    }
}
