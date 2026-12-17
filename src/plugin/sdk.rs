//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Author an endpoint plugin with normal Rust traits instead of raw FFI.
//!
//! An endpoint author implements the usual mq-bridge contracts —
//! [`CustomEndpointFactory`], [`MessageConsumer`]
//! and [`MessagePublisher`] — and exports them through the stable C ABI with one
//! macro:
//!
//! ```ignore
//! #[derive(Debug, Default)]
//! struct PulsarFactory;
//!
//! impl mq_bridge::traits::CustomEndpointFactory for PulsarFactory { /* ... */ }
//!
//! mq_bridge::export_endpoint_plugin! {
//!     name: "pulsar",
//!     factory: PulsarFactory,
//! }
//! ```
//!
//! Depend on mq-bridge with the `plugin-sdk` feature and build the crate as both
//! a normal library and a plugin:
//!
//! ```toml
//! [lib]
//! crate-type = ["rlib", "cdylib"]
//! ```
//!
//! The `rlib` lets Rust users link the endpoint directly (and lets you test it
//! as plain Rust); the `cdylib` is what [`load_endpoint_plugin`](super::load_endpoint_plugin)
//! opens, and what the Python and Node.js packages ship.
//!
//! This module takes care of everything the ABI requires: panic containment,
//! buffer allocation and release, handle lifetimes, error translation (retryable
//! / permanent / connection / end-of-stream), and the plugin's own async
//! runtime, since futures cannot cross the boundary. Acknowledgement timing is
//! passed through unchanged: the host's batch commit reaches your
//! [`ReceivedBatch`](crate::ReceivedBatch) commit function, so nothing is acked
//! before the route says so.
//!
//! The factory type must implement `Default` — the ABI constructs it with no
//! arguments — and be `Send + Sync`. Configure endpoints through the route's
//! `config` object, not through factory state.
//!
//! Publish responses, `MessageDisposition::Reply` and `status()` cross the ABI
//! from 1.2 on; per-message publish failures from 1.1 on. A host older than
//! that sees whole-batch results and an acknowledged reply.
//!
//! See [`conformance`](super::conformance) for the suite to run against your
//! endpoint both linked directly and loaded as a plugin.

use std::collections::HashMap;
use std::ffi::c_void;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use anyhow::Context;
use futures::FutureExt;
use tokio::sync::Mutex;

use crate::errors::{ConsumerError, InvalidConfig, ProcessingError};
use crate::plugin::message::{AbiMessages, from_abi, read_message};
use crate::support::plugin_abi::{
    MQB_CAP_CONSUMER, MQB_CAP_MIDDLEWARE, MQB_CAP_MIDDLEWARE_WRAP, MQB_CAP_PUBLISHER,
    MQB_DELIVERY_ACKNOWLEDGES, MQB_DELIVERY_IDEMPOTENT_SINK, MQB_DELIVERY_REPLAYS_FROM_START,
    MQB_DELIVERY_REQUIRES_FULL_REPLAY, MQB_DISCONNECT_COMPLETED, MQB_DISCONNECT_FAILED,
    MQB_DISPOSITION_NACK, MQB_DISPOSITION_REPLY, MQB_END_OF_STREAM, MQB_ERR_CONNECTION,
    MQB_ERR_INVALID_CONFIG, MQB_ERR_PANIC, MQB_ERR_PERMANENT, MQB_ERR_RETRYABLE,
    MQB_ERR_UNSUPPORTED, MQB_MESSAGE_DROPPED, MQB_MESSAGE_KEPT, MQB_MESSAGE_REPLACED,
    MQB_MIDDLEWARE_DEAD_LETTERS, MQB_MIDDLEWARE_RECEIVE, MQB_MIDDLEWARE_RETRIES,
    MQB_MIDDLEWARE_SEND, MQB_OK, MQB_OUTCOME_OK, MQB_OUTCOME_PERMANENT, MQB_OUTCOME_RETRYABLE,
    MQB_PACK_ACCEPT, MQB_PACK_DISABLED, MQB_PACK_UNSUPPORTED, MQB_PENDING, MQB_PLUGIN_ABI_MAJOR,
    MQB_PLUGIN_ABI_MINOR, MQB_SCHEMA_ENDPOINT, MQB_SCHEMA_MIDDLEWARE, MqbBatchHandle, MqbBuffer,
    MqbCompletion, MqbConsumerHandle, MqbFactoryHandle, MqbFilterHandle, MqbKeyValue, MqbMessage,
    MqbMiddlewareHandle, MqbPackOffer, MqbPluginVTable, MqbPublishTurn, MqbPublisherHandle,
    MqbResponsesHandle, MqbSlice, MqbStatus,
};
use crate::traits::{
    BatchCommitFunc, CustomEndpointFactory, CustomMiddlewareFactory, DisconnectOutcome,
    EndpointStatus, MessageConsumer, MessageDisposition, MessagePublisher, PackSupport,
};
use crate::{CanonicalMessage, SentBatch};

/// A runtime this library owns, or the host's own, for an endpoint the host lends to a
/// wrapping middleware: that endpoint may need the host runtime's I/O driver.
pub(crate) struct Runtime {
    handle: tokio::runtime::Handle,
    _owned: Option<tokio::runtime::Runtime>,
}

impl Runtime {
    fn current() -> Arc<Self> {
        Arc::new(Self {
            handle: tokio::runtime::Handle::current(),
            _owned: None,
        })
    }

    fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        self.handle.enter()
    }
}

/// The runtime that drives every endpoint of this library, shared by all the
/// plugins it exports and rebuilt if the last of them was freed.
fn shared_runtime() -> anyhow::Result<Arc<Runtime>> {
    static SHARED: std::sync::Mutex<std::sync::Weak<Runtime>> =
        std::sync::Mutex::new(std::sync::Weak::new());
    let mut shared = SHARED.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(runtime) = shared.upgrade() {
        return Ok(runtime);
    }
    let runtime = build_runtime()?;
    *shared = Arc::downgrade(&runtime);
    Ok(runtime)
}

fn build_runtime() -> anyhow::Result<Arc<Runtime>> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all().thread_name("mqb-plugin");
    if let Some(threads) = std::env::var("MQB_PLUGIN_WORKER_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|threads| *threads > 0)
    {
        builder.worker_threads(threads);
    }
    builder
        .build()
        .map(|runtime| {
            Arc::new(Runtime {
                handle: runtime.handle().clone(),
                _owned: Some(runtime),
            })
        })
        .context("failed to start the plugin's async runtime")
}

/// Why an ABI call never got a result from the plugin's runtime.
///
/// Distinguished from an ordinary endpoint error because the two map to
/// different ABI statuses: a panic is a bug and must not be retried, while a
/// shut-down runtime is a connection-level fault.
enum TaskFailure {
    Panicked(String),
    Lost,
    TimedOut(std::time::Duration),
}

impl TaskFailure {
    fn status(&self) -> MqbStatus {
        match self {
            TaskFailure::Panicked(_) => MQB_ERR_PANIC,
            TaskFailure::Lost | TaskFailure::TimedOut(_) => MQB_ERR_CONNECTION,
        }
    }
}

impl std::fmt::Display for TaskFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskFailure::Panicked(text) => write!(f, "plugin panicked: {text}"),
            TaskFailure::Lost => f.write_str("plugin task did not complete: its runtime shut down"),
            TaskFailure::TimedOut(limit) => write!(
                f,
                "plugin task did not complete within {limit:?} \
                 (MQB_PLUGIN_CALL_TIMEOUT_SECS); it was cancelled"
            ),
        }
    }
}

/// Optional bound on how long an ABI call waits for the plugin's runtime.
///
/// Unset by default: a `receive_batch` may legitimately park until a message
/// arrives, so a blanket timeout would turn a healthy idle source into an error.
fn call_timeout() -> Option<std::time::Duration> {
    static TIMEOUT: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        std::env::var("MQB_PLUGIN_CALL_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .map(std::time::Duration::from_secs)
    })
}

/// Runs `future` on the plugin's runtime and blocks until it completes.
///
/// Deliberately spawns instead of calling `Runtime::block_on`: the caller is one
/// of the host's blocking threads, which still carries the host runtime's
/// context, and `block_on` panics there. A panic inside `future` is caught here
/// so it cannot unwind past the ABI boundary either.
///
/// The wait is unbounded unless `MQB_PLUGIN_CALL_TIMEOUT_SECS` is set. On a
/// timeout the future is cancelled at its next `.await`, and the call returns
/// [`MQB_ERR_CONNECTION`] only once it is gone, so a host never counts a call as
/// finished, or frees its send slot, while it still runs.
fn block_on<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
) -> Result<T, TaskFailure> {
    block_on_within(runtime, future, call_timeout())
}

/// [`block_on`], bounded by `limit` instead of `MQB_PLUGIN_CALL_TIMEOUT_SECS`.
fn block_on_within<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
    limit: Option<std::time::Duration>,
) -> Result<T, TaskFailure> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task = runtime.spawn(async move {
        let result = AssertUnwindSafe(future).catch_unwind().await;
        let _ = tx.send(result.map_err(|payload| panic_text(payload.as_ref())));
    });
    let received = match limit {
        Some(limit) => rx.recv_timeout(limit).map_err(|err| match err {
            std::sync::mpsc::RecvTimeoutError::Timeout => {
                task.abort();
                // Returns once the aborted task dropped `tx`.
                let _ = rx.recv();
                TaskFailure::TimedOut(limit)
            }
            std::sync::mpsc::RecvTimeoutError::Disconnected => TaskFailure::Lost,
        }),
        None => rx.recv().map_err(|_| TaskFailure::Lost),
    };
    match received {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(text)) => Err(TaskFailure::Panicked(text)),
        Err(failure) => Err(failure),
    }
}

/// The async counterpart of [`block_on`]'s containment: catches a panic and
/// applies `MQB_PLUGIN_CALL_TIMEOUT_SECS`, cancelling a timed-out future and
/// waiting until it is gone.
/// Time spent waiting for a publish turn under `expiry` does not count.
async fn run_contained<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
    expiry: Option<&super::turn::TurnExpiry>,
) -> Result<T, TaskFailure> {
    run_contained_within(future, expiry, call_timeout()).await
}

/// [`run_contained`], bounded by `limit` instead of `MQB_PLUGIN_CALL_TIMEOUT_SECS`.
async fn run_contained_within<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
    expiry: Option<&super::turn::TurnExpiry>,
    limit: Option<std::time::Duration>,
) -> Result<T, TaskFailure> {
    let caught = AssertUnwindSafe(future).catch_unwind();
    let outcome = match limit {
        None => caught.await,
        Some(limit) => {
            let started = tokio::time::Instant::now();
            let mut task = tokio::spawn(caught);
            let mut deadline = started + limit;
            loop {
                match tokio::time::timeout_at(deadline, &mut task).await {
                    Ok(Ok(outcome)) => break outcome,
                    Ok(Err(_)) => return Err(TaskFailure::Lost),
                    Err(_) => {
                        let waited = expiry.map_or(std::time::Duration::ZERO, |e| e.waited());
                        deadline = started + limit + waited;
                        if deadline <= tokio::time::Instant::now() {
                            task.abort();
                            let _ = task.await;
                            return Err(TaskFailure::TimedOut(limit));
                        }
                    }
                }
            }
        }
    };
    outcome.map_err(|payload| TaskFailure::Panicked(panic_text(payload.as_ref())))
}

/// `stage` bounded by `MQB_PLUGIN_CALL_TIMEOUT_SECS`, a timeout being its error.
async fn within_call_timeout(
    what: &str,
    stage: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let Some(limit) = call_timeout() else {
        return stage.await;
    };
    tokio::time::timeout(limit, stage).await.unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "plugin {what} did not complete within {limit:?} (MQB_PLUGIN_CALL_TIMEOUT_SECS); it was cancelled"
        ))
    })
}

/// Calls the host's completion exactly once: with the task's status, or as a
/// lost task if the runtime drops it unfinished.
struct Completion {
    completion: Option<MqbCompletion>,
    err: *mut MqbBuffer,
    /// The borrowed publish turn, expired before the host hears of the end.
    expiry: Option<super::turn::TurnExpiry>,
}

// The host keeps `err` and `ctx` valid, from any thread, until the callback.
unsafe impl Send for Completion {}

impl Completion {
    fn finish(mut self, status: MqbStatus) {
        if let Some(completion) = self.completion.take() {
            self.expiry.take().inspect(super::turn::TurnExpiry::expire);
            unsafe { (completion.callback)(completion.ctx, status) };
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            self.expiry.take().inspect(super::turn::TurnExpiry::expire);
            let status = unsafe { task_failed(self.err, TaskFailure::Lost) };
            unsafe { (completion.callback)(completion.ctx, status) };
        }
    }
}

/// Carries a closure over the host's out-pointers onto the plugin's runtime.
struct SendCell<T>(T);

unsafe impl<T> Send for SendCell<T> {}

impl<T> SendCell<T> {
    // A method, so an `async move` block captures the whole cell, not the field.
    fn into_inner(self) -> T {
        self.0
    }
}

/// Starts `future` without blocking. `finish` writes its result through the
/// out-pointers and returns the status the host's completion receives.
fn start<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
    finish: impl FnOnce(Result<T, TaskFailure>) -> MqbStatus + 'static,
) -> MqbStatus {
    start_in_turn(runtime, future, err, completion, None, finish)
}

/// [`start`] for a send that borrowed a publish turn, which `expiry` ends with the call.
fn start_in_turn<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
    expiry: Option<super::turn::TurnExpiry>,
    finish: impl FnOnce(Result<T, TaskFailure>) -> MqbStatus + 'static,
) -> MqbStatus {
    let spawned = poll_or_spawn(runtime, future, err, completion, expiry.clone(), finish);
    if let Some(status) = spawned {
        Completion {
            completion: Some(completion),
            err,
            expiry,
        }
        .finish(status);
    }
    MQB_OK
}

/// Like [`start`], but a call that finishes at once returns its status instead of
/// completing; [`MQB_PENDING`] means the completion follows.
fn start_inline<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
    finish: impl FnOnce(Result<T, TaskFailure>) -> MqbStatus + 'static,
) -> MqbStatus {
    poll_or_spawn(runtime, future, err, completion, None, finish).unwrap_or(MQB_PENDING)
}

/// Polls the call once on the caller's thread: `Some(status)` if it finished there,
/// otherwise the rest runs on the runtime and reports through `completion`.
fn poll_or_spawn<T: Send + 'static>(
    runtime: &Runtime,
    future: impl Future<Output = T> + Send + 'static,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
    expiry: Option<super::turn::TurnExpiry>,
    finish: impl FnOnce(Result<T, TaskFailure>) -> MqbStatus + 'static,
) -> Option<MqbStatus> {
    let finish = SendCell(finish);
    let out = SendCell(err);
    let timed = expiry.clone();
    let mut task = Box::pin(async move {
        let result = run_contained(future, timed.as_ref()).await;
        let finish = finish.into_inner();
        guarded(out.into_inner(), || finish(result))
    });
    // Unconstrained, so a spent coop budget cannot force a ready call onto another thread.
    let _entered = runtime.enter();
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let first_poll = || {
        let once = tokio::task::unconstrained(std::future::poll_fn(|cx| task.as_mut().poll(cx)));
        std::pin::pin!(once).poll(&mut cx)
    };
    match std::panic::catch_unwind(AssertUnwindSafe(first_poll)) {
        Ok(std::task::Poll::Ready(status)) => Some(status),
        Ok(std::task::Poll::Pending) => {
            let done = Completion {
                completion: Some(completion),
                err,
                expiry,
            };
            drop(runtime.spawn(async move { done.finish(task.await) }));
            None
        }
        Err(_) => Some(unsafe { task_failed(err, TaskFailure::Lost) }),
    }
}

// ---------------------------------------------------------------- plugin state

struct FactoryState {
    factory: Arc<dyn CustomEndpointFactory>,
    runtime: Arc<Runtime>,
}

struct ConsumerState {
    consumer: Arc<Mutex<Box<dyn MessageConsumer>>>,
    runtime: Arc<Runtime>,
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Read once at creation: querying it later could deadlock against an
    /// in-flight `receive_batch` that holds the consumer lock.
    commit_requires_order: bool,
}

struct PublisherState {
    publisher: Arc<dyn MessagePublisher>,
    runtime: Arc<Runtime>,
    /// Read once at creation: the route asks once when it starts, and calling
    /// back into the publisher on every query would cross the ABI for a value
    /// that cannot change.
    requires_ordered_publish: bool,
    /// `deferred_commit_interval()` in milliseconds, read once like the ordering; 0 = none.
    deferred_commit_interval_ms: u64,
    /// Set once `publisher_disconnect` ran, so `publisher_close` does not
    /// repeat the flush and the hook.
    disconnected: std::sync::atomic::AtomicBool,
}

struct ResponsesState {
    /// Owns the memory the handed-out response array points into.
    _messages: AbiMessages,
}

struct BatchState {
    /// Owns the memory the handed-out ABI array points into.
    messages: AbiMessages,
    commit: Option<BatchCommitFunc>,
    runtime: Arc<Runtime>,
}

// ------------------------------------------------------------------- utilities

fn into_handle<T>(value: T) -> *mut c_void {
    Box::into_raw(Box::new(value)).cast()
}

/// # Safety
/// `handle` must be a live handle previously produced by [`into_handle`] for `T`.
unsafe fn borrow<'a, T>(handle: *mut c_void) -> Option<&'a T> {
    (!handle.is_null()).then(|| unsafe { &*handle.cast::<T>() })
}

/// # Safety
/// `handle` must be a live handle for `T`, and must not be used afterwards.
unsafe fn reclaim<T>(handle: *mut c_void) -> Option<Box<T>> {
    (!handle.is_null()).then(|| unsafe { Box::from_raw(handle.cast::<T>()) })
}

/// Drops a handle's state inside its runtime, since an endpoint's `Drop` may spawn.
fn drop_in_runtime<T>(state: Option<Box<T>>, runtime: fn(&T) -> &Arc<Runtime>) {
    let Some(state) = state else { return };
    let runtime = Arc::clone(runtime(&state));
    let _entered = runtime.enter();
    drop(state);
}

fn buffer_from(message: impl AsRef<str>) -> MqbBuffer {
    let mut bytes = message.as_ref().as_bytes().to_vec();
    let buffer = MqbBuffer {
        ptr: bytes.as_mut_ptr(),
        len: bytes.len(),
        cap: bytes.capacity(),
    };
    std::mem::forget(bytes);
    buffer
}

/// Writes error text for the host to read and release. Never overwrites an
/// already-populated slot, and tolerates a null out-parameter.
unsafe fn set_error(out: *mut MqbBuffer, message: impl AsRef<str>) {
    if out.is_null() {
        return;
    }
    if !unsafe { (*out).is_empty() } {
        unsafe { buffer_free(*out) };
    }
    unsafe { *out = buffer_from(message) };
}

/// Runs an ABI call body, turning any panic into [`MQB_ERR_PANIC`] so unwinding
/// never crosses the shared-library boundary.
fn guarded(err: *mut MqbBuffer, body: impl FnOnce() -> MqbStatus) -> MqbStatus {
    match std::panic::catch_unwind(AssertUnwindSafe(body)) {
        Ok(status) => status,
        Err(payload) => {
            unsafe {
                set_error(
                    err,
                    format!("plugin panicked: {}", panic_text(payload.as_ref())),
                )
            };
            MQB_ERR_PANIC
        }
    }
}

/// Same as [`guarded`] for functions that cannot report an error.
fn guarded_unit(body: impl FnOnce()) {
    if std::panic::catch_unwind(AssertUnwindSafe(body)).is_err() {
        tracing::error!("panic caught at the mq-bridge plugin ABI boundary; ignoring");
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// # Safety
/// `slice` must satisfy the ABI's borrow rules for the current call.
unsafe fn read_str(slice: MqbSlice, field: &str) -> Result<String, String> {
    std::str::from_utf8(unsafe { slice.as_bytes() })
        .map(str::to_owned)
        .map_err(|_| format!("`{field}` passed to the plugin is not valid UTF-8"))
}

/// # Safety
/// As [`read_str`]. An empty slice is read as an empty JSON object.
unsafe fn read_config(slice: MqbSlice) -> Result<serde_json::Value, String> {
    if slice.len == 0 {
        return Ok(serde_json::Value::Object(Default::default()));
    }
    serde_json::from_slice(unsafe { slice.as_bytes() })
        .map_err(|err| format!("endpoint configuration is not valid JSON: {err}"))
}

/// Reports a runtime-level failure (a panic, or a runtime that went away) with
/// the status matching its cause.
unsafe fn task_failed(err: *mut MqbBuffer, failure: TaskFailure) -> MqbStatus {
    unsafe { set_error(err, failure.to_string()) };
    failure.status()
}

fn consumer_status(err: &ConsumerError) -> MqbStatus {
    match err {
        ConsumerError::EndOfStream => MQB_END_OF_STREAM,
        ConsumerError::Permanent(_) => MQB_ERR_PERMANENT,
        ConsumerError::Gap { .. } => MQB_ERR_PERMANENT,
        ConsumerError::Connection(_) => MQB_ERR_CONNECTION,
    }
}

fn processing_status(err: &ProcessingError) -> MqbStatus {
    match err {
        ProcessingError::Retryable(_) => MQB_ERR_RETRYABLE,
        ProcessingError::NonRetryable(_) => MQB_ERR_PERMANENT,
        ProcessingError::Connection(_) => MQB_ERR_CONNECTION,
    }
}

/// Classifies a failed `create_consumer`/`create_publisher` the way a linked
/// route would: only [`InvalidConfig`] or a permanent error class stops the
/// route, anything else (a broker that is down) is reconnected.
fn create_status(error: &anyhow::Error) -> MqbStatus {
    if error.is::<InvalidConfig>() {
        return MQB_ERR_INVALID_CONFIG;
    }
    match (
        error.downcast_ref::<ConsumerError>(),
        error.downcast_ref::<ProcessingError>(),
    ) {
        (Some(ConsumerError::Connection(_)), _) => MQB_ERR_CONNECTION,
        (Some(_), _) | (_, Some(ProcessingError::NonRetryable(_))) => MQB_ERR_PERMANENT,
        _ => MQB_ERR_CONNECTION,
    }
}

/// A filter error is retried unless it carries a permanent error class.
fn filter_status(error: &anyhow::Error) -> MqbStatus {
    match (
        error.downcast_ref::<ConsumerError>(),
        error.downcast_ref::<ProcessingError>(),
    ) {
        (Some(ConsumerError::Permanent(_)), _) | (_, Some(ProcessingError::NonRetryable(_))) => {
            MQB_ERR_PERMANENT
        }
        _ => MQB_ERR_RETRYABLE,
    }
}

// ------------------------------------------------------------------- factory

/// Creates the factory. Generic so the export macro can name the author's type;
/// every other ABI function works through trait objects.
unsafe extern "C" fn factory_create<F>(out: *mut MqbFactoryHandle, err: *mut MqbBuffer) -> MqbStatus
where
    F: CustomEndpointFactory + Default + 'static,
{
    guarded(err, || {
        let runtime = match shared_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                unsafe { set_error(err, format!("{error:#}")) };
                return MQB_ERR_PERMANENT;
            }
        };
        let state = FactoryState {
            factory: Arc::new(F::default()),
            runtime,
        };
        unsafe { *out = MqbFactoryHandle(into_handle(state)) };
        MQB_OK
    })
}

unsafe extern "C" fn factory_free(factory: MqbFactoryHandle) {
    guarded_unit(|| {
        drop_in_runtime(unsafe { reclaim::<FactoryState>(factory.0) }, |state| {
            &state.runtime
        })
    });
}

unsafe extern "C" fn buffer_free(buffer: MqbBuffer) {
    guarded_unit(|| {
        if !buffer.ptr.is_null() {
            drop(unsafe { Vec::from_raw_parts(buffer.ptr, buffer.len, buffer.cap) });
        }
    });
}

/// Answers one `MQB_SCHEMA_*` selector, or nothing at all.
///
/// A selector this build does not know answers empty rather than failing, so a
/// newer host may ask for anything without first checking the minor version.
unsafe extern "C" fn factory_config_schema<M>(
    factory: MqbFactoryHandle,
    kind: u32,
    out: *mut MqbBuffer,
    err: *mut MqbBuffer,
) -> MqbStatus
where
    M: MiddlewareFactory,
{
    guarded(err, || {
        if out.is_null() {
            unsafe { set_error(err, "factory_config_schema called with no output slot") };
            return MQB_ERR_PERMANENT;
        }
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe {
                set_error(
                    err,
                    "factory_config_schema called with a null factory handle",
                )
            };
            return MQB_ERR_PERMANENT;
        };
        let schema = match kind {
            MQB_SCHEMA_ENDPOINT => state.factory.config_schema(),
            MQB_SCHEMA_MIDDLEWARE => M::default().config_schema(),
            _ => None,
        };
        if let Some(schema) = schema {
            unsafe { *out = buffer_from(schema.to_string()) };
        }
        MQB_OK
    })
}

/// Asks the factory's `idempotent_sink` and `acknowledges` about one config.
unsafe extern "C" fn factory_delivery(
    factory: MqbFactoryHandle,
    config_json: MqbSlice,
    out_flags: *mut u8,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        if out_flags.is_null() {
            unsafe { set_error(err, "factory_delivery called with no output slot") };
            return MQB_ERR_PERMANENT;
        }
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe { set_error(err, "factory_delivery called with a null factory handle") };
            return MQB_ERR_PERMANENT;
        };
        let config = match unsafe { read_config(config_json) } {
            Ok(config) => config,
            Err(message) => {
                unsafe { set_error(err, &message) };
                return MQB_ERR_INVALID_CONFIG;
            }
        };
        let mut flags = 0;
        if state.factory.idempotent_sink(&config) {
            flags |= MQB_DELIVERY_IDEMPOTENT_SINK;
        }
        if state.factory.acknowledges(&config) {
            flags |= MQB_DELIVERY_ACKNOWLEDGES;
        }
        if state.factory.requires_full_replay(&config) {
            flags |= MQB_DELIVERY_REQUIRES_FULL_REPLAY;
        }
        if state.factory.replays_from_start(&config) {
            flags |= MQB_DELIVERY_REPLAYS_FROM_START;
        }
        unsafe { *out_flags = flags };
        MQB_OK
    })
}

// ------------------------------------------------------------------ consumer

unsafe extern "C" fn consumer_create(
    factory: MqbFactoryHandle,
    route_name: MqbSlice,
    config_json: MqbSlice,
    out: *mut MqbConsumerHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe { set_error(err, "consumer_create called with a null factory handle") };
            return MQB_ERR_PERMANENT;
        };
        let (route, config) =
            match unsafe { (read_str(route_name, "route_name"), read_config(config_json)) } {
                (Ok(route), Ok(config)) => (route, config),
                (Err(message), _) | (_, Err(message)) => {
                    unsafe { set_error(err, message) };
                    return MQB_ERR_INVALID_CONFIG;
                }
            };

        let factory = Arc::clone(&state.factory);
        let runtime = Arc::clone(&state.runtime);
        let created = block_on(&runtime, async move {
            let consumer = factory
                .create_consumer(&route, &config)
                .await
                .map_err(|error| (create_status(&error), error))?;
            connect_consumer(consumer).await
        });
        unsafe { finish_consumer(created, runtime, out, err) }
    })
}

/// Runs the connect hook and reads what the handle caches.
async fn connect_consumer(consumer: Box<dyn MessageConsumer>) -> ConnectedConsumer {
    // The host route awaits this hook for endpoints it builds itself;
    // behind the ABI only the plugin can run it.
    if let Some(hook) = consumer.on_connect_hook() {
        hook.await.map_err(|error| (MQB_ERR_CONNECTION, error))?;
    }
    let commit_requires_order = consumer.commit_requires_order();
    Ok((consumer, commit_requires_order))
}

/// A connected consumer and whether its commits must stay in order, or why connecting failed.
type ConnectedConsumer = Result<(Box<dyn MessageConsumer>, bool), (MqbStatus, anyhow::Error)>;

unsafe fn finish_consumer(
    created: Result<ConnectedConsumer, TaskFailure>,
    runtime: Arc<Runtime>,
    out: *mut MqbConsumerHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let (consumer, commit_requires_order) = match created {
        Ok(Ok(created)) => created,
        Ok(Err((status, error))) => {
            unsafe { set_error(err, format!("{error:#}")) };
            return status;
        }
        Err(failure) => return unsafe { task_failed(err, failure) },
    };
    unsafe { *out = consumer_handle(consumer, commit_requires_order, runtime) };
    MQB_OK
}

fn consumer_handle(
    consumer: Box<dyn MessageConsumer>,
    commit_requires_order: bool,
    runtime: Arc<Runtime>,
) -> MqbConsumerHandle {
    let (shutdown, _) = tokio::sync::watch::channel(false);
    MqbConsumerHandle(into_handle(ConsumerState {
        consumer: Arc::new(Mutex::new(consumer)),
        runtime,
        shutdown,
        commit_requires_order,
    }))
}

unsafe extern "C" fn consumer_receive_batch(
    consumer: MqbConsumerHandle,
    max_messages: usize,
    out_batch: *mut MqbBatchHandle,
    out_messages: *mut *const MqbMessage,
    out_len: *mut usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            unsafe { set_error(err, "consumer_receive_batch called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let received = block_on(&state.runtime, receive(state, max_messages));
        unsafe {
            write_batch(
                received,
                Arc::clone(&state.runtime),
                out_batch,
                out_messages,
                out_len,
                err,
            )
        }
    })
}

/// The 1.2 non-blocking receive.
unsafe extern "C" fn consumer_receive_batch_async(
    consumer: MqbConsumerHandle,
    max_messages: usize,
    out_batch: *mut MqbBatchHandle,
    out_messages: *mut *const MqbMessage,
    out_len: *mut usize,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            unsafe { set_error(err, "consumer_receive_batch called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let runtime = Arc::clone(&state.runtime);
        start(
            &state.runtime,
            receive(state, max_messages),
            err,
            completion,
            move |received| unsafe {
                write_batch(received, runtime, out_batch, out_messages, out_len, err)
            },
        )
    })
}

/// A receive that ends early, as `None`, once the consumer is closed.
fn receive(
    state: &ConsumerState,
    max_messages: usize,
) -> impl Future<Output = Option<Result<crate::ReceivedBatch, ConsumerError>>> + Send + 'static + use<>
{
    let shared = Arc::clone(&state.consumer);
    let mut shutdown = state.shutdown.subscribe();
    async move {
        tokio::select! {
            batch = async { shared.lock().await.receive_batch(max_messages).await } => Some(batch),
            _ = shutdown.wait_for(|closed| *closed) => None,
        }
    }
}

unsafe fn write_batch(
    received: Result<Option<Result<crate::ReceivedBatch, ConsumerError>>, TaskFailure>,
    runtime: Arc<Runtime>,
    out_batch: *mut MqbBatchHandle,
    out_messages: *mut *const MqbMessage,
    out_len: *mut usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let batch = match received {
        Ok(Some(Ok(batch))) => batch,
        Ok(Some(Err(error))) => {
            let status = consumer_status(&error);
            unsafe { set_error(err, format!("{error:#}")) };
            return status;
        }
        Ok(None) => return MQB_END_OF_STREAM,
        Err(failure) => return unsafe { task_failed(err, failure) },
    };

    let state = Box::new(BatchState {
        messages: AbiMessages::new(batch.messages),
        commit: Some(batch.commit),
        runtime,
    });
    unsafe {
        *out_messages = state.messages.as_ptr();
        *out_len = state.messages.len();
        *out_batch = MqbBatchHandle(Box::into_raw(state).cast());
    }
    MQB_OK
}

unsafe extern "C" fn consumer_commit_requires_order(consumer: MqbConsumerHandle) -> u8 {
    // Defaults to the safe answer (ordered) if the handle is unusable.
    unsafe { borrow::<ConsumerState>(consumer.0) }
        .map_or(1, |state| u8::from(state.commit_requires_order))
}

unsafe extern "C" fn consumer_set_exit_on_empty(consumer: MqbConsumerHandle, exit_on_empty: u8) {
    guarded_unit(|| {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            return;
        };
        let shared = Arc::clone(&state.consumer);
        let _ = block_on(&state.runtime, async move {
            shared.lock().await.set_exit_on_empty(exit_on_empty != 0);
        });
    })
}

/// Runs on the calling thread, which `offer` may only be used on: a consumer busy receiving,
/// which the route never asks, keeps sending one message per record.
unsafe extern "C" fn consumer_offer_packed(
    consumer: MqbConsumerHandle,
    offer: *const MqbPackOffer,
) {
    guarded_unit(|| {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            return;
        };
        // SAFETY: the host passes a valid offer, borrowed for this call.
        let Some(offer) = (unsafe { offer.as_ref() }) else {
            return;
        };
        let Ok(mut consumer) = state.consumer.try_lock() else {
            return;
        };
        let _runtime = state.runtime.enter();
        consumer.offer_packed(&|format| {
            // SAFETY: `offer` is used during the call it was lent for, on its thread.
            match unsafe { (offer.accepts)(offer.ctx, MqbSlice::from_str(format)) } {
                MQB_PACK_ACCEPT => PackSupport::Accept,
                MQB_PACK_DISABLED => PackSupport::Disabled("the sink turned packing off".into()),
                _ => PackSupport::Unsupported("the sink takes one message per record".into()),
            }
        });
    })
}

unsafe extern "C" fn consumer_close(consumer: MqbConsumerHandle, err: *mut MqbBuffer) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            return MQB_OK;
        };
        let _ = state.shutdown.send(true);
        let shared = Arc::clone(&state.consumer);
        let closed = block_on(&state.runtime, async move {
            let mut consumer = shared.lock().await;
            // The host has no separate call for it, as on the publisher side.
            let hooked = match consumer.on_disconnect_hook() {
                Some(hook) => hook.await,
                None => Ok(()),
            };
            consumer.close().await.and(hooked)
        });
        match closed {
            Ok(Ok(())) => MQB_OK,
            Ok(Err(error)) => {
                unsafe { set_error(err, format!("{error:#}")) };
                MQB_ERR_RETRYABLE
            }
            Err(failure) => unsafe { task_failed(err, failure) },
        }
    })
}

unsafe extern "C" fn consumer_free(consumer: MqbConsumerHandle) {
    guarded_unit(|| {
        drop_in_runtime(unsafe { reclaim::<ConsumerState>(consumer.0) }, |state| {
            &state.runtime
        })
    });
}

// --------------------------------------------------------------------- batch

unsafe extern "C" fn batch_commit(
    batch: MqbBatchHandle,
    dispositions: *const u8,
    len: usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    unsafe { commit_batch(batch, dispositions, std::ptr::null(), len, err) }
}

/// The 1.2 commit: [`MQB_DISPOSITION_REPLY`] reads its reply from `replies`.
unsafe extern "C" fn batch_commit_replies(
    batch: MqbBatchHandle,
    dispositions: *const u8,
    replies: *const MqbMessage,
    len: usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    unsafe { commit_batch(batch, dispositions, replies, len, err) }
}

/// The 1.2 non-blocking commit, with replies.
unsafe extern "C" fn batch_commit_async(
    batch: MqbBatchHandle,
    dispositions: *const u8,
    replies: *const MqbMessage,
    len: usize,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        match unsafe { prepare_commit(batch, dispositions, replies, len, err) } {
            Ok((runtime, commit)) => start(&runtime, commit, err, completion, move |done| unsafe {
                unit_status(done, err)
            }),
            Err(status) => status,
        }
    })
}

/// Shared body of both commits; `replies` is null for the 1.0 one.
unsafe fn commit_batch(
    batch: MqbBatchHandle,
    dispositions: *const u8,
    replies: *const MqbMessage,
    len: usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        match unsafe { prepare_commit(batch, dispositions, replies, len, err) } {
            Ok((runtime, commit)) => unsafe { unit_status(block_on(&runtime, commit), err) },
            Err(status) => status,
        }
    })
}

/// Consumes the batch and decodes the dispositions into its commit future.
unsafe fn prepare_commit(
    batch: MqbBatchHandle,
    dispositions: *const u8,
    replies: *const MqbMessage,
    len: usize,
    err: *mut MqbBuffer,
) -> Result<
    (
        Arc<Runtime>,
        futures::future::BoxFuture<'static, anyhow::Result<()>>,
    ),
    MqbStatus,
> {
    let Some(mut state) = (unsafe { reclaim::<BatchState>(batch.0) }) else {
        unsafe { set_error(err, "batch_commit called with a null handle") };
        return Err(MQB_ERR_PERMANENT);
    };
    let Some(commit) = state.commit.take() else {
        unsafe { set_error(err, "batch_commit called twice for the same batch") };
        return Err(MQB_ERR_PERMANENT);
    };
    // Same check the middleware side makes: a mismatched count would
    // silently ack or drop messages instead of failing loudly.
    let expected = state.messages.len();
    if len != expected {
        unsafe {
            set_error(
                err,
                format!("batch_commit got {len} dispositions for a batch of {expected} messages"),
            )
        };
        return Err(MQB_ERR_PERMANENT);
    }
    if dispositions.is_null() && len != 0 {
        unsafe { set_error(err, "batch_commit got a null disposition array") };
        return Err(MQB_ERR_PERMANENT);
    }
    let codes: &[u8] = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(dispositions, len) }
    };
    let dispositions: Vec<MessageDisposition> = codes
        .iter()
        .enumerate()
        .map(|(index, code)| match *code {
            MQB_DISPOSITION_NACK => MessageDisposition::Nack,
            MQB_DISPOSITION_REPLY if !replies.is_null() => {
                unsafe { from_abi(replies.add(index), 1) }
                    .pop()
                    .map_or(MessageDisposition::Ack, MessageDisposition::Reply)
            }
            _ => MessageDisposition::Ack,
        })
        .collect();
    Ok((Arc::clone(&state.runtime), commit(dispositions)))
}

/// Status of a call whose only failure is retryable, such as a commit or flush.
unsafe fn unit_status(
    done: Result<anyhow::Result<()>, TaskFailure>,
    err: *mut MqbBuffer,
) -> MqbStatus {
    match done {
        Ok(Ok(())) => MQB_OK,
        Ok(Err(error)) => {
            unsafe { set_error(err, format!("{error:#}")) };
            MQB_ERR_RETRYABLE
        }
        Err(failure) => unsafe { task_failed(err, failure) },
    }
}

unsafe extern "C" fn batch_free(batch: MqbBatchHandle) {
    // Dropping the commit closure without calling it acknowledges nothing,
    // which is what an uncommitted batch must do.
    guarded_unit(|| {
        drop_in_runtime(unsafe { reclaim::<BatchState>(batch.0) }, |state| {
            &state.runtime
        })
    });
}

// ----------------------------------------------------------------- publisher

unsafe extern "C" fn publisher_create(
    factory: MqbFactoryHandle,
    route_name: MqbSlice,
    config_json: MqbSlice,
    out: *mut MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe { set_error(err, "publisher_create called with a null factory handle") };
            return MQB_ERR_PERMANENT;
        };
        let (route, config) =
            match unsafe { (read_str(route_name, "route_name"), read_config(config_json)) } {
                (Ok(route), Ok(config)) => (route, config),
                (Err(message), _) | (_, Err(message)) => {
                    unsafe { set_error(err, message) };
                    return MQB_ERR_INVALID_CONFIG;
                }
            };

        let factory = Arc::clone(&state.factory);
        let runtime = Arc::clone(&state.runtime);
        let created = block_on(&runtime, async move {
            let publisher = factory
                .create_publisher(&route, &config)
                .await
                .map_err(|error| (create_status(&error), error))?;
            connect_publisher(publisher).await
        });
        unsafe { finish_publisher(created, runtime, out, err) }
    })
}

type ConnectedPublisher = (Box<dyn MessagePublisher>, bool, u64);

/// Runs the connect hook and reads what the handle caches.
async fn connect_publisher(
    publisher: Box<dyn MessagePublisher>,
) -> Result<ConnectedPublisher, (MqbStatus, anyhow::Error)> {
    if let Some(hook) = publisher.on_connect_hook() {
        hook.await.map_err(|error| (MQB_ERR_CONNECTION, error))?;
    }
    let requires_ordered_publish = publisher.requires_ordered_publish();
    let deferred_commit_interval_ms = publisher.deferred_commit_interval().map_or(0, interval_ms);
    Ok((
        publisher,
        requires_ordered_publish,
        deferred_commit_interval_ms,
    ))
}

unsafe fn finish_publisher(
    created: Result<Result<ConnectedPublisher, (MqbStatus, anyhow::Error)>, TaskFailure>,
    runtime: Arc<Runtime>,
    out: *mut MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let (publisher, requires_ordered_publish, deferred_commit_interval_ms) = match created {
        Ok(Ok(created)) => created,
        Ok(Err((status, error))) => {
            unsafe { set_error(err, format!("{error:#}")) };
            return status;
        }
        Err(failure) => return unsafe { task_failed(err, failure) },
    };
    unsafe {
        *out = MqbPublisherHandle(into_handle(PublisherState {
            publisher: Arc::from(publisher),
            runtime,
            requires_ordered_publish,
            deferred_commit_interval_ms,
            disconnected: std::sync::atomic::AtomicBool::new(false),
        }))
    };
    MQB_OK
}

unsafe extern "C" fn publisher_send_batch(
    publisher: MqbPublisherHandle,
    messages: *const MqbMessage,
    len: usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe { set_error(err, "publisher_send_batch called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let messages: Vec<CanonicalMessage> = unsafe { from_abi(messages, len) };
        let shared = Arc::clone(&state.publisher);
        let sent = block_on(
            &state.runtime,
            async move { shared.send_batch(messages).await },
        );
        match sent {
            Ok(Ok(SentBatch::Ack)) => MQB_OK,
            // The v1 ABI is all-or-nothing per batch: report the first failure's
            // class so the host keeps the retry decision it would have made.
            Ok(Ok(SentBatch::Partial { failed, .. })) => match failed.into_iter().next() {
                None => MQB_OK,
                Some((_, error)) => {
                    let status = processing_status(&error);
                    unsafe { set_error(err, format!("{error:#}")) };
                    status
                }
            },
            Ok(Err(error)) => {
                let status = processing_status(&error);
                unsafe { set_error(err, format!("{error:#}")) };
                status
            }
            Err(failure) => unsafe { task_failed(err, failure) },
        }
    })
}

/// The 1.1 send: same publish, but the host learns which messages failed.
///
/// A whole-batch failure leaves `out_outcomes` untouched — the host reads "no
/// message marked" as exactly that, and the return status keeps carrying the
/// class, including [`MQB_ERR_CONNECTION`], which no per-message byte can express.
unsafe extern "C" fn publisher_send_batch_outcomes(
    publisher: MqbPublisherHandle,
    messages: *const MqbMessage,
    len: usize,
    out_outcomes: *mut u8,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe {
                set_error(
                    err,
                    "publisher_send_batch_outcomes called with a null handle",
                )
            };
            return MQB_ERR_PERMANENT;
        };
        let (ids, send) = unsafe { send(state, messages, len) };
        let sent = block_on(&state.runtime, send);
        unsafe { report_sent(sent, &ids, out_outcomes, err) }.0
    })
}

/// The 1.2 send: as [`publisher_send_batch_outcomes`], plus the responses.
unsafe extern "C" fn publisher_send_batch_responses(
    publisher: MqbPublisherHandle,
    messages: *const MqbMessage,
    len: usize,
    out_outcomes: *mut u8,
    out_result: *mut MqbResponsesHandle,
    out_responses: *mut *const MqbMessage,
    out_responses_len: *mut usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe {
                set_error(
                    err,
                    "publisher_send_batch_responses called with a null handle",
                )
            };
            return MQB_ERR_PERMANENT;
        };
        let (ids, send) = unsafe { send(state, messages, len) };
        let sent = block_on(&state.runtime, send);
        unsafe {
            write_sent(
                sent,
                &ids,
                out_outcomes,
                out_result,
                out_responses,
                out_responses_len,
                err,
            )
        }
    })
}

/// The 1.2 non-blocking send.
unsafe extern "C" fn publisher_send_batch_async(
    publisher: MqbPublisherHandle,
    messages: *const MqbMessage,
    len: usize,
    out_outcomes: *mut u8,
    out_result: *mut MqbResponsesHandle,
    out_responses: *mut *const MqbMessage,
    out_responses_len: *mut usize,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe { set_error(err, "publisher_send_batch_async called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let (ids, send) = unsafe { send(state, messages, len) };
        start(&state.runtime, send, err, completion, move |sent| unsafe {
            write_sent(
                sent,
                &ids,
                out_outcomes,
                out_result,
                out_responses,
                out_responses_len,
                err,
            )
        })
    })
}

/// The 1.6 send that carries the batch's publish turn: a `parallel` marker in the publisher
/// waits on the turn the host lent.
unsafe extern "C" fn publisher_send_batch_in_turn(
    publisher: MqbPublisherHandle,
    messages: *const MqbMessage,
    len: usize,
    turn: *const MqbPublishTurn,
    out_outcomes: *mut u8,
    out_result: *mut MqbResponsesHandle,
    out_responses: *mut *const MqbMessage,
    out_responses_len: *mut usize,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        // SAFETY: the host passes a handle from `publisher_create`, or null.
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            // SAFETY: the host's error slot, valid for this call.
            unsafe {
                set_error(
                    err,
                    "publisher_send_batch_in_turn called with a null handle",
                )
            };
            return MQB_ERR_PERMANENT;
        };
        // A send that timed out keeps running: the expiry stops it using the turn after that.
        let expiry = super::turn::TurnExpiry::default();
        // SAFETY: the host passes `turn` valid for this call, and `from_abi` copies it.
        let turn = unsafe { super::turn::Borrowed::from_abi(turn, expiry.clone()) };
        // SAFETY: the host passes `len` valid messages for this call; `send` copies them.
        let (ids, send) = unsafe { send(state, messages, len) };
        let send = crate::route::TURN.scope(std::cell::Cell::new(turn), send);
        let borrowed = Some(expiry.clone());
        // SAFETY: the host keeps the out slots valid until the completion runs.
        start_in_turn(
            &state.runtime,
            send,
            err,
            completion,
            borrowed,
            move |sent| {
                expiry.expire();
                unsafe {
                    write_sent(
                        sent,
                        &ids,
                        out_outcomes,
                        out_result,
                        out_responses,
                        out_responses_len,
                        err,
                    )
                }
            },
        )
    })
}

/// A panic answers 0, so the host waits for the turn around the whole send.
unsafe extern "C" fn publisher_takes_publish_turn(publisher: MqbPublisherHandle) -> u8 {
    // SAFETY: the host passes a handle from `publisher_create`, or null.
    let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
        return 0;
    };
    let asked = std::panic::catch_unwind(AssertUnwindSafe(|| state.publisher.takes_publish_turn()));
    asked.map_or_else(
        |payload| {
            tracing::warn!(
                "takes_publish_turn panicked: {}; the host waits around the whole send",
                panic_text(payload.as_ref())
            );
            0
        },
        u8::from,
    )
}

/// A panic answers 0, so the host sets no limit.
unsafe extern "C" fn publisher_max_concurrent_sends(publisher: MqbPublisherHandle) -> usize {
    // SAFETY: the host passes a handle from `publisher_create`, or null.
    let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
        return 0;
    };
    let asked =
        std::panic::catch_unwind(AssertUnwindSafe(|| state.publisher.max_concurrent_sends()));
    asked.map_or_else(
        |payload| {
            tracing::warn!(
                "max_concurrent_sends panicked: {}; the host sets no limit",
                panic_text(payload.as_ref())
            );
            0
        },
        |limit| limit.map_or(0, std::num::NonZeroUsize::get),
    )
}

/// A panic, or a format that is not UTF-8, answers [`MQB_PACK_UNSUPPORTED`].
unsafe extern "C" fn publisher_accepts_packed(
    publisher: MqbPublisherHandle,
    format: MqbSlice,
) -> u8 {
    // SAFETY: the host passes a handle from `publisher_create`, or null.
    let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
        return MQB_PACK_UNSUPPORTED;
    };
    // SAFETY: the host passes a valid slice, borrowed for this call.
    let Ok(format) = std::str::from_utf8(unsafe { format.as_bytes() }) else {
        return MQB_PACK_UNSUPPORTED;
    };
    let asked =
        std::panic::catch_unwind(AssertUnwindSafe(|| state.publisher.accepts_packed(format)));
    match asked {
        Ok(PackSupport::Accept) => MQB_PACK_ACCEPT,
        Ok(PackSupport::Disabled(_)) => MQB_PACK_DISABLED,
        Ok(PackSupport::Unsupported(_)) => MQB_PACK_UNSUPPORTED,
        Err(payload) => {
            tracing::warn!(
                "accepts_packed panicked: {}; the sink takes one message per record",
                panic_text(payload.as_ref())
            );
            MQB_PACK_UNSUPPORTED
        }
    }
}

/// Copies the borrowed messages into the publish future, returning their ids too.
///
/// `SentBatch::Partial` reports failures as messages, not indices, so the ids
/// recover each failure's position afterwards.
unsafe fn send(
    state: &PublisherState,
    messages: *const MqbMessage,
    len: usize,
) -> (
    Vec<u128>,
    impl Future<Output = Result<SentBatch, ProcessingError>> + Send + 'static + use<>,
) {
    let messages: Vec<CanonicalMessage> = unsafe { from_abi(messages, len) };
    let ids: Vec<u128> = messages.iter().map(|message| message.message_id).collect();
    let shared = Arc::clone(&state.publisher);
    (ids, async move { shared.send_batch(messages).await })
}

/// [`report_sent`] plus the responses, written as a plugin-owned result.
unsafe fn write_sent(
    sent: Result<Result<SentBatch, ProcessingError>, TaskFailure>,
    ids: &[u128],
    out_outcomes: *mut u8,
    out_result: *mut MqbResponsesHandle,
    out_responses: *mut *const MqbMessage,
    out_responses_len: *mut usize,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let (status, responses) = unsafe { report_sent(sent, ids, out_outcomes, err) };
    let responses = responses.filter(|responses| !responses.is_empty());
    if let (Some(responses), false, false, false) = (
        responses,
        out_result.is_null(),
        out_responses.is_null(),
        out_responses_len.is_null(),
    ) {
        let responses = AbiMessages::new(responses);
        unsafe {
            *out_responses = responses.as_ptr();
            *out_responses_len = responses.len();
            *out_result = MqbResponsesHandle(into_handle(ResponsesState {
                _messages: responses,
            }));
        }
    }
    status
}

unsafe extern "C" fn responses_free(result: MqbResponsesHandle) {
    guarded_unit(|| drop(unsafe { reclaim::<ResponsesState>(result.0) }));
}

/// Shared body of the 1.1 and 1.2 sends: the status, per-message outcomes
/// written to `out_outcomes`, and the responses the publisher produced.
///
/// A whole-batch failure leaves `out_outcomes` untouched.
unsafe fn report_sent(
    sent: Result<Result<SentBatch, ProcessingError>, TaskFailure>,
    ids: &[u128],
    out_outcomes: *mut u8,
    err: *mut MqbBuffer,
) -> (MqbStatus, Option<Vec<CanonicalMessage>>) {
    let len = ids.len();
    match sent {
        Ok(Ok(SentBatch::Ack)) => (MQB_OK, None),
        Ok(Ok(SentBatch::Partial { responses, failed })) => {
            let Some((_, first)) = failed.first() else {
                return (MQB_OK, responses);
            };
            let status = processing_status(first);
            let summary = format!(
                "{} of {len} messages failed to publish; first failure: {first:#}",
                failed.len()
            );
            let placed = unsafe { write_outcomes(out_outcomes, ids, &failed) };
            unsafe { set_error(err, summary) };
            // The host fails the whole batch then, and the delivered messages must not go
            // down as permanent failures with it.
            let status = if placed { status } else { MQB_ERR_RETRYABLE };
            (status, responses)
        }
        Ok(Err(error)) => {
            let status = processing_status(&error);
            unsafe { set_error(err, format!("{error:#}")) };
            (status, None)
        }
        Err(failure) => (unsafe { task_failed(err, failure) }, None),
    }
}

/// Marks each failed message's slot, leaving every other one [`MQB_OUTCOME_OK`].
/// Returns `false` when a failure had no slot and nothing was marked.
///
/// # Safety
/// `out` must be writable for `ids.len()` bytes, as the ABI requires of the
/// host's buffer.
unsafe fn write_outcomes(
    out: *mut u8,
    ids: &[u128],
    failed: &[(CanonicalMessage, ProcessingError)],
) -> bool {
    if out.is_null() || ids.is_empty() {
        return true;
    }
    let outcomes = unsafe { std::slice::from_raw_parts_mut(out, ids.len()) };
    outcomes.fill(MQB_OUTCOME_OK);
    // `None` = the id is in the batch more than once.
    let mut slots: HashMap<u128, Option<usize>> = HashMap::with_capacity(ids.len());
    for (slot, id) in ids.iter().enumerate() {
        slots
            .entry(*id)
            .and_modify(|seen| *seen = None)
            .or_insert(Some(slot));
    }
    for (message, error) in failed {
        // A failure with no slot, or with several, would acknowledge a message that
        // failed; with nothing marked the host fails the whole batch instead.
        let Some(Some(slot)) = slots.get(&message.message_id) else {
            outcomes.fill(MQB_OUTCOME_OK);
            return false;
        };
        outcomes[*slot] = outcome_code(error);
    }
    true
}

/// The per-message counterpart of [`processing_status`]. A connection fault has
/// no outcome byte, so it degrades to retryable — which is how the host acts on
/// one anyway; the batch status is where it stays visible.
fn outcome_code(error: &ProcessingError) -> u8 {
    match error {
        ProcessingError::NonRetryable(_) => MQB_OUTCOME_PERMANENT,
        ProcessingError::Retryable(_) | ProcessingError::Connection(_) => MQB_OUTCOME_RETRYABLE,
    }
}

unsafe extern "C" fn publisher_requires_ordered_publish(publisher: MqbPublisherHandle) -> u8 {
    // Defaults to the safe answer (ordered) if the handle is unusable, matching
    // `consumer_commit_requires_order`.
    unsafe { borrow::<PublisherState>(publisher.0) }
        .map_or(1, |state| u8::from(state.requires_ordered_publish))
}

/// Whole milliseconds, at least 1 so a sub-millisecond interval still defers.
fn interval_ms(interval: std::time::Duration) -> u64 {
    u64::try_from(interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

unsafe extern "C" fn publisher_deferred_commit_interval_ms(publisher: MqbPublisherHandle) -> u64 {
    unsafe { borrow::<PublisherState>(publisher.0) }
        .map_or(0, |state| state.deferred_commit_interval_ms)
}

unsafe extern "C" fn publisher_flush(
    publisher: MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            return MQB_OK;
        };
        let shared = Arc::clone(&state.publisher);
        let flushed = block_on(&state.runtime, async move { shared.flush().await });
        unsafe { unit_status(flushed, err) }
    })
}

/// The 1.2 non-blocking flush.
unsafe extern "C" fn publisher_flush_async(
    publisher: MqbPublisherHandle,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe { set_error(err, "publisher_flush_async called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let shared = Arc::clone(&state.publisher);
        start(
            &state.runtime,
            async move { shared.flush().await },
            err,
            completion,
            move |flushed| unsafe { unit_status(flushed, err) },
        )
    })
}

unsafe extern "C" fn publisher_close(
    publisher: MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            return MQB_OK;
        };
        // A 1.3 host already ran the disconnect work, with the outcome.
        if state
            .disconnected
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return MQB_OK;
        }
        unsafe { disconnect(state, None, err) }
    })
}

unsafe extern "C" fn publisher_disconnect(
    publisher: MqbPublisherHandle,
    outcome: u32,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            return MQB_OK;
        };
        if state
            .disconnected
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return MQB_OK;
        }
        let outcome = match outcome {
            MQB_DISCONNECT_COMPLETED => DisconnectOutcome::Completed,
            MQB_DISCONNECT_FAILED => DisconnectOutcome::Failed,
            _ => DisconnectOutcome::Stopped,
        };
        let status = unsafe { disconnect(state, Some(outcome), err) };
        // Unfinished, the cleanup is left to a later call: `publisher_close` or another disconnect.
        if status != MQB_OK {
            (state.disconnected).store(false, std::sync::atomic::Ordering::Release);
        }
        status
    })
}

/// Flushes and runs the disconnect hook, with `disconnect_outcome()` set when
/// the host said how the route ended. `MQB_PLUGIN_CALL_TIMEOUT_SECS` bounds each
/// of the two on its own, so a flush that times out still lets the hook run.
unsafe fn disconnect(
    state: &PublisherState,
    outcome: Option<DisconnectOutcome>,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let shared = Arc::clone(&state.publisher);
    let teardown = async move {
        // The hook releases resources, so a failed flush must not skip it.
        let flushed = within_call_timeout("flush", shared.flush()).await;
        let hooked = match shared.on_disconnect_hook() {
            Some(hook) => within_call_timeout("on_disconnect_hook", hook).await,
            None => Ok(()),
        };
        flushed?;
        hooked?;
        Ok::<_, anyhow::Error>(())
    };
    let closed = match outcome {
        Some(outcome) => block_on_within(
            &state.runtime,
            crate::traits::with_disconnect_outcome(outcome, teardown),
            None,
        ),
        None => block_on_within(&state.runtime, teardown, None),
    };
    match closed {
        Ok(Ok(())) => MQB_OK,
        Ok(Err(error)) => {
            unsafe { set_error(err, format!("{error:#}")) };
            MQB_ERR_RETRYABLE
        }
        Err(failure) => unsafe { task_failed(err, failure) },
    }
}

unsafe extern "C" fn publisher_free(publisher: MqbPublisherHandle) {
    guarded_unit(|| {
        drop_in_runtime(unsafe { reclaim::<PublisherState>(publisher.0) }, |state| {
            &state.runtime
        })
    });
}

// -------------------------------------------------------------------- status

/// A consumer parked in `receive_batch` holds its lock, so a busy consumer
/// reports healthy-and-receiving instead of waiting for the next message.
unsafe extern "C" fn consumer_status_json(
    consumer: MqbConsumerHandle,
    out: *mut MqbBuffer,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<ConsumerState>(consumer.0) }) else {
            unsafe { set_error(err, "consumer_status called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let shared = Arc::clone(&state.consumer);
        let status = block_on(&state.runtime, async move {
            match shared.try_lock() {
                Ok(consumer) => consumer.status().await,
                Err(_) => EndpointStatus {
                    details: serde_json::json!({ "state": "receiving" }),
                    ..Default::default()
                },
            }
        });
        unsafe { write_status(status, out, err) }
    })
}

unsafe extern "C" fn publisher_status_json(
    publisher: MqbPublisherHandle,
    out: *mut MqbBuffer,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<PublisherState>(publisher.0) }) else {
            unsafe { set_error(err, "publisher_status called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let shared = Arc::clone(&state.publisher);
        let status = block_on(&state.runtime, async move { shared.status().await });
        unsafe { write_status(status, out, err) }
    })
}

unsafe fn write_status(
    status: Result<EndpointStatus, TaskFailure>,
    out: *mut MqbBuffer,
    err: *mut MqbBuffer,
) -> MqbStatus {
    if out.is_null() {
        unsafe { set_error(err, "status called with no output slot") };
        return MQB_ERR_PERMANENT;
    }
    match status.map(|status| serde_json::to_string(&status)) {
        Ok(Ok(json)) => {
            unsafe { *out = buffer_from(json) };
            MQB_OK
        }
        Ok(Err(error)) => {
            unsafe { set_error(err, format!("status is not serializable: {error}")) };
            MQB_ERR_PERMANENT
        }
        Err(failure) => unsafe { task_failed(err, failure) },
    }
}

// ---------------------------------------------------------------- middleware

/// A message the host lends for one middleware call, read in place without a copy.
///
/// It is valid only while the call runs; [`MessageRef::to_message`] copies it out.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct MessageRef<'a> {
    raw: MqbMessage,
    _lent: std::marker::PhantomData<&'a [u8]>,
}

// Safety: the host neither changes nor frees the lent batch until the call completes.
unsafe impl Send for MessageRef<'_> {}
unsafe impl Sync for MessageRef<'_> {}

impl<'a> MessageRef<'a> {
    /// # Safety
    /// `ptr` must point at `len` messages that stay valid and unchanged for `'a`.
    unsafe fn slice(ptr: *const MqbMessage, len: usize) -> &'a [MessageRef<'a>] {
        if ptr.is_null() || len == 0 {
            return &[];
        }
        // SAFETY: the caller's contract; `repr(transparent)` gives MessageRef MqbMessage's layout.
        unsafe { std::slice::from_raw_parts(ptr.cast(), len) }
    }

    pub fn message_id(&self) -> u128 {
        u128::from_be_bytes(self.raw.message_id)
    }

    pub fn payload(&self) -> &'a [u8] {
        // SAFETY: the host keeps the lent batch valid and unchanged for `'a`.
        unsafe { self.raw.payload.as_bytes() }
    }

    /// The metadata entries; an entry that is not UTF-8 is skipped.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
        let entries: &'a [MqbKeyValue] = if self.raw.metadata.is_null() {
            &[]
        } else {
            // SAFETY: non-null, `metadata_len` entries of the batch lent for `'a`.
            unsafe { std::slice::from_raw_parts(self.raw.metadata, self.raw.metadata_len) }
        };
        entries.iter().filter_map(|entry| {
            // SAFETY: key and value slices belong to the same lent batch.
            let key = std::str::from_utf8(unsafe { entry.key.as_bytes() }).ok()?;
            let value = std::str::from_utf8(unsafe { entry.value.as_bytes() }).ok()?;
            Some((key, value))
        })
    }

    pub fn metadata(&self, key: &str) -> Option<&'a str> {
        self.metadata_iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    }

    /// An owned copy, e.g. to hand to [`Verdict::Replace`] after changing it.
    #[allow(clippy::wrong_self_convention)]
    pub fn to_message(&self) -> CanonicalMessage {
        // SAFETY: the batch is valid for `'a`, which outlives this call; everything is copied.
        unsafe { read_message(&self.raw, true, true) }
    }
}

impl crate::canonical_message::MessageView for MessageRef<'_> {
    fn payload(&self) -> &[u8] {
        MessageRef::payload(self)
    }

    fn get_metadata(&self, key: &str) -> Option<&str> {
        self.metadata(key)
    }

    fn metadata_iter(&self) -> impl Iterator<Item = (&str, &str)> {
        MessageRef::metadata_iter(self)
    }
}

/// What a middleware does with one message of a borrowed batch.
pub enum Verdict {
    /// Pass the message on as it is; nothing is copied.
    Keep,
    /// Drop it; the host acknowledges it, so it is not redelivered.
    Drop,
    /// Pass this message on instead.
    Replace(CanonicalMessage),
}

fn verdicts(filtered: Vec<Option<CanonicalMessage>>) -> Vec<Verdict> {
    filtered
        .into_iter()
        .map(|message| message.map_or(Verdict::Drop, Verdict::Replace))
        .collect()
}

/// A middleware, as a plugin sees it: a batch goes in, the same batch comes
/// back with entries rewritten or dropped.
///
/// A middleware never touches the endpoint it wraps — the host keeps that
/// wrapper — so only messages cross the ABI. Return **exactly one entry per
/// input message, in order**: `Some(message)` keeps it (rewritten or not),
/// `None` drops it. The host acknowledges dropped messages on your behalf, so a
/// dropped message is not redelivered.
#[async_trait::async_trait]
pub trait BatchFilter: Send + Sync + 'static {
    /// Applied on an input endpoint, after the source produced the batch.
    ///
    /// An error is retried, unless it is a `ProcessingError::NonRetryable` or a
    /// `ConsumerError::Permanent`; the same holds for [`Self::on_send`].
    async fn on_receive(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> anyhow::Result<Vec<Option<CanonicalMessage>>> {
        Ok(messages.into_iter().map(Some).collect())
    }

    /// Applied on an output endpoint, before the sink receives the batch.
    async fn on_send(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> anyhow::Result<Vec<Option<CanonicalMessage>>> {
        Ok(messages.into_iter().map(Some).collect())
    }

    /// [`Self::on_receive`] over the host's own batch, without copying it in. Return one
    /// [`Verdict`] per message, in order. The default copies and calls `on_receive`.
    async fn on_receive_ref(&self, messages: &[MessageRef<'_>]) -> anyhow::Result<Vec<Verdict>> {
        let owned = messages.iter().map(MessageRef::to_message).collect();
        Ok(verdicts(self.on_receive(owned).await?))
    }

    /// [`Self::on_send`] over the host's own batch; see [`Self::on_receive_ref`].
    async fn on_send_ref(&self, messages: &[MessageRef<'_>]) -> anyhow::Result<Vec<Verdict>> {
        let owned = messages.iter().map(MessageRef::to_message).collect();
        Ok(verdicts(self.on_send(owned).await?))
    }
}

/// Creates one [`BatchFilter`] per route and side.
#[async_trait::async_trait]
pub trait MiddlewareFactory: Default + Send + Sync + 'static {
    async fn create(
        &self,
        route_name: &str,
        config: &serde_json::Value,
    ) -> anyhow::Result<Box<dyn BatchFilter>>;

    /// The JSON Schema of the object this middleware accepts as `config`, for a
    /// host that renders a form for it. `None` describes nothing.
    fn config_schema(&self) -> Option<serde_json::Value> {
        None
    }
}

/// Stand-in for a plugin that exports no middleware.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct NoMiddleware;

#[async_trait::async_trait]
impl MiddlewareFactory for NoMiddleware {
    async fn create(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<Box<dyn BatchFilter>> {
        Err(anyhow::anyhow!("this plugin exports no middleware"))
    }
}

/// Stand-in for a plugin that exports no endpoint.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct NoEndpoint;

impl CustomEndpointFactory for NoEndpoint {}

struct MiddlewareState {
    filter: Arc<dyn BatchFilter>,
    /// `MQB_MIDDLEWARE_RECEIVE` or `MQB_MIDDLEWARE_SEND`, fixed at creation.
    side: u8,
    runtime: Arc<Runtime>,
}

/// The replacements of one apply, which the host reads until it frees the handle.
struct FilterResultState {
    /// The replacement messages, which `messages` points into.
    _replaced: AbiMessages,
    /// `middleware_apply_async`: one per replacement. `middleware_apply`: one per input,
    /// parallel to `kept`.
    messages: Vec<MqbMessage>,
    kept: Vec<u8>,
}

unsafe extern "C" fn middleware_create<M>(
    factory: MqbFactoryHandle,
    route_name: MqbSlice,
    config_json: MqbSlice,
    side: u8,
    out: *mut MqbMiddlewareHandle,
    err: *mut MqbBuffer,
) -> MqbStatus
where
    M: MiddlewareFactory,
{
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe { set_error(err, "middleware_create called with a null factory handle") };
            return MQB_ERR_PERMANENT;
        };
        let (route, config) =
            match unsafe { (read_str(route_name, "route_name"), read_config(config_json)) } {
                (Ok(route), Ok(config)) => (route, config),
                (Err(message), _) | (_, Err(message)) => {
                    unsafe { set_error(err, message) };
                    return MQB_ERR_INVALID_CONFIG;
                }
            };

        let runtime = Arc::clone(&state.runtime);
        let created = block_on(&runtime, async move {
            M::default().create(&route, &config).await
        });
        let filter = match created {
            Ok(Ok(filter)) => filter,
            Ok(Err(error)) => {
                unsafe { set_error(err, format!("{error:#}")) };
                return MQB_ERR_INVALID_CONFIG;
            }
            Err(failure) => return unsafe { task_failed(err, failure) },
        };

        unsafe {
            *out = MqbMiddlewareHandle(into_handle(MiddlewareState {
                filter: Arc::from(filter),
                side,
                runtime,
            }))
        };
        MQB_OK
    })
}

/// The filter run over the host's input in place; the host keeps it alive until the call
/// completes. With `copy` (a call timeout is set) it reads a copy the future owns instead,
/// since a timed-out future keeps running after the host has freed its input.
unsafe fn apply_filter(
    state: &MiddlewareState,
    messages: *const MqbMessage,
    len: usize,
    copy: bool,
) -> impl Future<Output = anyhow::Result<Vec<Verdict>>> + Send + 'static {
    let lent: &'static [MessageRef<'static>] = unsafe { MessageRef::slice(messages, len) };
    let copied = copy.then(|| {
        SendCell(AbiMessages::new(
            lent.iter().map(MessageRef::to_message).collect(),
        ))
    });
    let messages = match &copied {
        // SAFETY: the copy moves into the future below; its heap buffers stay in place.
        Some(copy) => unsafe { MessageRef::slice(copy.0.abi().as_ptr(), len) },
        None => lent,
    };
    let filter = Arc::clone(&state.filter);
    let receive = state.side == MQB_MIDDLEWARE_RECEIVE;
    async move {
        let _copied = copied;
        if receive {
            filter.on_receive_ref(messages).await
        } else {
            filter.on_send_ref(messages).await
        }
    }
}

/// Checks a filter's verdicts and writes one `MQB_MESSAGE_*` per input into `kinds`.
/// Returns the replacements, if any: an unchanged payload or metadata points back into
/// the host's `input`, which the host recognises and reuses instead of copying.
unsafe fn encode_verdicts(
    filtered: Result<anyhow::Result<Vec<Verdict>>, TaskFailure>,
    input: *const MqbMessage,
    kinds: &mut [u8],
    err: *mut MqbBuffer,
) -> Result<Option<Box<FilterResultState>>, MqbStatus> {
    let len = kinds.len();
    let filtered = match filtered {
        Ok(Ok(filtered)) => filtered,
        Ok(Err(error)) => {
            unsafe { set_error(err, format!("{error:#}")) };
            return Err(filter_status(&error));
        }
        Err(failure) => return Err(unsafe { task_failed(err, failure) }),
    };
    // Enforced here so a mistake surfaces as a clear error rather than as a
    // mismatched array the host would read out of bounds.
    if filtered.len() != len {
        unsafe {
            set_error(
                err,
                format!(
                    "middleware returned {} entries for a batch of {len}; it must return \
                     exactly one entry per message, in order",
                    filtered.len()
                ),
            )
        };
        return Err(MQB_ERR_PERMANENT);
    }

    let mut replaced = Vec::new();
    for (kind, verdict) in kinds.iter_mut().zip(filtered) {
        *kind = match verdict {
            Verdict::Keep => MQB_MESSAGE_KEPT,
            Verdict::Drop => MQB_MESSAGE_DROPPED,
            Verdict::Replace(message) => {
                replaced.push(message);
                MQB_MESSAGE_REPLACED
            }
        };
    }
    if replaced.is_empty() {
        return Ok(None);
    }
    // SAFETY: the host keeps `len` input messages valid until the call completes.
    let input = unsafe { MessageRef::slice(input, len) };
    let replaced = AbiMessages::new(replaced);
    let mut replacements = replaced.abi().iter();
    let messages = input
        .iter()
        .zip(kinds.iter())
        .filter(|(_, kind)| **kind == MQB_MESSAGE_REPLACED)
        .map(|(ours, _)| {
            let mut out = *replacements.next().expect("one entry per replacement");
            // SAFETY: `out` points into `replaced`, which is alive in this scope.
            if unsafe { out.payload.as_bytes() } == ours.payload() {
                out.payload = ours.raw.payload;
            }
            if out.metadata_len == ours.raw.metadata_len && same_entries(&out, &ours.raw) {
                out.metadata = ours.raw.metadata;
            }
            out
        })
        .collect();
    Ok(Some(Box::new(FilterResultState {
        _replaced: replaced,
        messages,
        kept: Vec::new(),
    })))
}

/// Writes a filter's verdicts through the blocking `middleware_apply` out-pointers: two
/// arrays parallel to the input, a kept message pointing back at the host's own.
#[allow(clippy::too_many_arguments)]
unsafe fn write_filtered(
    filtered: Result<anyhow::Result<Vec<Verdict>>, TaskFailure>,
    input: *const MqbMessage,
    len: usize,
    out_result: *mut MqbFilterHandle,
    out_messages: *mut *const MqbMessage,
    out_kept: *mut *const u8,
    err: *mut MqbBuffer,
) -> MqbStatus {
    let mut kept = vec![MQB_MESSAGE_DROPPED; len];
    let mut state = match unsafe { encode_verdicts(filtered, input, &mut kept, err) } {
        Ok(Some(state)) => state,
        Ok(None) => Box::new(FilterResultState {
            _replaced: AbiMessages::new(Vec::new()),
            messages: Vec::new(),
            kept: Vec::new(),
        }),
        Err(status) => return status,
    };
    // SAFETY: the host keeps `len` input messages valid until the call returns.
    let input = unsafe { MessageRef::slice(input, len) };
    let dropped = MqbMessage {
        message_id: [0; 16],
        payload: MqbSlice::from_bytes(&[]),
        metadata: std::ptr::null(),
        metadata_len: 0,
    };
    let mut replacements = std::mem::take(&mut state.messages).into_iter();
    state.messages = input
        .iter()
        .zip(&mut kept)
        .map(|(ours, kind)| match *kind {
            MQB_MESSAGE_KEPT => ours.raw,
            MQB_MESSAGE_REPLACED => {
                *kind = MQB_MESSAGE_KEPT;
                replacements.next().expect("one entry per replacement")
            }
            _ => dropped,
        })
        .collect();
    state.kept = kept;
    unsafe {
        *out_messages = state.messages.as_ptr();
        *out_kept = state.kept.as_ptr();
        *out_result = MqbFilterHandle(Box::into_raw(state).cast());
    }
    MQB_OK
}

/// True if both messages hold the same metadata entries, in any order.
fn same_entries(ours: &MqbMessage, theirs: &MqbMessage) -> bool {
    // SAFETY: each reference is one valid message; its slices live in the host's input or
    // in `replaced`, both alive while `encode_verdicts` runs.
    let (ours, theirs) = unsafe {
        (
            MessageRef::slice(std::ptr::from_ref(ours), 1)[0],
            MessageRef::slice(std::ptr::from_ref(theirs), 1)[0],
        )
    };
    ours.metadata_iter()
        .all(|(key, value)| theirs.metadata(key) == Some(value))
}

unsafe extern "C" fn middleware_apply(
    middleware: MqbMiddlewareHandle,
    messages: *const MqbMessage,
    len: usize,
    out_result: *mut MqbFilterHandle,
    out_messages: *mut *const MqbMessage,
    out_kept: *mut *const u8,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<MiddlewareState>(middleware.0) }) else {
            unsafe { set_error(err, "middleware_apply called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let filter = unsafe { apply_filter(state, messages, len, call_timeout().is_some()) };
        let filtered = block_on(&state.runtime, filter);
        unsafe {
            write_filtered(
                filtered,
                messages,
                len,
                out_result,
                out_messages,
                out_kept,
                err,
            )
        }
    })
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn middleware_apply_async(
    middleware: MqbMiddlewareHandle,
    messages: *const MqbMessage,
    len: usize,
    kinds: *mut u8,
    out_result: *mut MqbFilterHandle,
    out_replaced: *mut *const MqbMessage,
    err: *mut MqbBuffer,
    completion: MqbCompletion,
) -> MqbStatus {
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<MiddlewareState>(middleware.0) }) else {
            unsafe { set_error(err, "middleware_apply_async called with a null handle") };
            return MQB_ERR_PERMANENT;
        };
        let filter = unsafe { apply_filter(state, messages, len, call_timeout().is_some()) };
        let input = SendCell(messages);
        let kinds = SendCell(kinds);
        start_inline(
            &state.runtime,
            filter,
            err,
            completion,
            move |filtered| unsafe {
                let kinds = match len {
                    0 => &mut [],
                    _ => std::slice::from_raw_parts_mut(kinds.into_inner(), len),
                };
                match encode_verdicts(filtered, input.into_inner(), kinds, err) {
                    Ok(None) => MQB_OK,
                    Ok(Some(state)) => {
                        *out_replaced = state.messages.as_ptr();
                        *out_result = MqbFilterHandle(Box::into_raw(state).cast());
                        MQB_OK
                    }
                    Err(status) => status,
                }
            },
        )
    })
}

unsafe extern "C" fn middleware_result_free(result: MqbFilterHandle) {
    guarded_unit(|| drop(unsafe { reclaim::<FilterResultState>(result.0) }));
}

unsafe extern "C" fn middleware_free(middleware: MqbMiddlewareHandle) {
    guarded_unit(|| {
        drop_in_runtime(
            unsafe { reclaim::<MiddlewareState>(middleware.0) },
            |state| &state.runtime,
        )
    });
}

// ------------------------------------------------------- wrapping middleware

/// A wrapping middleware for one route and side, waiting for its inner endpoint.
struct WrapState {
    factory: Arc<dyn CustomMiddlewareFactory>,
    route: String,
    config: serde_json::Value,
    side: u8,
    runtime: Arc<Runtime>,
}

/// Asks the wrapping middleware `W` whether it retries or dead-letters with this config.
unsafe extern "C" fn wrap_middleware_delivery<W>(
    _factory: MqbFactoryHandle,
    config_json: MqbSlice,
    out_flags: *mut u8,
    err: *mut MqbBuffer,
) -> MqbStatus
where
    W: CustomMiddlewareFactory + Default + 'static,
{
    // SAFETY (all blocks below): the host passes `err` and `out_flags` valid for the call
    // (`out_flags` is checked for null) and `config_json` borrowed for the call.
    guarded(err, || {
        if out_flags.is_null() {
            unsafe { set_error(err, "middleware_delivery called with no output slot") };
            return MQB_ERR_PERMANENT;
        }
        let config = match unsafe { read_config(config_json) } {
            Ok(config) => config,
            Err(message) => {
                unsafe { set_error(err, &message) };
                return MQB_ERR_INVALID_CONFIG;
            }
        };
        let middleware = W::default();
        let mut flags = 0;
        if middleware.retries(&config) {
            flags |= MQB_MIDDLEWARE_RETRIES;
        }
        if middleware.dead_letters(&config) {
            flags |= MQB_MIDDLEWARE_DEAD_LETTERS;
        }
        unsafe { *out_flags = flags };
        MQB_OK
    })
}

unsafe extern "C" fn wrap_middleware_create<W>(
    factory: MqbFactoryHandle,
    route_name: MqbSlice,
    config_json: MqbSlice,
    side: u8,
    out: *mut MqbMiddlewareHandle,
    err: *mut MqbBuffer,
) -> MqbStatus
where
    W: CustomMiddlewareFactory + Default + 'static,
{
    guarded(err, || {
        let Some(state) = (unsafe { borrow::<FactoryState>(factory.0) }) else {
            unsafe { set_error(err, "middleware_create called with a null factory handle") };
            return MQB_ERR_PERMANENT;
        };
        let (route, config) =
            match unsafe { (read_str(route_name, "route_name"), read_config(config_json)) } {
                (Ok(route), Ok(config)) => (route, config),
                (Err(message), _) | (_, Err(message)) => {
                    unsafe { set_error(err, message) };
                    return MQB_ERR_INVALID_CONFIG;
                }
            };
        unsafe {
            *out = MqbMiddlewareHandle(into_handle(WrapState {
                factory: Arc::new(W::default()),
                route,
                config,
                side,
                runtime: Arc::clone(&state.runtime),
            }))
        };
        MQB_OK
    })
}

unsafe extern "C" fn wrap_middleware_free(middleware: MqbMiddlewareHandle) {
    guarded_unit(|| {
        drop_in_runtime(unsafe { reclaim::<WrapState>(middleware.0) }, |state| {
            &state.runtime
        })
    });
}

unsafe extern "C" fn wrap_middleware_apply(
    _: MqbMiddlewareHandle,
    _: *const MqbMessage,
    _: usize,
    _: *mut MqbFilterHandle,
    _: *mut *const MqbMessage,
    _: *mut *const u8,
    err: *mut MqbBuffer,
) -> MqbStatus {
    unsafe {
        set_error(
            err,
            "this middleware wraps the endpoint and maps no batches",
        )
    };
    MQB_ERR_UNSUPPORTED
}

unsafe extern "C" fn wrap_result_free(_: MqbFilterHandle) {}

/// Takes the wrap state, or reports why it cannot be used for `side`.
unsafe fn wrap_state<'a>(
    middleware: MqbMiddlewareHandle,
    side: u8,
    err: *mut MqbBuffer,
) -> Result<&'a WrapState, MqbStatus> {
    let Some(state) = (unsafe { borrow::<WrapState>(middleware.0) }) else {
        unsafe { set_error(err, "middleware wrap called with a null handle") };
        return Err(MQB_ERR_PERMANENT);
    };
    if state.side != side {
        unsafe {
            set_error(
                err,
                "middleware wrap called for the other side than it was created for",
            )
        };
        return Err(MQB_ERR_PERMANENT);
    }
    Ok(state)
}

unsafe extern "C" fn middleware_wrap_consumer(
    middleware: MqbMiddlewareHandle,
    inner_table: *const MqbPluginVTable,
    inner: MqbConsumerHandle,
    out: *mut MqbConsumerHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        // Owned from here on, whatever the result.
        let inner = unsafe { super::endpoint::lent_consumer(inner_table, inner) };
        let state = match unsafe { wrap_state(middleware, MQB_MIDDLEWARE_RECEIVE, err) } {
            Ok(state) => state,
            Err(status) => return status,
        };
        let (factory, route, config) = (
            Arc::clone(&state.factory),
            state.route.clone(),
            state.config.clone(),
        );
        let runtime = Arc::clone(&state.runtime);
        let created = block_on(&runtime, async move {
            let consumer = factory
                .apply_consumer(inner, &route, &config)
                .await
                .map_err(|error| (create_status(&error), error))?;
            connect_consumer(consumer).await
        });
        unsafe { finish_consumer(created, runtime, out, err) }
    })
}

unsafe extern "C" fn middleware_wrap_publisher(
    middleware: MqbMiddlewareHandle,
    inner_table: *const MqbPluginVTable,
    inner: MqbPublisherHandle,
    out: *mut MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        let inner = unsafe { super::endpoint::lent_publisher(inner_table, inner) };
        let state = match unsafe { wrap_state(middleware, MQB_MIDDLEWARE_SEND, err) } {
            Ok(state) => state,
            Err(status) => return status,
        };
        let (factory, route, config) = (
            Arc::clone(&state.factory),
            state.route.clone(),
            state.config.clone(),
        );
        let runtime = Arc::clone(&state.runtime);
        let created = block_on(&runtime, async move {
            let publisher = factory
                .apply_publisher(inner, &route, &config)
                .await
                .map_err(|error| (create_status(&error), error))?;
            connect_publisher(publisher).await
        });
        unsafe { finish_publisher(created, runtime, out, err) }
    })
}

unsafe extern "C" fn no_wrap_consumer(
    _: MqbMiddlewareHandle,
    inner_table: *const MqbPluginVTable,
    inner: MqbConsumerHandle,
    _: *mut MqbConsumerHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        drop(unsafe { super::endpoint::lent_consumer(inner_table, inner) });
        unsafe { set_error(err, "this middleware maps batches and wraps no endpoint") };
        MQB_ERR_UNSUPPORTED
    })
}

unsafe extern "C" fn no_wrap_publisher(
    _: MqbMiddlewareHandle,
    inner_table: *const MqbPluginVTable,
    inner: MqbPublisherHandle,
    _: *mut MqbPublisherHandle,
    err: *mut MqbBuffer,
) -> MqbStatus {
    guarded(err, || {
        drop(unsafe { super::endpoint::lent_publisher(inner_table, inner) });
        unsafe { set_error(err, "this middleware maps batches and wraps no endpoint") };
        MQB_ERR_UNSUPPORTED
    })
}

/// The schema half of [`MiddlewareFactory`] for a wrapping middleware `W`.
struct WrapSchema<W>(std::marker::PhantomData<fn() -> W>);

impl<W> Default for WrapSchema<W> {
    fn default() -> Self {
        Self(std::marker::PhantomData)
    }
}

#[async_trait::async_trait]
impl<W: CustomMiddlewareFactory + Default + 'static> MiddlewareFactory for WrapSchema<W> {
    async fn create(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<Box<dyn BatchFilter>> {
        Err(anyhow::anyhow!(
            "this middleware wraps the endpoint and maps no batches"
        ))
    }

    fn config_schema(&self) -> Option<serde_json::Value> {
        W::default().config_schema()
    }
}

// ------------------------------------------------- endpoints lent by the host

/// The table through which a plugin's wrapping middleware drives an endpoint the
/// host lends it: the same entries a plugin exports, run on the host's runtime.
pub(crate) fn host_table() -> *const MqbPluginVTable {
    static HOST: ExportedVTable = build_vtable::<NoEndpoint, NoMiddleware>(
        "host",
        env!("CARGO_PKG_VERSION"),
        CAPABILITIES_INPUT_AND_OUTPUT,
    );
    HOST.as_ptr()
}

/// Turns a host input endpoint into a handle of [`host_table`]. Call it on the host's
/// runtime, which then drives the endpoint.
pub(crate) async fn lend_consumer(
    consumer: Box<dyn MessageConsumer>,
) -> anyhow::Result<MqbConsumerHandle> {
    let (consumer, commit_requires_order) = connect_consumer(consumer)
        .await
        .map_err(|(_, error)| error)?;
    Ok(consumer_handle(
        consumer,
        commit_requires_order,
        Runtime::current(),
    ))
}

/// The publisher counterpart of [`lend_consumer`].
pub(crate) async fn lend_publisher(
    publisher: Box<dyn MessagePublisher>,
) -> anyhow::Result<MqbPublisherHandle> {
    let (publisher, requires_ordered_publish, deferred_commit_interval_ms) =
        connect_publisher(publisher)
            .await
            .map_err(|(_, error)| error)?;
    Ok(MqbPublisherHandle(into_handle(PublisherState {
        publisher: Arc::from(publisher),
        runtime: Runtime::current(),
        requires_ordered_publish,
        deferred_commit_interval_ms,
        disconnected: std::sync::atomic::AtomicBool::new(false),
    })))
}

/// A function table wrapped so it can live in a `static`.
///
/// The table holds raw pointers (to its own name and to code), which makes it
/// `!Sync` by default. It is written once at compile time and never mutated.
#[doc(hidden)]
pub struct ExportedVTable(pub MqbPluginVTable);

unsafe impl Sync for ExportedVTable {}

impl ExportedVTable {
    pub const fn as_ptr(&self) -> *const MqbPluginVTable {
        &self.0
    }
}

/// Both consumers and publishers, the usual case.
pub const CAPABILITIES_INPUT_AND_OUTPUT: u64 = MQB_CAP_CONSUMER | MQB_CAP_PUBLISHER;
/// Input endpoints only.
pub const CAPABILITIES_INPUT_ONLY: u64 = MQB_CAP_CONSUMER;
/// Output endpoints only.
pub const CAPABILITIES_OUTPUT_ONLY: u64 = MQB_CAP_PUBLISHER;
/// A middleware, no endpoint.
pub const CAPABILITIES_MIDDLEWARE_ONLY: u64 = MQB_CAP_MIDDLEWARE;

/// Builds the function table for endpoint factory `F` and middleware factory
/// `M`. Use [`NoEndpoint`] or [`NoMiddleware`] for whichever half the plugin
/// does not provide; `capabilities` is what actually tells the host.
///
/// Called by [`export_endpoint_plugin!`]; there is no reason to call it
/// directly unless you export the discovery symbol yourself.
#[doc(hidden)]
pub const fn build_vtable<F, M>(
    name: &'static str,
    version: &'static str,
    capabilities: u64,
) -> ExportedVTable
where
    F: CustomEndpointFactory + Default + 'static,
    M: MiddlewareFactory,
{
    ExportedVTable(MqbPluginVTable {
        // The table this plugin was actually compiled with, which is what tells
        // a host which appended fields exist.
        struct_size: std::mem::size_of::<MqbPluginVTable>(),
        abi_major: MQB_PLUGIN_ABI_MAJOR,
        abi_minor: MQB_PLUGIN_ABI_MINOR,
        capabilities,
        name: MqbSlice::from_str(name),
        version: MqbSlice::from_str(version),
        factory_create: factory_create::<F>,
        factory_free,
        buffer_free,
        consumer_create,
        consumer_receive_batch,
        consumer_commit_requires_order,
        consumer_set_exit_on_empty,
        consumer_close,
        consumer_free,
        batch_commit,
        batch_free,
        publisher_create,
        publisher_send_batch,
        publisher_flush,
        publisher_close,
        publisher_free,
        middleware_create: middleware_create::<M>,
        middleware_apply,
        middleware_result_free,
        middleware_free,
        publisher_requires_ordered_publish,
        publisher_send_batch_outcomes,
        factory_config_schema: factory_config_schema::<M>,
        publisher_send_batch_responses,
        responses_free,
        batch_commit_replies,
        consumer_status: consumer_status_json,
        publisher_status: publisher_status_json,
        consumer_receive_batch_async,
        batch_commit_async,
        publisher_send_batch_async,
        publisher_flush_async,
        plugin_init: super::forward::plugin_init,
        factory_delivery,
        publisher_disconnect,
        publisher_deferred_commit_interval_ms,
        middleware_wrap_consumer: no_wrap_consumer,
        middleware_wrap_publisher: no_wrap_publisher,
        middleware_apply_async: Some(middleware_apply_async),
        middleware_delivery: None,
        publisher_takes_publish_turn: Some(publisher_takes_publish_turn),
        publisher_send_batch_in_turn: Some(publisher_send_batch_in_turn),
        consumer_offer_packed: Some(consumer_offer_packed),
        publisher_max_concurrent_sends: Some(publisher_max_concurrent_sends),
        publisher_accepts_packed: Some(publisher_accepts_packed),
    })
}

/// Builds the function table for a wrapping middleware `W` with no endpoint: one that
/// gets the whole inner consumer or publisher, as a middleware linked into the host does.
///
/// Called by [`export_endpoint_plugins!`] for a `wrap_middleware:` entry.
#[doc(hidden)]
pub const fn build_wrap_vtable<W>(name: &'static str, version: &'static str) -> ExportedVTable
where
    W: CustomMiddlewareFactory + Default + 'static,
{
    let mut table = build_vtable::<NoEndpoint, WrapSchema<W>>(
        name,
        version,
        MQB_CAP_MIDDLEWARE | MQB_CAP_MIDDLEWARE_WRAP,
    );
    table.0.middleware_create = wrap_middleware_create::<W>;
    table.0.middleware_apply = wrap_middleware_apply;
    table.0.middleware_result_free = wrap_result_free;
    table.0.middleware_free = wrap_middleware_free;
    table.0.middleware_wrap_consumer = middleware_wrap_consumer;
    table.0.middleware_wrap_publisher = middleware_wrap_publisher;
    table.0.middleware_apply_async = None;
    table.0.middleware_delivery = Some(wrap_middleware_delivery::<W>);
    table
}

/// Exports an endpoint factory as a loadable mq-bridge plugin.
///
/// ```ignore
/// mq_bridge::export_endpoint_plugin! {
///     name: "pulsar",
///     factory: PulsarFactory,
/// }
/// ```
///
/// The plugin reports the exporting crate's version. Add a middleware under the
/// same name — routes then use it as `middlewares: [{ custom: { name: "pulsar" } }]`:
///
/// ```ignore
/// mq_bridge::export_endpoint_plugin! {
///     name: "pulsar",
///     factory: PulsarFactory,
///     middleware: PulsarMiddleware,
/// }
/// ```
///
/// `capabilities` defaults to [`CAPABILITIES_INPUT_AND_OUTPUT`] (plus
/// [`MQB_CAP_MIDDLEWARE`] when a middleware is given); set it explicitly for a
/// one-directional endpoint:
///
/// ```ignore
/// mq_bridge::export_endpoint_plugin! {
///     name: "metrics-sink",
///     factory: SinkFactory,
///     capabilities: mq_bridge::plugin::sdk::CAPABILITIES_OUTPUT_ONLY,
/// }
/// ```
///
/// The macro defines the `mq_bridge_plugin_v1` symbol, so a crate may use it
/// (or [`export_endpoint_plugins!`](crate::export_endpoint_plugins)) once — and two plugin crates cannot be
/// statically linked into the same binary. Gate the macro behind a feature if
/// your crate is also linked directly alongside others.
#[cfg(feature = "plugin-sdk")]
#[macro_export]
macro_rules! export_endpoint_plugin {
    ($($entry:tt)*) => {
        $crate::export_endpoint_plugins!({ $($entry)* });
    };
}

/// Exports several plugins from one library, each written as the arguments of
/// [`export_endpoint_plugin!`](crate::export_endpoint_plugin):
///
/// ```ignore
/// mq_bridge::export_endpoint_plugins! {
///     { name: "pulsar", factory: PulsarFactory },
///     { name: "pulsar-admin", factory: AdminFactory, capabilities: mq_bridge::plugin::sdk::CAPABILITIES_OUTPUT_ONLY },
/// }
/// ```
///
/// A host from 1.2 on registers all of them; an older host only the first.
#[cfg(feature = "plugin-sdk")]
#[macro_export]
macro_rules! export_endpoint_plugins {
    ($({ $($entry:tt)* }),+ $(,)?) => {
        const _: () = {
            static MQ_BRIDGE_PLUGIN_VTABLES: &[$crate::plugin::sdk::ExportedVTable] =
                &[$($crate::__mq_bridge_plugin_vtable!($($entry)*)),+];

            /// Discovery symbol read by `mq_bridge::plugin::load_endpoint_plugin`.
            #[unsafe(no_mangle)]
            pub extern "C" fn mq_bridge_plugin_v1() -> *const $crate::support::plugin_abi::MqbPluginVTable {
                MQ_BRIDGE_PLUGIN_VTABLES[0].as_ptr()
            }

            /// Every exported table by index, null past the last.
            #[unsafe(no_mangle)]
            pub extern "C" fn mq_bridge_plugin_v1_at(
                index: usize,
            ) -> *const $crate::support::plugin_abi::MqbPluginVTable {
                MQ_BRIDGE_PLUGIN_VTABLES
                    .get(index)
                    .map_or(std::ptr::null(), $crate::plugin::sdk::ExportedVTable::as_ptr)
            }
        };
    };
}

/// One table for [`export_endpoint_plugins!`], with the defaults filled in.
#[doc(hidden)]
#[cfg(feature = "plugin-sdk")]
#[macro_export]
macro_rules! __mq_bridge_plugin_vtable {
    (name: $name:expr, wrap_middleware: $middleware:ty $(,)?) => {
        $crate::plugin::sdk::build_wrap_vtable::<$middleware>($name, env!("CARGO_PKG_VERSION"))
    };
    (name: $name:expr, factory: $factory:ty $(,)?) => {
        $crate::__mq_bridge_plugin_vtable!(
            name: $name,
            factory: $factory,
            middleware: $crate::plugin::sdk::NoMiddleware,
            capabilities: $crate::plugin::sdk::CAPABILITIES_INPUT_AND_OUTPUT,
        )
    };
    (name: $name:expr, factory: $factory:ty, capabilities: $capabilities:expr $(,)?) => {
        $crate::__mq_bridge_plugin_vtable!(
            name: $name,
            factory: $factory,
            middleware: $crate::plugin::sdk::NoMiddleware,
            capabilities: $capabilities,
        )
    };
    (name: $name:expr, factory: $factory:ty, middleware: $middleware:ty $(,)?) => {
        $crate::__mq_bridge_plugin_vtable!(
            name: $name,
            factory: $factory,
            middleware: $middleware,
            capabilities: $crate::plugin::sdk::CAPABILITIES_INPUT_AND_OUTPUT
                | $crate::plugin::sdk::CAPABILITIES_MIDDLEWARE_ONLY,
        )
    };
    (name: $name:expr, factory: $factory:ty, middleware: $middleware:ty, capabilities: $capabilities:expr $(,)?) => {
        $crate::plugin::sdk::build_vtable::<$factory, $middleware>(
            $name,
            env!("CARGO_PKG_VERSION"),
            $capabilities,
        )
    };
}

/// Exports a middleware as a loadable mq-bridge plugin, with no endpoint.
///
/// ```ignore
/// mq_bridge::export_middleware_plugin! {
///     name: "redact",
///     middleware: RedactFactory,
/// }
/// ```
///
/// Routes then name it like any custom middleware:
///
/// ```yaml
/// input:
///   kafka: { topic: orders }
///   middlewares:
///     - custom:
///         name: redact
///         config: { fields: ["ssn"] }
/// ```
///
/// A middleware that needs the whole inner endpoint — its commits, outcomes, flushes —
/// implements [`CustomMiddlewareFactory`] instead and is exported with `wrap_middleware`
/// (needs a host from ABI 1.5 on):
///
/// ```ignore
/// mq_bridge::export_middleware_plugin! {
///     name: "audit",
///     wrap_middleware: AuditFactory,
/// }
/// ```
#[cfg(feature = "plugin-sdk")]
#[macro_export]
macro_rules! export_middleware_plugin {
    (name: $name:expr, wrap_middleware: $middleware:ty $(,)?) => {
        $crate::export_endpoint_plugins!({ name: $name, wrap_middleware: $middleware });
    };
    (name: $name:expr, middleware: $middleware:ty $(,)?) => {
        $crate::export_endpoint_plugin!(
            name: $name,
            factory: $crate::plugin::sdk::NoEndpoint,
            middleware: $middleware,
            capabilities: $crate::plugin::sdk::CAPABILITIES_MIDDLEWARE_ONLY,
        );
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Sets its flag when dropped: the future that holds it is gone.
    struct Gone(Arc<AtomicBool>);

    impl Drop for Gone {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_timed_out_blocking_call_returns_only_once_its_task_is_gone() {
        let runtime = build_runtime().unwrap();
        let gone = Arc::new(AtomicBool::new(false));
        let held = Gone(gone.clone());
        let result = block_on_within(
            &runtime,
            async move {
                let _held = held;
                std::future::pending::<()>().await
            },
            Some(Duration::from_millis(50)),
        );
        assert!(matches!(result, Err(TaskFailure::TimedOut(_))));
        assert!(
            gone.load(Ordering::SeqCst),
            "returned while the call still ran"
        );
    }

    #[tokio::test]
    async fn a_timed_out_async_call_returns_only_once_its_task_is_gone() {
        let gone = Arc::new(AtomicBool::new(false));
        let held = Gone(gone.clone());
        let result = run_contained_within(
            async move {
                let _held = held;
                std::future::pending::<()>().await
            },
            None,
            Some(Duration::from_millis(50)),
        )
        .await;
        assert!(matches!(result, Err(TaskFailure::TimedOut(_))));
        assert!(
            gone.load(Ordering::SeqCst),
            "returned while the call still ran"
        );
    }

    #[tokio::test]
    async fn waiting_for_the_publish_turn_does_not_count_against_the_call_timeout() {
        let call = |wait_for_turn: bool| async move {
            let expiry = super::super::turn::TurnExpiry::default();
            let queued = expiry.clone();
            run_contained_within(
                async move {
                    let _waiting = wait_for_turn.then(|| queued.waiting());
                    tokio::time::sleep(Duration::from_millis(120)).await;
                },
                Some(&expiry),
                Some(Duration::from_millis(50)),
            )
            .await
        };
        assert!(
            call(true).await.is_ok(),
            "the wait for the turn was counted"
        );
        assert!(matches!(call(false).await, Err(TaskFailure::TimedOut(_))));
    }

    #[tokio::test]
    async fn a_panicking_async_call_becomes_a_status() {
        let result = run_contained_within(async { panic!("boom") }, None, None).await;
        assert!(matches!(result, Err(TaskFailure::Panicked(text)) if text.contains("boom")));
        let result =
            run_contained_within(async { panic!("boom") }, None, Some(Duration::from_secs(5)))
                .await;
        assert!(matches!(result, Err(TaskFailure::Panicked(text)) if text.contains("boom")));
    }

    /// A timed-out filter keeps running after the host freed its input, so with a timeout
    /// the filter must read its own copy.
    #[tokio::test]
    async fn a_copied_filter_input_outlives_the_host_batch() {
        #[derive(Default)]
        struct Record(std::sync::Mutex<Vec<Vec<u8>>>);

        #[async_trait::async_trait]
        impl BatchFilter for Record {
            async fn on_send_ref(
                &self,
                messages: &[MessageRef<'_>],
            ) -> anyhow::Result<Vec<Verdict>> {
                tokio::task::yield_now().await;
                let mut seen = self.0.lock().unwrap();
                seen.extend(messages.iter().map(|m| m.payload().to_vec()));
                Ok(messages.iter().map(|_| Verdict::Keep).collect())
            }
        }

        let record = Arc::new(Record::default());
        let state = MiddlewareState {
            filter: record.clone(),
            side: MQB_MIDDLEWARE_SEND,
            runtime: Runtime::current(),
        };
        let host = AbiMessages::new(vec![
            CanonicalMessage::from("a"),
            CanonicalMessage::from("b"),
        ]);
        let future = unsafe { apply_filter(&state, host.abi().as_ptr(), 2, true) };
        drop(host);

        assert_eq!(future.await.unwrap().len(), 2);
        assert_eq!(*record.0.lock().unwrap(), [b"a".to_vec(), b"b".to_vec()]);
    }

    #[test]
    fn error_buffers_round_trip_through_the_host() {
        let mut slot = MqbBuffer::EMPTY;
        unsafe { set_error(&mut slot, "boom") };
        assert_eq!(unsafe { slot.as_bytes() }, b"boom");
        unsafe { buffer_free(slot) };
    }

    #[test]
    fn a_null_error_slot_is_tolerated() {
        unsafe { set_error(std::ptr::null_mut(), "dropped") };
    }

    #[test]
    fn panics_become_a_status_instead_of_unwinding() {
        let mut slot = MqbBuffer::EMPTY;
        let status = guarded(&mut slot, || panic!("kaboom"));
        assert_eq!(status, MQB_ERR_PANIC);
        let text = String::from_utf8_lossy(unsafe { slot.as_bytes() }).into_owned();
        assert!(text.contains("kaboom"), "{text}");
        unsafe { buffer_free(slot) };
    }

    #[test]
    fn only_a_rejected_config_stops_a_route_at_creation() {
        use anyhow::{Context, anyhow};
        let rejected = Err::<(), _>(anyhow::Error::new(InvalidConfig(anyhow!("no url"))))
            .context("route x")
            .unwrap_err();
        assert_eq!(create_status(&rejected), MQB_ERR_INVALID_CONFIG);
        assert_eq!(
            create_status(&anyhow::Error::new(ConsumerError::Permanent(anyhow!("x")))),
            MQB_ERR_PERMANENT
        );
        assert_eq!(
            create_status(&anyhow::Error::new(ConsumerError::Connection(anyhow!("x")))),
            MQB_ERR_CONNECTION
        );
        assert_eq!(create_status(&anyhow!("broker down")), MQB_ERR_CONNECTION);
    }

    #[test]
    fn error_classes_map_onto_abi_status_codes() {
        assert_eq!(
            consumer_status(&ConsumerError::EndOfStream),
            MQB_END_OF_STREAM
        );
        assert_eq!(
            consumer_status(&ConsumerError::Permanent(anyhow::anyhow!("x"))),
            MQB_ERR_PERMANENT
        );
        assert_eq!(
            consumer_status(&ConsumerError::Connection(anyhow::anyhow!("x"))),
            MQB_ERR_CONNECTION
        );
        assert_eq!(
            processing_status(&ProcessingError::Retryable(anyhow::anyhow!("x"))),
            MQB_ERR_RETRYABLE
        );
        assert_eq!(
            processing_status(&ProcessingError::NonRetryable(anyhow::anyhow!("x"))),
            MQB_ERR_PERMANENT
        );
    }

    /// A library exporting twenty endpoints would otherwise start twenty worker pools.
    #[test]
    fn plugins_of_one_library_share_a_runtime() {
        let mut first = MqbFactoryHandle::NULL;
        let mut second = MqbFactoryHandle::NULL;
        let mut err = MqbBuffer::EMPTY;
        unsafe {
            assert_eq!(factory_create::<NoEndpoint>(&mut first, &mut err), MQB_OK);
            assert_eq!(factory_create::<NoEndpoint>(&mut second, &mut err), MQB_OK);
            let a = borrow::<FactoryState>(first.0).unwrap();
            let b = borrow::<FactoryState>(second.0).unwrap();
            assert!(Arc::ptr_eq(&a.runtime, &b.runtime));
            factory_free(first);
            factory_free(second);
        }
    }

    fn failed(id: u128) -> (CanonicalMessage, ProcessingError) {
        (
            CanonicalMessage::new(Vec::new(), Some(id)),
            ProcessingError::NonRetryable(anyhow::anyhow!("refused")),
        )
    }

    #[test]
    fn a_failure_is_marked_at_its_message_position() {
        let mut outcomes = [u8::MAX; 3];
        assert!(unsafe { write_outcomes(outcomes.as_mut_ptr(), &[1, 2, 3], &[failed(2)]) });
        assert_eq!(
            outcomes,
            [MQB_OUTCOME_OK, MQB_OUTCOME_PERMANENT, MQB_OUTCOME_OK]
        );
    }

    /// The host reads "none marked" as a failure of the whole batch; marking only the
    /// failures it can place would acknowledge the one it cannot.
    #[test]
    fn a_failure_that_cannot_be_placed_marks_nothing() {
        let mut outcomes = [u8::MAX; 3];
        let placed =
            unsafe { write_outcomes(outcomes.as_mut_ptr(), &[1, 2, 3], &[failed(2), failed(9)]) };
        assert!(!placed);
        assert_eq!(outcomes, [MQB_OUTCOME_OK; 3]);
    }

    /// Either of the two messages with id 2 may be the one that failed.
    #[test]
    fn a_failure_that_matches_two_slots_marks_nothing() {
        let mut outcomes = [u8::MAX; 3];
        let placed = unsafe { write_outcomes(outcomes.as_mut_ptr(), &[2, 1, 2], &[failed(2)]) };
        assert!(!placed);
        assert_eq!(outcomes, [MQB_OUTCOME_OK; 3]);
        // A duplicate hides a failure without a slot from a count of marked slots.
        let placed =
            unsafe { write_outcomes(outcomes.as_mut_ptr(), &[2, 1, 2], &[failed(2), failed(9)]) };
        assert!(!placed);
        assert_eq!(outcomes, [MQB_OUTCOME_OK; 3]);
    }

    /// Message 1 and 3 were delivered, so the whole-batch failure must stay retryable.
    #[test]
    fn an_unplaceable_permanent_failure_reports_the_batch_as_retryable() {
        let mut outcomes = [u8::MAX; 3];
        let mut err = MqbBuffer::EMPTY;
        let sent = Ok(Ok(SentBatch::Partial {
            responses: None,
            failed: vec![failed(2), failed(9)],
        }));
        let (status, _) = unsafe { report_sent(sent, &[1, 2, 3], outcomes.as_mut_ptr(), &mut err) };
        assert_eq!(status, MQB_ERR_RETRYABLE);
        assert_eq!(outcomes, [MQB_OUTCOME_OK; 3]);
        unsafe { buffer_free(err) };
    }

    #[test]
    fn config_parsing_accepts_an_empty_slice() {
        let value = unsafe { read_config(MqbSlice::EMPTY) }.unwrap();
        assert!(value.as_object().is_some_and(serde_json::Map::is_empty));
        assert!(unsafe { read_config(MqbSlice::from_str("{oops")) }.is_err());
    }
}
