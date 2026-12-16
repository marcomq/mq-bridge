//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Starting a [`Route`]: the checks, then the reconnect loop around one run per connection.
//! The typed half is in `config/connect.rs`; without `config`, `untyped.rs` takes its place.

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
        crate::models::create_consumer(name, &self.output).await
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
    /// It returns a [`RouteHandle`]: [`RouteHandle::stop`] signals a graceful shutdown, and
    /// [`RouteHandle::join`] waits for the route to end.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use mq_bridge::{Route, route::RouteHandle, models::Endpoint};
    /// # async fn example() -> anyhow::Result<()> {
    /// let route = Route::new(Endpoint::new_memory("in", 10), Endpoint::new_memory("out", 10));
    ///
    /// // Start the route and wait until it's initialized
    /// let handle: RouteHandle = route.run("my_route").await?;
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
    ///
    /// Without the feature `config`, a `custom` source's factory gets no resume policy:
    /// reset its own cursor or checkpoint state for a full copy.
    pub async fn run_without_resume(&self, name_str: &str) -> anyhow::Result<RouteHandle> {
        self.run_with_resume_policy(name_str, true).await
    }

    pub(super) async fn run_with_resume_policy(
        &self,
        name_str: &str,
        no_resume: bool,
    ) -> anyhow::Result<RouteHandle> {
        let single_attempt = prepare_start(self, name_str, no_resume)?;
        // Use `Arc` so route/name clones are cheap (pointer copy) in the reconnect loop.
        let (route, name) = (Arc::new(self.clone()), Arc::new(name_str.to_string()));
        let attempt = move |signals| {
            let (route, name) = (Arc::clone(&route), Arc::clone(&name));
            async move { run_attempt(&route, &name, signals, no_resume).await }
        };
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
        self.options.validate()?;
        check_load_mode(self, name)?;
        let (_internal_shutdown_tx, internal_shutdown_rx) = bounded(1);
        let signals = RunSignals {
            shutdown_rx: shutdown_rx.unwrap_or(internal_shutdown_rx),
            ready_tx,
            drops: None,
            sends: None,
            listener: None,
        };
        run_attempt(self, name, signals, false).await
    }
}
