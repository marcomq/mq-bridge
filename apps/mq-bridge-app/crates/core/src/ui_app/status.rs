//! Runtime status, peer status and the status registry heartbeat.

use super::*;

impl From<&ConsumerStatusSnapshot> for StatusSummary {
    fn from(snapshot: &ConsumerStatusSnapshot) -> Self {
        Self {
            running: snapshot.running,
            healthy: snapshot.status.healthy,
            pending: snapshot.status.pending,
            capacity: snapshot.status.capacity,
            error: snapshot.status.error.clone(),
            throughput: snapshot.throughput,
            message_sequence: snapshot.message_sequence,
            outcome: snapshot.outcome,
            ..Default::default()
        }
    }
}

impl UiApp {
    pub fn render_metrics(&self) -> String {
        self.metrics_handle
            .as_ref()
            .map(PrometheusHandle::render)
            .unwrap_or_default()
    }

    pub async fn runtime_status(&self) -> RuntimeStatusResponse {
        let fallback = self
            .runtime_status_cache
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|(_, response)| response.clone())
            .unwrap_or_default();
        match tokio::time::timeout(RUNTIME_STATUS_PROBE_TIMEOUT, self.probe_runtime_status()).await
        {
            Ok(response) => {
                *self
                    .runtime_status_cache
                    .write()
                    .unwrap_or_else(|error| error.into_inner()) =
                    Some((Instant::now(), response.clone()));
                response
            }
            Err(_) => fallback,
        }
    }

    pub(super) async fn probe_runtime_status(&self) -> RuntimeStatusResponse {
        let config = self.config.read().await;
        // Finished routes keep their handle so the outcome stays queryable, so
        // map membership is not liveness; a route with an outcome is done.
        let (finished_consumers, mut active_consumers): (HashSet<String>, Vec<String>) = {
            let handles = self.ui_handles.read().await;
            let (finished, active): (Vec<_>, Vec<_>) = handles
                .iter()
                .partition(|(_, handle)| handle.outcome().is_some());
            (
                finished.into_iter().map(|(key, _)| key.clone()).collect(),
                active.into_iter().map(|(key, _)| key.clone()).collect(),
            )
        };

        // Consumers may run as internal collector routes even when ui_handles does not currently
        // track them (for example after restarts). Surface those as active consumers too.
        let consumer_route_ids: Vec<String> = mq_bridge::list_routes()
            .into_iter()
            .filter_map(|runtime_id| {
                runtime_id
                    .strip_prefix("ui_collector_route_")
                    .and_then(decode_collector_route_key)
            })
            // The route registry keeps a route registered after its task ends, so
            // it would re-add a drained consumer here. Where we hold a handle, the
            // handle decides.
            .filter(|consumer_key| !finished_consumers.contains(consumer_key))
            .collect();
        active_consumers.extend(consumer_route_ids);
        let active_routes: Vec<String> = mq_bridge::list_routes()
            .into_iter() // Filter out internal UI routes
            .filter(|name| name != "web_ui" && !name.starts_with("ui_collector_route_"))
            .collect();

        let throughputs = self.metrics.throughputs().await;
        // Only consumers that are actually running: a configured-but-stopped
        // consumer keeps its metrics entry (nothing forgets it on stop), so
        // filtering by configuration alone would report it as a live route.
        let active_consumer_keys: HashSet<String> = active_consumers.iter().cloned().collect();
        let route_throughput: HashMap<String, f64> = throughputs
            .iter()
            .filter(|(key, _)| active_consumer_keys.contains(*key))
            .map(|(key, throughput)| (key.clone(), *throughput))
            .collect();

        active_consumers.sort();
        active_consumers.dedup();
        let mut active_routes = active_routes;
        active_routes.sort();

        let consumer_sequences = self.metrics.sequences().await;
        let mut consumers = HashMap::new();
        for consumer in &config.consumers {
            let consumer_key = consumer_runtime_key(consumer);
            let running = active_consumers.contains(&consumer_key);
            if let Some(snapshot) = self
                .consumer_status_snapshot_with_running(consumer, running)
                .await
            {
                let message_sequence = consumer_sequences.get(&consumer_key).copied().unwrap_or(0);
                let throughput = throughputs.get(&consumer_key).copied().unwrap_or(0.0);
                let status_snapshot = ConsumerStatusSnapshot {
                    throughput,
                    message_sequence,
                    capture_enabled: consumer.message_capture.enabled,
                    capture_keep_last: consumer.message_capture.keep_last,
                    ..snapshot
                };
                consumers.insert(consumer_key, status_snapshot);
            }
        }

        RuntimeStatusResponse {
            active_consumers,
            active_routes,
            route_throughput,
            consumers,
        }
    }

    /// The last runtime status while it is still fresh, so a
    /// heartbeat costs nothing whenever the UI is already polling. With nothing
    /// polling it falls back to computing one, which also refreshes the cache.
    pub(super) async fn cached_runtime_status(&self) -> RuntimeStatusResponse {
        let cached = self
            .runtime_status_cache
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|(at, _)| at.elapsed() < RUNTIME_STATUS_CACHE_TTL)
            .map(|(_, response)| response.clone());
        match cached {
            Some(response) => response,
            None => self.runtime_status().await,
        }
    }

    /// What this process is currently running, in registry terms.
    ///
    /// Only entities with real runtime state carry live values. A configured
    /// publisher is a destination rather than a running thing, so it advertises
    /// the same idle summary the local publisher rows render.
    pub(super) async fn status_snapshot(&self) -> StatusSnapshot {
        let runtime = self.cached_runtime_status().await;
        let config = self.config.read().await;
        let mut snapshot = StatusSnapshot {
            consumers: config
                .consumers
                .iter()
                .filter_map(|consumer| {
                    let key = consumer_runtime_key(consumer);
                    runtime.consumers.get(&key).map(|snapshot| StatusEntity {
                        id: key,
                        label: consumer.name.clone(),
                        endpoint: endpoint_type_label(&consumer.endpoint.endpoint_type).to_string(),
                        summary: StatusSummary::from(snapshot),
                    })
                })
                .collect(),
            publishers: config
                .publishers
                .iter()
                .map(|publisher| StatusEntity {
                    id: publisher.id.clone(),
                    label: publisher.name.clone(),
                    endpoint: endpoint_type_label(&publisher.endpoint.endpoint_type).to_string(),
                    summary: StatusSummary::default(),
                })
                .collect(),
            routes: runtime
                .active_routes
                .iter()
                .map(|name| {
                    // Membership in `active_routes` is what "running" means here;
                    // the rate comes from the same metrics the local rows use.
                    let summary = StatusSummary {
                        running: true,
                        healthy: true,
                        throughput: runtime.route_throughput.get(name).copied().unwrap_or(0.0),
                        ..Default::default()
                    };
                    let (input, output) = config
                        .routes
                        .get(name)
                        .map(|route| {
                            (
                                endpoint_type_label(&route.route.input.endpoint_type),
                                endpoint_type_label(&route.route.output.endpoint_type),
                            )
                        })
                        .unwrap_or(("unknown", "unknown"));
                    StatusRoute {
                        id: name.clone(),
                        label: name.clone(),
                        input: StatusEntity {
                            id: format!("{name}:input"),
                            label: name.clone(),
                            endpoint: input.to_string(),
                            summary: summary.clone(),
                        },
                        output: StatusEntity {
                            id: format!("{name}:output"),
                            label: name.clone(),
                            endpoint: output.to_string(),
                            summary: summary.clone(),
                        },
                        summary,
                    }
                })
                .collect(),
        };
        drop(config);
        for consumer in &mut snapshot.consumers {
            self.fill_timing(&consumer.id, &mut consumer.summary).await;
        }
        for route in &mut snapshot.routes {
            route.summary.message_sequence = self.metrics.sequence(&route.id).await;
            self.fill_timing(&route.id, &mut route.summary).await;
            route.input.summary = route.summary.clone();
            route.output.summary = route.summary.clone();
        }
        snapshot
    }

    /// Start time and lifetime average from the counters `key` already has.
    pub(super) async fn fill_timing(&self, key: &str, summary: &mut StatusSummary) {
        if summary.running || summary.outcome.is_some() {
            summary.started_at_ms = self.metrics.started_at_ms(key).await;
        }
        if let Some(timing) = self.metrics.timing(key).await {
            summary.average_throughput = timing.average_throughput;
        }
    }

    /// Reads the registry. Deliberately does not publish: the heartbeat task
    /// owns that, and a poll-rate fsync on the read path buys nothing.
    pub async fn peer_status(&self) -> PeerStatusResponse {
        let current_instance_id = self
            .status_lease
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|lease| lease.instance_id().to_string())
            .unwrap_or_default();
        let instances = match &self.status_registry {
            Some(registry) => list_off_thread(registry).await,
            None => Vec::new(),
        };
        PeerStatusResponse {
            current_instance_id,
            instances,
        }
    }

    pub fn spawn_status_registry_publisher(&self) {
        let mut slot = self
            .status_lease
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_some() {
            return;
        }
        let app = self.clone();
        *slot = StatusLease::spawn(
            self.instance_kind,
            env!("CARGO_PKG_VERSION"),
            self.config_file_path(),
            move || {
                let app = app.clone();
                async move { app.status_snapshot().await }
            },
        );
    }

    /// Stops heartbeating and removes this process's lease.
    ///
    /// Still explicit rather than left to `Drop`: the heartbeat task holds a
    /// `UiApp` clone, so the `Arc` graph is cyclic and nothing here is dropped
    /// on its own.
    pub fn remove_status_registry_lease(&self) {
        if let Some(mut lease) = self
            .status_lease
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            lease.release();
        }
    }
}
