//! Python functions and coroutines as message handlers.

use std::cell::Cell;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use super::json::{json_bytes_to_python, python_to_json_bytes};
use super::{Message, RetryableError};
use ::mq_bridge as core;
use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use core::canonical_message::format_message_id;
use core::traits::Handler;
use core::{CanonicalMessage, Handled, HandlerError};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyAny, PyByteArray, PyBytes, PyDict, PyList, PySet, PyString};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tracing::error;

static PYTHON_HANDLER_CONCURRENCY: OnceLock<Option<Arc<Semaphore>>> = OnceLock::new();
#[derive(Clone, Copy, Debug)]
pub(super) enum PythonHandlerMode {
    Message,
    Json,
    /// One call per batch with a list of `Message`s, returning one result per message.
    Batch,
}

#[derive(Clone)]
pub(super) struct PythonHandler {
    label: String,
    mode: PythonHandlerMode,
    pub(super) executor: PythonHandlerExecutor,
}

#[derive(Clone)]
pub(super) enum PythonHandlerExecutor {
    Worker(Arc<PythonWorker>),
    Direct(Arc<Py<PyAny>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PythonHandlerExecutorMode {
    Worker,
    Direct,
}

pub(super) struct PythonWorker {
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
    pub(super) fn message(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Message, callable)
    }

    pub(super) fn json(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Json, callable)
    }

    pub(super) fn batch(label: impl Into<String>, callable: Py<PyAny>) -> Self {
        Self::new(label, PythonHandlerMode::Batch, callable)
    }

    fn new(label: impl Into<String>, mode: PythonHandlerMode, callable: Py<PyAny>) -> Self {
        Self::with_executor_mode(label, mode, callable, python_handler_executor_mode())
    }

    pub(super) fn with_executor_mode(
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

pub(super) fn parse_python_handler_executor_mode(value: Option<&str>) -> PythonHandlerExecutorMode {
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
    pub(super) static ON_HANDLER_LOOP: Cell<bool> = const { Cell::new(false) };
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

pub(super) struct PyErrorContext<'a> {
    label: &'a str,
    message_id: u128,
}

pub(super) fn py_err_context(label: &str, message_id: u128) -> PyErrorContext<'_> {
    PyErrorContext { label, message_id }
}

pub(super) fn python_error_to_handler_error(ctx: PyErrorContext<'_>, err: PyErr) -> HandlerError {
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

pub(super) fn python_result_to_handled(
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
