//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Builds a run's parts from the route's configuration, then hands them to the loops in `run.rs`.

use super::*;

impl Route {
    /// Creates a new Publisher configured for this route's output.
    /// This is useful if you want to send messages to the same destination as this route.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use mq_bridge::{Route, models::Endpoint};
    ///
    /// let route = Route::new(Endpoint::new_memory("in", 10), Endpoint::new_memory("out", 10));
    /// let publisher = route.create_publisher().await;
    /// assert!(publisher.is_ok());
    /// # });
    /// ```
    pub async fn create_publisher(&self) -> anyhow::Result<crate::Publisher> {
        crate::Publisher::new(self.output.clone()).await
    }

    /// Creates a consumer connected to the route's output.
    /// This is primarily useful for integration tests to verify messages reaching the destination.
    pub async fn connect_to_output(
        &self,
        name: &str,
    ) -> anyhow::Result<Box<dyn crate::traits::MessageConsumer>> {
        create_consumer_from_route(name, &self.output).await
    }
}

impl Route {
    /// Runs the message processing route with concurrency, error handling, and graceful shutdown.
    ///
    /// This function spawns the necessary background tasks to process messages. It waits asynchronously
    /// until the route is successfully initialized (i.e., connections are established) or until
    /// a timeout occurs.
    /// The name_str parameter is just used for logging and tracing.
    ///
    /// It returns a `JoinHandle` for the main route task and a `Sender` channel
    /// that can be used to signal a graceful shutdown. The result is typically converted into a
    /// [`RouteHandle`] for easier management.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use mq_bridge::{Route, route::RouteHandle, models::Endpoint};
    /// # async fn example() -> anyhow::Result<()> {
    /// let route = Route::new(Endpoint::new_memory("in", 10), Endpoint::new_memory("out", 10));
    ///
    /// // Start the route (blocks until initialized) and convert to RouteHandle
    /// let handle: RouteHandle = route.run("my_route").await?.into();
    ///
    /// // Stop the route later
    /// handle.stop().await;
    /// handle.join().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn run(&self, name_str: &str) -> anyhow::Result<RouteHandle> {
        self.run_with_resume_policy(name_str, false).await
    }

    /// Runs the route without optional cursor/checkpoint resume state.
    ///
    /// This is intended for deliberate full copies. It suppresses resume setup,
    /// warnings, and errors for cursor-based sources without changing native
    /// broker offsets or other consumption semantics.
    pub async fn run_without_resume(&self, name_str: &str) -> anyhow::Result<RouteHandle> {
        self.run_with_resume_policy(name_str, true).await
    }

    pub(super) async fn run_with_resume_policy(
        &self,
        name_str: &str,
        no_resume: bool,
    ) -> anyhow::Result<RouteHandle> {
        let shown = route_display_name(name_str);
        // The checks take the key; only their text shows the display name.
        let warnings = self
            .check_with_resume(name_str, None, no_resume)
            .map_err(|e| show_route_error(e, name_str, &shown))?;
        for warning in warnings {
            let warning = show_route_name(warning, name_str, &shown);
            tracing::warn!(route = %shown, "Configuration warning: {}", warning);
        }
        let relaxed_output = relax_object_naming(
            name_str,
            self.source_has_position(),
            &self.input,
            &self.output,
        )
        .map_err(|e| show_route_error(e, name_str, &shown))?
        .map(|(output, _)| output);
        let inferred_output = relaxed_output.as_ref().unwrap_or(&self.output);
        match self.inferred_delivery(inferred_output) {
            (delivery, Some(mechanism)) => tracing::info!(
                route = %shown,
                delivery = %delivery,
                mechanism,
                "Inferred delivery guarantee from idempotent sink configuration"
            ),
            (delivery, None) => tracing::info!(
                route = %shown,
                delivery = %delivery,
                "Inferred delivery guarantee"
            ),
        }
        // A reconnect would open a fresh transaction while the source resumes past the rolled-back rows.
        let single_attempt = self.output_load_mode().is_some();
        // Use `Arc` so route/name clones are cheap (pointer copy) in the reconnect loop.
        let (route, name) = (Arc::new(self.clone()), Arc::new(name_str.to_string()));
        let attempt = move |signals| {
            let (route, name) = (Arc::clone(&route), Arc::clone(&name));
            async move { route.run_attempt(&name, signals, no_resume).await }
        };
        let is_auth_failure = crate::endpoints::backends::is_authentication_failure;
        (self.options)
            .run_with_reconnects(name_str, single_attempt, is_auth_failure, attempt)
            .await
    }

    /// The core logic of running the route, designed to be called within a reconnect loop.
    pub async fn run_until_err(
        &self,
        name: &str,
        shutdown_rx: Option<async_channel::Receiver<()>>,
        ready_tx: Option<Sender<()>>,
    ) -> anyhow::Result<bool> {
        self.check_load_mode(name, false)?;
        let (_internal_shutdown_tx, internal_shutdown_rx) = bounded(1);
        let signals = RunSignals {
            shutdown_rx: shutdown_rx.unwrap_or(internal_shutdown_rx),
            ready_tx,
            drops: None,
            sends: None,
        };
        self.run_attempt(name, signals, false).await
    }

    /// Connects and runs the route once, on the fast path if there is one.
    async fn run_attempt(
        &self,
        name: &str,
        signals: RunSignals,
        no_resume: bool,
    ) -> anyhow::Result<bool> {
        crate::endpoints::check_distinct_files(name, &self.input, &self.output)?;
        if let Some(result) = crate::endpoints::try_run_fast_path_route(
            self,
            name,
            signals.shutdown_rx.clone(),
            signals.ready_tx.clone(),
        )
        .await
        {
            return result;
        }
        let parts = self.connect(name, no_resume).await?;
        parts.run(name, &self.options, signals).await
    }

    /// Settles this run's output, then creates the publisher and consumer.
    async fn connect(&self, name: &str, no_resume: bool) -> anyhow::Result<RouteParts> {
        let source_has_position = self.source_has_position();
        let relaxed_output;
        let output =
            match relax_object_naming(name, source_has_position, &self.input, &self.output)? {
                Some((endpoint, reason)) => {
                    warn!(route = name, "{reason}");
                    relaxed_output = endpoint;
                    &relaxed_output
                }
                None => &self.output,
            };
        let synced_output;
        let output = match sync_file_sinks_behind_saved_position(
            name,
            &self.input,
            output,
            source_has_position,
            no_resume,
        ) {
            Some(endpoint) => {
                synced_output = endpoint;
                &synced_output
            }
            None => output,
        };
        let unsynced_output;
        let output = match relax_object_store_fsync(
            name,
            &self.input,
            output,
            source_has_position,
            no_resume,
        ) {
            Some(endpoint) => {
                unsynced_output = endpoint;
                &unsynced_output
            }
            None => output,
        };
        let source_metadata_required =
            output_requires_source_metadata(name, output, source_has_position)?;
        check_source_position_available(name, &self.input, source_metadata_required)?;
        let source_metadata_required = source_metadata_required
            || (source_has_position && output_keys_on_source_position(name, output)?);
        // A write-time name is minted inside the worker pool, so it is arrival order here
        // whether or not the input could have supplied a position instead. Checked after the
        // relaxation above, so a route it just moved onto write-time names is warned about too.
        if self.options.concurrency > 1
            && output_has_write_time_named_object_store(name, output, source_has_position)?
        {
            warn!(
                route = name,
                concurrency = self.options.concurrency,
                "object_store sink names objects by write time, which this route's worker pool \
                 makes arrival order rather than source order. Replaying a change stream through \
                 the bucket can reorder updates to the same key. Set name_by: source_position \
                 where the input carries a replay position; otherwise concurrency: 1 is the only \
                 remedy."
            );
        }
        let publisher =
            create_publisher_from_route_with_source_position(name, output, source_has_position)
                .await?;
        let transient_failure_policy = transient_publish_failure_policy(
            &self.input,
            output_passes_through_http_status(name, output)?,
        );
        let consumer = create_consumer_from_route_with_policy(
            name,
            &self.input,
            source_metadata_required,
            no_resume,
        )
        .await?;
        let middlewares = resolve_endpoint(&self.output, name)?.middlewares;
        let has = |matches: fn(&Middleware) -> bool| middlewares.iter().any(matches);
        let policy = OutputPolicy {
            has_retry_middleware: has(|m| matches!(m, Middleware::Retry(_))),
            has_dlq_middleware: has(|m| matches!(m, Middleware::Dlq(_))),
            has_parallel_marker: has(|m| matches!(m, Middleware::Parallel(_))),
            commits_on_close: self.output_load_mode().is_some(),
            transient_failure_policy,
        };
        Ok(RouteParts {
            publisher,
            consumer,
            policy,
        })
    }
}
