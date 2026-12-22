//! Middlewares written in Python.

use std::fmt;
use std::sync::Arc;

use super::Message;
use super::endpoints::{
    PyEndpointCall, PyEndpointCapabilities, PyEndpointFailure, PyEndpointOutcome, PyEndpointWorker,
    py_endpoint_item_to_canonical,
};
use ::mq_bridge as core;
use anyhow::anyhow;
use async_trait::async_trait;
use core::traits::{MessageConsumer, MessageDisposition};
use core::{CanonicalMessage, SentBatch};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyList};

/// Run a middleware hook over a batch. The host returns one slot per input
/// message: a message (kept, possibly rewritten) or `None` (dropped). Keeping
/// the length fixed is what lets the commit stay aligned with the source batch.
pub(super) fn py_middleware_filter(
    py: Python<'_>,
    endpoint: &Bound<'_, PyAny>,
    method: &str,
    messages: Vec<CanonicalMessage>,
) -> PyResult<PyEndpointOutcome> {
    let expected = messages.len();
    let batch = PyList::empty(py);
    for message in &messages {
        batch.append(Py::new(py, Message::from_canonical(message))?)?;
    }
    let result = endpoint.call_method1(method, (batch,))?;
    let mut kept = Vec::with_capacity(expected);
    for item in result.try_iter()? {
        let item = item?;
        if item.is_none() {
            kept.push(None);
        } else {
            kept.push(Some(py_endpoint_item_to_canonical(&item)?));
        }
    }
    if kept.len() != expected {
        return Err(PyValueError::new_err(format!(
            "{method} returned {} items for a batch of {expected}; return one item per message (None to drop it)",
            kept.len()
        )));
    }
    Ok(PyEndpointOutcome::Filtered(kept))
}

pub(super) struct PyMiddlewareFactory {
    pub(super) name: String,
    pub(super) factory: Py<PyAny>,
}

impl fmt::Debug for PyMiddlewareFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PyMiddlewareFactory")
            .field("name", &self.name)
            .finish()
    }
}

impl PyMiddlewareFactory {
    async fn build(
        &self,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<(Arc<PyEndpointWorker>, PyEndpointCapabilities)> {
        let label = format!("{}:{}", self.name, route_name);
        let factory = Python::attach(|py| self.factory.clone_ref(py));
        let route_name = route_name.to_string();
        let config = config.clone();
        let (worker, capabilities) = tokio::task::spawn_blocking(move || {
            PyEndpointWorker::spawn(label, factory, route_name, config)
        })
        .await??;
        Ok((Arc::new(worker), capabilities))
    }
}

#[async_trait]
impl core::traits::CustomMiddlewareFactory for PyMiddlewareFactory {
    async fn apply_consumer(
        &self,
        consumer: Box<dyn MessageConsumer>,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        let (worker, capabilities) = self.build(route_name, config).await?;
        // Matching the trait's own default: a middleware that does not implement
        // this side simply passes through.
        if !capabilities.on_receive {
            return Ok(consumer);
        }
        Ok(Box::new(PyMiddlewareConsumer {
            inner: consumer,
            worker,
        }))
    }

    async fn apply_publisher(
        &self,
        publisher: Box<dyn core::traits::MessagePublisher>,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn core::traits::MessagePublisher>> {
        let (worker, capabilities) = self.build(route_name, config).await?;
        if !capabilities.on_send {
            return Ok(publisher);
        }
        Ok(Box::new(PyMiddlewarePublisher {
            inner: publisher,
            worker,
        }))
    }
}

struct PyMiddlewareConsumer {
    inner: Box<dyn MessageConsumer>,
    worker: Arc<PyEndpointWorker>,
}

#[async_trait]
impl MessageConsumer for PyMiddlewareConsumer {
    async fn receive_batch(
        &mut self,
        max_messages: usize,
    ) -> Result<core::ReceivedBatch, core::errors::ConsumerError> {
        // Keep pulling until something survives the filter. Returning an empty
        // batch here would be read as "the source is drained" and would end an
        // `exit_on_empty` route early; only the inner consumer may say that.
        loop {
            let batch = self.inner.receive_batch(max_messages).await?;
            if batch.messages.is_empty() {
                return Ok(batch);
            }
            let outcome = self
                .worker
                .call(PyEndpointCall::OnReceive(batch.messages))
                .await
                .map_err(PyEndpointFailure::into_consumer_error)?;
            // `on_receive` always yields one slot per message; anything else is
            // a bug here, and swallowing it would drop the batch silently.
            let PyEndpointOutcome::Filtered(results) = outcome else {
                return Err(core::errors::ConsumerError::Permanent(anyhow!(
                    "Python middleware '{}' on_receive returned an unexpected result",
                    self.worker.label
                )));
            };

            let mut kept = Vec::with_capacity(results.len());
            let mut keep_flags = Vec::with_capacity(results.len());
            for result in results {
                keep_flags.push(result.is_some());
                if let Some(message) = result {
                    kept.push(message);
                }
            }

            let inner_commit = batch.commit;
            if kept.is_empty() {
                // The route will never commit a batch it never sees, so ack the
                // dropped messages here or the source redelivers them forever.
                let dispositions = vec![MessageDisposition::Ack; keep_flags.len()];
                inner_commit(dispositions)
                    .await
                    .map_err(core::errors::ConsumerError::Connection)?;
                continue;
            }

            // The route only sees the kept messages, so expand its dispositions
            // back to one per source message, acking the ones we dropped.
            let commit: core::traits::BatchCommitFunc = Box::new(move |dispositions| {
                let mut kept_dispositions = dispositions.into_iter();
                let expanded: Vec<MessageDisposition> = keep_flags
                    .iter()
                    .map(|keep| {
                        if *keep {
                            kept_dispositions.next().unwrap_or(MessageDisposition::Ack)
                        } else {
                            MessageDisposition::Ack
                        }
                    })
                    .collect();
                inner_commit(expanded)
            });
            return Ok(core::ReceivedBatch {
                messages: kept,
                commit,
            });
        }
    }

    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.inner.set_exit_on_empty(exit_on_empty);
    }

    fn set_redelivery_needed(&mut self, needed: bool) {
        self.inner.set_redelivery_needed(needed);
    }

    fn on_connect_hook(&self) -> Option<core::traits::BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_connect_hook()
    }

    fn on_disconnect_hook(&self) -> Option<core::traits::BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_disconnect_hook()
    }

    async fn status(&self) -> core::traits::EndpointStatus {
        self.inner.status().await
    }

    fn commit_requires_order(&self) -> bool {
        self.inner.commit_requires_order()
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        self.inner.close().await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct PyMiddlewarePublisher {
    inner: Box<dyn core::traits::MessagePublisher>,
    worker: Arc<PyEndpointWorker>,
}

#[async_trait]
impl core::traits::MessagePublisher for PyMiddlewarePublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, core::errors::PublisherError> {
        let outcome = self
            .worker
            .call(PyEndpointCall::OnSend(messages))
            .await
            .map_err(PyEndpointFailure::into_publisher_error)?;
        // Acking here without sending would lose the batch, so treat anything
        // other than a filter result as a failure.
        let PyEndpointOutcome::Filtered(results) = outcome else {
            return Err(core::errors::PublisherError::NonRetryable(anyhow!(
                "Python middleware '{}' on_send returned an unexpected result",
                self.worker.label
            )));
        };
        let kept: Vec<CanonicalMessage> = results.into_iter().flatten().collect();
        if kept.is_empty() {
            return Ok(SentBatch::Ack);
        }
        self.inner.send_batch(kept).await
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.inner.flush().await
    }

    fn requires_ordered_publish(&self) -> bool {
        self.inner.requires_ordered_publish()
    }

    fn deferred_commit_interval(&self) -> Option<std::time::Duration> {
        self.inner.deferred_commit_interval()
    }

    fn on_connect_hook(&self) -> Option<core::traits::BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_connect_hook()
    }

    fn on_disconnect_hook(&self) -> Option<core::traits::BoxFuture<'_, anyhow::Result<()>>> {
        self.inner.on_disconnect_hook()
    }

    async fn status(&self) -> core::traits::EndpointStatus {
        self.inner.status().await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
