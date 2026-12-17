//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Start and reconnect: one run per connection, again after each failure a reconnect can fix,
//! and the route's health and outcome as the runs end.

use super::*;

/// How many reconnects in a row a route with `exit_on_empty` may make before it is
/// declared failed, once it has delivered something. A source commit between two failures
/// starts the count again, as Kafka Connect counts its retry budget per stuck record. A drain
/// job that keeps failing on the same pass never reaches the empty batch it exits on. A drain
/// that has delivered nothing does not reconnect at all: see [`drain_gives_up`]. A continuous
/// route has no bound: coming back after an outage is the whole point.
pub(super) const DRAIN_MAX_RECONNECT_ATTEMPTS: usize = 10;

/// How long a connection has to stay up before the route counts as recovered: the flap
/// counter resets and the health cell goes back to healthy. Until then a reconnect keeps
/// the last error visible, so a route that only ever connects and immediately fails is
/// never reported healthy on the strength of the connect alone.
pub(super) const STABLE_RUN: std::time::Duration = std::time::Duration::from_secs(30);

tokio::task_local! {
    pub(crate) static RUN_POSITIONS: RunPositions;
}

/// Read positions of sources without a durable checkpoint, kept for one route run so a
/// reconnect continues where it was instead of starting over. A sink may also mark here
/// that it connected once in this run (the SQL sink's table check).
pub(crate) type RunPositions = Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>;

/// Runs a route on a consumer and a publisher that `connect` makes, once at the start and again
/// after each failure that a reconnect can fix. Nothing is registered under `name`.
/// [`RouteOptions::required_delivery`] is refused: a delivery guarantee needs a configuration.
#[cfg(test)]
pub(crate) async fn run_with_connect<F>(
    name: &str,
    options: &RouteOptions,
    connect: impl Fn() -> F + Send + Sync + 'static,
) -> anyhow::Result<RouteHandle>
where
    F: Future<Output = anyhow::Result<(Box<dyn MessageConsumer>, Arc<dyn MessagePublisher>)>>
        + Send
        + 'static,
{
    options.validate()?;
    anyhow::ensure!(
        options.required_delivery.is_none(),
        "[route:{name}] required_delivery needs a route with a configuration"
    );
    let (run_options, route_name) = (options.clone(), Arc::<str>::from(name));
    let connect = Arc::new(connect);
    let attempt = move |signals| {
        let (options, name) = (run_options.clone(), Arc::clone(&route_name));
        let connect = Arc::clone(&connect);
        async move {
            let (consumer, publisher) = connect().await?;
            let policy = OutputPolicy::default();
            let parts = RouteParts {
                publisher,
                consumer,
                policy,
                kept_listener: false,
            };
            parts.run(&name, &options, signals).await
        }
    };
    options
        .run_with_reconnects(name, false, |_| false, attempt)
        .await
}

impl RouteOptions {
    /// Starts a task that calls `attempt` for every connection, again after each failure that a
    /// reconnect can fix, and waits until the first one is ready. `single_attempt` never reconnects.
    pub(super) async fn run_with_reconnects<F>(
        &self,
        name_str: &str,
        single_attempt: bool,
        is_authentication_failure: fn(&anyhow::Error) -> bool,
        attempt: impl Fn(RunSignals) -> F + Send + 'static,
    ) -> anyhow::Result<RouteHandle>
    where
        F: Future<Output = anyhow::Result<bool>> + Send + 'static,
    {
        let startup_timeout = std::time::Duration::from_millis(self.startup_timeout_ms);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let (ready_tx, ready_rx) = bounded(1);
        let shown = Arc::new(route_display_name(name_str));

        // Live health cell shared with the returned `RouteHandle`. Starts unhealthy
        // ("connecting") and is flipped to healthy once the route reports ready, back
        // to unhealthy (with the last error) whenever the run task fails.
        let status = Arc::new(RwLock::new(EndpointStatus {
            healthy: false,
            target: name_str.to_string(),
            error: Some("connecting".to_string()),
            ..Default::default()
        }));
        // Terminal outcome cell, published by `OutcomeGuard` as the task exits.
        let outcome = Arc::new(RwLock::new(None::<RouteOutcome>));
        // Tally of discarded messages, published alongside the terminal outcome.
        let drops = Arc::new(RwLock::new(DropReport::default()));
        let sends = Arc::new(PendingSends::new(self.concurrency));
        let reconnects = Reconnects {
            name: name_str.to_string(),
            shown: Arc::clone(&shown),
            status: Arc::clone(&status),
            drops: Arc::clone(&drops),
            sends: Arc::clone(&sends),
            outcome: OutcomeGuard {
                outcome: Arc::clone(&outcome),
                status: Arc::clone(&status),
                drops: Arc::clone(&drops),
                resolved: None,
            },
            ready_tx,
            startup_notified: false,
            consecutive_failures: 0,
            single_attempt,
            exit_on_empty: self.exit_on_empty,
            is_authentication_failure,
            reconnect_interval: tokio::time::Duration::from_millis(self.reconnect_interval_ms),
            listener: Arc::default(),
        };
        let handle = tokio::spawn(reconnects.run(shutdown_rx, attempt));

        let started = tokio::time::timeout(startup_timeout, ready_rx.recv()).await;
        if let Ok(Ok(_)) = started {
            return Ok(RouteHandle {
                handle,
                shutdown_tx,
                status,
                outcome,
                sends: Some(sends),
                drops: Some(drops),
            });
        }
        // Read before aborting: the abort drops `OutcomeGuard`, which replaces
        // the recorded cause with its panicked-or-aborted fallback as soon as
        // the task is polled. Under load that lands first and the real reason
        // — an unusable filter expression, say — is lost.
        let cause = startup_cause(&status);
        handle.abort();
        // Every `ready_tx` was dropped: the route task ended without ever
        // signalling ready. That returns immediately, so calling it a timeout
        // sends the reader after a stall that never happened.
        let ended_early = matches!(started, Ok(Err(_)));
        Err(startup_error(
            &shown,
            ended_early,
            &outcome,
            startup_timeout,
            cause,
        ))
    }
}

/// The startup failure itself stays inside the reconnect loop, so surface the cause it
/// recorded rather than a bare timeout. "connecting" is the initial marker, not a failure.
fn startup_cause(status: &RwLock<EndpointStatus>) -> String {
    recover_read_lock(status, "route_handle_status")
        .error
        .clone()
        .filter(|e| e != "connecting")
        .map(|e| format!(": {e}"))
        .unwrap_or_default()
}

fn startup_error(
    shown: &str,
    ended_early: bool,
    outcome: &RwLock<Option<RouteOutcome>>,
    startup_timeout: std::time::Duration,
    cause: String,
) -> anyhow::Error {
    if ended_early {
        let terminal = *recover_read_lock(outcome, "route_handle_outcome");
        return anyhow::anyhow!(
            "Route '{}' failed to start: ended before it signalled ready (outcome: {}){}",
            shown,
            terminal.map_or("unknown", |o| match o {
                RouteOutcome::Completed => "completed",
                RouteOutcome::Stopped => "stopped",
                RouteOutcome::Failed => "failed",
            }),
            cause
        );
    }
    anyhow::anyhow!(
        "Route '{}' failed to start: did not become ready within {}ms{}",
        shown,
        startup_timeout.as_millis(),
        if cause.is_empty() {
            ": an endpoint was still connecting and had reported no error"
        } else {
            cause.as_str()
        }
    )
}

/// The reconnect loop of one route: one attempt per connection, and the route's health and
/// outcome as they end.
struct Reconnects {
    name: String,
    /// The display name, for logs and errors.
    shown: Arc<String>,
    status: Arc<RwLock<EndpointStatus>>,
    drops: Arc<RwLock<DropReport>>,
    sends: Arc<PendingSends>,
    outcome: OutcomeGuard,
    /// The startup `ready` channel is consumed once by `run()`; only the first
    /// (re)connect needs to notify it.
    ready_tx: Sender<()>,
    startup_notified: bool,
    /// Reconnects since the route last ran stably. A route that reconnects on a loop is
    /// flapping; reporting it healthy the moment it connects again would hide that.
    consecutive_failures: usize,
    single_attempt: bool,
    exit_on_empty: bool,
    is_authentication_failure: fn(&anyhow::Error) -> bool,
    reconnect_interval: tokio::time::Duration,
    listener: Arc<KeptListener>,
}

/// What the reconnect loop does once a connection's run ended.
enum Next {
    Stop(RouteOutcome),
    Reconnect,
    ReconnectAfterInterval,
}

impl Reconnects {
    async fn run<F>(
        mut self,
        shutdown_rx: async_channel::Receiver<()>,
        attempt: impl Fn(RunSignals) -> F,
    ) where
        F: Future<Output = anyhow::Result<bool>> + Send + 'static,
    {
        let run_positions = RunPositions::default();
        loop {
            // Per attempt, so this loop and the attempt never race for the same signal,
            // and every (re)connection reports ready.
            let (stop_tx, stop_rx) = bounded(1);
            let (ready_tx, ready_rx) = bounded(1);
            let run = attempt(RunSignals {
                shutdown_rx: stop_rx,
                ready_tx: Some(ready_tx),
                drops: Some(Arc::clone(&self.drops)),
                sends: Some(Arc::clone(&self.sends)),
                listener: Some(Arc::clone(&self.listener)),
            });
            let run_task = tokio::spawn(RUN_POSITIONS.scope(Arc::clone(&run_positions), run));
            match self
                .watch(run_task, &shutdown_rx, &stop_tx, &ready_rx)
                .await
            {
                Next::Stop(outcome) => {
                    self.listener.close(&self.name).await;
                    self.outcome.set(outcome);
                    return;
                }
                Next::Reconnect => continue,
                Next::ReconnectAfterInterval if self.reconnect_interval.is_zero() => continue,
                Next::ReconnectAfterInterval => {}
            }
            select! {
                _ = tokio::time::sleep(self.reconnect_interval) => {}
                _ = shutdown_rx.recv() => {
                    info!("Shutdown signal received for route '{}'.", self.shown);
                    self.listener.close(&self.name).await;
                    self.outcome.set(RouteOutcome::Stopped);
                    return;
                }
            }
        }
    }

    /// Watches one attempt until it ends or the route is shut down.
    async fn watch(
        &mut self,
        mut run_task: JoinHandle<anyhow::Result<bool>>,
        shutdown_rx: &async_channel::Receiver<()>,
        stop_tx: &Sender<()>,
        ready_rx: &async_channel::Receiver<()>,
    ) -> Next {
        let mut connecting = StopConnecting(Some(run_task.abort_handle()));
        loop {
            select! {
                _ = shutdown_rx.recv() => {
                    info!("Shutdown signal received for route '{}'.", self.shown);
                    // Connecting doesn't read the stop signal, so a hanging connect would block
                    // the stop. A ready attempt, its signal maybe still buffered, stops gracefully.
                    if connecting.0.is_some() && ready_rx.is_empty() {
                        run_task.abort();
                    }
                    let _ = stop_tx.send(()).await;
                    // It may have completed or failed before it saw the signal.
                    let pass = self.pass(run_task.await);
                    forward_buffered_ready(&mut self.startup_notified, ready_rx, &self.ready_tx).await;
                    return Next::Stop(self.stopped(pass));
                }
                // A pass that stays up this long has recovered. Connecting doesn't count.
                _ = tokio::time::sleep(STABLE_RUN), if self.consecutive_failures > 0 && connecting.0.is_none() => {
                    self.consecutive_failures = 0;
                    set_health(&self.status, None);
                }
                Ok(_) = ready_rx.recv() => {
                    connecting.0 = None;
                    // Connected isn't healthy while every pass still fails: the stable
                    // timer above clears the last error.
                    if self.consecutive_failures == 0 {
                        set_health(&self.status, None);
                    }
                    if !self.startup_notified {
                        let _ = self.ready_tx.send(()).await;
                        self.startup_notified = true;
                    }
                }
                res = &mut run_task => {
                    forward_buffered_ready(&mut self.startup_notified, ready_rx, &self.ready_tx).await;
                    let pass = self.pass(res);
                    return self.ended(pass);
                }
            }
        }
    }

    fn pass(&self, res: Result<anyhow::Result<bool>, tokio::task::JoinError>) -> Pass {
        let stops_drain =
            |e: &anyhow::Error| self.exit_on_empty && (self.is_authentication_failure)(e);
        Pass::from(res, &stops_drain)
    }

    /// Errors embed the route name (`[route:…]`); print the display name there too.
    fn show(&self, text: String) -> String {
        show_route_name(text, &self.name, &self.shown)
    }

    /// The outcome of an attempt that a shutdown ended.
    fn stopped(&self, pass: Pass) -> RouteOutcome {
        match pass {
            Pass::Completed { .. } => RouteOutcome::Completed,
            Pass::Failed { why, .. } => {
                set_health(&self.status, Some(self.show(why)));
                RouteOutcome::Failed
            }
            Pass::Died {
                why,
                panicked: true,
            } => {
                set_health(&self.status, Some(format!("route task panicked: {why}")));
                RouteOutcome::Failed
            }
            Pass::Lost | Pass::Died { .. } => RouteOutcome::Stopped,
        }
    }

    /// Decides after an attempt ended by itself: stop, or reconnect.
    fn ended(&mut self, pass: Pass) -> Next {
        let shown = &self.shown;
        let interval = self.reconnect_interval.as_millis();
        // A drain that can't get past the same failure never reaches its
        // empty batch; a continuous route reconnects indefinitely.
        let delivered_anything = self.sends.delivered.load(Ordering::Relaxed);
        let committed = self.sends.committed.swap(false, Ordering::Relaxed);
        let failed_again = if committed {
            1
        } else {
            self.consecutive_failures + 1
        };
        match pass {
            Pass::Completed { end_of_stream } => {
                let how = match end_of_stream {
                    true => "completed: end of stream",
                    false => "completed gracefully",
                };
                info!("Route '{shown}' {how}. Shutting down.");
                Next::Stop(RouteOutcome::Completed)
            }
            Pass::Lost if !self.single_attempt => Next::Reconnect,
            Pass::Lost => {
                error!(
                    "Route '{shown}' lost its connection; a `load_mode` output does not reconnect, its load was rolled back."
                );
                Next::Stop(RouteOutcome::Failed)
            }
            Pass::Failed { why, permanent } => {
                let why = self.show(why);
                set_health(&self.status, Some(why.clone()));
                self.consecutive_failures = failed_again;
                let failures = failed_again;
                let permanent = permanent || self.single_attempt;
                if !permanent && self.exit_on_empty && drain_gives_up(delivered_anything, failures)
                {
                    if delivered_anything {
                        error!(
                            "Route '{shown}' failed {failures} times in a row while draining; giving up. Last error: {why}"
                        );
                    } else {
                        error!(
                            "Route '{shown}' failed before it delivered anything; a drain does not wait for an endpoint to become available. Error: {why}"
                        );
                    }
                    return Next::Stop(RouteOutcome::Failed);
                }
                if permanent {
                    error!("Route '{shown}' failed with a permanent error: {why}. Shutting down.");
                    return Next::Stop(RouteOutcome::Failed);
                }
                warn!("Route '{shown}' failed: {why}. Reconnecting in {interval}ms...");
                Next::ReconnectAfterInterval
            }
            Pass::Died { why, .. } => {
                set_health(&self.status, Some(format!("route task panicked: {why}")));
                self.consecutive_failures = failed_again;
                let failures = failed_again;
                if self.single_attempt {
                    error!(
                        "Route '{shown}' task panicked; a `load_mode` output does not reconnect, its load was rolled back. Error: {why}"
                    );
                    return Next::Stop(RouteOutcome::Failed);
                }
                if self.exit_on_empty && drain_gives_up(delivered_anything, failures) {
                    error!(
                        "Route '{shown}' panicked {failures} times in a row while draining; giving up. Last error: {why}"
                    );
                    return Next::Stop(RouteOutcome::Failed);
                }
                error!("Route '{shown}' task panicked: {why}. Reconnecting in {interval}ms...");
                Next::ReconnectAfterInterval
            }
        }
    }
}

/// How one connection's run ended.
enum Pass {
    /// Drained, or the source reached its end.
    Completed { end_of_stream: bool },
    /// Ended without an error, by shutdown or a dropped connection: reconnect at once.
    Lost,
    /// Failed; a `permanent` failure doesn't reconnect.
    Failed { why: String, permanent: bool },
    /// The run task panicked or was cancelled.
    Died { why: String, panicked: bool },
}

impl Pass {
    /// `stops` marks further errors as permanent.
    fn from(
        res: Result<anyhow::Result<bool>, tokio::task::JoinError>,
        stops: &dyn Fn(&anyhow::Error) -> bool,
    ) -> Self {
        let consumer_error = |e: &anyhow::Error, f: fn(&ConsumerError) -> bool| {
            e.downcast_ref::<ConsumerError>().is_some_and(f)
        };
        match res {
            Ok(Ok(false)) => Pass::Completed {
                end_of_stream: false,
            },
            Ok(Ok(true)) => Pass::Lost,
            Ok(Err(e)) if consumer_error(&e, |ce| matches!(ce, ConsumerError::EndOfStream)) => {
                Pass::Completed {
                    end_of_stream: true,
                }
            }
            Ok(Err(e)) => Pass::Failed {
                permanent: stops(&e)
                    || consumer_error(&e, |ce| matches!(ce, ConsumerError::Permanent(_)))
                    || e.downcast_ref::<ProcessingError>()
                        .is_some_and(|pe| matches!(pe, ProcessingError::NonRetryable(_)))
                    || e.is::<crate::errors::InvalidConfig>(),
                why: e.to_string(),
            },
            Err(e) => Pass::Died {
                panicked: e.is_panic(),
                why: e.to_string(),
            },
        }
    }
}

/// Healthy without an error, unhealthy with one.
fn set_health(status: &RwLock<EndpointStatus>, error: Option<String>) {
    let mut status = recover_write_lock(status, "route_handle_status");
    status.healthy = error.is_none();
    status.error = error;
}

/// Aborts an attempt that is still connecting when its route's task ends, for example after the
/// startup timeout. Once ready, it stops by itself when its shutdown channel closes.
struct StopConnecting(Option<tokio::task::AbortHandle>);

impl Drop for StopConnecting {
    fn drop(&mut self) {
        if let Some(attempt) = &self.0 {
            attempt.abort();
        }
    }
}

/// Whether a failed drain pass ends the route. A drain copies what is there and does not
/// wait for an endpoint to appear, so a failure before anything was delivered is final.
pub(super) fn drain_gives_up(delivered_anything: bool, consecutive_failures: usize) -> bool {
    !delivered_anything || consecutive_failures >= DRAIN_MAX_RECONNECT_ATTEMPTS
}

/// Forward a ready signal the run task already emitted but the reconnect loop
/// never observed.
///
/// The inner task signals ready onto a `bounded(1)` channel *before* its consume
/// loop, so the signal sits buffered. A drain over a small source can then reach
/// its terminal within the same scheduling window, leaving `select!` with two
/// ready branches and free to pick the terminal one at random. Without this, a
/// route that ran to completion is reported to `run()` as one that never started.
pub(super) async fn forward_buffered_ready(
    startup_notified: &mut bool,
    iter_ready_rx: &async_channel::Receiver<()>,
    ready_tx: &Sender<()>,
) {
    if !*startup_notified && iter_ready_rx.try_recv().is_ok() {
        let _ = ready_tx.send(()).await;
        *startup_notified = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(res: anyhow::Result<bool>) -> Pass {
        Pass::from(Ok(res), &|_| false)
    }

    fn is_failed(pass: &Pass, permanent: bool) -> bool {
        matches!(pass, Pass::Failed { permanent: p, .. } if *p == permanent)
    }

    #[test]
    fn a_pass_is_classified_by_how_it_ended() {
        assert!(matches!(
            pass(Ok(false)),
            Pass::Completed {
                end_of_stream: false
            }
        ));
        assert!(matches!(pass(Ok(true)), Pass::Lost));
        let end = anyhow::Error::new(ConsumerError::EndOfStream);
        assert!(matches!(
            pass(Err(end)),
            Pass::Completed {
                end_of_stream: true
            }
        ));
        let retryable = anyhow::Error::new(ConsumerError::Connection(anyhow::anyhow!("gone")));
        assert!(is_failed(&pass(Err(retryable)), false));
    }

    #[test]
    fn only_final_failures_end_the_route() {
        let final_errors = [
            anyhow::Error::new(ConsumerError::Permanent(anyhow::anyhow!("bad"))),
            anyhow::Error::new(ProcessingError::NonRetryable(anyhow::anyhow!("bad"))),
            anyhow::Error::new(crate::errors::InvalidConfig(anyhow::anyhow!("bad"))),
        ];
        for error in final_errors {
            assert!(is_failed(&pass(Err(error)), true));
        }
        let marked = Pass::from(Ok(Err(anyhow::anyhow!("auth"))), &|_| true);
        assert!(
            is_failed(&marked, true),
            "a drain's stop marker was ignored"
        );
    }

    #[tokio::test]
    async fn a_panicked_run_is_told_apart_from_a_cancelled_one() {
        let panicked = tokio::spawn(async { panic!("boom") }).await;
        assert!(matches!(
            Pass::from(panicked.map(|()| Ok(false)), &|_| false),
            Pass::Died { panicked: true, .. }
        ));
        let task = tokio::spawn(std::future::pending::<anyhow::Result<bool>>());
        task.abort();
        assert!(matches!(
            Pass::from(task.await, &|_| false),
            Pass::Died {
                panicked: false,
                ..
            }
        ));
    }

    #[test]
    fn a_drain_gives_up_at_once_before_it_delivered_and_after_repeated_failures() {
        assert!(drain_gives_up(false, 1));
        assert!(!drain_gives_up(true, 1));
        assert!(!drain_gives_up(true, DRAIN_MAX_RECONNECT_ATTEMPTS - 1));
        assert!(drain_gives_up(true, DRAIN_MAX_RECONNECT_ATTEMPTS));
    }
}
