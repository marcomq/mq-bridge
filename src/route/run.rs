//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The run loops: start, reconnect, sequential and concurrent execution.

use super::*;
use crate::traits::PackSupport;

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
        let handle = tokio::spawn(async move {
            // The startup `ready` channel is consumed once by `run()`; only the first
            // (re)connect needs to notify it.
            let mut startup_notified = false;
            // Reconnects since the route last ran stably. Drives both the drain-mode
            // bound below and the health cell: a route that reconnects on a loop is
            // flapping, and reporting it `healthy` the moment it connects again hides
            // exactly the failure an operator is looking for.
            let mut consecutive_failures = 0usize;
            let run_positions = RunPositions::default();
            'reconnect: loop {
                // Create a new, per-iteration internal shutdown channel.
                // This avoids a race where both this loop and the inner task
                // try to consume the same external shutdown signal.
                let (internal_shutdown_tx, internal_shutdown_rx) = bounded(1);
                // Per-iteration ready channel so we can observe every (re)connection,
                // not just the first startup, and update the shared health cell.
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

                // Inner loop: process ready + result events for this connection attempt.
                loop {
                    select! {
                        _ = shutdown_rx.recv() => {
                            info!("Shutdown signal received for route '{}'.", shown_loop);
                            // Notify the inner task to shut down.
                            let _ = internal_shutdown_tx.send(()).await;
                            // Wait for the inner task to finish gracefully; it may have
                            // completed or failed before it saw the signal.
                            let finished = run_task.await;
                            forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
                            outcome_guard.set(match finished {
                                Ok(Ok(false)) => RouteOutcome::Completed,
                                Ok(Err(e)) if !e.downcast_ref::<ConsumerError>().is_some_and(|ce| matches!(ce, ConsumerError::EndOfStream)) => {
                                    let mut s = recover_write_lock(&status_loop, "route_handle_status");
                                    s.healthy = false;
                                    s.error = Some(show(e.to_string()));
                                    RouteOutcome::Failed
                                }
                                Ok(Err(_)) => RouteOutcome::Completed,
                                Err(e) if e.is_panic() => RouteOutcome::Failed,
                                _ => RouteOutcome::Stopped,
                            });
                            break 'reconnect;
                        }
                        // A pass that stays up this long has recovered: clear the flap
                        // state and the stale error. Disabled while healthy, so a route
                        // that never fails never arms the timer. Connecting doesn't count.
                        _ = tokio::time::sleep(STABLE_RUN), if consecutive_failures > 0 && connecting.0.is_none() => {
                            consecutive_failures = 0;
                            let mut s = recover_write_lock(&status_loop, "route_handle_status");
                            s.healthy = true;
                            s.error = None;
                        }
                        Ok(_) = iter_ready_rx.recv() => {
                            connecting.0 = None;
                            // The route (re)connected and is ready to process messages.
                            // Connected is not the same as healthy while it is still
                            // failing on every pass: keep the last error visible until the
                            // pass above proves it stayed up.
                            {
                                let mut s = recover_write_lock(&status_loop, "route_handle_status");
                                if consecutive_failures == 0 {
                                    s.healthy = true;
                                    s.error = None;
                                }
                            }
                            // Forward to the startup `ready` channel so `run()` can return.
                            if !startup_notified {
                                let _ = ready_tx.send(()).await;
                                startup_notified = true;
                            }
                            // Keep waiting for the run result / shutdown.
                        }
                        res = &mut run_task => {
                            forward_buffered_ready(&mut startup_notified, &iter_ready_rx, &ready_tx).await;
                            match res {
                                Ok(Ok(should_continue)) if !should_continue => {
                                    info!("Route '{}' completed gracefully. Shutting down.", shown_loop);
                                    outcome_guard.set(RouteOutcome::Completed);
                                    break 'reconnect;
                                }
                                Ok(Err(e)) => {
                                    // An exhausted source is a clean terminal, not a failure:
                                    // it ends the route the same way `exit_on_empty` does.
                                    let is_end_of_stream = e.downcast_ref::<ConsumerError>().is_some_and(|ce| matches!(ce, ConsumerError::EndOfStream));
                                    let is_permanent = single_attempt
                                        || e.downcast_ref::<ProcessingError>().is_some_and(|pe| matches!(pe, ProcessingError::NonRetryable(_)))
                                        || e.downcast_ref::<ConsumerError>().is_some_and(|ce| matches!(ce, ConsumerError::Permanent(_)))
                                        || e.is::<crate::errors::InvalidConfig>()
                                        || (exit_on_empty && is_authentication_failure(&e))
                                        || is_end_of_stream;

                                    // EndOfStream is a clean terminal, not a failure, so
                                    // it must not mark the route unhealthy.
                                    if !is_end_of_stream {
                                        let mut s = recover_write_lock(&status_loop, "route_handle_status");
                                        s.healthy = false;
                                        s.error = Some(show(e.to_string()));
                                        consecutive_failures += 1;
                                    }

                                    // A drain job is finite: if it cannot get past the same
                                    // failure it will never reach the empty batch it is
                                    // waiting for, so bound it instead of retrying forever.
                                    // A continuous route is meant to reconnect indefinitely.
                                    let delivered_anything = sends_loop.delivered.load(Ordering::Relaxed);
                                    if !is_permanent
                                        && exit_on_empty
                                        && drain_gives_up(delivered_anything, consecutive_failures)
                                    {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        if delivered_anything {
                                            error!(
                                                "Route '{}' failed {} times in a row while draining; giving up. Last error: {}",
                                                shown_loop, consecutive_failures, show(e.to_string())
                                            );
                                        } else {
                                            error!(
                                                "Route '{}' failed before it delivered anything; a drain does not wait for an endpoint to become available. Error: {}",
                                                shown_loop, show(e.to_string())
                                            );
                                        }
                                        break 'reconnect;
                                    }

                                    if is_permanent {
                                        if is_end_of_stream {
                                            outcome_guard.set(RouteOutcome::Completed);
                                            info!("Route '{}' completed: end of stream. Shutting down.", shown_loop);
                                        } else {
                                            outcome_guard.set(RouteOutcome::Failed);
                                            error!("Route '{}' failed with a permanent error: {}. Shutting down.", shown_loop, show(e.to_string()));
                                        }
                                        break 'reconnect;
                                    }

                                    warn!(
                                        "Route '{}' failed: {}. Reconnecting in {}ms...",
                                        shown_loop,
                                        show(e.to_string()),
                                        reconnect_interval.as_millis()
                                    );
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
                                    break; // -> next reconnect iteration
                                }
                                Err(e) => {
                                    {
                                        let mut s = recover_write_lock(&status_loop, "route_handle_status");
                                        s.healthy = false;
                                        s.error = Some(format!("route task panicked: {}", e));
                                        consecutive_failures += 1;
                                    }
                                    // Same bound as the error arm: a drain whose task keeps
                                    // panicking will never reach its empty batch.
                                    if single_attempt
                                        || exit_on_empty
                                            && drain_gives_up(
                                                sends_loop.delivered.load(Ordering::Relaxed),
                                                consecutive_failures,
                                            )
                                    {
                                        outcome_guard.set(RouteOutcome::Failed);
                                        error!(
                                            "Route '{}' panicked {} times in a row while draining; giving up. Last error: {}",
                                            shown_loop, consecutive_failures, e
                                        );
                                        break 'reconnect;
                                    }
                                    error!(
                                        "Route '{}' task panicked: {}. Reconnecting in {}ms...",
                                        shown_loop,
                                        e,
                                        reconnect_interval.as_millis()
                                    );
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
                                    break; // -> next reconnect iteration
                                }
                                _ if single_attempt => {
                                    outcome_guard.set(RouteOutcome::Failed);
                                    error!("Route '{}' lost its connection; a `load_mode` output does not reconnect, its load was rolled back.", shown_loop);
                                    break 'reconnect;
                                }
                                _ => break, // The route should reconnect and continue running.
                            }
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

/// How a run is stopped, and where it reports to.
pub(super) struct RunSignals {
    pub(super) shutdown_rx: async_channel::Receiver<()>,
    pub(super) ready_tx: Option<Sender<()>>,
    /// `None` for a caller that drives a route directly, without a [`RouteHandle`]. With one, a
    /// permanent sink rejection stays visible after the route completes.
    pub(super) drops: Option<Arc<RwLock<DropReport>>>,
    pub(super) sends: Option<Arc<PendingSends>>,
}

/// What a run needs besides its options, so the loops don't read the configuration.
pub(super) struct RouteParts {
    pub(super) publisher: Arc<dyn MessagePublisher>,
    pub(super) consumer: Box<dyn MessageConsumer>,
    pub(super) policy: OutputPolicy,
}

impl RouteParts {
    /// Runs the connect hooks, then the loop that fits `concurrency`.
    pub(super) async fn run(
        mut self,
        name: &str,
        options: &RouteOptions,
        signals: RunSignals,
    ) -> anyhow::Result<bool> {
        self.consumer.set_exit_on_empty(options.exit_on_empty);
        let publisher = &self.publisher;
        // The answer the source got; an `Accept` to any format it asked for stays.
        let answer = std::cell::RefCell::new(None);
        self.consumer.offer_packed(&|format| {
            let support = publisher.accepts_packed(format);
            let mut answer = answer.borrow_mut();
            if !answer.as_ref().is_some_and(PackSupport::is_accept) {
                *answer = Some(support.clone());
            }
            support
        });
        // Only a source that wanted to pack asked; a decline it can fix is worth an info line.
        match answer.into_inner() {
            Some(PackSupport::Disabled(why)) => {
                tracing::info!(route = %name, "Route reads one message per record: {why}")
            }
            Some(PackSupport::Unsupported(why)) => {
                tracing::debug!(route = %name, "Route reads one message per record: {why}")
            }
            _ => {}
        }
        let (publisher, consumer) = (&self.publisher, self.consumer.as_ref());
        if let Err(err) = run_publisher_connect_hook(name, publisher).await {
            run_publisher_disconnect_hook(name, publisher, DisconnectOutcome::Failed).await;
            return Err(err);
        }
        if let Err(err) = run_consumer_connect_hook(name, consumer).await {
            run_consumer_disconnect_hook(name, consumer).await;
            run_publisher_disconnect_hook(name, publisher, DisconnectOutcome::Failed).await;
            return Err(err);
        }
        if options.concurrency == 1 {
            self.run_sequentially(name, options, signals).await
        } else {
            self.run_concurrently(name, options, signals).await
        }
    }

    /// A simplified, sequential runner for when concurrency is 1.
    async fn run_sequentially(
        self,
        name: &str,
        options: &RouteOptions,
        signals: RunSignals,
    ) -> anyhow::Result<bool> {
        let (publisher, mut consumer, policy) = (self.publisher, self.consumer, self.policy);
        let (err_tx, err_rx) = bounded(1);
        let commit_tasks = JoinSet::new();

        // Ordered consumers (cumulative-ack) commit through the serial sequencer;
        // individual-ack consumers commit concurrently under a semaphore.
        let commit_router = CommitRouter::new(
            consumer.commit_requires_order(),
            options.commit_concurrency_limit,
            // The batch being sent and the one read ahead.
            2,
        );
        let commit_semaphore = commit_router.dispatch_semaphore();
        let read_semaphore = commit_router.read_semaphore();
        let mut read_permit = None;
        let mut seq_counter = 0u64;
        let flush_gate = commit_router.flush_gate(&publisher, &err_tx);

        if let Some(tx) = signals.ready_tx {
            let _ = tx.send(()).await;
        }
        let send_context = Arc::new(SendContext {
            publisher: Arc::clone(&publisher),
            policy,
            err_tx: err_tx.clone(),
            commit_semaphore: commit_semaphore.clone(),
            drops: signals.drops,
            sends: signals.sends,
            nacked_in_a_row: Default::default(),
        });
        // One batch is sent in its own task while the next is read. Sends never overlap, so
        // they stay in source order, and a started send is never cancelled.
        let mut sending: Option<JoinHandle<SendTaskOutput>> = None;
        let mut send_parts = Some((
            commit_tasks,
            BatchScratch::with_capacity(options.batch_size),
        ));
        let mut prefetched: Option<(Vec<crate::CanonicalMessage>, BatchCommitFunc)> = None;
        // Set once reading stops; returned when the last send has finished.
        let mut ending: Option<anyhow::Result<bool>> = None;
        let mut idle = false;
        // Messages processed since the last cooperative yield (see YIELD_EVERY_MSGS).
        let mut since_yield = 0usize;
        let mut reaped: Reaped = None;
        let mut run_result = loop {
            if let Some(joined) = reaped.take() {
                match joined {
                    Ok((result, tasks, scratch)) => {
                        send_parts = Some((tasks, scratch));
                        if let Err(err) = result {
                            if !matches!(ending, Some(Err(_))) {
                                ending = Some(Err(err));
                            }
                        }
                    }
                    Err(join_error) => {
                        // Its batch is never committed; ordered commits behind it must not wait.
                        commit_router.abandon();
                        ending = Some(Err(anyhow::anyhow!(
                            "The send task failed; its batch was never committed: {join_error}"
                        )));
                    }
                }
                // Cooperatively yield, amortized over messages processed so a
                // hot loop can't starve other tasks (see YIELD_EVERY_MSGS).
                if since_yield >= YIELD_EVERY_MSGS {
                    since_yield = 0;
                    tokio::task::yield_now().await;
                }
            }
            if sending.is_none() {
                if let Some((messages, commit)) = prefetched.take() {
                    if matches!(ending, Some(Err(_))) {
                        // As in the concurrent runner: a batch read but not sent goes back.
                        let _ = commit(vec![MessageDisposition::Nack; messages.len()]).await;
                    } else if let Some((tasks, scratch)) = send_parts.take() {
                        since_yield += messages.len();
                        sending = Some(spawn_send(&send_context, messages, commit, tasks, scratch));
                    }
                }
                if sending.is_none() {
                    if let Some(result) = ending.take() {
                        break result;
                    }
                }
            }
            let want_receive = prefetched.is_none() && !idle && ending.is_none();
            select! {
                Ok(err) = err_rx.recv(), if ending.is_none() => ending = Some(Err(err)),

                _ = signals.shutdown_rx.recv(), if ending.is_none() => {
                    info!("Shutdown signal received in sequential runner for route '{}'.", route_display_name(name));
                    ending = Some(Ok(true)); // Stopped by shutdown signal
                }

                _ = pause_after_empty_batch(options.empty_batch_delay_ms), if idle && ending.is_none() => {
                    idle = false;
                }

                step = next_step(
                    want_receive.then(|| receive_with_permit(
                        consumer.as_mut(),
                        options.batch_size,
                        read_semaphore.as_ref(),
                        &mut read_permit,
                        flush_gate.as_ref(),
                    )),
                    &mut sending,
                    &mut reaped,
                ), if want_receive || sending.is_some() => {
                    match step {
                        Some(Ok(batch)) if batch.messages.is_empty() => {
                            if options.exit_on_empty {
                                info!("Consumer for route '{}' drained (empty batch, exit_on_empty). Shutting down.", route_display_name(name));
                                ending = Some(Ok(false)); // Graceful drain-then-exit
                            } else {
                                if let Some(gate) = &flush_gate {
                                    gate.nudge();
                                }
                                idle = true;
                            }
                        }
                        Some(Ok(batch)) => {
                            debug!("Received a batch of {} messages sequentially", batch.messages.len());
                            let mut commit = commit_router.wrap(batch.commit, seq_counter, read_permit.take());
                            seq_counter += 1;
                            if let Some(gate) = &flush_gate {
                                commit = gate.hold(commit);
                            }
                            prefetched = Some((batch.messages, commit));
                        }
                        Some(Err(ConsumerError::EndOfStream)) => {
                            info!("Consumer for route '{}' reached end of stream. Shutting down.", route_display_name(name));
                            ending = Some(Ok(false)); // Graceful exit
                        }
                        Some(Err(ConsumerError::Connection(e))) => {
                            // Propagate error to trigger reconnect by the outer loop
                            ending = Some(Err(e));
                        }
                        Some(Err(ConsumerError::Gap { requested, base })) => {
                            // Propagate gap error to trigger reconnect by the outer loop
                            ending = Some(Err(anyhow::anyhow!("Consumer gap: requested offset {requested} but earliest available is {base}")));
                        }
                        Some(Err(ConsumerError::Permanent(e))) => {
                            // Non-retryable: shut the route down instead of reconnecting
                            // and re-reading the same poison message forever.
                            ending = Some(Err(ConsumerError::Permanent(e).into()));
                        }
                        // Only a send finished; it waits in `reaped`.
                        None => {}
                    }
                }
            }
        };
        // A failed send task took its commit tasks with it.
        let (mut commit_tasks, _) =
            send_parts.unwrap_or_else(|| (JoinSet::new(), BatchScratch::with_capacity(0)));

        // A clean end flushes and commits what is held; a failed one commits nothing more.
        if let Some(gate) = &flush_gate {
            if run_result.is_ok() {
                gate.close();
            } else {
                gate.abandon();
            }
        }
        // Drain errors while waiting for tasks to finish to prevent deadlocks and lost errors
        loop {
            select! {
                biased;
                res = err_rx.recv() => {
                    if let Ok(err) = res {
                        error!("Error reported during shutdown: {}", err);
                        if matches!(&run_result, Ok(false)) {
                            run_result = Err(err);
                        }
                    }
                }
                res = commit_tasks.join_next() => {
                    match res {
                        Some(res) => report_join_result(res, "Commit task"),
                        None => break,
                    }
                }
            }
        }
        drop(err_rx);
        if let Some(gate) = flush_gate {
            gate.shutdown().await;
        }
        commit_router.shutdown().await;
        run_consumer_disconnect_hook(name, consumer.as_ref()).await;
        policy.close_publisher(name, &publisher, run_result).await
    }

    /// The main concurrent runner for when concurrency > 1.
    async fn run_concurrently(
        self,
        name: &str,
        options: &RouteOptions,
        signals: RunSignals,
    ) -> anyhow::Result<bool> {
        let (publisher, mut consumer, policy) = (self.publisher, self.consumer, self.policy);
        if let Some(tx) = signals.ready_tx {
            let _ = tx.send(()).await;
        }
        let (err_tx, err_rx) = bounded(1); // For critical, route-stopping errors

        // --- Publish Dispatch ---
        // Workers send concurrently, so batches can reach the sink out of source order. An
        // ordered sink (`requires_ordered_publish()`) gets a per-batch [`OrderTicket`] that
        // sequences the whole output chain; a `parallel` marker on the output takes over that
        // wait, so the entries above it overlap.
        let ordered_publish = publisher.requires_ordered_publish();
        if ordered_publish {
            debug!(
                "Route '{}' publishes to an order-sensitive sink: sends are sequenced.",
                name
            );
        } else if policy.has_parallel_marker {
            warn!(
                "Route '{name}' has `parallel` on its output, but its sink accepts batches in any \
                 order, so the marker has no effect; `concurrency` already overlaps the sends."
            );
        }
        // channel capacity is measured in batches, not messages
        let work_capacity = options.concurrency;
        let (work_tx, work_rx) = bounded::<(
            Vec<crate::CanonicalMessage>,
            BatchCommitFunc,
            Option<OrderTicket>,
        )>(work_capacity);
        // --- Commit Dispatch ---
        // Cumulative-ack brokers (Kafka/AMQP) must commit in order, so their commits
        // are funnelled through a single sequencer to prevent data loss. Individual-ack
        // brokers commit concurrently (bounded by commit_concurrency_limit) so the
        // per-batch ack round trip no longer caps throughput.
        let commit_router = CommitRouter::new(
            consumer.commit_requires_order(),
            options.commit_concurrency_limit,
            // One batch per worker, a full work queue, and the one being enqueued.
            options.concurrency + work_capacity + 1,
        );
        // Shared across workers so the limit bounds total commits in flight, not per-worker.
        let commit_semaphore = commit_router.dispatch_semaphore();
        let read_semaphore = commit_router.read_semaphore();
        let mut read_permit = None;
        let flush_gate = commit_router.flush_gate(&publisher, &err_tx);

        // --- Worker Pool ---
        let order_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut join_set = JoinSet::new();
        let send_context = Arc::new(SendContext {
            publisher: Arc::clone(&publisher),
            policy,
            err_tx: err_tx.clone(),
            commit_semaphore: commit_semaphore.clone(),
            drops: signals.drops,
            sends: signals.sends,
            nacked_in_a_row: Default::default(),
        });
        for i in 0..options.concurrency {
            let work_rx_clone = work_rx.clone();
            let context = Arc::clone(&send_context);
            let mut commit_tasks = JoinSet::new();
            let batch_size = options.batch_size;
            let order_failed = Arc::clone(&order_failed);
            join_set.spawn(async move {
                debug!("Starting worker {}", i);
                let mut batch_scratch = BatchScratch::with_capacity(batch_size);
                let mut since_yield = 0usize;
                // A worker only leaves this loop when the route is going down, so closing the
                // channel on the way out (panic included) unblocks a producer waiting on a full one.
                let work = CloseOnDrop(work_rx_clone);
                while let Ok((messages, commit_func, mut ticket)) = work.0.recv().await {
                    let batch_len = messages.len();
                    if let Err(err) = send_batch_and_commit(
                        &context,
                        messages,
                        commit_func,
                        &mut commit_tasks,
                        &mut batch_scratch,
                        i,
                        &mut ticket,
                    )
                    .await
                    {
                        // Before the ticket is dropped, which lets the next batch in.
                        order_failed.store(true, Ordering::Relaxed);
                        error!("Worker failed to process message batch: {}", err);
                        report_route_error(
                            &context.err_tx,
                            err,
                            "Could not send error to main task",
                        );
                        break;
                    }
                    // Amortized cooperative yield (see YIELD_EVERY_MSGS).
                    since_yield += batch_len;
                    if since_yield >= YIELD_EVERY_MSGS {
                        since_yield = 0;
                        tokio::task::yield_now().await;
                    }
                }
                drop(work);
                // Wait for all in-flight commits to complete
                while let Some(res) = commit_tasks.join_next().await {
                    report_join_result(res, "Commit task");
                }
            });
        }

        let mut seq_counter = 0u64;
        // Tail of the publish-ordering chain: what the *next* batch waits on. `None`
        // while the sink tolerates unordered sends.
        let mut prev_publish: Option<tokio::sync::oneshot::Receiver<()>> = None;
        // Messages enqueued to workers since the last cooperative yield (see YIELD_EVERY_MSGS).
        let mut since_yield = 0usize;
        // Holds an error that caused the loop to break, to be returned after graceful shutdown.
        let mut loop_error: Option<anyhow::Error> = None;
        // Set when the loop breaks on a graceful terminal -- an empty batch under
        // exit_on_empty, or a source reporting end of stream -- so we report a
        // completion rather than a shutdown-driven exit.
        let mut drained = false;
        // The batch that could not be enqueued because the workers were already gone.
        let mut leftover = None;
        // A panicked worker never commits its batch, which leaves a gap in the commit sequence.
        let mut worker_panicked = false;
        loop {
            select! {
                biased; // Prioritize checking for errors

                Ok(err) = err_rx.recv() => {
                    error!("A worker reported a critical error. Shutting down route.");
                    loop_error = Some(err);
                    break;
                }

                Some(res) = join_set.join_next() => {
                    match res {
                        Ok(_) => {
                            error!("A worker task finished unexpectedly. Shutting down route.");
                            loop_error = Some(anyhow::anyhow!("Worker task finished unexpectedly"));
                        }
                        Err(e) => {
                            worker_panicked |= e.is_panic();
                            error!("A worker task panicked: {}. Shutting down route.", e);
                            loop_error = Some(e.into());
                        }
                    }
                    break;
                }

                _ = signals.shutdown_rx.recv() => {
                    info!("Shutdown signal received in concurrent runner for route '{}'.", route_display_name(name));
                    break;
                }

                res = receive_with_permit(
                    consumer.as_mut(),
                    options.batch_size,
                    read_semaphore.as_ref(),
                    &mut read_permit,
                    flush_gate.as_ref(),
                ) => {
                    let (messages, commit) = match res {
                        Ok(batch) => {
                            if batch.messages.is_empty() {
                                if options.exit_on_empty {
                                    info!("Consumer for route '{}' drained (empty batch, exit_on_empty). Shutting down.", route_display_name(name));
                                    drained = true;
                                    break; // Graceful drain-then-exit
                                }
                                if let Some(gate) = &flush_gate {
                                    gate.nudge();
                                }
                                pause_after_empty_batch(options.empty_batch_delay_ms).await;
                                continue; // No messages, loop to select! again
                            }
                            (batch.messages, batch.commit)
                        }
                        Err(ConsumerError::EndOfStream) => {
                            info!("Consumer for route '{}' reached end of stream. Shutting down.", route_display_name(name));
                            // Without this the tail below reads "no shutdown was
                            // requested" as "reconnect", and the outer loop reruns
                            // the whole source again, forever.
                            drained = true;
                            break; // Graceful exit
                        }
                        Err(ConsumerError::Connection(e)) => {
                            // Propagate error to trigger reconnect by the outer loop
                            loop_error = Some(e);
                            break;
                        }
                        Err(ConsumerError::Gap { requested, base }) => {
                            // Propagate gap error to trigger reconnect by the outer loop
                            loop_error = Some(ConsumerError::Gap { requested, base }.into());
                            break;
                        }
                        Err(ConsumerError::Permanent(e)) => {
                            // Non-retryable: shut the route down instead of reconnecting
                            // and re-reading the same poison message forever.
                            loop_error = Some(ConsumerError::Permanent(e).into());
                            break;
                        }
                    };
                    debug!("Received a batch of {} messages concurrently", messages.len());

                    // Wrap the commit function to route it through the sequencer.
                    // Only advance the sequence counter after we've successfully enqueued
                    // the work item to avoid creating sequence gaps if the work channel
                    // is closed while producing batches.
                    let seq = seq_counter;
                    let batch_len = messages.len();
                    let mut wrapped_commit = commit_router.wrap(commit, seq, read_permit.take());
                    if let Some(gate) = &flush_gate {
                        wrapped_commit = gate.hold(wrapped_commit);
                    }
                    let ticket = ordered_publish.then(|| {
                        let (release, next_prev) = tokio::sync::oneshot::channel();
                        let ticket = OrderTicket {
                            prev: prev_publish.take(),
                            _release: release,
                            failed: Arc::clone(&order_failed),
                        };
                        prev_publish = Some(next_prev);
                        ticket
                    });

                    match work_tx.send((messages, wrapped_commit, ticket)).await {
                        Ok(()) => {
                            seq_counter += 1;
                        }
                        Err(e) => {
                            warn!("Work channel closed, cannot process more messages concurrently. Shutting down.");
                            // Keep the batch: it is nacked below, after the batches queued
                            // ahead of it, so the commit sequence stays in order.
                            leftover = Some(e.into_inner());
                            break;
                        }
                    }

                    // Amortized cooperative yield (see YIELD_EVERY_MSGS).
                    since_yield += batch_len;
                    if since_yield >= YIELD_EVERY_MSGS {
                        since_yield = 0;
                        tokio::task::yield_now().await;
                    }
                }
            }
        }

        // --- Graceful Shutdown ---
        // Close the work channel so workers drain their current messages and exit the loop.
        // This applies on both normal shutdown AND error paths, ensuring in-flight commits
        // are not aborted mid-sequence.
        drop(work_tx);
        // A clean end flushes and commits what is held; a failed one commits nothing more.
        if let Some(gate) = &flush_gate {
            if loop_error.is_some() || worker_panicked {
                gate.abandon();
            } else {
                gate.close();
            }
        }
        // A panicked worker never commits its batch. Ordered commits behind that gap would
        // wait on it forever, so they are failed at once and stay uncommitted for redelivery.
        if worker_panicked {
            commit_router.abandon();
        }
        // Wait for all worker tasks to complete.
        while let Some(res) = join_set.join_next().await {
            if matches!(&res, Err(e) if e.is_panic()) {
                worker_panicked = true;
                commit_router.abandon();
                if let Some(gate) = &flush_gate {
                    gate.abandon();
                }
            }
            report_join_result(res, "Worker task");
        }
        // Batches no worker picked up are nacked for redelivery. After a panic an ordered
        // nack fails on the abandoned sequencer, which leaves the batch uncommitted.
        let unprocessed = std::iter::from_fn(|| work_rx.try_recv().ok()).chain(leftover);
        for (messages, commit, _) in unprocessed {
            let _ = commit(vec![MessageDisposition::Nack; messages.len()]).await;
        }

        if let Some(gate) = flush_gate {
            gate.shutdown().await;
        }
        // Close sequencer (if any) now that all in-flight commits have drained.
        commit_router.shutdown().await;
        run_consumer_disconnect_hook(name, consumer.as_ref()).await;
        // Decided once so the outcome the publisher is told cannot drift from what the
        // route returns. A drain-then-exit is a graceful completion, not a shutdown-driven
        // exit; what is left after it is a shutdown signal (channel empty means it was
        // closed/consumed) or a dropped connection the outer loop should reconnect.
        let result = if let Some(err) = loop_error {
            Err(err)
        } else if worker_panicked {
            Err(anyhow::anyhow!(
                "A worker task panicked; its batch was never committed"
            ))
        } else if let Ok(err) = err_rx.try_recv() {
            Err(err)
        } else if drained {
            Ok(false)
        } else {
            Ok(signals.shutdown_rx.is_empty())
        };
        policy.close_publisher(name, &publisher, result).await
    }
}

impl OutputPolicy {
    /// Runs the publisher's disconnect hook. For a `load_mode` output that hook commits the
    /// load, so its failure turns a completed run into a failed one.
    async fn close_publisher(
        &self,
        name: &str,
        publisher: &Arc<dyn MessagePublisher>,
        result: anyhow::Result<bool>,
    ) -> anyhow::Result<bool> {
        let closed =
            publisher_disconnect_result(name, publisher, disconnect_outcome(&result)).await;
        match (result, closed) {
            (Ok(false), Err(err)) if self.commits_on_close => Err(anyhow::anyhow!(
                "Route '{name}' drained, but its `load_mode` load was not committed: {err:#}"
            )),
            (result, _) => result,
        }
    }
}
