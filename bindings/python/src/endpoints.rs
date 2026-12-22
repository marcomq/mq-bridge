//! Endpoints written in Python, called on a worker thread of their own.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use super::json::{json_to_python, python_to_json_bytes};
use super::middleware::py_middleware_filter;
use super::{Message, NonRetryableError, RetryableError, message_input_to_canonical};
use ::mq_bridge as core;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use core::traits::{MessageConsumer, MessageDisposition};
use core::{CanonicalMessage, SentBatch};
use pyo3::exceptions::PyAttributeError;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyList};
use tokio::sync::oneshot;
use tracing::error;

/// Which methods the host object implements, probed once when it is built so a
/// misconfigured route fails at startup instead of at first message.
pub(super) struct PyEndpointCapabilities {
    consumer: bool,
    publisher: bool,
    pub(super) on_receive: bool,
    pub(super) on_send: bool,
    /// Media types listed in `packed_formats`: blocks the output takes as one message.
    packed_formats: Vec<String>,
}

pub(super) enum PyEndpointCall {
    Receive(usize),
    Commit(Vec<&'static str>),
    Send(Vec<CanonicalMessage>),
    /// Middleware hook on the way in from a consumer.
    OnReceive(Vec<CanonicalMessage>),
    /// Middleware hook on the way out to a publisher.
    OnSend(Vec<CanonicalMessage>),
    Close,
}

pub(super) enum PyEndpointOutcome {
    Messages(Vec<CanonicalMessage>),
    /// One slot per input message: `None` means the middleware dropped it.
    Filtered(Vec<Option<CanonicalMessage>>),
    EndOfStream,
    Done,
}

/// How a Python exception classifies. `RetryableError`/`NonRetryableError` are the
/// same markers the handler path honours; anything else is unclassified and each
/// side picks its own default.
#[derive(Clone, Copy, Eq, PartialEq)]
enum PyEndpointErrorKind {
    Retryable,
    NonRetryable,
    Unclassified,
}

pub(super) struct PyEndpointFailure {
    message: String,
    kind: PyEndpointErrorKind,
}

impl PyEndpointFailure {
    fn gone(label: &str, detail: impl fmt::Display) -> Self {
        Self {
            message: format!("Python endpoint worker for '{label}' is unavailable: {detail}"),
            kind: PyEndpointErrorKind::Unclassified,
        }
    }

    /// A failed read is a transport problem by default, so the route reconnects.
    /// `NonRetryableError` opts out: the route shuts down instead of re-reading a
    /// message that cannot heal.
    pub(super) fn into_consumer_error(self) -> core::errors::ConsumerError {
        match self.kind {
            PyEndpointErrorKind::NonRetryable => {
                core::errors::ConsumerError::Permanent(anyhow!(self.message))
            }
            _ => core::errors::ConsumerError::Connection(anyhow!(self.message)),
        }
    }

    /// A failed write is non-retryable by default, matching Python handlers, so
    /// `dlq` catches it and `retry` does not spin on it.
    pub(super) fn into_publisher_error(self) -> core::errors::PublisherError {
        match self.kind {
            PyEndpointErrorKind::Retryable => {
                core::errors::PublisherError::Retryable(anyhow!(self.message))
            }
            _ => core::errors::PublisherError::NonRetryable(anyhow!(self.message)),
        }
    }
}

struct PyEndpointRequest {
    call: PyEndpointCall,
    reply_tx: oneshot::Sender<Result<PyEndpointOutcome, PyEndpointFailure>>,
}

/// Owns one Python endpoint object on a dedicated thread. Every call into the
/// object — construction included — runs there, so the route's tokio workers
/// never block acquiring the GIL, and the host object never sees concurrent calls
/// even when the route runs with `concurrency > 1`.
pub(super) struct PyEndpointWorker {
    pub(super) label: String,
    tx: std::sync::mpsc::Sender<PyEndpointRequest>,
    /// Guards `close()` so the host object sees it at most once, whether it comes
    /// from an explicit close or from the worker being dropped.
    closed: std::sync::atomic::AtomicBool,
}

impl PyEndpointWorker {
    pub(super) fn spawn(
        label: String,
        factory: Py<PyAny>,
        route_name: String,
        config: serde_json::Value,
    ) -> anyhow::Result<(Self, PyEndpointCapabilities)> {
        let (tx, rx) = std::sync::mpsc::channel::<PyEndpointRequest>();
        let (init_tx, init_rx) =
            std::sync::mpsc::channel::<Result<PyEndpointCapabilities, String>>();
        let thread_label = label.clone();
        thread::Builder::new()
            .name(format!("mqb-py-endpoint-{label}"))
            .spawn(move || {
                let built = Python::attach(|py| -> PyResult<(Py<PyAny>, PyEndpointCapabilities)> {
                    let config = json_to_python(py, &config)?;
                    let endpoint = factory.bind(py).call1((route_name.as_str(), config))?;
                    let capabilities = PyEndpointCapabilities {
                        consumer: endpoint.hasattr("receive_batch")?,
                        publisher: endpoint.hasattr("send_batch")?,
                        on_receive: endpoint.hasattr("on_receive")?,
                        on_send: endpoint.hasattr("on_send")?,
                        packed_formats: match endpoint.getattr("packed_formats") {
                            Ok(formats) => formats.extract()?,
                            Err(err) if err.is_instance_of::<PyAttributeError>(py) => Vec::new(),
                            Err(err) => return Err(err),
                        },
                    };
                    Ok((endpoint.unbind(), capabilities))
                });
                let endpoint = match built {
                    Ok((endpoint, capabilities)) => {
                        let _ = init_tx.send(Ok(capabilities));
                        endpoint
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                while let Ok(request) = rx.recv() {
                    let result = Python::attach(|py| {
                        run_py_endpoint_call(py, &endpoint, &thread_label, request.call)
                    });
                    let _ = request.reply_tx.send(result);
                }
            })
            .with_context(|| format!("failed to spawn Python endpoint thread for '{label}'"))?;

        let capabilities = init_rx
            .recv()
            .map_err(|_| anyhow!("Python endpoint factory for '{label}' died during construction"))?
            .map_err(|err| anyhow!("Python endpoint factory for '{label}' failed: {err}"))?;
        Ok((
            Self {
                label,
                tx,
                closed: std::sync::atomic::AtomicBool::new(false),
            },
            capabilities,
        ))
    }

    /// Claims the right to close, so only the first caller reaches the host.
    fn claim_close(&self) -> bool {
        !self.closed.swap(true, Ordering::SeqCst)
    }

    pub(super) async fn call(
        &self,
        call: PyEndpointCall,
    ) -> Result<PyEndpointOutcome, PyEndpointFailure> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if let Err(err) = self.tx.send(PyEndpointRequest { call, reply_tx }) {
            return Err(PyEndpointFailure::gone(&self.label, err));
        }
        match reply_rx.await {
            Ok(result) => result,
            Err(err) => Err(PyEndpointFailure::gone(&self.label, err)),
        }
    }
}

impl Drop for PyEndpointWorker {
    /// A route can tear down without anyone calling `close()` — a host object
    /// holding a broker connection still needs to hear about it. The reply is
    /// dropped, but the worker thread runs the call before it sees that.
    fn drop(&mut self) {
        if !self.claim_close() {
            return;
        }
        let (reply_tx, _reply_rx) = oneshot::channel();
        let _ = self.tx.send(PyEndpointRequest {
            call: PyEndpointCall::Close,
            reply_tx,
        });
    }
}

fn run_py_endpoint_call(
    py: Python<'_>,
    endpoint: &Py<PyAny>,
    label: &str,
    call: PyEndpointCall,
) -> Result<PyEndpointOutcome, PyEndpointFailure> {
    let endpoint = endpoint.bind(py);
    // Only a read may end the stream. A `StopIteration` escaping a send or a
    // middleware hook is an ordinary bug, and treating it as end-of-stream
    // would silently ack a batch that was never delivered.
    let ends_stream = matches!(call, PyEndpointCall::Receive(_));
    let result = match call {
        PyEndpointCall::Receive(max_messages) => endpoint
            .call_method1("receive_batch", (max_messages,))
            .and_then(|batch| py_endpoint_batch_to_outcome(&batch)),
        // `commit` and `close` are optional; without them the endpoint is
        // fire-and-forget, which is all a simple source or sink needs.
        PyEndpointCall::Commit(dispositions) => {
            py_endpoint_optional_call(endpoint, "commit", |method| method.call1((dispositions,)))
        }
        PyEndpointCall::Send(messages) => py_endpoint_send(py, endpoint, messages),
        PyEndpointCall::OnReceive(messages) => {
            py_middleware_filter(py, endpoint, "on_receive", messages)
        }
        PyEndpointCall::OnSend(messages) => py_middleware_filter(py, endpoint, "on_send", messages),
        PyEndpointCall::Close => {
            py_endpoint_optional_call(endpoint, "close", |method| method.call0())
        }
    };
    match result {
        Ok(outcome) => Ok(outcome),
        // The host signals "this source is finished" by raising StopIteration.
        Err(err) if ends_stream && err.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => {
            Ok(PyEndpointOutcome::EndOfStream)
        }
        Err(err) => Err(py_endpoint_failure(py, label, err)),
    }
}

fn py_endpoint_optional_call<'py>(
    endpoint: &Bound<'py, PyAny>,
    name: &str,
    call: impl FnOnce(Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<PyEndpointOutcome> {
    match endpoint.getattr(name) {
        Ok(method) => call(method).map(|_| PyEndpointOutcome::Done),
        Err(err) if err.is_instance_of::<PyAttributeError>(endpoint.py()) => {
            Ok(PyEndpointOutcome::Done)
        }
        Err(err) => Err(err),
    }
}

fn py_endpoint_send(
    py: Python<'_>,
    endpoint: &Bound<'_, PyAny>,
    messages: Vec<CanonicalMessage>,
) -> PyResult<PyEndpointOutcome> {
    let batch = PyList::empty(py);
    for message in &messages {
        batch.append(Py::new(py, Message::from_canonical(message))?)?;
    }
    endpoint.call_method1("send_batch", (batch,))?;
    Ok(PyEndpointOutcome::Done)
}

/// Interpret what `receive_batch` returned. `None` or an empty sequence means
/// "nothing right now" — the route backs off and retries, and under
/// `exit_on_empty` treats it as the drain signal. End of stream is a separate
/// thing the host signals by raising `StopIteration`.
fn py_endpoint_batch_to_outcome(batch: &Bound<'_, PyAny>) -> PyResult<PyEndpointOutcome> {
    if batch.is_none() {
        return Ok(PyEndpointOutcome::Messages(Vec::new()));
    }
    let mut messages = Vec::new();
    for item in batch.try_iter()? {
        messages.push(py_endpoint_item_to_canonical(&item?)?);
    }
    Ok(PyEndpointOutcome::Messages(messages))
}

/// Accepts anything a Python endpoint may reasonably yield: a `Message`, a
/// bytes-like payload, a `str`, or any JSON-encodable value.
pub(super) fn py_endpoint_item_to_canonical(item: &Bound<'_, PyAny>) -> PyResult<CanonicalMessage> {
    if let Ok(message) = message_input_to_canonical(item, None) {
        return Ok(message);
    }
    if let Ok(text) = item.extract::<String>() {
        return Ok(CanonicalMessage::from(text));
    }
    Ok(CanonicalMessage::from_vec(python_to_json_bytes(item)?))
}

fn py_endpoint_failure(py: Python<'_>, label: &str, err: PyErr) -> PyEndpointFailure {
    error!(endpoint = %label, "Python endpoint raised an exception: {err}");
    let kind = if err.is_instance_of::<RetryableError>(py) {
        PyEndpointErrorKind::Retryable
    } else if err.is_instance_of::<NonRetryableError>(py) {
        PyEndpointErrorKind::NonRetryable
    } else {
        PyEndpointErrorKind::Unclassified
    };
    PyEndpointFailure {
        message: format!("Python endpoint '{label}' failed: {err}"),
        kind,
    }
}

pub(super) struct PyEndpointFactory {
    pub(super) name: String,
    pub(super) factory: Py<PyAny>,
}

impl fmt::Debug for PyEndpointFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PyEndpointFactory")
            .field("name", &self.name)
            .finish()
    }
}

impl PyEndpointFactory {
    /// Builds one host object. Runs on a blocking thread because the Python
    /// factory may open a real connection, and the first thing it does is take
    /// the GIL.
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
impl core::traits::CustomEndpointFactory for PyEndpointFactory {
    async fn create_consumer(
        &self,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn MessageConsumer>> {
        let (worker, capabilities) = self.build(route_name, config).await?;
        if !capabilities.consumer {
            // A missing method is a config error, not a transport blip. The
            // route only stops retrying if it can downcast to `Permanent`.
            return Err(anyhow::Error::new(core::errors::ConsumerError::Permanent(
                anyhow!(
                    "Python endpoint '{}' has no receive_batch(max_messages) method, so it cannot be used as an input",
                    self.name
                ),
            )));
        }
        Ok(Box::new(PyEndpointConsumer { worker }))
    }

    async fn create_publisher(
        &self,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn core::traits::MessagePublisher>> {
        let (worker, capabilities) = self.build(route_name, config).await?;
        if !capabilities.publisher {
            return Err(anyhow::Error::new(
                core::errors::ProcessingError::NonRetryable(anyhow!(
                    "Python endpoint '{}' has no send_batch(messages) method, so it cannot be used as an output",
                    self.name
                )),
            ));
        }
        Ok(Box::new(PyEndpointPublisher {
            worker,
            packed_formats: capabilities.packed_formats,
        }))
    }
}

struct PyEndpointConsumer {
    worker: Arc<PyEndpointWorker>,
}

#[async_trait]
impl MessageConsumer for PyEndpointConsumer {
    async fn receive_batch(
        &mut self,
        max_messages: usize,
    ) -> Result<core::ReceivedBatch, core::errors::ConsumerError> {
        match self
            .worker
            .call(PyEndpointCall::Receive(max_messages))
            .await
        {
            Ok(PyEndpointOutcome::Messages(messages)) => {
                if messages.is_empty() {
                    return Ok(core::ReceivedBatch::empty());
                }
                let worker = Arc::clone(&self.worker);
                let commit: core::traits::BatchCommitFunc = Box::new(move |dispositions| {
                    let names = dispositions.iter().map(disposition_name).collect();
                    Box::pin(async move {
                        match worker.call(PyEndpointCall::Commit(names)).await {
                            Ok(_) => Ok(()),
                            Err(failure) => Err(anyhow!(failure.message)),
                        }
                    })
                });
                Ok(core::ReceivedBatch { messages, commit })
            }
            Ok(PyEndpointOutcome::EndOfStream) => Err(core::errors::ConsumerError::EndOfStream),
            Ok(PyEndpointOutcome::Done) | Ok(PyEndpointOutcome::Filtered(_)) => {
                Ok(core::ReceivedBatch::empty())
            }
            Err(failure) => Err(failure.into_consumer_error()),
        }
    }

    async fn close(&mut self) -> anyhow::Result<()> {
        if !self.worker.claim_close() {
            return Ok(());
        }
        match self.worker.call(PyEndpointCall::Close).await {
            Ok(_) => Ok(()),
            Err(failure) => Err(anyhow!(failure.message)),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct PyEndpointPublisher {
    worker: Arc<PyEndpointWorker>,
    packed_formats: Vec<String>,
}

#[async_trait]
impl core::traits::MessagePublisher for PyEndpointPublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, core::errors::PublisherError> {
        match self.worker.call(PyEndpointCall::Send(messages)).await {
            Ok(_) => Ok(SentBatch::Ack),
            Err(failure) => Err(failure.into_publisher_error()),
        }
    }

    fn accepts_packed(&self, format: &str) -> core::traits::PackSupport {
        if self.packed_formats.iter().any(|f| f == format) {
            return core::traits::PackSupport::Accept;
        }
        core::traits::PackSupport::Unsupported(
            format!(
                "Python endpoint '{}' does not list {format} in packed_formats",
                self.worker.label
            )
            .into(),
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The string a `MessageDisposition` is reported as to a Python `commit`.
/// A `Reply` payload is not delivered to host endpoints yet; it acks.
fn disposition_name(disposition: &MessageDisposition) -> &'static str {
    match disposition {
        MessageDisposition::Ack | MessageDisposition::Reply(_) => "ack",
        MessageDisposition::Nack => "nack",
    }
}
