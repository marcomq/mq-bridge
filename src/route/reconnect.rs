//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Start and reconnect: one run per connection, again after each failure a reconnect can fix,
//! and the route's health and outcome as the runs end.

use super::*;

impl RouteOptions {
    /// Runs a route on a consumer and a publisher made in code, without a configuration.
    /// `connect` makes both: once at the start, and again after each failure that a reconnect
    /// can fix. Nothing is registered under `name`, and the endpoints aren't checked.
    ///
    /// A route that fails temporarily while sending reconnects. [`Self::required_delivery`]
    /// is refused, because a delivery guarantee can only be derived from a configuration.
    pub async fn run<F>(
        &self,
        name: &str,
        connect: impl Fn() -> F + Send + Sync + 'static,
    ) -> anyhow::Result<RouteHandle>
    where
        F: Future<Output = anyhow::Result<(Box<dyn MessageConsumer>, Arc<dyn MessagePublisher>)>>
            + Send
            + 'static,
    {
        self.validate()?;
        anyhow::ensure!(
            self.required_delivery.is_none(),
            "[route:{name}] required_delivery needs a route with a configuration"
        );
        let (options, route_name) = (self.clone(), Arc::<str>::from(name));
        let connect = Arc::new(connect);
        let attempt = move |signals| {
            let (options, name) = (options.clone(), Arc::clone(&route_name));
            let connect = Arc::clone(&connect);
            async move {
                let (consumer, publisher) = connect().await?;
                let policy = OutputPolicy::default();
                let parts = RouteParts {
                    publisher,
                    consumer,
                    policy,
                };
                parts.run(&name, &options, signals).await
            }
        };
        self.run_with_reconnects(name, false, |_| false, attempt)
            .await
    }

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
        let reconnect_interval = tokio::time::Duration::from_millis(self.reconnect_interval_ms);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let (ready_tx, ready_rx) = bounded(1);
        let shown = Arc::new(route_display_name(name_str));
        let name = name_str.to_string();
        let shown_loop = Arc::clone(&shown);
        // Errors embed the route name (`[route:…]`); print the display name there too.
        let show = {
            let shown = Arc::clone(&shown);
            move |text: String| show_route_name(text, &name, &shown)
        };

        // Live health cell shared with the returned `RouteHandle`. Starts unhealthy
        // ("connecting") and is flipped to healthy once the route reports ready, back
        // to unhealthy (with the last error) whenever the run task fails.
        let status = Arc::new(RwLock::new(EndpointStatus {
            healthy: false,
            target: name_str.to_string(),
            error: Some("connecting".to_string()),
            ..Default::default()
        }));
        let status_loop = Arc::clone(&status);
        // Terminal outcome cell, published by `OutcomeGuard` as the task exits.
        let outcome = Arc::new(RwLock::new(None::<RouteOutcome>));
        // Tally of discarded messages, published alongside the terminal outcome.
        let drops = Arc::new(RwLock::new(DropReport::default()));
        let sends = Arc::new(PendingSends::new(self.concurrency));
        let sends_loop = Arc::clone(&sends);
        let mut outcome_guard = OutcomeGuard {
            outcome: Arc::clone(&outcome),
            status: Arc::clone(&status),
            drops: Arc::clone(&drops),
            resolved: None,
        };

        let exit_on_empty = self.exit_on_empty;
        let stops_drain = move |e: &anyhow::Error| exit_on_empty && is_authentication_failure(e);
        let handle = tokio::spawn(async move {
            // The startup `ready` channel is consumed once by `run()`; only the first
            // (re)connect needs to notify it.
            let mut startup_notified = false;
            // Reconnects since the route last ran stably. A route that reconnects on a loop is
            // flapping; reporting it healthy the moment it connects again would hide that.
            let mut consecutive_failures = 0usize;
            let run_positions = RunPositions::default();
            'reconnect: loop {
                // Per attempt, so this loop and the attempt never race for the same signal,
                // and every (re)connection reports ready.
                let (internal_shutdown_tx, internal_shutdown_rx) = bounded(1);
                let (iter_ready_tx, iter_ready_rx) = bounded(1);

                let run = attempt(RunSignals {
                    shutdown_rx: internal_shutdown_rx,
                    ready_tx: Some(iter_ready_tx),
                    drops: Some(Arc::clone(&drops)),
                    sends: Some(Arc::clone(&sends_loop)),
                });
                let mut run_task =
                    tokio::spawn(RUN_POSITIONS.scope(Arc::clone(&run_positions), run));
                let mut connecting = StopConnecting(Some(run_task.abort_handle()));

                loop {
                    select! {
                        _ = shutdown_rx.recv() => {
                            info!("Shutdown signal received for route '{}'.", shown_loop);
                            let _ = internal_shutdown_tx.send(()).await;
                            // It may have completed or failed before it saw the signal.
                            let pass = Pass::from(run_task.await, &stops_drain);
                            forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
                            outcome_guard.set(match pass {
                                Pass::Completed { .. } => RouteOutcome::Completed,
                                Pass::Failed { why, .. } => {
                                    set_health(&status_loop, Some(show(why)));
                                    RouteOutcome::Failed
                                }
                                Pass::Died { why, panicked: true } => {
                                    set_health(&status_loop, Some(format!("route task panicked: {why}")));
                                    RouteOutcome::Failed
                                }
                                Pass::Lost | Pass::Died { .. } => RouteOutcome::Stopped,
                            });
                            break 'reconnect;
                        }
                        // A pass that stays up this long has recovered. Connecting doesn't count.
                        _ = tokio::time::sleep(STABLE_RUN), if consecutive_failures > 0 && connecting.0.is_none() => {
                            consecutive_failures = 0;
                            set_health(&status_loop, None);
                        }
                        Ok(_) = iter_ready_rx.recv() => {
                            connecting.0 = None;
                            // Connected isn't healthy while every pass still fails: the stable
                            // timer above clears the last error.
                            if consecutive_failures == 0 {
                                set_health(&status_loop, None);
                            }
                            if !startup_notified {
                                let _ = ready_tx.send(()).await;
                                startup_notified = true;
                            }
                        }
                        res = &mut run_task => {
                            forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
                            // A drain that can't get past the same failure never reaches its
                            // empty batch; a continuous route reconnects indefinitely.
                            let delivered_anything = || sends_loop.delivered.load(Ordering::Relaxed);
                            match Pass::from(res, &stops_drain) {
                                Pass::Completed { end_of_stream: false } => {
                                    info!("Route '{}' completed gracefully. Shutting down.", shown_loop);
                                    outcome_guard.set(RouteOutcome::Completed);
                                    break 'reconnect;
                                }
                                Pass::Completed { end_of_stream: true } => {
                                    info!("Route '{}' completed: end of stream. Shutting down.", shown_loop);
                                    outcome_guard.set(RouteOutcome::Completed);
                                    break 'reconnect;
                                }
                                Pass::Lost if !single_attempt => break,
                                Pass::Lost => {
                                    outcome_guard.set(RouteOutcome::Failed);
                                    error!("Route '{}' lost its connection; a `load_mode` output does not reconnect, its load was rolled back.", shown_loop);
                                    break 'reconnect;
                                }
                                Pass::Failed { why, permanent } => {
                                    let why = show(why);
                                    set_health(&status_loop, Some(why.clone()));
                                    consecutive_failures += 1;
                                    let permanent = permanent || single_attempt;
                                    let delivered = delivered_anything();
                                    if !permanent && exit_on_empty && drain_gives_up(delivered, consecutive_failures) {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        if delivered {
                                            error!(
                                                "Route '{}' failed {} times in a row while draining; giving up. Last error: {}",
                                                shown_loop, consecutive_failures, why
                                            );
                                        } else {
                                            error!(
                                                "Route '{}' failed before it delivered anything; a drain does not wait for an endpoint to become available. Error: {}",
                                                shown_loop, why
                                            );
                                        }
                                        break 'reconnect;
                                    }
                                    if permanent {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        error!("Route '{}' failed with a permanent error: {}. Shutting down.", shown_loop, why);
                                        break 'reconnect;
                                    }
                                    warn!(
                                        "Route '{}' failed: {}. Reconnecting in {}ms...",
                                        shown_loop,
                                        why,
                                        reconnect_interval.as_millis()
                                    );
                                }
                                Pass::Died { why, .. } => {
                                    set_health(&status_loop, Some(format!("route task panicked: {why}")));
                                    consecutive_failures += 1;
                                    if single_attempt {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        error!("Route '{}' task panicked; a `load_mode` output does not reconnect, its load was rolled back. Error: {}", shown_loop, why);
                                        break 'reconnect;
                                    }
                                    if exit_on_empty && drain_gives_up(delivered_anything(), consecutive_failures) {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        error!(
                                            "Route '{}' panicked {} times in a row while draining; giving up. Last error: {}",
                                            shown_loop, consecutive_failures, why
                                        );
                                        break 'reconnect;
                                    }
                                    error!(
                                        "Route '{}' task panicked: {}. Reconnecting in {}ms...",
                                        shown_loop,
                                        why,
                                        reconnect_interval.as_millis()
                                    );
                                }
                            }
                            if !reconnect_interval.is_zero() {
                                select! {
                                    _ = tokio::time::sleep(reconnect_interval) => {}
                                    _ = shutdown_rx.recv() => {
                                        info!("Shutdown signal received for route '{}'.", shown_loop);
                                        outcome_guard.set(RouteOutcome::Stopped);
                                        break 'reconnect;
                                    }
                                }
                            }
                            break;
                        }
                    }
                }
            }
        });

        let started = tokio::time::timeout(startup_timeout, ready_rx.recv()).await;
        if let Ok(Ok(_)) = started {
            return Ok(RouteHandle {
                handle,
                shutdown_tx,
                status,
                outcome,
                sends: Some(sends),
            });
        }
        // The startup failure itself stays inside the reconnect loop, so
        // surface the cause it recorded rather than a bare timeout.
        // "connecting" is the initial marker, not a recorded failure.
        //
        // Read before aborting: the abort drops `OutcomeGuard`, which replaces
        // the recorded cause with its panicked-or-aborted fallback as soon as
        // the task is polled. Under load that lands first and the real reason
        // — an unusable filter expression, say — is lost.
        let cause = recover_read_lock(&status, "route_handle_status")
            .error
            .clone()
            .filter(|e| e != "connecting")
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        handle.abort();
        Err(match started {
            // Every `ready_tx` was dropped: the route task ended without ever
            // signalling ready. That returns immediately, so calling it a timeout
            // sends the reader after a stall that never happened.
            Ok(Err(_)) => {
                let terminal = *recover_read_lock(&outcome, "route_handle_outcome");
                anyhow::anyhow!(
                    "Route '{}' failed to start: ended before it signalled ready (outcome: {}){}",
                    shown,
                    terminal.map_or("unknown", |o| match o {
                        RouteOutcome::Completed => "completed",
                        RouteOutcome::Stopped => "stopped",
                        RouteOutcome::Failed => "failed",
                    }),
                    cause
                )
            }
            _ => anyhow::anyhow!(
                "Route '{}' failed to start: did not become ready within {}ms{}",
                shown,
                startup_timeout.as_millis(),
                if cause.is_empty() {
                    ": an endpoint was still connecting and had reported no error"
                } else {
                    cause.as_str()
                }
            ),
        })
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
