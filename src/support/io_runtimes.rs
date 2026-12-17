//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Single-threaded runtimes for the connections of a listener.
//!
//! On one large runtime, many small requests are limited twice: only one thread at a time asks
//! the system for ready sockets, and the streams of one HTTP/2 connection are tasks that its
//! threads take from each other, only to wait for the lock of that connection. With a thread per
//! connection neither happens. User code that is slow moves back to the caller's runtime, see
//! [`UserCode`].

use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
#[cfg(feature = "websocket")]
use tokio::net::TcpListener;
use tokio::runtime::{Handle, Runtime};

/// The runtimes to serve connections on: one per worker of the caller's, or only that one.
pub(crate) struct IoRuntimes {
    /// Empty when the caller's runtime serves the connections itself.
    owned: Vec<Runtime>,
}

impl IoRuntimes {
    /// The runtimes for a listener of the current runtime, shared by the whole process.
    pub(crate) fn for_current() -> std::io::Result<Arc<Self>> {
        static SHARED: Mutex<Weak<IoRuntimes>> = Mutex::new(Weak::new());
        let count = Handle::current().metrics().num_workers();
        if count <= 1 {
            return Ok(Self::caller_only());
        }
        let mut shared = SHARED.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(runtimes) = shared.upgrade() {
            return Ok(runtimes);
        }
        // Not `new_current_thread`: there, `block_in_place` in user code panics.
        let build = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("mqb-io")
                .enable_all()
                .build()
        };
        let mut runtimes = Self {
            owned: Vec::with_capacity(count),
        };
        // One by one, so that after a failure `Drop` shuts down those already built.
        for _ in 0..count {
            runtimes.owned.push(build()?);
        }
        let runtimes = Arc::new(runtimes);
        *shared = Arc::downgrade(&runtimes);
        Ok(runtimes)
    }

    /// Serves the connections on the caller's runtime.
    pub(crate) fn caller_only() -> Arc<Self> {
        Arc::new(Self { owned: Vec::new() })
    }

    /// The runtimes to spread connections over, at least one.
    #[cfg(feature = "grpc")]
    pub(crate) fn handles(&self) -> Vec<Handle> {
        match self.owned.as_slice() {
            [] => vec![Handle::current()],
            owned => owned.iter().map(|r| r.handle().clone()).collect(),
        }
    }

    /// Moves the `index`-th listener to its runtime. Returns that runtime.
    #[cfg(feature = "websocket")]
    pub(crate) fn place(
        &self,
        index: usize,
        listener: TcpListener,
    ) -> std::io::Result<(Handle, TcpListener)> {
        if self.owned.is_empty() {
            return Ok((Handle::current(), listener));
        }
        let runtime = &self.owned[index % self.owned.len()];
        let listener = listener.into_std()?;
        let _context = runtime.enter();
        Ok((runtime.handle().clone(), TcpListener::from_std(listener)?))
    }

    /// Runs handlers for the connections of one of these runtimes. Call it on the caller's.
    pub(crate) fn user_code(self: &Arc<Self>) -> UserCode {
        UserCode {
            runtimes: self.clone(),
            caller: (!self.owned.is_empty()).then(Handle::current),
            debt: AtomicU32::new(INITIAL_DEBT),
        }
    }
}

impl Drop for IoRuntimes {
    fn drop(&mut self) {
        // Dropping a runtime waits for it, which an async caller must not do.
        for runtime in self.owned.drain(..) {
            runtime.shutdown_background();
        }
    }
}

/// A poll longer than this is slow: it costs more than handing the call to another thread.
const SLOW_POLL: Duration = Duration::from_micros(50);
/// Calls that have to be fast before the first one runs on a connection's thread.
const INITIAL_DEBT: u32 = 32;
const MAX_DEBT: u32 = 100_000;

/// Runs handlers on the connection's thread while they only compute, and not for long. Others
/// run on the caller's runtime, so that they hold up no other request of the connection, and
/// what they spawn or open belongs to the application.
///
/// The caller's runtime is never entered on the connection's thread: that counts on a line all
/// threads share, and `block_in_place` would move this thread's work into the caller's pool.
pub(crate) struct UserCode {
    /// `None` when the connections run on the caller's runtime anyway.
    caller: Option<Handle>,
    /// Calls to run on the caller's runtime. A slow or waiting one adds to it, others take one off.
    debt: AtomicU32,
    runtimes: Arc<IoRuntimes>,
}

impl UserCode {
    /// Runs `call`. Dropping the returned future cancels it.
    pub(crate) async fn run<F>(self: &Arc<Self>, call: F) -> F::Output
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let Some(caller) = &self.caller else {
            return call.await;
        };
        if self.debt.load(Ordering::Relaxed) == 0 {
            return self.inline(call).await;
        }
        let this = self.clone();
        let mut task = tokio::task::JoinSet::new();
        task.spawn_on(async move { this.offloaded(call).await }, caller);
        match task.join_next().await.expect("one task was spawned") {
            Ok(output) => output,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // The caller's runtime is shutting down, and this connection with it.
            Err(_) => std::future::pending().await,
        }
    }

    /// Polls `call` on the caller's runtime.
    async fn offloaded<F: Future>(&self, call: F) -> F::Output {
        let mut call = std::pin::pin!(call);
        let output = std::future::poll_fn(|cx| {
            let poll = self.timed(|| call.as_mut().poll(cx));
            if poll.is_pending() {
                self.owe(MAX_DEBT);
            }
            poll
        })
        .await;
        // Losing a race to another call only delays the last one.
        let debt = self.debt.load(Ordering::Relaxed);
        if debt > 0 {
            let (set, fail) = (Ordering::Relaxed, Ordering::Relaxed);
            let _ = self.debt.compare_exchange(debt, debt - 1, set, fail);
        }
        output
    }

    /// Polls `call` on the connection's thread.
    async fn inline<F: Future>(&self, call: F) -> F::Output {
        let mut call = std::pin::pin!(call);
        // Nothing else runs on this runtime's only thread during a poll.
        let alive_tasks = || Handle::current().metrics().num_alive_tasks();
        std::future::poll_fn(|cx| {
            let before = alive_tasks();
            let poll = self.timed(|| call.as_mut().poll(cx));
            if poll.is_pending() || alive_tasks() != before {
                self.owe(MAX_DEBT);
                // A task, timer or socket of the application may now live on this runtime and
                // outlast the listener, so the runtimes stay for the life of the process.
                std::mem::forget(self.runtimes.clone());
            }
            poll
        })
        .await
    }

    /// Runs one poll and adds to the debt if it was slow.
    fn timed<T>(&self, poll: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let output = poll();
        let took = start.elapsed();
        if took > SLOW_POLL {
            self.owe((took.as_micros() / 10).min(u128::from(MAX_DEBT)) as u32);
        }
        output
    }

    fn owe(&self, calls: u32) {
        // Checked first, so that the sum stays far from an overflow.
        if self.debt.load(Ordering::Relaxed) < MAX_DEBT {
            self.debt.fetch_add(calls, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_single_thread_serves_its_connections_itself() {
        let runtimes = IoRuntimes::for_current().unwrap();
        assert!(runtimes.owned.is_empty());
        assert!(runtimes.user_code().caller.is_none());
    }

    /// The thread and the runtime a call runs on.
    async fn place_of(code: &Arc<UserCode>) -> (std::thread::ThreadId, tokio::runtime::Id) {
        code.run(async { (std::thread::current().id(), Handle::current().id()) })
            .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_calls_stay_on_the_connections_thread_and_slow_ones_leave_it() {
        let runtimes = IoRuntimes::for_current().unwrap();
        let caller = Handle::current().id();
        let code = Arc::new(runtimes.user_code());
        let connection = async move {
            let (_, runtime) = place_of(&code).await;
            assert_eq!(runtime, caller, "an unknown handler runs elsewhere");

            code.debt.store(0, Ordering::Relaxed);
            let own = std::thread::current().id();
            let (thread, runtime) = place_of(&code).await;
            assert_eq!(thread, own);
            assert_ne!(runtime, caller);

            code.run(async { tokio::task::block_in_place(|| std::thread::sleep(SLOW_POLL * 20)) })
                .await;
            assert!(code.debt.load(Ordering::Relaxed) >= 100);
            assert_eq!(place_of(&code).await.1, caller);

            code.debt.store(1, Ordering::Relaxed);
            code.run(tokio::time::sleep(Duration::from_millis(1))).await;
            assert!(code.debt.load(Ordering::Relaxed) >= MAX_DEBT, "it waits");
        };
        runtimes.owned[0].spawn(connection).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_calls_pay_the_debt() {
        let runtimes = IoRuntimes::for_current().unwrap();
        let code = Arc::new(runtimes.user_code());
        code.debt.store(1, Ordering::Relaxed);
        for _ in 0..1000 {
            code.run(async {}).await;
            if code.debt.load(Ordering::Relaxed) == 0 {
                return;
            }
        }
        panic!("calls that do nothing are fast");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_call_is_cancelled_on_the_callers_runtime() {
        let code = Arc::new(IoRuntimes::for_current().unwrap().user_code());
        let (alive, cancelled) = tokio::sync::oneshot::channel::<()>();
        let call = code.run(async move {
            let _alive = alive;
            std::future::pending::<()>().await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(20), call)
                .await
                .is_err()
        );
        let cancelled = tokio::time::timeout(Duration::from_secs(5), cancelled).await;
        assert!(cancelled.unwrap().is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_spawn_that_comes_late_survives_the_listener() {
        let runtimes = IoRuntimes::for_current().unwrap();
        let caller = Handle::current().id();
        let code = Arc::new(runtimes.user_code());
        code.debt.store(0, Ordering::Relaxed);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let connection = async move {
            let late = code
                .run(async { Some(tokio::spawn(async { released.await.unwrap() })) })
                .await;
            assert_eq!(place_of(&code).await.1, caller);
            late
        };
        let late = runtimes.owned[0].spawn(connection).await.unwrap();
        drop(runtimes);
        release.send(()).unwrap();
        late.unwrap().await.unwrap();
    }
}
