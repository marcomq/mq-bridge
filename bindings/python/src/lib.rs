#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
#[cfg(test)]
use std::fs;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use ::mq_bridge as core;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use core::canonical_message::format_message_id;
use core::endpoints::memory::MemoryConsumer;
use core::models::Endpoint;
use core::traits::{Handler, MessageConsumer, MessageDisposition};
use core::type_handler::TypeHandler;
use core::{
    CanonicalMessage, Handled, HandlerError, Publisher as CorePublisher, Route as CoreRoute, Sent,
    SentBatch,
};
use mq_bridge_bindings_common as common;
use pyo3::conversion::IntoPyObjectExt;
use pyo3::create_exception;
use pyo3::exceptions::{PyAttributeError, PyException, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyAny, PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyModule, PySet, PyString,
    PyTuple, PyType,
};
use serde::de::{DeserializeSeed, Error as DeError, MapAccess, SeqAccess, Visitor};
use serde::ser::{Error as SerError, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value as JsonValue;
use tokio::runtime::Runtime;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tracing::error;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const MAX_JSON_DEPTH: usize = 64;
/// How often a blocking `run()`/`join()` checks whether the route ended on its own.
const ROUTE_END_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How often a blocking `run()`/`join()` returns to Python to run signal handlers.
const SIGNAL_CHECK_INTERVAL: Duration = Duration::from_millis(50);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(5);

static PYTHON_HANDLER_CONCURRENCY: OnceLock<Option<Arc<Semaphore>>> = OnceLock::new();
static ACTIVE_ROUTE_NAMES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

create_exception!(mq_bridge, RetryableError, PyException);
create_exception!(mq_bridge, NonRetryableError, PyException);

#[derive(Default)]
struct RouteRunState {
    running: bool,
    /// Runs started and runs ended, so `stop()` waits for its own run, not a later one.
    started: u64,
    ended: u64,
    stop_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<thread::JoinHandle<()>>,
    /// Set when a route started with `start()` ended on a permanent failure, so
    /// `join()` can report the cause instead of returning as if it had stopped
    /// cleanly. Taken by `join()`.
    failure: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum PythonHandlerMode {
    Message,
    Json,
    /// One call per batch with a list of `Message`s, returning one result per message.
    Batch,
}

#[derive(Clone)]
struct PythonHandler {
    label: String,
    mode: PythonHandlerMode,
    executor: PythonHandlerExecutor,
}

#[derive(Clone)]
enum PythonHandlerExecutor {
    Worker(Arc<PythonWorker>),
    Direct(Arc<Py<PyAny>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PythonHandlerExecutorMode {
    Worker,
    Direct,
}

struct PythonWorker {
    tx: std::sync::mpsc::Sender<PythonWorkerRequest>,
}

struct PythonWorkerRequest {
    messages: Vec<CanonicalMessage>,
    reply_tx: oneshot::Sender<Vec<HandlerOutcome>>,
    permit: Option<OwnedSemaphorePermit>,
}

/// What a handler call produced for one message: its result, or the channel on which the
/// asyncio loop sends it once the handler's coroutine is done.
enum HandlerOutcome {
    Ready(Result<Handled, HandlerError>),
    Pending(oneshot::Receiver<Result<Handled, HandlerError>>),
}

impl PythonHandler {
    fn message(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Message, callable)
    }

    fn json(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Json, callable)
    }

    fn batch(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Batch, callable)
    }

    fn new(label: impl Into<String>, mode: PythonHandlerMode, callable: Py<PyAny>) -> Self {
        Self::with_executor_mode(label, mode, callable, python_handler_executor_mode())
    }

    fn with_executor_mode(
        label: impl Into<String>,
        mode: PythonHandlerMode,
        callable: Py<PyAny>,
        executor_mode: PythonHandlerExecutorMode,
    ) -> Self {
        let label = label.into();
        let executor = match executor_mode {
            PythonHandlerExecutorMode::Worker => PythonHandlerExecutor::Worker(Arc::new(
                PythonWorker::spawn(label.clone(), mode, callable),
            )),
            PythonHandlerExecutorMode::Direct => PythonHandlerExecutor::Direct(Arc::new(callable)),
        };
        Self {
            label,
            mode,
            executor,
        }
    }

    async fn invoke_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Vec<Result<Handled, HandlerError>> {
        let len = messages.len();
        let permit = if let Some(semaphore) = python_handler_semaphore() {
            match semaphore.acquire_owned().await {
                Ok(permit) => Some(permit),
                Err(err) => {
                    let error =
                        HandlerError::NonRetryable(anyhow!("Python handler limit failed: {err}"));
                    return std::iter::repeat_with(|| {
                        Err(HandlerError::NonRetryable(anyhow!(error.to_string())))
                    })
                    .take(len)
                    .collect();
                }
            }
        } else {
            None
        };

        let outcomes = match &self.executor {
            PythonHandlerExecutor::Worker(worker) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                if let Err(err) = worker.tx.send(PythonWorkerRequest {
                    messages,
                    reply_tx,
                    permit,
                }) {
                    let error = HandlerError::NonRetryable(anyhow!(
                        "Python handler worker unavailable for '{}': {}",
                        self.label,
                        err
                    ));
                    return std::iter::repeat_with(|| {
                        Err(HandlerError::NonRetryable(anyhow!(error.to_string())))
                    })
                    .take(len)
                    .collect();
                }

                match reply_rx.await {
                    Ok(outcomes) => outcomes,
                    Err(err) => {
                        return std::iter::repeat_with(|| {
                            Err(HandlerError::NonRetryable(anyhow!(
                                "Python handler worker failed for '{}': {err}",
                                self.label
                            )))
                        })
                        .take(len)
                        .collect();
                    }
                }
            }
            PythonHandlerExecutor::Direct(callable) => {
                let _permit = permit;
                invoke_python_handler_many(callable.as_ref(), self.mode, &self.label, messages)
            }
        };

        // Without coroutines there is nothing to wait for; `collect` can reuse the allocation.
        if !outcomes
            .iter()
            .any(|outcome| matches!(outcome, HandlerOutcome::Pending(_)))
        {
            return outcomes
                .into_iter()
                .filter_map(|outcome| match outcome {
                    HandlerOutcome::Ready(result) => Some(result),
                    HandlerOutcome::Pending(_) => None,
                })
                .collect();
        }

        // The permit is free by now: a suspended coroutine does not occupy the interpreter.
        let mut results = Vec::with_capacity(len);
        for outcome in outcomes {
            results.push(match outcome {
                HandlerOutcome::Ready(result) => result,
                HandlerOutcome::Pending(reply_rx) => reply_rx.await.unwrap_or_else(|_| {
                    Err(HandlerError::NonRetryable(anyhow!(
                        "asyncio loop dropped the handler call for '{}'",
                        self.label
                    )))
                }),
            });
        }
        results
    }
}

fn python_handler_executor_mode() -> PythonHandlerExecutorMode {
    match std::env::var("MQ_BRIDGE_PY_HANDLER_EXECUTOR") {
        Ok(value) => parse_python_handler_executor_mode(Some(value.as_str())),
        Err(_) => PythonHandlerExecutorMode::Worker,
    }
}

fn parse_python_handler_executor_mode(value: Option<&str>) -> PythonHandlerExecutorMode {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if value.eq_ignore_ascii_case("direct") => PythonHandlerExecutorMode::Direct,
        Some(value) if value.eq_ignore_ascii_case("worker") => PythonHandlerExecutorMode::Worker,
        Some(value) => {
            tracing::warn!(
                value,
                "Unknown MQ_BRIDGE_PY_HANDLER_EXECUTOR value; falling back to worker"
            );
            PythonHandlerExecutorMode::Worker
        }
        None => PythonHandlerExecutorMode::Worker,
    }
}

impl PythonWorker {
    fn spawn(label: String, mode: PythonHandlerMode, callable: Py<PyAny>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<PythonWorkerRequest>();
        thread::Builder::new()
            .name(format!("mqb-py-{}", label))
            // Keeps this thread's Python thread state for its lifetime; otherwise every
            // handler call creates and frees one, with a fresh frame stack (mmap/munmap).
            .spawn(move || {
                Python::attach(move |py| {
                    py.detach(move || {
                        while let Ok(first) = rx.recv() {
                            // Drain any requests that piled up while we were busy so a
                            // single GIL acquisition serves all of them. Under load this
                            // amortizes the Python interpreter entry/exit cost across many
                            // requests (the dominant per-request cost at high concurrency);
                            // at low load the channel is empty and this stays a single call.
                            let mut requests = vec![first];
                            while let Ok(next) = rx.try_recv() {
                                requests.push(next);
                            }

                            if requests.len() == 1 {
                                let request = requests.pop().unwrap();
                                let _permit = request.permit;
                                let results = invoke_python_handler_many(
                                    &callable,
                                    mode,
                                    &label,
                                    request.messages,
                                );
                                let _ = request.reply_tx.send(results);
                                continue;
                            }

                            // Coalesce: flatten every queued request's messages into one
                            // batch, invoke Python once, then split results back to each
                            // caller in order (invoke_python_handler_many preserves order).
                            let mut all_messages = Vec::new();
                            let mut replies = Vec::with_capacity(requests.len());
                            let mut permits = Vec::with_capacity(requests.len());
                            for request in requests {
                                let count = request.messages.len();
                                all_messages.extend(request.messages);
                                replies.push((request.reply_tx, count));
                                permits.push(request.permit);
                            }

                            let mut results =
                                invoke_python_handler_many(&callable, mode, &label, all_messages)
                                    .into_iter();
                            for (reply_tx, count) in replies {
                                let chunk: Vec<_> = results.by_ref().take(count).collect();
                                let _ = reply_tx.send(chunk);
                            }
                            drop(permits);
                        }
                    })
                })
            })
            .expect("failed to spawn Python handler worker");
        Self { tx }
    }
}

#[async_trait]
impl Handler for PythonHandler {
    async fn handle(&self, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
        match self.invoke_batch(vec![msg]).await.into_iter().next() {
            Some(result) => result,
            None => Err(HandlerError::NonRetryable(anyhow!(
                "Python handler worker returned no result for '{}'",
                self.label
            ))),
        }
    }

    async fn handle_many(&self, msgs: Vec<CanonicalMessage>) -> Vec<Result<Handled, HandlerError>> {
        self.invoke_batch(msgs).await
    }

    fn prefers_batches(&self) -> bool {
        matches!(self.mode, PythonHandlerMode::Batch)
    }
}

// --- Custom endpoints implemented in Python ---------------------------------

/// Which methods the host object implements, probed once when it is built so a
/// misconfigured route fails at startup instead of at first message.
struct PyEndpointCapabilities {
    consumer: bool,
    publisher: bool,
    on_receive: bool,
    on_send: bool,
    /// Media types listed in `packed_formats`: blocks the output takes as one message.
    packed_formats: Vec<String>,
}

enum PyEndpointCall {
    Receive(usize),
    Commit(Vec<&'static str>),
    Send(Vec<CanonicalMessage>),
    /// Middleware hook on the way in from a consumer.
    OnReceive(Vec<CanonicalMessage>),
    /// Middleware hook on the way out to a publisher.
    OnSend(Vec<CanonicalMessage>),
    Close,
}

enum PyEndpointOutcome {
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

struct PyEndpointFailure {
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
    fn into_consumer_error(self) -> core::errors::ConsumerError {
        match self.kind {
            PyEndpointErrorKind::NonRetryable => {
                core::errors::ConsumerError::Permanent(anyhow!(self.message))
            }
            _ => core::errors::ConsumerError::Connection(anyhow!(self.message)),
        }
    }

    /// A failed write is non-retryable by default, matching Python handlers, so
    /// `dlq` catches it and `retry` does not spin on it.
    fn into_publisher_error(self) -> core::errors::PublisherError {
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
struct PyEndpointWorker {
    label: String,
    tx: std::sync::mpsc::Sender<PyEndpointRequest>,
    /// Guards `close()` so the host object sees it at most once, whether it comes
    /// from an explicit close or from the worker being dropped.
    closed: std::sync::atomic::AtomicBool,
}

impl PyEndpointWorker {
    fn spawn(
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

    async fn call(&self, call: PyEndpointCall) -> Result<PyEndpointOutcome, PyEndpointFailure> {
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

/// Run a middleware hook over a batch. The host returns one slot per input
/// message: a message (kept, possibly rewritten) or `None` (dropped). Keeping
/// the length fixed is what lets the commit stay aligned with the source batch.
fn py_middleware_filter(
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
fn py_endpoint_item_to_canonical(item: &Bound<'_, PyAny>) -> PyResult<CanonicalMessage> {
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

struct PyEndpointFactory {
    name: String,
    factory: Py<PyAny>,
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

struct PyMiddlewareFactory {
    name: String,
    factory: Py<PyAny>,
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

/// The string a `MessageDisposition` is reported as to a Python `commit`.
/// A `Reply` payload is not delivered to host endpoints yet; it acks.
fn disposition_name(disposition: &MessageDisposition) -> &'static str {
    match disposition {
        MessageDisposition::Ack | MessageDisposition::Reply(_) => "ack",
        MessageDisposition::Nack => "nack",
    }
}

#[pyclass(module = "mq_bridge")]
#[derive(Debug)]
struct Message {
    payload: Bytes,
    metadata: core::Metadata,
    id: Option<u128>,
}

impl Message {
    fn from_canonical(message: &CanonicalMessage) -> Self {
        Self {
            payload: message.payload.clone(),
            metadata: message.metadata.clone(),
            id: Some(message.message_id),
        }
    }

    fn to_canonical(&self) -> PyResult<CanonicalMessage> {
        let mut message = CanonicalMessage::new_bytes(self.payload.clone(), self.id);
        message.metadata = self.metadata.clone();
        Ok(message)
    }
}

#[pymethods]
impl Message {
    #[new]
    #[pyo3(signature = (payload, metadata=None, id=None))]
    fn new(
        payload: Vec<u8>,
        metadata: Option<HashMap<String, String>>,
        id: Option<String>,
    ) -> PyResult<Self> {
        let id = id.as_deref().map(parse_message_id).transpose()?;
        Ok(Self {
            payload: Bytes::from(payload),
            metadata: metadata.unwrap_or_default().into(),
            id,
        })
    }

    #[classmethod]
    #[pyo3(signature = (data, metadata=None, id=None))]
    fn from_json(
        _cls: &Bound<'_, PyType>,
        data: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
        id: Option<String>,
    ) -> PyResult<Self> {
        let id = id.as_deref().map(parse_message_id).transpose()?;
        let payload = python_to_json_bytes(data)?;
        Ok(Self {
            payload: Bytes::from(payload),
            metadata: metadata.unwrap_or_default().into(),
            id,
        })
    }

    #[getter]
    fn payload<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.payload)
    }

    #[getter]
    fn metadata<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let metadata = PyDict::new(py);
        for (key, value) in self.metadata.iter() {
            metadata.set_item(key, value)?;
        }
        Ok(metadata)
    }

    #[getter]
    fn id(&self) -> Option<String> {
        self.id.map(format_message_id)
    }

    fn json(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        json_bytes_to_python(py, &self.payload)
    }

    fn text(&self) -> PyResult<String> {
        std::str::from_utf8(&self.payload)
            .map(str::to_owned)
            .map_err(|err| PyValueError::new_err(format!("payload is not valid UTF-8: {err}")))
    }

    fn with_json(&self, data: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self {
            payload: Bytes::from(python_to_json_bytes(data)?),
            metadata: self.metadata.clone(),
            id: self.id,
        })
    }

    fn with_payload(&self, payload: Vec<u8>) -> Self {
        Self {
            payload: Bytes::from(payload),
            metadata: self.metadata.clone(),
            id: self.id,
        }
    }

    fn __repr__(&self) -> String {
        let id = self.id.map(format_message_id);
        format!(
            "Message(id={:?}, metadata={:?}, payload_len={})",
            id,
            self.metadata,
            self.payload.len()
        )
    }
}

/// Serves the files of a directory from a handler, with an in-memory cache in Rust.
#[pyclass(module = "mq_bridge", frozen)]
struct StaticFiles {
    #[cfg(feature = "http")]
    files: core::endpoints::http::StaticFiles,
}

#[pymethods]
impl StaticFiles {
    /// `revalidate_after` is in seconds; `max_cache_bytes=0` turns the cache off.
    #[new]
    #[pyo3(signature = (root, *, revalidate_after=None, max_cache_bytes=None))]
    fn new(
        root: std::path::PathBuf,
        revalidate_after: Option<f64>,
        max_cache_bytes: Option<usize>,
    ) -> PyResult<Self> {
        #[cfg(feature = "http")]
        {
            let mut files = core::endpoints::http::StaticFiles::new(root);
            if let Some(seconds) = revalidate_after {
                let interval = Duration::try_from_secs_f64(seconds).map_err(|err| {
                    PyValueError::new_err(format!("invalid revalidate_after: {err}"))
                })?;
                files = files.with_revalidate_after(interval);
            }
            if let Some(bytes) = max_cache_bytes {
                files = files.with_max_cache_bytes(bytes);
            }
            Ok(Self { files })
        }
        #[cfg(not(feature = "http"))]
        {
            let _ = (root, revalidate_after, max_cache_bytes);
            Err(PyRuntimeError::new_err(
                "this mq_bridge build was compiled without HTTP support",
            ))
        }
    }

    /// The reply for the file at `path`, relative to the root, or a 404.
    #[pyo3(signature = (path, accepts_gzip=false))]
    fn serve(&self, py: Python<'_>, path: &str, accepts_gzip: bool) -> Message {
        #[cfg(feature = "http")]
        {
            let reply = py.detach(|| self.files.serve_blocking(path, accepts_gzip));
            Message::from_canonical(&reply)
        }
        #[cfg(not(feature = "http"))]
        {
            let _ = (py, path, accepts_gzip);
            unreachable!("StaticFiles cannot be created without HTTP support")
        }
    }
}

#[pyclass(module = "mq_bridge")]
struct Route {
    runtime: Arc<Runtime>,
    route: Arc<Mutex<CoreRoute>>,
    name: String,
    run_state: Arc<Mutex<RouteRunState>>,
}

#[pymethods]
impl Route {
    /// Build a route from a YAML or JSON config file. Accepts a `routes:`
    /// document, a bare `{name: route}` map, or a single route body. Omit
    /// `name` (or pass `""`) when the file is a single bare route body.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_file(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        let path = path.to_string();
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let route = common::load_named_route(Path::new(&path), name.as_deref())?;
            Self::build(route, name.unwrap_or_else(common::default_route_name))
        })
        .map_err(to_py_runtime_error)
    }

    /// Deprecated alias for `from_file`.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_yaml(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        warn_deprecated(py, "Route.from_yaml is deprecated; use Route.from_file")?;
        Self::from_file(py, path, name)
    }

    /// Build a route from an in-memory YAML or JSON string. Accepts the same
    /// shapes as `from_file`. Omit `name` (or pass `""`) when the string is a
    /// single bare route body.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        let text = text.to_string();
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let value = serde_yaml_ng::from_str(&text).context("failed to parse YAML config")?;
            let route = common::named_route_from_value(value, name.as_deref())?;
            Self::build(route, name.unwrap_or_else(common::default_route_name))
        })
        .map_err(to_py_runtime_error)
    }

    /// Deprecated alias for `from_str`.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_yaml_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        warn_deprecated(py, "Route.from_yaml_str is deprecated; use Route.from_str")?;
        Self::from_str(py, text, name)
    }

    /// Build a route from an in-memory mapping (e.g. a Python ``dict``).
    ///
    /// The mapping may be a ``{"routes": {...}, "publishers": {...}}`` document,
    /// a bare ``{name: route}`` map, or a single route body. ``mq_bridge.config``
    /// exposes ``TypedDict`` types (``ConfigDocument``, ``RouteConfig``,
    /// ``EndpointConfig``) for editor autocompletion, and ``config_schema()``
    /// returns the full JSON Schema. Example::
    ///
    ///     Route.from_config(
    ///         {"routes": {"orders": {
    ///             "input": {"memory": {"topic": "orders.in"}},
    ///             "output": {"response": {}},
    ///         }}},
    ///         "orders",
    ///     )
    ///
    /// Omit ``name`` (or pass ``""``) to treat the mapping as a single bare
    /// route body, in which case a name is generated automatically::
    ///
    ///     Route.from_config({
    ///         "input": {"memory": {"topic": "orders.in"}},
    ///         "output": {"response": {}},
    ///     })
    #[staticmethod]
    #[pyo3(signature = (config, name=None))]
    fn from_config(
        py: Python<'_>,
        config: &Bound<'_, PyAny>,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let bytes = python_to_json_bytes(config)?;
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let text = std::str::from_utf8(&bytes).context("config is not valid UTF-8")?;
            let value = serde_yaml_ng::from_str(text).context("failed to parse config mapping")?;
            let route = common::named_route_from_value(value, name.as_deref())?;
            Self::build(route, name.unwrap_or_else(common::default_route_name))
        })
        .map_err(to_py_runtime_error)
    }

    fn with_handler<'py>(
        slf: PyRefMut<'py, Self>,
        py: Python<'py>,
        handler: Py<PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        if !handler.bind(py).is_callable() {
            return Err(PyTypeError::new_err("handler must be callable"));
        }
        slf.ensure_not_running()?;

        let mut route = slf.lock_route()?;
        let updated = route
            .clone()
            .with_handler(PythonHandler::message(slf.name.clone(), handler));
        *route = updated;
        drop(route);
        Ok(slf)
    }

    /// Attach a handler that gets a whole batch: `handler(messages: list[Message])` returns a
    /// list with one result per message, in order. Use it for work that is cheaper per batch,
    /// such as one database transaction for all messages. On an `http` -> `response` route,
    /// requests that arrive while a batch runs reach the handler together as the next batch.
    fn with_batch_handler<'py>(
        slf: PyRefMut<'py, Self>,
        py: Python<'py>,
        handler: Py<PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        if !handler.bind(py).is_callable() {
            return Err(PyTypeError::new_err("handler must be callable"));
        }
        slf.ensure_not_running()?;

        let mut route = slf.lock_route()?;
        let updated = route
            .clone()
            .with_handler(PythonHandler::batch(slf.name.clone(), handler));
        *route = updated;
        drop(route);
        Ok(slf)
    }

    fn add_handler<'py>(
        slf: PyRefMut<'py, Self>,
        py: Python<'py>,
        kind: &str,
        handler: Py<PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        if !handler.bind(py).is_callable() {
            return Err(PyTypeError::new_err("handler must be callable"));
        }
        slf.ensure_not_running()?;

        let mut route = slf.lock_route()?;
        let prev_handler = route.output.handler.take();
        let python_handler = PythonHandler::json(format!("{}:{kind}", slf.name), handler);

        let new_handler = if let Some(existing) = prev_handler {
            if let Some(extended) =
                existing.register_handler(kind, Arc::new(python_handler.clone()))
            {
                extended
            } else {
                Arc::new(
                    TypeHandler::new()
                        .with_fallback(existing)
                        .add_handler(kind, python_handler),
                )
            }
        } else {
            Arc::new(TypeHandler::new().add_handler(kind, python_handler))
        };

        route.output.handler = Some(new_handler);
        drop(route);
        Ok(slf)
    }

    /// Deploy the route and block the calling thread until it ends: either
    /// `stop()` is called (typically from another thread) or the route finishes
    /// on its own — a drained source under `exit_on_empty`, or an exhausted
    /// stream. Raises if the route ended on a permanent error. Use `start()`
    /// instead if you want to keep running Python code after the route is up.
    ///
    /// Python signal handlers keep running while it blocks: a `KeyboardInterrupt`
    /// (or any exception a handler raises) stops the route gracefully and is then
    /// re-raised.
    fn run(&self, py: Python<'_>) -> PyResult<()> {
        let route = self.lock_route()?.clone();
        let stop_rx = self.begin_run()?;
        let name = self.name.clone();
        let deployed_name = name.clone();
        let run_state = Arc::clone(&self.run_state);

        let mut task = self.runtime.spawn(async move {
            let result = async {
                route.deploy(&deployed_name).await?;
                let outcome = wait_for_stop_or_end(&deployed_name, stop_rx).await;
                let result = outcome_to_result(&deployed_name, outcome);
                core::Route::stop(&deployed_name).await;
                result
            }
            .await;
            finish_run(&run_state, &name);
            result
        });

        let runtime = Arc::clone(&self.runtime);
        loop {
            let joined = py.detach(|| {
                runtime.block_on(async {
                    tokio::time::timeout(SIGNAL_CHECK_INTERVAL, &mut task)
                        .await
                        .ok()
                })
            });
            if let Some(joined) = joined {
                return joined
                    .map_err(to_py_runtime_error)?
                    .map_err(to_py_runtime_error);
            }
            if let Err(interrupt) = py.check_signals() {
                self.stop(py)?;
                let _ = py.detach(|| runtime.block_on(task));
                return Err(interrupt);
            }
        }
    }

    /// Deploy the route and return immediately, running it on a background
    /// thread. Configuration and connection errors surface here. Call `stop()`
    /// (and optionally `join()`) to shut it down. The route is also usable as a
    /// context manager, which starts on enter and stops on exit.
    fn start(&self, py: Python<'_>) -> PyResult<()> {
        let route = self.lock_route()?.clone();
        let stop_rx = self.begin_run()?;
        let name = self.name.clone();
        let runtime = Arc::clone(&self.runtime);
        let run_state = Arc::clone(&self.run_state);

        // Deploy synchronously so config/connection errors raise from start()
        // rather than disappearing on the background thread.
        let deploy_name = name.clone();
        let deploy_runtime = Arc::clone(&runtime);
        let deploy_result = py.detach(move || {
            deploy_runtime.block_on(async move { route.deploy(&deploy_name).await })
        });
        if let Err(err) = deploy_result {
            finish_run(&run_state, &name);
            return Err(to_py_runtime_error(err));
        }

        let wait_name = name.clone();
        let wait_run_state = Arc::clone(&run_state);
        let cleanup_runtime = Arc::clone(&runtime);
        let handle = match thread::Builder::new()
            .name(format!("mqb-route-{name}"))
            .spawn(move || {
                let stop_name = wait_name.clone();
                let result = runtime.block_on(async move {
                    let outcome = wait_for_stop_or_end(&stop_name, stop_rx).await;
                    let result = outcome_to_result(&stop_name, outcome);
                    core::Route::stop(&stop_name).await;
                    result
                });
                if let Err(err) = result {
                    if let Ok(mut state) = wait_run_state.lock() {
                        state.failure = Some(err.to_string());
                    }
                }
                finish_run(&wait_run_state, &wait_name);
            }) {
            Ok(handle) => handle,
            Err(err) => {
                // The route is already deployed and run_state marked running; a failed
                // spawn would otherwise leak the deployed route and its name reservation.
                py.detach(|| cleanup_runtime.block_on(async { core::Route::stop(&name).await }));
                finish_run(&run_state, &name);
                return Err(to_py_runtime_error(err));
            }
        };

        self.lock_run_state()?.join_handle = Some(handle);
        Ok(())
    }

    /// Block until a route started with `start()` has fully stopped — either by
    /// `stop()` or by ending on its own (a drained source under `exit_on_empty`,
    /// an exhausted stream). Raises if the route ended on a permanent error.
    /// No-op for routes that were never started or that ran via `run()`.
    /// Like `run()`, an exception from a signal handler stops the route and is
    /// re-raised.
    fn join(&self, py: Python<'_>) -> PyResult<()> {
        let handle = self.lock_run_state()?.join_handle.take();
        if let Some(handle) = handle {
            while !handle.is_finished() {
                py.detach(|| thread::sleep(SIGNAL_CHECK_INTERVAL));
                if let Err(interrupt) = py.check_signals() {
                    self.stop(py)?;
                    let _ = py.detach(|| handle.join());
                    return Err(interrupt);
                }
            }
            py.detach(|| handle.join())
                .map_err(|_| PyRuntimeError::new_err("Route background thread panicked"))?;
        }
        if let Some(failure) = self.lock_run_state()?.failure.take() {
            return Err(PyRuntimeError::new_err(failure));
        }
        Ok(())
    }

    /// Stop the route and return once it has ended and its name is free again. Called
    /// from a handler of a route, it returns at once: waiting there would block the route.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        let run = {
            let mut state = self.lock_run_state()?;
            if let Some(stop_tx) = state.stop_tx.take() {
                let _ = stop_tx.send(());
            }
            state.running.then_some(state.started)
        };
        let Some(run) = run.filter(|_| may_wait_for_stop()) else {
            return Ok(());
        };
        while self.lock_run_state()?.ended < run {
            py.detach(|| thread::sleep(STOP_POLL_INTERVAL));
            py.check_signals()?;
        }
        Ok(())
    }

    fn __enter__<'a>(slf: PyRef<'a, Self>, py: Python<'a>) -> PyResult<PyRef<'a, Self>> {
        slf.start(py)?;
        Ok(slf)
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, py: Python<'_>, _args: &Bound<'_, PyTuple>) -> PyResult<bool> {
        self.stop(py)?;
        self.join(py)?;
        Ok(false)
    }
}

impl Route {
    fn build(route: CoreRoute, name: String) -> anyhow::Result<Self> {
        Ok(Self {
            runtime: common::shared_runtime()?,
            route: Arc::new(Mutex::new(route)),
            name,
            run_state: Arc::new(Mutex::new(RouteRunState::default())),
        })
    }

    /// Mark the route as running, reserve its name, and return the stop
    /// receiver. Shared prologue for both `run()` and `start()`.
    fn begin_run(&self) -> PyResult<oneshot::Receiver<()>> {
        let mut state = self.lock_run_state()?;
        if state.running {
            return Err(PyRuntimeError::new_err("Route is already running"));
        }
        let mut active_route_names = lock_active_route_names()?;
        if active_route_names.contains(&self.name) || core::Route::get(&self.name).is_some() {
            return Err(PyRuntimeError::new_err(format!(
                "A route named '{}' is already running",
                self.name
            )));
        }
        active_route_names.insert(self.name.clone());
        let (stop_tx, stop_rx) = oneshot::channel();
        state.running = true;
        state.started += 1;
        state.stop_tx = Some(stop_tx);
        // Drop any failure left unclaimed by a previous run, so `join()` cannot
        // report a stale error for this one.
        state.failure = None;
        Ok(stop_rx)
    }

    fn lock_route(&self) -> PyResult<std::sync::MutexGuard<'_, CoreRoute>> {
        self.route
            .lock()
            .map_err(|_| PyRuntimeError::new_err("Route lock poisoned"))
    }

    fn lock_run_state(&self) -> PyResult<std::sync::MutexGuard<'_, RouteRunState>> {
        self.run_state
            .lock()
            .map_err(|_| PyRuntimeError::new_err("Route state lock poisoned"))
    }

    fn ensure_not_running(&self) -> PyResult<()> {
        if self.lock_run_state()?.running {
            Err(PyRuntimeError::new_err(
                "Route handlers cannot be modified while the route is running",
            ))
        } else {
            Ok(())
        }
    }
}

/// Call a route like a function: `call(path=key)` sends the fields through the route and
/// returns its JSON answer. Calls made at the same time from several threads reach the
/// route as one batch.
#[pyclass(module = "mq_bridge")]
struct Caller {
    runtime: Arc<Runtime>,
    caller: core::Caller,
    /// `acall`s for [`dispatch_calls`], which starts them on the runtime's own threads.
    calls: tokio::sync::mpsc::UnboundedSender<PendingCall>,
}

struct PendingCall {
    request: CanonicalMessage,
    event_loop: Py<PyAny>,
    future: Py<PyAny>,
    runtime: Arc<Runtime>,
}

/// Starts the queued `acall`s as tasks from inside the runtime: spawning from the event
/// loop's thread would cost that thread a task allocation and often a worker wake-up per
/// call. Calls that queued up while it worked go to the route as one batch.
async fn dispatch_calls(
    caller: core::Caller,
    mut calls: tokio::sync::mpsc::UnboundedReceiver<PendingCall>,
) {
    let mut queued = Vec::new();
    while calls.recv_many(&mut queued, MAX_DISPATCH_BATCH).await > 0 {
        let caller = caller.clone();
        let batch = std::mem::take(&mut queued);
        tokio::spawn(async move {
            let (requests, mut waiting): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .map(|call| {
                    (
                        call.request,
                        Some((call.event_loop, call.future, call.runtime)),
                    )
                })
                .unzip();
            // Each answer resolves its own future as it arrives, not when the batch is done.
            let mut deliver = |index: usize, answer| {
                let Some((event_loop, future, runtime)) = waiting[index].take() else {
                    return;
                };
                let reply = AsyncReply {
                    event_loop,
                    future,
                    caller: caller.name().to_string(),
                    answer,
                    runtime: Some(runtime),
                };
                if let Err(mpsc::SendError(reply)) = async_replies().send(reply) {
                    // The interpreter is shutting down; dropping the runtime here would panic.
                    std::mem::forget(reply.runtime);
                }
            };
            if requests.len() == 1 {
                let request = requests.into_iter().next().expect("one request");
                let answer = caller.call_message(request).await;
                deliver(0, answer);
            } else {
                caller.call_many_messages_each(requests, &mut deliver).await;
            }
        });
    }
}

const MAX_DISPATCH_BATCH: usize = 1024;

#[pymethods]
impl Caller {
    /// Deploy a `Route` (with its handlers) as a caller under the route's name.
    #[staticmethod]
    fn from_route(py: Python<'_>, route: &Route) -> PyResult<Self> {
        let core_route = route.lock_route()?.clone();
        Self::deploy(
            py,
            Arc::clone(&route.runtime),
            route.name.clone(),
            core_route,
        )
    }

    /// Load a route from a YAML or JSON file and deploy it. Unlike `Route.from_file`, a
    /// missing `input` reads from the caller's own memory topic and a missing `output`
    /// answers with the message.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_file(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        let value = common::load_config_value(Path::new(path)).map_err(to_py_runtime_error)?;
        Self::from_value(py, value, name)
    }

    /// Like `from_file`, but parses the config from a YAML or JSON string.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        let value = serde_yaml_ng::from_str(text)
            .context("failed to parse YAML config")
            .map_err(to_py_runtime_error)?;
        Self::from_value(py, value, name)
    }

    /// Like `from_file`, but takes the config as a mapping.
    #[staticmethod]
    #[pyo3(signature = (config, name=None))]
    fn from_config(
        py: Python<'_>,
        config: &Bound<'_, PyAny>,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let bytes = python_to_json_bytes(config)?;
        let value = serde_yaml_ng::from_slice(&bytes)
            .context("failed to parse config mapping")
            .map_err(to_py_runtime_error)?;
        Self::from_value(py, value, name)
    }

    #[getter]
    fn name(&self) -> String {
        self.caller.name().to_string()
    }

    /// Send the fields as one JSON object through the route and return its answer, parsed:
    /// `caller.call(path=key)` or `caller.call({"path": key})`.
    #[pyo3(signature = (fields=None, /, **kwargs))]
    fn call(
        &self,
        py: Python<'_>,
        fields: Option<&Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        let request = CanonicalMessage::new(call_fields(fields, kwargs)?, None);
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        let answer = py
            .detach(move || {
                run_sync_task(&runtime, async move { caller.call_message(request).await })
            })
            .map_err(to_py_runtime_error)?;
        call_answer_to_python(py, self.caller.name(), &answer)
    }

    /// Like `call`, for asyncio: `await caller.acall(path=key)`. Must be called from a
    /// running event loop. Cancelling the awaiting task does not withdraw the request.
    #[pyo3(signature = (fields=None, /, **kwargs))]
    fn acall(
        &self,
        py: Python<'_>,
        fields: Option<&Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        let request = CanonicalMessage::new(call_fields(fields, kwargs)?, None);
        let event_loop = GET_RUNNING_LOOP
            .import(py, "asyncio", "get_running_loop")?
            .call0()?;
        let future = event_loop.call_method0("create_future")?.unbind();
        let call = PendingCall {
            request,
            event_loop: event_loop.unbind(),
            future: future.clone_ref(py),
            runtime: Arc::clone(&self.runtime),
        };
        self.calls.send(call).map_err(|_| {
            PyRuntimeError::new_err(format!("Caller '{}' is shut down", self.caller.name()))
        })?;
        Ok(future)
    }

    /// Send a message through the route and return its answer as a message.
    #[pyo3(signature = (message, metadata=None))]
    fn call_message(
        &self,
        py: Python<'_>,
        message: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
    ) -> PyResult<Message> {
        let message = message_input_to_canonical(message, metadata)?;
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                Ok(Message::from_canonical(
                    &caller.call_message(message).await?,
                ))
            })
        })
        .map_err(to_py_runtime_error)
    }

    /// Send several field mappings through the route as one batch. Returns one entry per
    /// request, in order: its parsed answer, or the exception it failed with (not raised).
    fn call_many(
        &self,
        py: Python<'_>,
        requests: Vec<Bound<'_, PyAny>>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let requests = requests
            .iter()
            .map(python_json_value)
            .collect::<PyResult<Vec<_>>>()?;
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        let answers =
            py.detach(move || runtime.block_on(caller.call_many::<JsonValue, _>(requests)));
        answers
            .into_iter()
            .map(|answer| match answer {
                Ok(answer) => json_to_python(py, &answer),
                Err(err) => Ok(to_py_runtime_error(err).into_value(py).into_any()),
            })
            .collect()
    }

    /// Like `call_many` for messages; each answer is a `Message`.
    fn call_many_messages(
        &self,
        py: Python<'_>,
        messages: Vec<Bound<'_, PyAny>>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let messages = messages
            .iter()
            .map(|message| message_input_to_canonical(message, None))
            .collect::<PyResult<Vec<_>>>()?;
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        let answers = py.detach(move || runtime.block_on(caller.call_many_messages(messages)));
        answers
            .into_iter()
            .map(|answer| match answer {
                Ok(answer) => Ok(Py::new(py, Message::from_canonical(&answer))?.into_any()),
                Err(err) => Ok(to_py_runtime_error(err).into_value(py).into_any()),
            })
            .collect()
    }

    /// Send a message through the route and wait until it is handled; the answer, if any,
    /// is returned, otherwise `None`.
    #[pyo3(signature = (message, metadata=None))]
    fn send(
        &self,
        py: Python<'_>,
        message: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
    ) -> PyResult<Option<Message>> {
        let message = message_input_to_canonical(message, metadata)?;
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                Ok(match caller.send(message).await? {
                    Sent::Ack => None,
                    Sent::Response(response) => Some(Message::from_canonical(&response)),
                })
            })
        })
        .map_err(to_py_runtime_error)
    }

    /// Stop the route. Returns `False` if it was already stopped.
    fn stop(&self, py: Python<'_>) -> bool {
        let caller = self.caller.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || runtime.block_on(async move { caller.stop().await }))
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (*_args))]
    fn __exit__(&self, py: Python<'_>, _args: &Bound<'_, PyTuple>) -> bool {
        self.stop(py);
        false
    }
}

impl Caller {
    fn deploy(
        py: Python<'_>,
        runtime: Arc<Runtime>,
        name: String,
        route: CoreRoute,
    ) -> PyResult<Self> {
        let deploy_runtime = Arc::clone(&runtime);
        let caller = py
            .detach(move || {
                deploy_runtime.block_on(async move { core::Caller::deploy(&name, route).await })
            })
            .map_err(to_py_runtime_error)?;
        let (calls, pending) = tokio::sync::mpsc::unbounded_channel();
        runtime.spawn(dispatch_calls(caller.clone(), pending));
        Ok(Self {
            runtime,
            caller,
            calls,
        })
    }

    fn from_value(
        py: Python<'_>,
        value: serde_yaml_ng::Value,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let name =
            common::normalize_name(name).map_or_else(common::default_route_name, str::to_string);
        let route = common::caller_route_from_value(value, &name)
            .and_then(|route| Route::build(route, name))
            .map_err(to_py_runtime_error)?;
        Self::from_route(py, &route)
    }
}

fn call_answer_to_python(
    py: Python<'_>,
    caller: &str,
    answer: &CanonicalMessage,
) -> PyResult<Py<PyAny>> {
    json_bytes_to_python(py, &answer.payload).map_err(|_| {
        PyRuntimeError::new_err(format!(
            "Caller '{caller}': the answer does not parse as JSON: {}",
            answer.get_payload_str()
        ))
    })
}

static GET_RUNNING_LOOP: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static RESOLVE_FUTURES: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static ASYNC_REPLIES: OnceLock<mpsc::Sender<AsyncReply>> = OnceLock::new();

struct AsyncReply {
    event_loop: Py<PyAny>,
    future: Py<PyAny>,
    caller: String,
    answer: anyhow::Result<CanonicalMessage>,
    /// Keeps the runtime alive until the reply is out, even if the `Caller` is gone. Dropped
    /// on the reply thread, as a runtime can't be shut down on its own workers.
    runtime: Option<Arc<Runtime>>,
}

fn async_replies() -> &'static mpsc::Sender<AsyncReply> {
    ASYNC_REPLIES.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("mq-bridge-py-replies".to_string())
            .spawn(move || {
                // Keeps one Python thread state for this thread, as in `PythonWorker`.
                Python::try_attach(move |py| py.detach(move || deliver_async_replies(&receiver)));
            })
            .expect("failed to spawn the asyncio reply thread");
        sender
    })
}

/// Hands finished `acall`s to their event loops: everything queued since the last wake-up
/// goes in one GIL acquisition and one `call_soon_threadsafe` per loop.
fn deliver_async_replies(receiver: &mpsc::Receiver<AsyncReply>) {
    while let Ok(first) = receiver.recv() {
        let mut replies: Vec<AsyncReply> =
            std::iter::once(first).chain(receiver.try_iter()).collect();
        let runtimes: Vec<_> = replies
            .iter_mut()
            .filter_map(|r| r.runtime.take())
            .collect();
        let attached = Python::try_attach(|py| {
            if let Err(err) = schedule_async_replies(py, replies) {
                error!("failed to deliver asyncio replies: {err}");
            }
        });
        drop(runtimes);
        if attached.is_none() {
            return;
        }
    }
}

fn schedule_async_replies(py: Python<'_>, replies: Vec<AsyncReply>) -> PyResult<()> {
    let mut by_loop: Vec<(Py<PyAny>, Vec<Py<PyTuple>>)> = Vec::new();
    for reply in replies {
        let (failed, value) = match reply
            .answer
            .map_err(to_py_runtime_error)
            .and_then(|answer| call_answer_to_python(py, &reply.caller, &answer))
        {
            Ok(value) => (false, value),
            Err(err) => (true, err.into_value(py).into_any()),
        };
        let entry = PyTuple::new(py, [reply.future, value, failed.into_py_any(py)?])?.unbind();
        match by_loop
            .iter_mut()
            .find(|(event_loop, _)| event_loop.is(&reply.event_loop))
        {
            Some((_, entries)) => entries.push(entry),
            None => by_loop.push((reply.event_loop, vec![entry])),
        }
    }
    let resolve = RESOLVE_FUTURES.get_or_try_init(py, || {
        wrap_pyfunction!(resolve_futures, py).map(|f| f.into_any().unbind())
    })?;
    for (event_loop, entries) in by_loop {
        // A closed loop raises here; its futures are gone with it.
        let _ = event_loop.call_method1(
            py,
            "call_soon_threadsafe",
            (resolve, PyList::new(py, entries)?),
        );
    }
    Ok(())
}

#[pyfunction]
fn resolve_futures(entries: &Bound<'_, PyList>) -> PyResult<()> {
    for entry in entries {
        let (future, value, failed): (Bound<'_, PyAny>, Bound<'_, PyAny>, bool) =
            entry.extract()?;
        if future.call_method0("done")?.is_truthy()? {
            continue;
        }
        let method = if failed {
            "set_exception"
        } else {
            "set_result"
        };
        future.call_method1(method, (value,))?;
    }
    Ok(())
}

#[pyclass(module = "mq_bridge")]
struct Publisher {
    runtime: Arc<Runtime>,
    publisher: CorePublisher,
}

impl Publisher {
    fn build(endpoint: Endpoint) -> anyhow::Result<Self> {
        let runtime = common::shared_runtime()?;
        let publisher = runtime.block_on(CorePublisher::new(endpoint))?;
        Ok(Self { runtime, publisher })
    }
}

#[pymethods]
impl Publisher {
    /// Build a publisher from a YAML or JSON config file. Accepts a
    /// `publishers:` document, a bare `{name: endpoint}` map, or a single
    /// endpoint body. Omit `name` (or pass `""`) for a single bare endpoint.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_file(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        let path = path.to_string();
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            Self::build(common::load_named_publisher(
                Path::new(&path),
                name.as_deref(),
            )?)
        })
        .map_err(to_py_runtime_error)
    }

    /// Deprecated alias for `from_file`.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_yaml(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        warn_deprecated(
            py,
            "Publisher.from_yaml is deprecated; use Publisher.from_file",
        )?;
        Self::from_file(py, path, name)
    }

    /// Build a publisher from an in-memory YAML or JSON string. Omit `name`
    /// (or pass `""`) when the string is a single bare endpoint body.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        let text = text.to_string();
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let value = serde_yaml_ng::from_str(&text).context("failed to parse YAML config")?;
            Self::build(common::named_publisher_from_value(value, name.as_deref())?)
        })
        .map_err(to_py_runtime_error)
    }

    /// Deprecated alias for `from_str`.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_yaml_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        warn_deprecated(
            py,
            "Publisher.from_yaml_str is deprecated; use Publisher.from_str",
        )?;
        Self::from_str(py, text, name)
    }

    /// Build a publisher from an in-memory mapping. Omit `name` (or pass `""`)
    /// to treat the mapping as a single bare endpoint body, e.g.
    /// ``Publisher.from_config({"response": {}})``.
    #[staticmethod]
    #[pyo3(signature = (config, name=None))]
    fn from_config(
        py: Python<'_>,
        config: &Bound<'_, PyAny>,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let bytes = python_to_json_bytes(config)?;
        let name = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let text = std::str::from_utf8(&bytes).context("config is not valid UTF-8")?;
            let value = serde_yaml_ng::from_str(text).context("failed to parse config mapping")?;
            Self::build(common::named_publisher_from_value(value, name.as_deref())?)
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (message, metadata=None))]
    fn send(
        &self,
        py: Python<'_>,
        message: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
    ) -> PyResult<()> {
        let message = message_input_to_canonical(message, metadata)?;
        let publisher = self.publisher.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                match publisher.send(message).await? {
                    Sent::Ack | Sent::Response(_) => Ok(()),
                }
            })
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (messages))]
    fn send_batch(&self, py: Python<'_>, messages: &Bound<'_, PyAny>) -> PyResult<()> {
        // Convert each item (Message or bytes) up front, on the Python thread.
        let mut batch = Vec::new();
        for item in messages.try_iter()? {
            batch.push(message_input_to_canonical(&item?, None)?);
        }
        let publisher = self.publisher.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                let count = batch.len();
                match publisher.send_batch(batch).await? {
                    SentBatch::Ack => Ok(()),
                    // A `Partial` with no failures (e.g. request-reply responses) is a full success.
                    SentBatch::Partial { failed, .. } if failed.is_empty() => Ok(()),
                    SentBatch::Partial { failed, .. } => Err(anyhow::anyhow!(
                        "send_batch: {} of {count} message(s) failed to publish. First error: {}",
                        failed.len(),
                        failed[0].1
                    )),
                }
            })
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (message, metadata=None))]
    fn request(
        &self,
        py: Python<'_>,
        message: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
    ) -> PyResult<Message> {
        let message = message_input_to_canonical(message, metadata)?;
        let publisher = self.publisher.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                let response = publisher.request(message).await?;
                Ok(Message::from_canonical(&response))
            })
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (data, metadata=None, id=None))]
    fn send_json(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
        id: Option<String>,
    ) -> PyResult<()> {
        let message = json_input_to_canonical(data, metadata, id.as_deref())?;
        let publisher = self.publisher.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                match publisher.send(message).await? {
                    Sent::Ack | Sent::Response(_) => Ok(()),
                }
            })
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (data, metadata=None, id=None))]
    fn request_json(
        &self,
        py: Python<'_>,
        data: &Bound<'_, PyAny>,
        metadata: Option<HashMap<String, String>>,
        id: Option<String>,
    ) -> PyResult<Message> {
        let message = json_input_to_canonical(data, metadata, id.as_deref())?;
        let publisher = self.publisher.clone();
        let runtime = Arc::clone(&self.runtime);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                let response = publisher.request(message).await?;
                Ok(Message::from_canonical(&response))
            })
        })
        .map_err(to_py_runtime_error)
    }
}

#[pyclass(module = "mq_bridge")]
struct MemoryDrainer {
    runtime: Arc<Runtime>,
    consumer: Arc<tokio::sync::Mutex<MemoryConsumer>>,
}

#[pymethods]
impl MemoryDrainer {
    #[staticmethod]
    #[pyo3(signature = (topic, capacity=65536))]
    fn from_topic(py: Python<'_>, topic: &str, capacity: usize) -> PyResult<Self> {
        let topic = topic.to_string();
        py.detach(move || -> anyhow::Result<Self> {
            Ok(Self {
                runtime: common::shared_runtime()?,
                consumer: Arc::new(tokio::sync::Mutex::new(MemoryConsumer::new_local(
                    &topic, capacity,
                ))),
            })
        })
        .map_err(to_py_runtime_error)
    }

    #[pyo3(signature = (count, timeout=None, batch_size=256))]
    fn drain(
        &self,
        py: Python<'_>,
        count: usize,
        timeout: Option<f64>,
        batch_size: usize,
    ) -> PyResult<usize> {
        let runtime = Arc::clone(&self.runtime);
        let consumer = Arc::clone(&self.consumer);
        let batch_size = batch_size.max(1);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                let drain_future = async move {
                    let mut drained = 0usize;
                    while drained < count {
                        let needed = (count - drained).min(batch_size);
                        let received_batch = {
                            let mut consumer = consumer.lock().await;
                            consumer.receive_batch(needed).await?
                        };
                        let batch_len = received_batch.messages.len();
                        if batch_len == 0 {
                            continue;
                        }
                        (received_batch.commit)(vec![MessageDisposition::Ack; batch_len]).await?;
                        drained += batch_len;
                    }
                    Ok(drained)
                };

                if let Some(timeout_secs) = timeout {
                    if !timeout_secs.is_finite() || timeout_secs < 0.0 {
                        return Err(anyhow!(
                            "timeout must be a finite, non-negative number of seconds"
                        ));
                    }
                    tokio::time::timeout(Duration::from_secs_f64(timeout_secs), drain_future)
                        .await
                        .map_err(|_| {
                            anyhow!(
                                "timed out after {:.3}s while draining {} message(s)",
                                timeout_secs,
                                count
                            )
                        })?
                } else {
                    drain_future.await
                }
            })
        })
        .map_err(to_py_runtime_error)
    }
}

/// A pull-based consumer over any mq-bridge input endpoint.
///
/// `poll()` receives a batch of messages but does **not** acknowledge them;
/// call `commit()` once the messages have been durably handled to ack every
/// batch returned since the previous commit (advancing offsets / removing them
/// from the source). This manual-commit model gives at-least-once delivery
/// across a failed downstream load (e.g. feeding a `dlt` resource). The endpoint
/// config decides durability (consumer vs subscriber mode), exactly as it does
/// for a route input.
///
/// Relationship to the Rust core: this is a boundary-friendly projection of the
/// core `MessageConsumer::receive_batch`, which is the low-level primitive. Two
/// differences are deliberate, both because a Rust commit closure cannot be
/// handed across the FFI boundary for Python to call later:
///   - `receive_batch` returns the messages *and* their commit closure together;
///     `poll()` returns only the messages and keeps the closure on the Rust side,
///     so committing becomes the separate `commit()` call.
///   - that closure accepts a per-message disposition vector (ack/nack/reject);
///     `poll()` + `commit()` only ack the whole batch.
/// `poll()` additionally layers a `timeout_ms` over `receive_batch` (which has no
/// timeout of its own). Native Rust code should use `receive_batch` directly — it
/// is strictly more expressive and needs no deferred-commit state.
#[pyclass(module = "mq_bridge")]
struct Consumer {
    runtime: Arc<Runtime>,
    // `None` once `close()` has dropped the underlying consumer.
    consumer: Arc<tokio::sync::Mutex<Option<Box<dyn MessageConsumer>>>>,
    // Polled-but-uncommitted batches, keyed by a monotonic token. Ordered so
    // `commit()` acks them oldest-first; `ack(token)`/`nack(token)` address one.
    pending: Arc<Mutex<BTreeMap<u64, (core::traits::BatchCommitFunc, usize)>>>,
    next_token: Arc<AtomicU64>,
    exhausted: Arc<std::sync::atomic::AtomicBool>,
    // `true` for cumulative-ack transports (Kafka, …) where acking a later batch
    // implicitly acks earlier ones, so token acks must stay oldest-first.
    requires_order: bool,
}

impl Consumer {
    fn build(name: String, endpoint: Endpoint) -> anyhow::Result<Self> {
        let runtime = common::shared_runtime()?;
        let consumer = runtime.block_on(core::endpoints::create_consumer_from_route(
            &name, &endpoint,
        ))?;
        let requires_order = consumer.commit_requires_order();
        Ok(Self {
            runtime,
            consumer: Arc::new(tokio::sync::Mutex::new(Some(consumer))),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            next_token: Arc::new(AtomicU64::new(0)),
            exhausted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            requires_order,
        })
    }

    fn lock_pending(
        &self,
    ) -> PyResult<std::sync::MutexGuard<'_, BTreeMap<u64, (core::traits::BatchCommitFunc, usize)>>>
    {
        self.pending
            .lock()
            .map_err(|_| PyRuntimeError::new_err("Consumer commit lock poisoned"))
    }

    /// Receive up to `max` messages, registering the batch's commit closure under
    /// a fresh token. Returns `None` on timeout or end-of-stream, otherwise the
    /// messages and their token. Shared by `poll()` and `poll_batch()`.
    fn receive(
        &self,
        py: Python<'_>,
        max: usize,
        timeout_ms: Option<u64>,
    ) -> PyResult<Option<(Vec<Message>, u64)>> {
        let runtime = Arc::clone(&self.runtime);
        let consumer = Arc::clone(&self.consumer);
        let exhausted = Arc::clone(&self.exhausted);
        let pending = Arc::clone(&self.pending);
        let next_token = Arc::clone(&self.next_token);
        let max = max.max(1);
        // Returns the raw canonical messages and the token they were registered
        // under. The token is allocated and the batch registered while still
        // holding the consumer lock, so token order matches receive order even
        // when several threads poll concurrently.
        let outcome = py
            .detach(move || {
                run_sync_task(&runtime, async move {
                    let mut guard = consumer.lock().await;
                    let consumer = guard
                        .as_mut()
                        .ok_or_else(|| anyhow!("consumer is closed"))?;
                    let recv = consumer.receive_batch(max);
                    let batch = if let Some(timeout_ms) = timeout_ms {
                        match tokio::time::timeout(Duration::from_millis(timeout_ms), recv).await {
                            Ok(result) => result,
                            Err(_) => return Ok(None),
                        }
                    } else {
                        recv.await
                    };
                    match batch {
                        Ok(batch) => {
                            let count = batch.messages.len();
                            if count == 0 {
                                return Ok(None);
                            }
                            let token = next_token.fetch_add(1, Ordering::SeqCst);
                            let mut pending = pending
                                .lock()
                                .map_err(|_| anyhow!("Consumer commit lock poisoned"))?;
                            if pending.contains_key(&token) {
                                return Err(anyhow!(
                                    "batch token space exhausted (token counter wrapped with batches still outstanding)"
                                ));
                            }
                            pending.insert(token, (batch.commit, count));
                            drop(pending);
                            Ok(Some((batch.messages, token)))
                        }
                        Err(core::errors::ConsumerError::EndOfStream) => {
                            exhausted.store(true, Ordering::SeqCst);
                            Ok(None)
                        }
                        Err(err) => Err(err.into()),
                    }
                })
            })
            .map_err(to_py_runtime_error)?;

        let Some((messages, token)) = outcome else {
            return Ok(None);
        };
        let messages: Vec<Message> = messages.iter().map(Message::from_canonical).collect();
        Ok(Some((messages, token)))
    }

    /// Run one batch's commit closure with a uniform disposition, removing it from
    /// `pending`. Used by `ack(token)` and `nack(token)`.
    fn commit_one(
        &self,
        py: Python<'_>,
        token: u64,
        disposition: MessageDisposition,
    ) -> PyResult<()> {
        let entry = {
            let mut pending = self.lock_pending()?;
            // On cumulative-ack transports, acking a later batch implicitly acks
            // the earlier ones, so an out-of-order ack would silently drop them.
            // Reject it (the token stays outstanding) instead of committing.
            if matches!(disposition, MessageDisposition::Ack) && self.requires_order {
                if let Some((&oldest, _)) = pending.iter().next() {
                    if token != oldest && pending.contains_key(&token) {
                        return Err(PyValueError::new_err(format!(
                            "cannot ack batch token {token} before older outstanding token {oldest}: this transport commits cumulatively, so acks must follow receive order (ack older batches first, or use commit())"
                        )));
                    }
                }
            }
            pending.remove(&token)
        };
        let Some((commit, len)) = entry else {
            return Err(PyValueError::new_err(format!(
                "unknown batch token {token} (already committed, or never polled)"
            )));
        };
        let runtime = Arc::clone(&self.runtime);
        let result = py
            .detach(move || {
                run_sync_task(
                    &runtime,
                    async move { Ok(commit(vec![disposition; len]).await) },
                )
            })
            .map_err(to_py_runtime_error)?;
        // On failure the closure consumed the batch; it cannot be retried by token.
        result.map_err(to_py_runtime_error)
    }
}

#[pymethods]
impl Consumer {
    /// Build a consumer from a YAML or JSON config file. Accepts a
    /// `consumers:` document entry (with `name`) or a single bare endpoint body.
    #[staticmethod]
    #[pyo3(signature = (path, name=None))]
    fn from_file(py: Python<'_>, path: &str, name: Option<&str>) -> PyResult<Self> {
        let path = path.to_string();
        let resolved = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let endpoint = common::load_named_consumer(Path::new(&path), resolved.as_deref())?;
            Self::build(
                resolved.unwrap_or_else(common::default_route_name),
                endpoint,
            )
        })
        .map_err(to_py_runtime_error)
    }

    /// Build a consumer from an in-memory YAML or JSON string.
    #[staticmethod]
    #[pyo3(signature = (text, name=None))]
    fn from_str(py: Python<'_>, text: &str, name: Option<&str>) -> PyResult<Self> {
        let text = text.to_string();
        let resolved = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let value = serde_yaml_ng::from_str(&text).context("failed to parse YAML config")?;
            let endpoint = common::named_consumer_from_value(value, resolved.as_deref())?;
            Self::build(
                resolved.unwrap_or_else(common::default_route_name),
                endpoint,
            )
        })
        .map_err(to_py_runtime_error)
    }

    /// Build a consumer from an in-memory mapping (e.g. a Python ``dict``).
    /// Omit ``name`` to treat the mapping as a single bare endpoint body, e.g.
    /// ``Consumer.from_config({"nats": {"subject": "orders", "url": ...}})``.
    #[staticmethod]
    #[pyo3(signature = (config, name=None))]
    fn from_config(
        py: Python<'_>,
        config: &Bound<'_, PyAny>,
        name: Option<&str>,
    ) -> PyResult<Self> {
        let bytes = python_to_json_bytes(config)?;
        let resolved = common::normalize_name(name).map(str::to_string);
        py.detach(move || -> anyhow::Result<Self> {
            let text = std::str::from_utf8(&bytes).context("config is not valid UTF-8")?;
            let value = serde_yaml_ng::from_str(text).context("failed to parse config mapping")?;
            let endpoint = common::named_consumer_from_value(value, resolved.as_deref())?;
            Self::build(
                resolved.unwrap_or_else(common::default_route_name),
                endpoint,
            )
        })
        .map_err(to_py_runtime_error)
    }

    /// Receive up to `max` messages without acknowledging them. Returns an empty
    /// list if `timeout_ms` milliseconds elapse with nothing received, or if the
    /// source is exhausted (see `exhausted`). Omit `timeout_ms` to block until a
    /// message arrives. The returned messages are committed by the next
    /// `commit()` call.
    #[pyo3(signature = (max=256, timeout_ms=None))]
    fn poll(&self, py: Python<'_>, max: usize, timeout_ms: Option<u64>) -> PyResult<Vec<Message>> {
        match self.receive(py, max, timeout_ms)? {
            Some((messages, _token)) => Ok(messages),
            None => Ok(Vec::new()),
        }
    }

    /// Like `poll()`, but also return the batch's token so it can be acked or
    /// nacked individually with `ack(token)` / `nack(token)` — the shape a `dlt`
    /// resource wants (`poll → yield → commit load package → ack(token)`).
    /// Returns `(messages, token)`, or `([], None)` on timeout or end-of-stream.
    /// Tokens stay outstanding until acked/nacked; `commit()` still acks every
    /// outstanding batch at once, so don't mix the two styles on one consumer.
    #[pyo3(signature = (max=256, timeout_ms=None))]
    fn poll_batch(
        &self,
        py: Python<'_>,
        max: usize,
        timeout_ms: Option<u64>,
    ) -> PyResult<(Vec<Message>, Option<u64>)> {
        match self.receive(py, max, timeout_ms)? {
            Some((messages, token)) => Ok((messages, Some(token))),
            None => Ok((Vec::new(), None)),
        }
    }

    /// Acknowledge a single batch by the token from `poll_batch()`, advancing the
    /// consumer offset for just that batch. Raises if the token is unknown
    /// (already acked/nacked, or never polled).
    fn ack(&self, py: Python<'_>, token: u64) -> PyResult<()> {
        self.commit_one(py, token, MessageDisposition::Ack)
    }

    /// Negatively acknowledge so the broker can redeliver. With a `token`, nacks
    /// just that batch; without one, nacks every outstanding batch (oldest
    /// first). On Kafka there is no per-message nack — this leaves the offset
    /// unadvanced, so redelivery happens on the next run/rebalance, not at once.
    #[pyo3(signature = (token=None))]
    fn nack(&self, py: Python<'_>, token: Option<u64>) -> PyResult<()> {
        if let Some(token) = token {
            return self.commit_one(py, token, MessageDisposition::Nack);
        }
        // Nack all outstanding batches, oldest first.
        let pending: Vec<(u64, (core::traits::BatchCommitFunc, usize))> =
            std::mem::take(&mut *self.lock_pending()?)
                .into_iter()
                .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let runtime = Arc::clone(&self.runtime);
        let (err, tail) = py
            .detach(move || {
                run_sync_task(&runtime, async move {
                    let mut iter = pending.into_iter();
                    while let Some((_token, (commit, len))) = iter.next() {
                        if let Err(err) = commit(vec![MessageDisposition::Nack; len]).await {
                            return Ok((Some(err), iter.collect::<Vec<_>>()));
                        }
                    }
                    Ok((None, Vec::new()))
                })
            })
            .map_err(to_py_runtime_error)?;
        if !tail.is_empty() {
            let mut pending = self.lock_pending()?;
            for (token, entry) in tail {
                pending.insert(token, entry);
            }
        }
        match err {
            Some(err) => Err(to_py_runtime_error(err)),
            None => Ok(()),
        }
    }

    /// Acknowledge every batch returned by `poll()` since the last `commit()`,
    /// advancing the consumer offset.
    ///
    /// Calling this is required, not optional. Without it the offset never
    /// advances (messages are re-delivered on the next run), most brokers stall
    /// once their unacknowledged/prefetch window fills, and uncommitted batches
    /// are held in memory so the process grows unbounded. To retry a failed
    /// batch, simply don't commit it — it will be redelivered.
    fn commit(&self, py: Python<'_>) -> PyResult<()> {
        // Drain oldest-first; `BTreeMap` iterates in token order.
        let commits: Vec<(u64, (core::traits::BatchCommitFunc, usize))> =
            std::mem::take(&mut *self.lock_pending()?)
                .into_iter()
                .collect();
        if commits.is_empty() {
            return Ok(());
        }
        let runtime = Arc::clone(&self.runtime);
        let (err, tail) = py
            .detach(move || {
                run_sync_task(&runtime, async move {
                    let mut iter = commits.into_iter();
                    while let Some((_token, (commit, len))) = iter.next() {
                        if let Err(err) = commit(vec![MessageDisposition::Ack; len]).await {
                            // Hand back the batches we never attempted so they can be retried.
                            return Ok((Some(err), iter.collect::<Vec<_>>()));
                        }
                    }
                    Ok((None, Vec::new()))
                })
            })
            .map_err(to_py_runtime_error)?;
        if !tail.is_empty() {
            // Re-insert the un-attempted batches under their original tokens.
            let mut pending = self.lock_pending()?;
            for (token, entry) in tail {
                pending.insert(token, entry);
            }
        }
        match err {
            Some(err) => Err(to_py_runtime_error(err)),
            None => Ok(()),
        }
    }

    /// `True` once the source has signalled end-of-stream (e.g. a fully drained
    /// file). Streaming brokers never set this.
    #[getter]
    fn exhausted(&self) -> bool {
        self.exhausted.load(Ordering::SeqCst)
    }

    /// Return a status snapshot for the underlying endpoint as a ``dict``:
    /// ``healthy``, ``target``, optional ``pending`` (broker backlog/lag where
    /// the transport reports it — e.g. Kafka offset lag, AMQP queue depth, NATS
    /// JetStream ``num_pending``), optional ``capacity``/``error``, and
    /// ``details``. ``pending == 0`` is a precise "caught up" signal on those
    /// transports; it is `null` where the broker exposes no backlog (e.g. core
    /// NATS, MQTT). The value is a point-in-time snapshot, not a guarantee.
    fn status(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let runtime = Arc::clone(&self.runtime);
        let consumer = Arc::clone(&self.consumer);
        let bytes = py
            .detach(move || -> anyhow::Result<Vec<u8>> {
                run_sync_task(&runtime, async move {
                    let guard = consumer.lock().await;
                    let consumer = guard
                        .as_ref()
                        .ok_or_else(|| anyhow!("consumer is closed"))?;
                    Ok(serde_json::to_vec(&consumer.status().await)?)
                })
            })
            .map_err(to_py_runtime_error)?;
        json_bytes_to_python(py, &bytes)
    }

    /// Release the underlying consumer connection. Idempotent. After this,
    /// `poll()` and `status()` raise. Prefer the context-manager form, which
    /// calls this on exit. GC'd Python has no deterministic drop, so closing
    /// explicitly is how the broker connection is freed promptly.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let runtime = Arc::clone(&self.runtime);
        let consumer = Arc::clone(&self.consumer);
        py.detach(move || {
            run_sync_task(&runtime, async move {
                let taken = consumer.lock().await.take();
                if let Some(mut consumer) = taken {
                    consumer.close().await?;
                }
                Ok(())
            })
        })
        .map_err(to_py_runtime_error)
    }

    fn __enter__<'a>(slf: PyRef<'a, Self>) -> PyRef<'a, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.close(py)?;
        Ok(false)
    }
}

/// Emit a Python `DeprecationWarning` from a deprecated constructor alias.
fn warn_deprecated(py: Python<'_>, message: &str) -> PyResult<()> {
    // Build the C string at runtime rather than with a `c"..."` literal so the
    // crate keeps compiling on its MSRV (c-string literals stabilized in 1.77).
    let message =
        std::ffi::CString::new(message).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    PyErr::warn(
        py,
        &py.get_type::<pyo3::exceptions::PyDeprecationWarning>(),
        &message,
        1,
    )
}

fn validate_message_id(id: Option<&str>) -> PyResult<()> {
    if let Some(id) = id {
        let _ = parse_message_id(id)?;
    }
    Ok(())
}

/// Resolve a user-supplied id string. A UUID, `0x` hex literal or decimal integer parses
/// directly; anything else is hashed to a stable id, so this no longer raises `ValueError`
/// for arbitrary strings. The `PyResult` is kept for the API's shape.
fn parse_message_id(id: &str) -> PyResult<u128> {
    core::canonical_message::message_id_from_str(id).map_err(PyValueError::new_err)
}

fn build_message(
    payload: Vec<u8>,
    metadata: Option<HashMap<String, String>>,
    id: Option<&str>,
) -> PyResult<CanonicalMessage> {
    let message_id = id.map(parse_message_id).transpose()?;
    let mut message = CanonicalMessage::new(payload, message_id);
    if let Some(metadata) = metadata {
        message.extend_metadata(metadata);
    }
    Ok(message)
}

fn message_input_to_canonical(
    message: &Bound<'_, PyAny>,
    metadata: Option<HashMap<String, String>>,
) -> PyResult<CanonicalMessage> {
    if let Ok(py_message) = message.cast::<Message>() {
        if metadata.is_some() {
            return Err(PyTypeError::new_err(
                "metadata must be None when message is a Message instance",
            ));
        }
        return py_message.borrow().to_canonical();
    }

    if let Ok(payload) = message.extract::<Vec<u8>>() {
        return build_message(payload, metadata, None);
    }

    Err(PyTypeError::new_err(
        "message must be a Message instance or bytes-like payload",
    ))
}

fn json_input_to_canonical(
    data: &Bound<'_, PyAny>,
    metadata: Option<HashMap<String, String>>,
    id: Option<&str>,
) -> PyResult<CanonicalMessage> {
    validate_message_id(id)?;
    build_message(python_to_json_bytes(data)?, metadata, id)
}

/// Cyclic-GC strategy for the Python handler interpreter.
///
/// CPython's cyclic collector runs a stop-the-world sweep roughly every 700
/// net container allocations. At high request rates that fires hundreds of
/// times per second, each pause landing in a random request's tail latency.
/// Because mq-bridge runs Python handlers on a single worker interpreter we can
/// take the collector over: disable it and run `gc.collect()` off the hot path
/// on a fixed request cadence instead. Reference counting still frees the vast
/// majority of objects immediately, so only genuine reference cycles wait for
/// the periodic sweep. Inspired by pyronova's GC-takeover approach.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GcMode {
    /// Leave CPython's cyclic GC untouched (default; fully backward compatible).
    Default,
    /// Disable the cyclic GC; run `gc.collect()` every `threshold` messages.
    Count,
    /// Disable the cyclic GC entirely; never auto-collect (pure refcount).
    Off,
}

struct GcConfig {
    mode: GcMode,
    threshold: u64,
}

fn gc_config() -> &'static GcConfig {
    static GC_CONFIG: OnceLock<GcConfig> = OnceLock::new();
    GC_CONFIG.get_or_init(|| {
        let mode = match std::env::var("MQ_BRIDGE_PY_GC_MODE") {
            Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
                "count" => GcMode::Count,
                "off" => GcMode::Off,
                "" | "default" => GcMode::Default,
                other => {
                    tracing::warn!(
                        value = other,
                        "Unknown MQ_BRIDGE_PY_GC_MODE; leaving CPython GC untouched"
                    );
                    GcMode::Default
                }
            },
            Err(_) => GcMode::Default,
        };
        let threshold = std::env::var("MQ_BRIDGE_PY_GC_THRESHOLD")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|count| *count > 0)
            .unwrap_or(100_000);
        GcConfig { mode, threshold }
    })
}

/// Disable CPython's cyclic GC the first time a worker holds the GIL. Cheap
/// (`Once` fast path) on every subsequent call.
fn ensure_gc_configured(py: Python<'_>) {
    static CONFIGURED: std::sync::Once = std::sync::Once::new();
    let cfg = gc_config();
    if cfg.mode == GcMode::Default {
        return;
    }
    CONFIGURED.call_once(
        || match py.import("gc").and_then(|gc| gc.call_method0("disable")) {
            Ok(_) => tracing::info!(
                mode = if cfg.mode == GcMode::Count {
                    "count"
                } else {
                    "off"
                },
                threshold = cfg.threshold,
                "Python cyclic GC disabled; mq-bridge driving collection off the hot path"
            ),
            Err(err) => tracing::warn!("Failed to disable Python GC: {err}"),
        },
    );
}

/// Account for `processed` handled messages and, in `count` mode, trigger
/// `gc.collect()` when a threshold boundary is crossed. Runs under the GIL.
fn gc_tick(py: Python<'_>, processed: u64) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let cfg = gc_config();
    if cfg.mode != GcMode::Count || processed == 0 {
        return;
    }
    let prev = COUNTER.fetch_add(processed, Ordering::Relaxed);
    // Only collect when this batch pushes the running total past a multiple of
    // the threshold, so the sweep is amortized across `threshold` requests.
    if prev / cfg.threshold != (prev + processed) / cfg.threshold {
        if let Ok(gc) = py.import("gc") {
            let _ = gc.call_method0("collect");
        }
    }
}

fn invoke_python_handler_many(
    callable: &Py<PyAny>,
    mode: PythonHandlerMode,
    label: &str,
    messages: Vec<CanonicalMessage>,
) -> Vec<HandlerOutcome> {
    let processed = messages.len() as u64;
    Python::attach(|py| {
        ensure_gc_configured(py);
        let mut coroutines = Vec::new();
        let outcomes = if matches!(mode, PythonHandlerMode::Batch) {
            invoke_python_batch_handler(py, callable, label, messages, &mut coroutines)
        } else {
            messages
                .into_iter()
                .map(|message| {
                    let arg = match mode {
                        PythonHandlerMode::Message | PythonHandlerMode::Batch => {
                            Py::new(py, Message::from_canonical(&message)).map(|msg| msg.into_any())
                        }
                        PythonHandlerMode::Json => {
                            json_bytes_to_python(py, message.payload.as_ref())
                        }
                    };
                    let returned = arg.and_then(|arg| callable.bind(py).call1((arg,)));
                    match returned.as_ref().ok().and_then(to_coroutine) {
                        Some(coroutine) => {
                            let (reply_tx, reply_rx) = oneshot::channel();
                            coroutines.push(HandlerCoroutine {
                                coroutine,
                                label: label.to_string(),
                                reply: CoroutineReply::Message(message, reply_tx),
                            });
                            HandlerOutcome::Pending(reply_rx)
                        }
                        None => HandlerOutcome::Ready(message_result(label, message, returned)),
                    }
                })
                .collect()
        };
        if !coroutines.is_empty() {
            // On failure the dropped reply channels fail their calls in `invoke_batch`.
            if let Err(err) = start_coroutines(py, coroutines) {
                error!(handler = %label, "failed to start async handler calls: {err}");
            }
        }
        gc_tick(py, processed);
        outcomes
    })
}

/// Calls a batch handler once with every message.
fn invoke_python_batch_handler(
    py: Python<'_>,
    callable: &Py<PyAny>,
    label: &str,
    messages: Vec<CanonicalMessage>,
    coroutines: &mut Vec<HandlerCoroutine>,
) -> Vec<HandlerOutcome> {
    if messages.is_empty() {
        return Vec::new();
    }
    let returned = (|| {
        let batch = PyList::empty(py);
        for message in &messages {
            batch.append(Py::new(py, Message::from_canonical(message))?)?;
        }
        callable.bind(py).call1((batch,))
    })();
    match returned.as_ref().ok().and_then(to_coroutine) {
        Some(coroutine) => {
            let (replies, outcomes) = messages
                .iter()
                .map(|_| {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    (reply_tx, HandlerOutcome::Pending(reply_rx))
                })
                .unzip();
            coroutines.push(HandlerCoroutine {
                coroutine,
                label: label.to_string(),
                reply: CoroutineReply::Batch(messages, replies),
            });
            outcomes
        }
        None => batch_results(label, messages, returned)
            .into_iter()
            .map(HandlerOutcome::Ready)
            .collect(),
    }
}

fn message_result(
    label: &str,
    message: CanonicalMessage,
    returned: PyResult<Bound<'_, PyAny>>,
) -> Result<Handled, HandlerError> {
    let message_id = message.message_id;
    returned
        .and_then(|result| python_result_to_handled(&result, message_id, message))
        .map_err(|err| python_error_to_handler_error(py_err_context(label, message_id), err))
}

/// Maps a batch handler's list back, one result per message. An exception or a list of the
/// wrong length fails every message in the batch.
fn batch_results(
    label: &str,
    messages: Vec<CanonicalMessage>,
    returned: PyResult<Bound<'_, PyAny>>,
) -> Vec<Result<Handled, HandlerError>> {
    let Some(first_id) = messages.first().map(|m| m.message_id) else {
        return Vec::new();
    };
    let expected = messages.len();
    let outcome = returned.and_then(|returned| {
        let results = returned.try_iter()?.collect::<PyResult<Vec<_>>>()?;
        if results.len() != expected {
            return Err(PyValueError::new_err(format!(
                "batch handler returned {} results for {expected} messages",
                results.len()
            )));
        }
        Ok(results)
    });
    match outcome {
        Ok(results) => messages
            .into_iter()
            .zip(results)
            .map(|(message, result)| message_result(label, message, Ok(result)))
            .collect(),
        Err(err) => {
            let failure = python_error_to_handler_error(py_err_context(label, first_id), err);
            let retryable = matches!(failure, HandlerError::Retryable(_));
            let text = failure.to_string();
            (0..expected)
                .map(|_| {
                    let error = anyhow!(text.clone());
                    Err(if retryable {
                        HandlerError::Retryable(error)
                    } else {
                        HandlerError::NonRetryable(error)
                    })
                })
                .collect()
        }
    }
}

static COROUTINE_TYPE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static GET_HANDLER_LOOP: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
static AWAIT_RESULT: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
/// The handler tasks that run: asyncio itself only keeps weak references to its tasks.
static HANDLER_TASKS: PyOnceLock<Py<PySet>> = PyOnceLock::new();

fn handler_tasks(py: Python<'_>) -> PyResult<&Bound<'_, PySet>> {
    Ok(HANDLER_TASKS
        .get_or_try_init(py, || PySet::empty(py).map(Bound::unbind))?
        .bind(py))
}

thread_local! {
    /// Set on the thread that runs the asyncio loop for `async def` handlers.
    static ON_HANDLER_LOOP: Cell<bool> = const { Cell::new(false) };
}

/// What a handler returned, as a coroutine for the handler loop; `None` if it is no awaitable.
fn to_coroutine(result: &Bound<'_, PyAny>) -> Option<Py<PyAny>> {
    let py = result.py();
    let is_coroutine = COROUTINE_TYPE
        .import(py, "types", "CoroutineType")
        .is_ok_and(|coroutine| result.get_type().is(coroutine));
    if is_coroutine {
        return Some(result.clone().unbind());
    }
    // The usual plain results, told by their type alone: looking up `__await__` costs more.
    if result.is_none()
        || result.is_exact_instance_of::<Message>()
        || result.is_exact_instance_of::<PyDict>()
        || result.is_exact_instance_of::<PyList>()
        || result.is_exact_instance_of::<PyBytes>()
        || result.is_exact_instance_of::<PyString>()
        || !(result.get_type().hasattr(pyo3::intern!(py, "__await__"))).unwrap_or(false)
    {
        return None;
    }
    // `create_task` takes only coroutines, not a future or another awaitable.
    AWAIT_RESULT
        .import(py, "mq_bridge._handler_loop", "await_result")
        .and_then(|wrap| wrap.call1((result,)))
        .ok()
        .map(Bound::unbind)
}

/// A coroutine for what a handler returned, with the messages its result answers.
struct HandlerCoroutine {
    coroutine: Py<PyAny>,
    label: String,
    reply: CoroutineReply,
}

type HandlerReplySender = oneshot::Sender<Result<Handled, HandlerError>>;

enum CoroutineReply {
    Message(CanonicalMessage, HandlerReplySender),
    Batch(Vec<CanonicalMessage>, Vec<HandlerReplySender>),
}

/// Hands the coroutines to the process's handler loop with a single wake-up.
fn start_coroutines(py: Python<'_>, coroutines: Vec<HandlerCoroutine>) -> PyResult<()> {
    let event_loop = GET_HANDLER_LOOP
        .import(py, "mq_bridge._handler_loop", "get_loop")?
        .call0()?;
    let starter = CoroutineStarter {
        event_loop: event_loop.clone().unbind(),
        coroutines,
    };
    event_loop.call_method1("call_soon_threadsafe", (Py::new(py, starter)?,))?;
    Ok(())
}

/// Loop callback that turns a batch of coroutines into tasks.
#[pyclass]
struct CoroutineStarter {
    event_loop: Py<PyAny>,
    coroutines: Vec<HandlerCoroutine>,
}

#[pymethods]
impl CoroutineStarter {
    fn __call__(&mut self, py: Python<'_>) -> PyResult<()> {
        ON_HANDLER_LOOP.set(true);
        let create_task = self.event_loop.bind(py).getattr("create_task")?;
        let running = handler_tasks(py)?;
        for call in self.coroutines.drain(..) {
            let completion = Py::new(py, CoroutineCompletion(Some((call.label, call.reply))))?;
            let task = create_task.call1((call.coroutine,))?;
            running.add(&task)?;
            task.call_method1("add_done_callback", (completion,))?;
        }
        Ok(())
    }
}

/// Done-callback of a handler task: sends its result back to the waiting route.
#[pyclass]
struct CoroutineCompletion(Option<(String, CoroutineReply)>);

#[pymethods]
impl CoroutineCompletion {
    fn __call__(&mut self, task: &Bound<'_, PyAny>) {
        let _ = handler_tasks(task.py()).and_then(|running| running.discard(task));
        let Some((label, reply)) = self.0.take() else {
            return;
        };
        let returned = task.call_method0("result");
        match reply {
            CoroutineReply::Message(message, reply_tx) => {
                let _ = reply_tx.send(message_result(&label, message, returned));
            }
            CoroutineReply::Batch(messages, replies) => {
                let results = batch_results(&label, messages, returned);
                for (reply_tx, result) in replies.into_iter().zip(results) {
                    let _ = reply_tx.send(result);
                }
            }
        }
    }
}

struct PyErrorContext<'a> {
    label: &'a str,
    message_id: u128,
}

fn py_err_context(label: &str, message_id: u128) -> PyErrorContext<'_> {
    PyErrorContext { label, message_id }
}

fn python_error_to_handler_error(ctx: PyErrorContext<'_>, err: PyErr) -> HandlerError {
    Python::attach(|py| {
        error!(
            handler = %ctx.label,
            message_id = %format_message_id(ctx.message_id),
            "Python handler raised an exception: {err}"
        );
        let message = anyhow!("Python handler failed for '{}': {}", ctx.label, err);
        // RetryableError requests a retry; every other exception (including
        // NonRetryableError) is non-retryable.
        if err.is_instance_of::<RetryableError>(py) {
            HandlerError::Retryable(message)
        } else {
            HandlerError::NonRetryable(message)
        }
    })
}

fn python_result_to_handled(
    obj: &Bound<'_, PyAny>,
    message_id: u128,
    inherited: CanonicalMessage,
) -> PyResult<Handled> {
    if obj.is_none() {
        return Ok(Handled::Ack);
    }

    if let Ok(message) = obj.cast::<Message>() {
        let mut message = message.borrow().to_canonical()?;
        message.set_id(message_id);
        return Ok(Handled::Publish(message));
    }

    if obj.is_instance_of::<PyBytes>() || obj.is_instance_of::<PyByteArray>() {
        let mut message = inherited;
        message.payload = Bytes::from(obj.extract::<Vec<u8>>()?);
        message.set_id(message_id);
        return Ok(Handled::Publish(message));
    }

    if let Ok(text) = obj.extract::<String>() {
        let mut message = inherited;
        message.payload = Bytes::from(text);
        message.set_id(message_id);
        return Ok(Handled::Publish(message));
    }

    let mut message = inherited;
    message.payload = Bytes::from(python_to_json_bytes(obj)?);
    message.set_id(message_id);
    Ok(Handled::Publish(message))
}

struct PyJsonDecodeSeed<'py> {
    py: Python<'py>,
}

struct PyJsonDecodeVisitor<'py> {
    py: Python<'py>,
}

impl<'de, 'py> DeserializeSeed<'de> for PyJsonDecodeSeed<'py> {
    type Value = Py<PyAny>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PyJsonDecodeVisitor { py: self.py })
    }
}

impl<'de, 'py> Visitor<'de> for PyJsonDecodeVisitor<'py> {
    type Value = Py<PyAny>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(self.py.None())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(self.py.None())
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        PyJsonDecodeSeed { py: self.py }.deserialize(deserializer)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let list = PyList::empty(self.py);
        while let Some(value) = seq.next_element_seed(PyJsonDecodeSeed { py: self.py })? {
            list.append(value.bind(self.py)).map_err(A::Error::custom)?;
        }
        Ok(list.into_any().unbind())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let dict = PyDict::new(self.py);
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(PyJsonDecodeSeed { py: self.py })?;
            dict.set_item(key, value.bind(self.py))
                .map_err(A::Error::custom)?;
        }
        Ok(dict.into_any().unbind())
    }
}

struct PyJsonEncodeContext {
    seen: RefCell<HashSet<usize>>,
}

struct PyJsonEncodeValue<'a, 'py> {
    obj: &'a Bound<'py, PyAny>,
    ctx: &'a PyJsonEncodeContext,
    depth: usize,
}

struct PyJsonContainerGuard<'a> {
    ctx: &'a PyJsonEncodeContext,
    ptr: usize,
}

impl Drop for PyJsonContainerGuard<'_> {
    fn drop(&mut self) {
        self.ctx.seen.borrow_mut().remove(&self.ptr);
    }
}

impl<'a, 'py> PyJsonEncodeValue<'a, 'py> {
    fn enter_container<E>(&self, ptr: usize) -> Result<PyJsonContainerGuard<'a>, E>
    where
        E: SerError,
    {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(E::custom(format!(
                "Python value exceeds the maximum JSON nesting depth of {MAX_JSON_DEPTH}"
            )));
        }

        let mut seen = self.ctx.seen.borrow_mut();
        if !seen.insert(ptr) {
            return Err(E::custom(
                "Cyclic Python container values are not supported",
            ));
        }
        Ok(PyJsonContainerGuard { ctx: self.ctx, ptr })
    }
}

impl Serialize for PyJsonEncodeValue<'_, '_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.obj.is_none() {
            return serializer.serialize_none();
        }

        // Exact builtin types first: each failed `extract` below raises and discards a PyErr.
        if let Ok(value) = self.obj.cast_exact::<PyString>() {
            return serializer.serialize_str(&value.to_cow().map_err(S::Error::custom)?);
        }
        if let Ok(value) = self.obj.cast_exact::<PyBool>() {
            return serializer.serialize_bool(value.is_true());
        }
        if self.obj.is_exact_instance_of::<PyInt>() {
            if let Ok(value) = self.obj.extract::<i64>() {
                return serializer.serialize_i64(value);
            }
        }
        if let Ok(value) = self.obj.cast_exact::<PyFloat>() {
            let value = value.value();
            if !value.is_finite() {
                return Err(S::Error::custom("NaN and infinity are not valid JSON"));
            }
            return serializer.serialize_f64(value);
        }

        if let Ok(dict) = self.obj.cast::<PyDict>() {
            let _guard = self.enter_container::<S::Error>(dict.as_ptr() as usize)?;
            let mut map = serializer.serialize_map(Some(dict.len()))?;
            for (key, value) in dict.iter() {
                let key = key.extract::<String>().map_err(S::Error::custom)?;
                map.serialize_entry(
                    &key,
                    &PyJsonEncodeValue {
                        obj: &value,
                        ctx: self.ctx,
                        depth: self.depth + 1,
                    },
                )?;
            }
            return map.end();
        }

        if let Ok(list) = self.obj.cast::<PyList>() {
            let _guard = self.enter_container::<S::Error>(list.as_ptr() as usize)?;
            let mut seq = serializer.serialize_seq(Some(list.len()))?;
            for value in list.iter() {
                seq.serialize_element(&PyJsonEncodeValue {
                    obj: &value,
                    ctx: self.ctx,
                    depth: self.depth + 1,
                })?;
            }
            return seq.end();
        }

        if let Ok(tuple) = self.obj.cast::<PyTuple>() {
            let _guard = self.enter_container::<S::Error>(tuple.as_ptr() as usize)?;
            let mut seq = serializer.serialize_seq(Some(tuple.len()))?;
            for value in tuple.iter() {
                seq.serialize_element(&PyJsonEncodeValue {
                    obj: &value,
                    ctx: self.ctx,
                    depth: self.depth + 1,
                })?;
            }
            return seq.end();
        }

        if let Ok(value) = self.obj.extract::<bool>() {
            return serializer.serialize_bool(value);
        }

        if let Ok(value) = self.obj.extract::<i64>() {
            return serializer.serialize_i64(value);
        }

        if let Ok(value) = self.obj.extract::<u64>() {
            return serializer.serialize_u64(value);
        }

        if let Ok(value) = self.obj.extract::<f64>() {
            if !value.is_finite() {
                return Err(S::Error::custom("NaN and infinity are not valid JSON"));
            }
            return serializer.serialize_f64(value);
        }

        if let Ok(value) = self.obj.extract::<String>() {
            return serializer.serialize_str(&value);
        }

        Err(S::Error::custom(
            "Python value must be a JSON scalar, list, tuple, or dict",
        ))
    }
}

fn json_bytes_to_python(py: Python<'_>, payload: &[u8]) -> PyResult<Py<PyAny>> {
    let mut deserializer = serde_json::Deserializer::from_slice(payload);
    let value = PyJsonDecodeSeed { py }
        .deserialize(&mut deserializer)
        .map_err(|err| PyValueError::new_err(format!("failed to decode JSON payload: {err}")))?;
    deserializer
        .end()
        .map_err(|err| PyValueError::new_err(format!("failed to decode JSON payload: {err}")))?;
    Ok(value)
}

/// A Python value as JSON, for the fields of `Caller.call`.
fn python_json_value(obj: &Bound<'_, PyAny>) -> PyResult<JsonValue> {
    serde_json::from_slice(&python_to_json_bytes(obj)?)
        .map_err(|err| PyValueError::new_err(format!("failed to encode JSON: {err}")))
}

/// The JSON of `Caller.call`: the `fields` mapping, then the keyword arguments.
fn call_fields(
    fields: Option<&Bound<'_, PyAny>>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Vec<u8>> {
    let (fields, kwargs) = match (fields, kwargs) {
        (None, None) => return Ok(b"{}".to_vec()),
        (Some(fields), None) => return python_to_json_bytes(fields),
        (None, Some(kwargs)) => return python_to_json_bytes(kwargs.as_any()),
        (Some(fields), Some(kwargs)) => (fields, kwargs),
    };
    let JsonValue::Object(mut object) = python_json_value(fields)? else {
        return Err(PyTypeError::new_err(
            "Caller.call: keyword fields need a mapping as the first argument",
        ));
    };
    if let JsonValue::Object(extra) = python_json_value(kwargs.as_any())? {
        object.extend(extra);
    }
    serde_json::to_vec(&object)
        .map_err(|err| PyValueError::new_err(format!("failed to encode JSON: {err}")))
}

fn python_to_json_bytes(obj: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    let ctx = PyJsonEncodeContext {
        seen: RefCell::new(HashSet::new()),
    };
    let mut payload = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut payload);
    PyJsonEncodeValue {
        obj,
        ctx: &ctx,
        depth: 0,
    }
    .serialize(&mut serializer)
    .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))?;
    Ok(payload)
}

fn json_to_python(py: Python<'_>, value: &JsonValue) -> PyResult<Py<PyAny>> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))?;
    json_bytes_to_python(py, &payload)
}

#[cfg(test)]
fn python_to_json(obj: &Bound<'_, PyAny>) -> PyResult<JsonValue> {
    let payload = python_to_json_bytes(obj)?;
    serde_json::from_slice(&payload)
        .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))
}

/// The alternate form keeps an `anyhow` error's causes, such as the field a config typo names.
fn to_py_runtime_error(err: impl std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(format!("{err:#}"))
}

fn install_default_crypto_provider() {
    #[cfg(feature = "rustls-aws-lc")]
    {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

fn run_sync_task<F, T>(runtime: &Runtime, future: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    runtime.block_on(future)
}

fn python_handler_semaphore() -> Option<Arc<Semaphore>> {
    PYTHON_HANDLER_CONCURRENCY
        .get_or_init(|| {
            python_handler_concurrency_limit().map(|limit| Arc::new(Semaphore::new(limit)))
        })
        .clone()
}

fn python_handler_concurrency_limit() -> Option<usize> {
    if let Ok(value) = std::env::var("MQ_BRIDGE_PY_HANDLER_CONCURRENCY") {
        if value.trim() == "0" {
            return None;
        }
        if let Ok(limit) = value.parse::<usize>() {
            return Some(limit.max(1));
        }
    }

    Some(
        std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(4)
            .max(1),
    )
}

fn active_route_names() -> &'static Mutex<HashSet<String>> {
    ACTIVE_ROUTE_NAMES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn lock_active_route_names() -> PyResult<std::sync::MutexGuard<'static, HashSet<String>>> {
    active_route_names()
        .lock()
        .map_err(|_| PyRuntimeError::new_err("Active route name lock poisoned"))
}

/// Wait for an explicit `stop()` or for the route to end on its own — a drained
/// source under `exit_on_empty`, an exhausted stream, or a permanent failure.
///
/// Returns the terminal outcome when the route ended by itself, `None` when a
/// stop or a process-wide shutdown was requested. Without this a drain-then-exit
/// route would block its caller forever on a stop signal that never arrives.
async fn wait_for_stop_or_end(
    name: &str,
    stop_rx: oneshot::Receiver<()>,
) -> Option<core::RouteOutcome> {
    tokio::pin!(stop_rx);
    loop {
        tokio::select! {
            _ = &mut stop_rx => return None,
            _ = core::shutdown::shutdown_requested() => return None,
            _ = tokio::time::sleep(ROUTE_END_POLL_INTERVAL) => {
                if let Some(outcome) = core::route_outcome(name) {
                    return Some(outcome);
                }
            }
        }
    }
}

/// Turn a self-terminated route's outcome into the result `run()`/`join()`
/// reports. A clean drain is success; a permanent failure raises with the cause
/// from the route's status.
fn outcome_to_result(name: &str, outcome: Option<core::RouteOutcome>) -> anyhow::Result<()> {
    if outcome == Some(core::RouteOutcome::Failed) {
        let cause = core::route_status(name)
            .and_then(|status| status.error)
            .unwrap_or_else(|| "permanent error".to_string());
        return Err(anyhow!("Route '{name}' failed: {cause}"));
    }
    Ok(())
}

/// Clear a route's running state and release its reserved name once it has
/// stopped. Called from whichever thread drives the route to completion.
fn finish_run(run_state: &Arc<Mutex<RouteRunState>>, name: &str) {
    // The name goes first: `stop()` returns once `ended` counts its run.
    if let Ok(mut active_route_names) = active_route_names().lock() {
        active_route_names.remove(name);
    }
    if let Ok(mut state) = run_state.lock() {
        state.running = false;
        state.ended = state.started;
        state.stop_tx = None;
    }
}

/// False on a thread that runs a route's work: a Tokio worker, a Python handler thread or the
/// asyncio loop of the `async def` handlers.
fn may_wait_for_stop() -> bool {
    let route_thread = thread::current()
        .name()
        .is_some_and(|name| name.starts_with("mqb-py") || name.starts_with("mq-bridge-py"));
    tokio::runtime::Handle::try_current().is_err() && !route_thread && !ON_HANDLER_LOOP.get()
}

/// Register a Python endpoint factory under `name`, making `name` usable as an
/// endpoint type in route configs (`{"input": {"pulsar": {...}}}`, or the
/// explicit `{"custom": {"name": "pulsar", "config": {...}}}` form).
///
/// `factory` is called as `factory(route_name, config)` once per route leg and
/// must return an object implementing `receive_batch(max_messages)` (input side)
/// and/or `send_batch(messages)` (output side), optionally `commit(dispositions)`
/// and `close()`. Register before starting any route that names it; registering
/// the same name twice raises and keeps the first factory — call
/// `unregister_endpoint(name)` first to replace it.
#[pyfunction]
fn register_endpoint(py: Python<'_>, name: &str, factory: Py<PyAny>) -> PyResult<()> {
    if name.trim().is_empty() {
        return Err(PyValueError::new_err("endpoint name must not be empty"));
    }
    if !factory.bind(py).is_callable() {
        return Err(PyTypeError::new_err(
            "factory must be callable as factory(route_name, config)",
        ));
    }
    core::extensions::register_endpoint_factory(
        name,
        Arc::new(PyEndpointFactory {
            name: name.to_string(),
            factory,
        }),
    )
    .map_err(|err| PyValueError::new_err(format!("{err:#}")))?;
    Ok(())
}

/// Drop the endpoint factory registered under `name`, releasing the reference it
/// holds on the Python factory object. Returns `True` when a factory was removed,
/// `False` when `name` was not registered. Call only after every route using the
/// endpoint has stopped; routes already holding an instance keep running.
#[pyfunction]
fn unregister_endpoint(name: &str) -> bool {
    core::extensions::unregister_endpoint_factory(name)
}

/// Register a Python middleware factory under `name`, making it usable in any
/// endpoint's `middlewares` list as `{"custom": {"name": name, "config": {...}}}`.
///
/// `factory` is called as `factory(route_name, config)` once per endpoint the
/// middleware is attached to. It must return an object implementing
/// `on_receive(messages)` (applies on an input endpoint) and/or
/// `on_send(messages)` (applies on an output endpoint). A side the object does
/// not implement passes through untouched.
///
/// Both hooks take the batch and must return one item per input message: a
/// `Message` (kept, possibly rewritten) or `None` to drop it. Keeping the length
/// fixed is what lets acknowledgements stay aligned with the source batch.
#[pyfunction]
fn register_middleware(py: Python<'_>, name: &str, factory: Py<PyAny>) -> PyResult<()> {
    if name.trim().is_empty() {
        return Err(PyValueError::new_err("middleware name must not be empty"));
    }
    if !factory.bind(py).is_callable() {
        return Err(PyTypeError::new_err(
            "factory must be callable as factory(route_name, config)",
        ));
    }
    core::extensions::register_middleware_factory(
        name,
        Arc::new(PyMiddlewareFactory {
            name: name.to_string(),
            factory,
        }),
    )
    .map_err(|err| PyValueError::new_err(format!("{err:#}")))?;
    Ok(())
}

/// Drop the middleware factory registered under `name`, releasing the reference
/// it holds on the Python factory object. Returns `True` when a factory was
/// removed, `False` when `name` was not registered. Call only after every route
/// using the middleware has stopped.
#[pyfunction]
fn unregister_middleware(name: &str) -> bool {
    core::extensions::unregister_middleware_factory(name)
}

/// Load a native endpoint plugin and register the endpoint it provides.
///
/// `path` is the compiled plugin library shipped by an endpoint package (for
/// example `mq_bridge_pulsar`); those packages expose a `register()` helper that
/// resolves the bundled file and calls this. Returns the registered endpoint
/// name, which routes then use as `type`/`custom name`.
///
/// Call once, before starting routes. Loading the same file again is a no-op.
/// A plugin is native code with the same privileges as the interpreter.
#[pyfunction]
fn load_endpoint_plugin(py: Python<'_>, path: String) -> PyResult<String> {
    #[cfg(feature = "plugin")]
    {
        py.detach(|| core::plugin::load_endpoint_plugin(&path))
            .map(|info| info.name)
            .map_err(|err| PyRuntimeError::new_err(format!("{err:#}")))
    }
    #[cfg(not(feature = "plugin"))]
    {
        let _ = (py, path);
        Err(PyRuntimeError::new_err(
            "this mq_bridge build was compiled without native plugin support",
        ))
    }
}

/// Load the one installed plugin library named for `name` (`libmq_bridge_<name>`)
/// from the plugin search path, and nothing else. Returns the names it registered.
#[pyfunction]
fn load_installed_plugin(py: Python<'_>, name: String) -> PyResult<Vec<String>> {
    #[cfg(feature = "plugin")]
    {
        py.detach(|| core::plugin::load_installed_plugin(&name))
            .map(|infos| infos.into_iter().map(|info| info.name).collect())
            .map_err(|err| PyRuntimeError::new_err(format!("{err:#}")))
    }
    #[cfg(not(feature = "plugin"))]
    {
        let _ = (py, name);
        Err(PyRuntimeError::new_err(
            "this mq_bridge build was compiled without native plugin support",
        ))
    }
}

/// Let routes load any installed plugin whose endpoint or middleware they name.
/// Off by default; `MQB_PLUGIN_DISCOVERY=1` does the same.
#[pyfunction]
fn enable_plugin_discovery() {
    #[cfg(feature = "plugin")]
    core::plugin::enable_plugin_discovery();
}

/// Return the JSON Schema for the route/config mapping, generated on demand
/// from the compiled Rust models (no checked-in copy, so it cannot drift).
#[pyfunction]
fn config_schema(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let schema = schemars::schema_for!(core::models::Config);
    let json = serde_json::to_vec(&schema)
        .map_err(|err| PyRuntimeError::new_err(format!("failed to serialize schema: {err}")))?;
    json_bytes_to_python(py, &json)
}

/// Forward one library log event into Python's `logging` module.
fn emit_to_python_logging(py: Python<'_>, record: &common::logging::LogEvent) -> PyResult<()> {
    let logging = py.import("logging")?;
    let logger = logging.call_method1("getLogger", (record.python_logger_name(),))?;
    let levelno = record.python_levelno();
    // Let Python's per-logger level/config decide before we pay for the call.
    if logger
        .call_method1("isEnabledFor", (levelno,))?
        .extract::<bool>()?
    {
        logger.call_method1("log", (levelno, record.message.as_str()))?;
    }
    Ok(())
}

/// A `tracing` layer that delivers events to Python's `logging` module.
struct PyLogLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PyLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        // Background transport threads can emit events during/after interpreter
        // shutdown; touching a torn-down interpreter would segfault.
        if unsafe { pyo3::ffi::Py_IsInitialized() } == 0 {
            return;
        }
        let record = common::logging::record_from_event(event);
        Python::attach(|py| {
            // A logging failure must never propagate out of the event path.
            let _ = emit_to_python_logging(py, &record);
        });
    }
}

/// Route the library's `tracing` events into Python's standard `logging`
/// module. Call once at startup; configure output with `logging` as usual
/// (`logging.basicConfig(level=...)`, handlers, formatters). `level` seeds the
/// Rust-side filter (default `"warn"`); the `MQ_BRIDGE_LOG` / `RUST_LOG` env
/// vars override it. Filtering happens in Rust, so suppressed events never
/// cross into Python.
#[pyfunction]
#[pyo3(signature = (level=None))]
fn init_logging(level: Option<String>) -> PyResult<()> {
    let filter = common::logging::env_filter(level.as_deref());
    tracing_subscriber::registry()
        .with(filter)
        .with(PyLogLayer)
        .try_init()
        .map_err(|err| {
            PyRuntimeError::new_err(format!("mq_bridge logging is already initialized: {err}"))
        })?;
    Ok(())
}

/// Request a graceful shutdown of every route: running ones stop, and ones
/// started afterwards stop immediately. Wire it to your own signal handling, e.g.
/// `signal.signal(signal.SIGTERM, lambda *_: mq_bridge.request_shutdown())`.
/// Returns `True` only for the first request, so a caller can force-exit on the
/// second. The request cannot be undone.
#[pyfunction]
fn request_shutdown() -> bool {
    core::shutdown::request_shutdown()
}

/// `True` once `request_shutdown()` has been called.
#[pyfunction]
fn is_shutdown_requested() -> bool {
    core::shutdown::is_shutdown_requested()
}

#[pymodule(gil_used = true)]
#[pyo3(name = "_mq_bridge")]
fn _mq_bridge(module: &Bound<'_, PyModule>) -> PyResult<()> {
    install_default_crypto_provider();
    module.add_class::<Message>()?;
    module.add_class::<Route>()?;
    module.add_class::<Publisher>()?;
    module.add_class::<Caller>()?;
    module.add_class::<Consumer>()?;
    module.add_class::<MemoryDrainer>()?;
    module.add_class::<StaticFiles>()?;
    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    module.add_function(wrap_pyfunction!(config_schema, module)?)?;
    module.add_function(wrap_pyfunction!(init_logging, module)?)?;
    module.add_function(wrap_pyfunction!(is_shutdown_requested, module)?)?;
    module.add_function(wrap_pyfunction!(request_shutdown, module)?)?;
    module.add_function(wrap_pyfunction!(load_endpoint_plugin, module)?)?;
    module.add_function(wrap_pyfunction!(load_installed_plugin, module)?)?;
    module.add_function(wrap_pyfunction!(enable_plugin_discovery, module)?)?;
    module.add_function(wrap_pyfunction!(register_endpoint, module)?)?;
    module.add_function(wrap_pyfunction!(register_middleware, module)?)?;
    module.add_function(wrap_pyfunction!(unregister_endpoint, module)?)?;
    module.add_function(wrap_pyfunction!(unregister_middleware, module)?)?;
    module.add("RetryableError", module.py().get_type::<RetryableError>())?;
    module.add(
        "NonRetryableError",
        module.py().get_type::<NonRetryableError>(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn write_yaml(contents: &str) -> String {
        let path =
            std::env::temp_dir().join(format!("mq-bridge-py-{}.yaml", fast_uuid_v7::gen_id()));
        fs::write(&path, contents).expect("failed to write test config");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn test_route_from_yaml_supports_top_level_map() {
        let path = write_yaml(
            r#"
my_route:
  input:
    memory: { topic: "inbox", capacity: 8 }
  output:
    memory: { topic: "outbox", capacity: 8 }
"#,
        );

        let route = Python::attach(|py| Route::from_file(py, &path, Some("my_route"))).unwrap();
        assert_eq!(route.name, "my_route");
    }

    #[test]
    fn test_route_from_yaml_supports_routes_section() {
        let path = write_yaml(
            r#"
routes:
  section_route:
    input:
      memory: { topic: "inbox", capacity: 8 }
    output:
      memory: { topic: "outbox", capacity: 8 }
"#,
        );

        let route =
            Python::attach(|py| Route::from_file(py, &path, Some("section_route"))).unwrap();
        assert_eq!(route.name, "section_route");
    }

    #[test]
    fn test_route_from_yaml_supports_single_route_document() {
        let path = write_yaml(
            r#"
input:
  memory: { topic: "single-in", capacity: 8 }
output:
  memory: { topic: "single-out", capacity: 8 }
"#,
        );

        let route = Python::attach(|py| Route::from_file(py, &path, Some("orders_route"))).unwrap();
        assert_eq!(route.name, "orders_route");
    }

    #[test]
    fn test_route_from_yaml_without_name_parses_single_route() {
        let path = write_yaml(
            r#"
input:
  memory: { topic: "nameless-in", capacity: 8 }
output:
  memory: { topic: "nameless-out", capacity: 8 }
"#,
        );

        let route = Python::attach(|py| Route::from_file(py, &path, None)).unwrap();
        assert!(route.name.starts_with("route-"));
    }

    #[test]
    fn test_publisher_from_yaml_loads_publishers_section() {
        let path = write_yaml(
            r#"
publishers:
  echo:
    response: {}
"#,
        );

        let _publisher =
            Python::attach(|py| Publisher::from_file(py, &path, Some("echo"))).unwrap();
    }

    #[test]
    fn test_publisher_from_yaml_supports_single_endpoint_document() {
        let path = write_yaml(
            r#"
memory:
  topic: "single-publisher"
  capacity: 8
"#,
        );

        let _publisher =
            Python::attach(|py| Publisher::from_file(py, &path, Some("orders_publisher"))).unwrap();
    }

    #[test]
    fn test_load_document_supports_mqb_export_json() {
        let path = write_yaml(
            r#"
{
  "type": "mqb-export",
  "version": 1,
  "config": {
    "publishers": [
      {
        "name": "incoming",
        "endpoint": {
          "memory": {
            "topic": "orders",
            "capacity": 16
          }
        }
      }
    ],
    "routes": {
      "orders_route": {
        "input": {
          "memory": {
            "topic": "orders",
            "capacity": 16
          }
        },
        "output": {
          "response": {}
        }
      }
    }
  }
}
"#,
        );

        let document =
            common::load_document_from_value(common::load_config_value(Path::new(&path)).unwrap())
                .unwrap();
        assert!(document.routes.contains_key("orders_route"));
        assert!(document.publishers.contains_key("incoming"));
    }

    #[test]
    fn test_json_conversion_round_trip() {
        Python::attach(|py| {
            let value = json!({
                "name": "mq-bridge",
                "count": 3,
                "enabled": true,
                "items": [1, 2, null, {"nested": "ok"}]
            });

            let py_value = json_to_python(py, &value).unwrap();
            let round_trip = python_to_json(py_value.bind(py)).unwrap();
            assert_eq!(round_trip, value);
        });
    }

    #[test]
    fn test_python_result_mapping() {
        Python::attach(|py| {
            let none_value = py.None();
            assert!(matches!(
                python_result_to_handled(none_value.bind(py), 7, CanonicalMessage::from(""))
                    .unwrap(),
                Handled::Ack
            ));

            let py_message = Py::new(
                py,
                Message::new(
                    b"hello".to_vec(),
                    Some(HashMap::from([("kind".to_string(), "demo".to_string())])),
                    Some(format_message_id(9)),
                )
                .unwrap(),
            )
            .unwrap();
            match python_result_to_handled(
                py_message.bind(py).as_any(),
                11,
                CanonicalMessage::from("")
                    .with_metadata(HashMap::from([("source".to_string(), "input".to_string())])),
            )
            .unwrap()
            {
                Handled::Publish(message) => {
                    assert_eq!(message.payload.as_ref(), b"hello");
                    assert_eq!(message.get_metadata("kind"), Some("demo"));
                    assert_eq!(message.message_id, 11);
                }
                Handled::Ack => panic!("expected publish"),
            }

            let py_dict = PyDict::new(py);
            py_dict.set_item("seen", 42).unwrap();
            match python_result_to_handled(
                py_dict.as_any(),
                13,
                CanonicalMessage::from("").with_metadata(HashMap::from([
                    ("kind".to_string(), "demo.kind".to_string()),
                    ("reply_to".to_string(), "memory://reply".to_string()),
                ])),
            )
            .unwrap()
            {
                Handled::Publish(message) => {
                    let parsed: JsonValue = message.parse().unwrap();
                    assert_eq!(parsed, json!({ "seen": 42 }));
                    assert_eq!(message.get_metadata("kind"), Some("demo.kind"));
                    assert_eq!(message.message_id, 13);
                }
                Handled::Ack => panic!("expected publish"),
            }
        });
    }

    #[test]
    fn test_python_to_json_rejects_cycles() {
        Python::attach(|py| {
            let list = PyList::empty(py);
            list.append(list.clone()).unwrap();

            let err = python_to_json(list.as_any()).unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.to_string()
                    .contains("Cyclic Python container values are not supported"),
                "unexpected error: {err}"
            );
        });
    }

    #[test]
    fn test_config_schema_is_always_available() {
        Python::attach(|py| {
            let schema = config_schema(py).unwrap();
            let schema = schema.bind(py).cast::<PyDict>().unwrap();

            assert_eq!(
                schema
                    .get_item("type")
                    .unwrap()
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "object"
            );
        });
    }

    #[cfg(feature = "rustls-aws-lc")]
    #[test]
    fn test_module_init_installs_rustls_provider() {
        Python::attach(|py| {
            let module = PyModule::new(py, "_mq_bridge").unwrap();
            _mq_bridge(&module).unwrap();
        });

        assert!(
            rustls::crypto::CryptoProvider::get_default().is_some(),
            "Python module init should install the selected rustls CryptoProvider"
        );
    }

    #[test]
    fn test_python_error_mapping_respects_retryable_exceptions() {
        Python::attach(|py| {
            let retryable = PyErr::new::<RetryableError, _>("temporary");
            let non_retryable = PyErr::new::<NonRetryableError, _>("permanent");
            let generic = PyRuntimeError::new_err("boom");

            assert!(matches!(
                python_error_to_handler_error(py_err_context("demo", 1), retryable),
                HandlerError::Retryable(_)
            ));
            assert!(matches!(
                python_error_to_handler_error(py_err_context("demo", 2), non_retryable),
                HandlerError::NonRetryable(_)
            ));
            assert!(matches!(
                python_error_to_handler_error(py_err_context("demo", 3), generic),
                HandlerError::NonRetryable(_)
            ));

            let retryable_type = py.get_type::<RetryableError>();
            let non_retryable_type = py.get_type::<NonRetryableError>();
            assert_eq!(retryable_type.name().unwrap(), "RetryableError");
            assert_eq!(non_retryable_type.name().unwrap(), "NonRetryableError");
        });
    }

    #[test]
    fn test_with_handler_receives_message() {
        let path = write_yaml(
            r#"
routes:
  raw_route:
    input:
      memory: { topic: "inbox", capacity: 8 }
    output:
      memory: { topic: "outbox", capacity: 8 }
"#,
        );

        let route = Python::attach(|py| {
            Py::new(py, Route::from_file(py, &path, Some("raw_route")).unwrap()).unwrap()
        });
        Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                pyo3::ffi::c_str!("def handle(msg):\n    return msg\n"),
                pyo3::ffi::c_str!("raw_route_handler.py"),
                pyo3::ffi::c_str!("raw_route_handler"),
            )
            .unwrap();
            let route_ref = route.bind(py).borrow_mut();
            Route::with_handler(route_ref, py, module.getattr("handle").unwrap().unbind()).unwrap();
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_handler_dispatches_json() {
        let path = write_yaml(
            r#"
routes:
  typed_route:
    input:
      memory: { topic: "typed-in", capacity: 8 }
    output:
      response: {}
"#,
        );

        let route = Python::attach(|py| {
            Py::new(
                py,
                Route::from_file(py, &path, Some("typed_route")).unwrap(),
            )
            .unwrap()
        });
        Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                pyo3::ffi::c_str!("def handle(data):\n    return {'seen': data['value']}\n"),
                pyo3::ffi::c_str!("typed_route_handler.py"),
                pyo3::ffi::c_str!("typed_route_handler"),
            )
            .unwrap();
            let route_ref = route.bind(py).borrow_mut();
            Route::add_handler(
                route_ref,
                py,
                "demo.kind",
                module.getattr("handle").unwrap().unbind(),
            )
            .unwrap();
        });

        let handler = Python::attach(|py| {
            route
                .bind(py)
                .borrow()
                .route
                .lock()
                .unwrap()
                .output
                .handler
                .clone()
                .expect("handler should be attached")
        });

        let message = CanonicalMessage::from_json(json!({ "value": 21 }))
            .unwrap()
            .with_type_key("demo.kind");
        match handler.handle(message).await.unwrap() {
            Handled::Publish(message) => {
                let parsed: JsonValue = message.parse().unwrap();
                assert_eq!(parsed, json!({ "seen": 21 }));
                assert_eq!(message.get_metadata("kind"), Some("demo.kind"));
            }
            Handled::Ack => panic!("expected publish"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_direct_python_handler_dispatches_json() {
        let callable = Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                pyo3::ffi::c_str!("def handle(data):\n    return {'seen': data['value']}\n"),
                pyo3::ffi::c_str!("direct_handler.py"),
                pyo3::ffi::c_str!("direct_handler"),
            )
            .unwrap();
            module.getattr("handle").unwrap().unbind()
        });
        let handler = PythonHandler::with_executor_mode(
            "direct:test",
            PythonHandlerMode::Json,
            callable,
            PythonHandlerExecutorMode::Direct,
        );

        let message = CanonicalMessage::from_json(json!({ "value": 34 })).unwrap();
        match handler.handle(message).await.unwrap() {
            Handled::Publish(message) => {
                let parsed: JsonValue = message.parse().unwrap();
                assert_eq!(parsed, json!({ "seen": 34 }));
            }
            Handled::Ack => panic!("expected publish"),
        }
    }

    fn batch_handler(code: &std::ffi::CStr) -> PythonHandler {
        let callable = Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                code,
                pyo3::ffi::c_str!("batch_handler.py"),
                pyo3::ffi::c_str!("batch_handler"),
            )
            .unwrap();
            module.getattr("handle").unwrap().unbind()
        });
        PythonHandler::with_executor_mode(
            "batch:test",
            PythonHandlerMode::Batch,
            callable,
            PythonHandlerExecutorMode::Direct,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_batch_handler_gets_whole_batch() {
        let handler = batch_handler(pyo3::ffi::c_str!(
            "def handle(msgs):\n    n = len(msgs)\n    return [{'n': n, 'v': m.json()['v']} for m in msgs]\n"
        ));
        assert!(handler.prefers_batches());
        let msgs = (1..=3)
            .map(|v| CanonicalMessage::from_json(json!({ "v": v })).unwrap())
            .collect();
        let results = handler.handle_many(msgs).await;
        let parsed: Vec<JsonValue> = results
            .into_iter()
            .map(|r| match r.unwrap() {
                Handled::Publish(m) => m.parse().unwrap(),
                Handled::Ack => panic!("expected publish"),
            })
            .collect();
        assert_eq!(
            parsed,
            vec![
                json!({ "n": 3, "v": 1 }),
                json!({ "n": 3, "v": 2 }),
                json!({ "n": 3, "v": 3 })
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_batch_handler_wrong_length_fails_every_message() {
        let handler = batch_handler(pyo3::ffi::c_str!("def handle(msgs):\n    return [None]\n"));
        let msgs = (0..2)
            .map(|v| CanonicalMessage::from_json(json!({ "v": v })).unwrap())
            .collect();
        let results = handler.handle_many(msgs).await;
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|r| matches!(r, Err(HandlerError::NonRetryable(_))))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_message_handler_does_not_prefer_batches() {
        let callable = Python::attach(|py| {
            py.eval(pyo3::ffi::c_str!("lambda m: m"), None, None)
                .unwrap()
                .unbind()
        });
        let handler = PythonHandler::with_executor_mode(
            "message:test",
            PythonHandlerMode::Message,
            callable,
            PythonHandlerExecutorMode::Direct,
        );
        assert!(!handler.prefers_batches());
    }

    #[test]
    fn test_python_handler_executor_mode_parser() {
        assert_eq!(
            parse_python_handler_executor_mode(None),
            PythonHandlerExecutorMode::Worker
        );
        assert_eq!(
            parse_python_handler_executor_mode(Some("")),
            PythonHandlerExecutorMode::Worker
        );
        assert_eq!(
            parse_python_handler_executor_mode(Some("worker")),
            PythonHandlerExecutorMode::Worker
        );
        assert_eq!(
            parse_python_handler_executor_mode(Some("DIRECT")),
            PythonHandlerExecutorMode::Direct
        );
        assert_eq!(
            parse_python_handler_executor_mode(Some("unknown")),
            PythonHandlerExecutorMode::Worker
        );
    }

    #[test]
    fn test_python_handler_executor_mode_constructs_direct() {
        let callable = Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                pyo3::ffi::c_str!("def handle(data):\n    return data\n"),
                pyo3::ffi::c_str!("executor_mode_handler.py"),
                pyo3::ffi::c_str!("executor_mode_handler"),
            )
            .unwrap();
            module.getattr("handle").unwrap().unbind()
        });
        let handler = PythonHandler::with_executor_mode(
            "executor-mode:test",
            PythonHandlerMode::Json,
            callable,
            PythonHandlerExecutorMode::Direct,
        );

        assert!(matches!(handler.executor, PythonHandlerExecutor::Direct(_)));
    }

    #[test]
    fn test_publisher_send_and_request_support_message_and_bytes() {
        let path = write_yaml(
            r#"
publishers:
  echo:
    response: {}
"#,
        );

        let publisher = Python::attach(|py| Publisher::from_file(py, &path, Some("echo"))).unwrap();
        Python::attach(|py| {
            let bytes_arg = PyBytes::new(py, b"hello");
            publisher
                .send(
                    py,
                    bytes_arg.as_any(),
                    Some(HashMap::from([("kind".to_string(), "demo".to_string())])),
                )
                .unwrap();

            let message = Py::new(
                py,
                Message::new(
                    b"world".to_vec(),
                    Some(HashMap::from([("kind".to_string(), "reply".to_string())])),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
            let response = publisher
                .request(py, message.bind(py).as_any(), None)
                .unwrap();

            assert_eq!(response.payload.as_ref(), b"world");
            assert_eq!(response.metadata.get("kind"), Some("reply"));
            assert!(response.id.is_some());
        });
    }

    #[test]
    fn test_publisher_send_batch_publishes_all() {
        let path = write_yaml(
            r#"
publishers:
  mem:
    memory:
      topic: send_batch_topic
"#,
        );

        let publisher = Python::attach(|py| Publisher::from_file(py, &path, Some("mem"))).unwrap();
        Python::attach(|py| {
            let msg = Py::new(py, Message::new(b"one".to_vec(), None, None).unwrap()).unwrap();
            let items = PyList::new(
                py,
                [
                    msg.bind(py).as_any().clone(),
                    PyBytes::new(py, b"two").into_any(),
                    PyBytes::new(py, b"three").into_any(),
                ],
            )
            .unwrap();
            publisher.send_batch(py, items.as_any()).unwrap();
        });

        let drainer =
            Python::attach(|py| MemoryDrainer::from_topic(py, "send_batch_topic", 65536)).unwrap();
        let drained = Python::attach(|py| drainer.drain(py, 3, Some(5.0), 256)).unwrap();
        assert_eq!(drained, 3);
    }

    #[test]
    fn test_publisher_send_json_and_request_json_serialize_in_rust() {
        let path = write_yaml(
            r#"
publishers:
  echo:
    response: {}
"#,
        );

        let publisher = Python::attach(|py| Publisher::from_file(py, &path, Some("echo"))).unwrap();
        Python::attach(|py| {
            let data = PyDict::new(py);
            data.set_item("order_id", 42).unwrap();
            data.set_item("status", "created").unwrap();

            publisher
                .send_json(
                    py,
                    data.as_any(),
                    Some(HashMap::from([(
                        "kind".to_string(),
                        "order.created".to_string(),
                    )])),
                    None,
                )
                .unwrap();

            let response = publisher
                .request_json(py, data.as_any(), None, None)
                .unwrap();
            let parsed: JsonValue = serde_json::from_slice(&response.payload).unwrap();

            assert_eq!(parsed, json!({ "order_id": 42, "status": "created" }));
            assert!(response.id.is_some());
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_python_exceptions_become_handler_errors() {
        let handler = Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                pyo3::ffi::c_str!("def fail(msg):\n    raise RuntimeError('boom')\n"),
                pyo3::ffi::c_str!("failing_handler.py"),
                pyo3::ffi::c_str!("failing_handler"),
            )
            .unwrap();
            PythonHandler::message("failing", module.getattr("fail").unwrap().unbind())
        });

        let message = CanonicalMessage::from_vec(b"hello".to_vec());
        let result = handler.handle(message).await;
        assert!(matches!(result, Err(HandlerError::NonRetryable(_))));
    }

    #[test]
    fn test_route_stop_unblocks_run() {
        let path = write_yaml(
            r#"
routes:
  stoppable_route:
    input:
      memory: { topic: "stop-in", capacity: 8 }
    output:
      memory: { topic: "stop-out", capacity: 8 }
"#,
        );

        let route = Arc::new(
            Python::attach(|py| Route::from_file(py, &path, Some("stoppable_route"))).unwrap(),
        );
        let run_route = Arc::clone(&route);
        let thread = std::thread::spawn(move || {
            Python::attach(|py| run_route.run(py)).unwrap();
        });

        std::thread::sleep(Duration::from_millis(200));
        Python::attach(|py| route.stop(py)).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn test_route_run_rejects_duplicate_name() {
        let path = write_yaml(
            r#"
routes:
  shared_route:
    input:
      memory: { topic: "shared-in", capacity: 8 }
    output:
      memory: { topic: "shared-out", capacity: 8 }
"#,
        );

        let first = Arc::new(
            Python::attach(|py| Route::from_file(py, &path, Some("shared_route"))).unwrap(),
        );
        let second =
            Python::attach(|py| Route::from_file(py, &path, Some("shared_route"))).unwrap();

        let run_route = Arc::clone(&first);
        let thread = std::thread::spawn(move || {
            Python::attach(|py| run_route.run(py)).unwrap();
        });

        std::thread::sleep(Duration::from_millis(200));

        let err = Python::attach(|py| second.run(py)).unwrap_err();
        assert!(
            err.to_string()
                .contains("A route named 'shared_route' is already running"),
            "unexpected error: {err}"
        );

        Python::attach(|py| first.stop(py)).unwrap();
        // Once `stop()` returns, the name is free for another route.
        Python::attach(|py| {
            second.start(py)?;
            second.stop(py)
        })
        .unwrap();
        thread.join().unwrap();
    }
}
