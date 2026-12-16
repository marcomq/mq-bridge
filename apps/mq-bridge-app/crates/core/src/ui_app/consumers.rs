//! Consumers: their output, the collector routes that run them, and their status.

use super::*;

/// The key a consumer is known by at runtime: its id, or its name when it has
/// none. Shared with the CLI so both surfaces report the same identity.
pub fn consumer_runtime_key(consumer: &ConsumerConfig) -> String {
    let trimmed_id = consumer.id.trim();
    if trimmed_id.is_empty() {
        consumer.name.trim().to_string()
    } else {
        trimmed_id.to_string()
    }
}

/// A route name a consumer started in this process has claimed. It keeps the name across
/// restarts, but owns the route only while `active`: once stopped, a route of that name is
/// someone else's.
struct Claim {
    key: String,
    base: String,
    active: bool,
}

static COLLECTOR_ROUTES: std::sync::LazyLock<std::sync::RwLock<HashMap<String, Claim>>> =
    std::sync::LazyLock::new(Default::default);

/// The mq-bridge route name a started consumer runs under, which is what
/// [`mq_bridge::list_routes`] reports — not the consumer key itself.
pub fn collector_route_name(consumer_key: &str) -> Option<String> {
    let routes = COLLECTOR_ROUTES.read().unwrap_or_else(|e| e.into_inner());
    routes
        .iter()
        .find(|(_, claim)| claim.active && claim.key == consumer_key)
        .map(|(name, _)| name.clone())
}

/// The consumer key behind a route name, if the route runs a consumer.
pub fn collector_consumer_key(route_name: &str) -> Option<String> {
    let routes = COLLECTOR_ROUTES.read().unwrap_or_else(|e| e.into_inner());
    (routes.get(route_name))
        .filter(|claim| claim.active)
        .map(|claim| claim.key.clone())
}

/// Marks a stopped consumer's route name as no longer its route; the name stays its claim.
pub(super) fn release_collector_route(consumer_key: &str) {
    let mut routes = COLLECTOR_ROUTES.write().unwrap_or_else(|e| e.into_inner());
    (routes.values_mut())
        .filter(|claim| claim.key == consumer_key)
        .for_each(|claim| claim.active = false);
}

/// The name a consumer's route asks for: its configured name, else its key.
pub(super) fn collector_route_base<'a>(
    consumer: &'a ConsumerConfig,
    consumer_key: &'a str,
) -> &'a str {
    match consumer.name.trim() {
        "" => consumer_key,
        name => name,
    }
}

/// The route name for a consumer: its configured name, with `#2`, `#3` … added while a running
/// consumer or another route has that name, as config ids do. Kept across restarts until the
/// consumer is renamed or a route of another kind took it; `is_running` says whether a
/// consumer key still runs.
pub(super) fn claim_collector_route_name(
    consumer: &ConsumerConfig,
    consumer_key: &str,
    is_running: impl Fn(&str) -> bool,
) -> String {
    let base = collector_route_base(consumer, consumer_key);
    let mut routes = COLLECTOR_ROUTES.write().unwrap_or_else(|e| e.into_inner());
    let running = mq_bridge::list_routes();
    let owned = routes
        .iter()
        .find(|(_, claim)| claim.key == consumer_key)
        .map(|(name, claim)| (name.clone(), claim.base == base));
    if let Some((name, same_base)) = owned {
        routes.remove(&name);
        if same_base && !running.contains(&name) {
            routes.insert(name.clone(), claim(consumer_key, base));
            return name;
        }
    }
    let taken = |name: &str| {
        running.iter().any(|r| r == name)
            || (routes.get(name)).is_some_and(|claim| claim.active && is_running(&claim.key))
    };
    let mut name = base.to_string();
    let mut attempt = 2;
    while taken(&name) {
        name = format!("{base}#{attempt}");
        attempt += 1;
    }
    routes.insert(name.clone(), claim(consumer_key, base));
    name
}

fn claim(key: &str, base: &str) -> Claim {
    Claim {
        key: key.to_string(),
        base: base.to_string(),
        active: true,
    }
}

pub(super) fn consumer_matches_lookup(consumer: &ConsumerConfig, lookup: &str) -> bool {
    consumer_runtime_key(consumer) == lookup || consumer.name == lookup
}

pub(super) fn endpoint_supports_consumer_response(endpoint: &Endpoint) -> bool {
    use mq_bridge::endpoints::capabilities::Capability;
    match &endpoint.endpoint_type {
        // A gRPC client has no caller to answer; only the embedded server has.
        #[cfg(feature = "grpc")]
        EndpointType::Grpc(config) => config.server_mode,
        endpoint_type => !matches!(
            endpoint_type.capabilities().answers,
            Capability::No | Capability::NotApplicable
        ),
    }
}

pub(super) fn normalize_consumer_response(
    response: Option<ConsumerResponseConfig>,
) -> Option<ConsumerResponseConfig> {
    response.and_then(|mut response| {
        response.headers.retain(|key, value| {
            let trimmed_key = key.trim();
            let trimmed_value = value.trim();
            !trimmed_key.is_empty() && !trimmed_value.is_empty()
        });

        if response.headers.is_empty() && response.payload.trim().is_empty() {
            None
        } else {
            Some(response)
        }
    })
}

pub(super) fn normalize_consumer_output(
    output: ConsumerOutputConfig,
    fallback_response: Option<ConsumerResponseConfig>,
) -> ConsumerOutputConfig {
    let normalized_fallback = normalize_consumer_response(fallback_response);

    match output {
        ConsumerOutputConfig::Publisher {
            publisher,
            publisher_id,
        } => {
            let publisher = publisher.trim().to_string();
            ConsumerOutputConfig::Publisher {
                publisher,
                publisher_id,
            }
        }
        ConsumerOutputConfig::Response { response } => ConsumerOutputConfig::Response {
            response: normalize_consumer_response(response).or(normalized_fallback),
        },
        ConsumerOutputConfig::None => {
            if let Some(response) = normalized_fallback {
                ConsumerOutputConfig::Response {
                    response: Some(response),
                }
            } else {
                ConsumerOutputConfig::None
            }
        }
    }
}

pub(super) fn consumer_output_response_compat(
    output: &ConsumerOutputConfig,
) -> Option<ConsumerResponseConfig> {
    match output {
        ConsumerOutputConfig::Response { response } => {
            normalize_consumer_response(response.clone())
        }
        _ => None,
    }
}

pub(super) fn normalize_consumer_capture(
    capture: ConsumerMessageCaptureConfig,
) -> ConsumerMessageCaptureConfig {
    ConsumerMessageCaptureConfig {
        enabled: capture.enabled,
        keep_last: capture.keep_last.max(1),
    }
}

#[derive(Clone)]
pub(super) enum ResolvedConsumerOutput {
    None,
    Publisher {
        endpoint: Arc<Endpoint>,
    },
    Response {
        response: Option<Arc<ConsumerResponseConfig>>,
    },
}

pub(super) struct CollectorContext {
    source_key: String,
    capture: MessageCapture,
    counter: Arc<AtomicU64>,
    output: ResolvedConsumerOutput,
    capture_enabled: bool,
    /// Set once the route said packed messages will come (see `accepts_packed`).
    packed: std::sync::atomic::AtomicBool,
}

impl CollectorContext {
    fn capture_one(&self, msg: &CanonicalMessage) {
        let mut enriched = msg.clone();

        // The configured response, if any, is recorded alongside the
        // request so the UI can show both halves of a request/reply.
        if let ResolvedConsumerOutput::Response { response: Some(r) } = &self.output {
            enriched.set_metadata("ui_response_payload", r.payload.clone());
            if let Ok(headers) = serde_json::to_string(&r.headers) {
                enriched.set_metadata("ui_response_metadata", headers);
            }
        }

        // Tags the source/capture time and never blocks the bridge:
        // a full buffer drops its oldest entry to keep "last N".
        self.capture.push(&self.source_key, enriched);
    }

    fn passthrough(&self) -> Passthrough {
        match &self.output {
            ResolvedConsumerOutput::None => Passthrough::Ack,
            // A `null` output with middlewares still runs them.
            ResolvedConsumerOutput::Publisher { endpoint, .. }
                if matches!(endpoint.endpoint_type, EndpointType::Null)
                    && endpoint.middlewares.is_empty() =>
            {
                Passthrough::Ack
            }
            ResolvedConsumerOutput::Publisher { .. } => Passthrough::Forward,
            // The `Static` output endpoint produces the response
            // (payload + headers); we just trigger it.
            ResolvedConsumerOutput::Response { response: Some(_) } => Passthrough::Forward,
            ResolvedConsumerOutput::Response { response: None } => Passthrough::Ack,
        }
    }
}

// Only observes: `observe` lets the engine forward each batch untouched.
#[async_trait::async_trait]
impl mq_bridge::traits::Handler for CollectorContext {
    async fn handle(&self, msg: CanonicalMessage) -> Result<Handled, HandlerError> {
        match self.observe(std::slice::from_ref(&msg)) {
            Some(Passthrough::Forward) => Ok(Handled::Publish(msg)),
            _ => Ok(Handled::Ack),
        }
    }

    fn observe(&self, msgs: &[CanonicalMessage]) -> Option<Passthrough> {
        self.counter.fetch_add(
            crate::route_metrics::first_delivery_rows(msgs, self.packed.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        if self.capture_enabled {
            msgs.iter().for_each(|msg| self.capture_one(msg));
        }
        Some(self.passthrough())
    }

    fn accepts_packed(&self, _format: &str) -> mq_bridge::traits::PackSupport {
        self.packed.store(!self.capture_enabled, Ordering::Relaxed);
        match self.capture_enabled {
            true => mq_bridge::traits::PackSupport::Disabled("message capture is on".into()),
            false => mq_bridge::traits::PackSupport::Accept,
        }
    }
}

/// Makes every publisher reachable as `ref: "<name>"`; names gone since `previous` stop resolving.
pub(super) fn register_publisher_refs(previous: &[PublisherClient], current: &[PublisherClient]) {
    let names = |publishers: &[PublisherClient]| -> HashSet<String> {
        publishers
            .iter()
            .map(|publisher| publisher.name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    };
    let current_names = names(current);
    for stale in names(previous).difference(&current_names) {
        unregister_endpoint(stale);
    }
    for publisher in current {
        let name = publisher.name.trim();
        if !name.is_empty() {
            register_endpoint(name, publisher.endpoint.clone());
        }
    }
}

/// The ref changes `register_publisher_refs(previous, current)` makes, as an overlay.
pub(super) fn publisher_ref_overrides(
    previous: &[PublisherClient],
    current: &[PublisherClient],
) -> HashMap<String, Option<Endpoint>> {
    let mut overrides: HashMap<String, Option<Endpoint>> = previous
        .iter()
        .map(|publisher| publisher.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .map(|name| (name, None))
        .collect();
    for publisher in current {
        let name = publisher.name.trim();
        if !name.is_empty() {
            overrides.insert(name.to_string(), Some(publisher.endpoint.clone()));
        }
    }
    overrides
}

pub(super) fn validate_consumers(
    consumers: &[ConsumerConfig],
    publishers: &[PublisherClient],
) -> std::result::Result<(), UpdateConfigError> {
    for consumer in consumers {
        let resolved_output = resolve_consumer_output(consumer, publishers)?;
        let output_endpoint = match &resolved_output {
            ResolvedConsumerOutput::None => Endpoint::null(),
            ResolvedConsumerOutput::Response { .. } => Endpoint::new_response(),
            ResolvedConsumerOutput::Publisher { endpoint, .. } => (*endpoint).as_ref().clone(),
        };
        // With the consumer's options, so one that cannot run is refused here.
        let temp_route = Route::new(consumer.endpoint.clone(), output_endpoint)
            .with_options(consumer.options.clone());
        let consumer_key = consumer_runtime_key(consumer);
        temp_route.check(&consumer_key, None).map_err(|e| {
            UpdateConfigError::Validation(format!(
                "Consumer {}: validation failed: {}",
                if consumer.name.is_empty() {
                    consumer_key.as_str()
                } else {
                    consumer.name.as_str()
                },
                e
            ))
        })?;
    }
    Ok(())
}

pub(super) fn resolve_consumer_output(
    consumer: &ConsumerConfig,
    publishers: &[PublisherClient],
) -> std::result::Result<ResolvedConsumerOutput, UpdateConfigError> {
    match &consumer.output {
        ConsumerOutputConfig::None => Ok(ResolvedConsumerOutput::None),
        ConsumerOutputConfig::Response { response } => {
            if !endpoint_supports_consumer_response(&consumer.endpoint) {
                return Err(UpdateConfigError::UnsupportedCustomResponses(format!(
                    "Consumer {}: custom responses are not supported for endpoint type {}",
                    consumer.name,
                    consumer.endpoint.endpoint_type.name()
                )));
            }

            Ok(ResolvedConsumerOutput::Response {
                response: normalize_consumer_response(response.clone()).map(Arc::new),
            })
        }
        ConsumerOutputConfig::Publisher {
            publisher,
            publisher_id,
        } => {
            let publisher_name = publisher.trim();
            let publisher_id = publisher_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if publisher_name.is_empty() && publisher_id.is_none() {
                return Err(UpdateConfigError::Validation(format!(
                    "Consumer {}: publisher output requires a selected publisher",
                    consumer.name
                )));
            }
            let Some(publisher_config) = publishers.iter().find(|candidate| {
                publisher_id.is_some_and(|id| candidate.id == id)
                    || (!publisher_name.is_empty() && candidate.name == publisher_name)
            }) else {
                return Err(UpdateConfigError::Validation(format!(
                    "Consumer {}: referenced publisher not found: {}",
                    consumer.name,
                    publisher_id.unwrap_or(publisher_name)
                )));
            };

            Ok(ResolvedConsumerOutput::Publisher {
                endpoint: Arc::new(publisher_config.endpoint.clone()),
            })
        }
    }
}

impl UiApp {
    pub async fn consumer_status(&self, consumer_key: &str) -> Option<ConsumerStatusResponse> {
        let config = self.config.read().await;
        let consumer_config = config
            .consumers
            .iter()
            .find(|c| consumer_matches_lookup(c, consumer_key));

        consumer_config
            .map(|c| async move { self.consumer_status_snapshot(c).await })?
            .await
            .map(|snapshot| ConsumerStatusResponse {
                running: snapshot.running,
                status: snapshot.status,
                outcome: snapshot.outcome,
            })
    }

    pub async fn start_consumer(&self, consumer_key: &str) -> Result<bool> {
        let consumer_config = {
            let config = self.config.read().await;
            config
                .consumers
                .iter()
                .find(|c| consumer_matches_lookup(c, consumer_key))
                .cloned()
                .map(|consumer| (consumer, config.publishers.clone()))
        };

        if let Some((consumer, publishers)) = consumer_config {
            self.start_ui_collector_routes(&[(consumer, publishers)])
                .await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Starts every enabled consumer, logging and skipping failures rather than
    /// aborting the rest. Returns the number started so every caller can report
    /// partial or complete startup failure appropriately.
    pub async fn start_configured_consumers(&self) -> usize {
        let consumers = {
            let config = self.config.read().await;
            config
                .consumers
                .iter()
                .filter(|consumer| consumer.enabled)
                .cloned()
                .map(|consumer| (consumer, config.publishers.clone()))
                .collect::<Vec<_>>()
        };

        let mut started = 0;
        for entry in &consumers {
            match self
                .start_ui_collector_routes(std::slice::from_ref(entry))
                .await
            {
                Ok(()) => started += 1,
                Err(e) => tracing::error!("Consumer '{}' failed to start: {:#}", entry.0.name, e),
            }
        }
        if !consumers.is_empty() {
            tracing::info!(
                "Started {started} of {} configured consumer(s)",
                consumers.len()
            );
        }
        started
    }

    /// Each started consumer by name, with how its route ended (`None` while it
    /// runs) and the error it last reported.
    /// Registry summaries of the consumers this app holds a handle for, keyed by
    /// runtime key. Reads handles and counters only; never probes an endpoint.
    pub async fn tracked_consumer_summaries(&self) -> HashMap<String, StatusSummary> {
        let states: Vec<_> = self
            .ui_handles
            .read()
            .await
            .iter()
            .map(|(key, handle)| (key.clone(), handle.status(), handle.outcome()))
            .collect();
        let mut summaries = HashMap::with_capacity(states.len());
        for (key, status, outcome) in states {
            let summary = StatusSummary {
                running: outcome.is_none(),
                healthy: status.healthy,
                pending: status.pending,
                capacity: status.capacity,
                error: status.error,
                throughput: self.metrics.throughput(&key).await,
                message_sequence: self.metrics.sequence(&key).await,
                started_at_ms: self.metrics.started_at_ms(&key).await,
                outcome: outcome.map(RouteOutcomeSnapshot::from),
                average_throughput: self
                    .metrics
                    .timing(&key)
                    .await
                    .map_or(0.0, |timing| timing.average_throughput),
            };
            summaries.insert(key, summary);
        }
        summaries
    }

    pub async fn consumer_outcomes(&self) -> Vec<(String, Option<RouteOutcome>, Option<String>)> {
        let config = self.config.read().await;
        let handles = self.ui_handles.read().await;
        config
            .consumers
            .iter()
            .filter_map(|consumer| {
                let handle = handles.get(&consumer_runtime_key(consumer))?;
                Some((
                    consumer.name.clone(),
                    handle.outcome(),
                    handle.status().error,
                ))
            })
            .collect()
    }

    pub async fn stop_consumer(&self, consumer_key: &str) -> bool {
        let resolved_consumer_key = {
            let config = self.config.read().await;
            config
                .consumers
                .iter()
                .find(|c| consumer_matches_lookup(c, consumer_key))
                .map(consumer_runtime_key)
        };
        let handle_key = resolved_consumer_key.as_deref().unwrap_or(consumer_key);
        let mut handles = self.ui_handles.write().await;
        if let Some(handle) = handles.remove(handle_key) {
            handle.stop().await;
            release_collector_route(handle_key);
            true
        } else {
            false
        }
    }

    /// Stops every consumer's route and waits until each has ended, disconnect hooks included.
    pub async fn stop_all_consumers(&self) -> usize {
        let handles: Vec<_> = self.ui_handles.write().await.drain().collect();
        let stopped = handles.len();
        futures::future::join_all(handles.into_iter().map(|(key, handle)| async move {
            handle.stop().await;
            release_collector_route(&key);
            let _ = handle.join().await;
        }))
        .await;
        stopped
    }

    pub async fn get_messages(
        &self,
        target_consumer: Option<&str>,
    ) -> HashMap<String, VecDeque<serde_json::Value>> {
        let mut grouped_messages: HashMap<String, VecDeque<serde_json::Value>> = HashMap::new();

        if let Some(target_consumer) = target_consumer {
            let (consumer_key, keep_last) = {
                let config = self.config.read().await;
                config
                    .consumers
                    .iter()
                    .find(|consumer| consumer_matches_lookup(consumer, target_consumer))
                    .map(|consumer| {
                        (
                            consumer_runtime_key(consumer),
                            Some(consumer.message_capture.keep_last),
                        )
                    })
                    .unwrap_or_else(|| (target_consumer.to_string(), None))
            };
            let topic = format!("ui_collector_{consumer_key}");
            {
                // Reading can precede the collector route that writes, and the
                // underlying channel is created on first access — so open it
                // with the consumer's configured capacity rather than letting
                // the default one win and silently override `keep_last`.
                let capture = match keep_last {
                    Some(keep_last) => MessageCapture::with_capacity(&topic, keep_last),
                    None => MessageCapture::open(&topic),
                };
                for m in capture.drain() {
                    let mut metadata: HashMap<String, String> = m
                        .metadata_iter()
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                        .collect();
                    let source = metadata
                        .remove(CAPTURE_SOURCE_KEY)
                        .unwrap_or_else(|| "unknown".into());

                    if let Some(capture_time_ms) = metadata.remove(CAPTURE_TIME_KEY) {
                        let id = fast_uuid_v7::format_uuid(m.message_id).to_string();
                        let time = capture_time_ms
                            .parse::<i64>()
                            .ok()
                            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                            .map(|ts| ts.to_string())
                            .unwrap_or_default();

                        let response = metadata.remove("ui_response_payload");
                        let response_metadata_str = metadata.remove("ui_response_metadata");
                        let response_metadata: Option<serde_json::Value> =
                            response_metadata_str.and_then(|s| serde_json::from_str(&s).ok());

                        let payload_json: serde_json::Value = serde_json::from_slice(&m.payload)
                            .unwrap_or_else(|_| {
                                serde_json::Value::String(m.get_payload_str().to_string())
                            });

                        grouped_messages
                            .entry(source.clone())
                            .or_default()
                            .push_back(serde_json::json!({
                                "id": id,
                                "time": time,
                                "metadata": metadata,
                                "payload": payload_json,
                                "response": response,
                                "response_metadata": response_metadata
                            }));
                    } else {
                        let body: serde_json::Value =
                            serde_json::from_slice(&m.payload).unwrap_or_default();
                        grouped_messages.entry(source).or_default().push_back(body);
                    }
                }
            }
        }

        grouped_messages
    }

    pub(super) async fn consumer_status_snapshot(
        &self,
        consumer: &ConsumerConfig,
    ) -> Option<ConsumerStatusSnapshot> {
        // This path has no route registry to consult, so a tracked handle is the
        // only liveness there is.
        self.consumer_status_snapshot_with_running(consumer, false)
            .await
    }

    /// `running_untracked` is the caller's liveness for a consumer this app holds
    /// no [`RouteHandle`] for — one recovered from the route registry after a
    /// restart. Where a handle exists it decides, because map membership is not
    /// liveness: a route whose task ended on its own keeps its handle so the
    /// outcome stays queryable.
    pub(super) async fn consumer_status_snapshot_with_running(
        &self,
        consumer: &ConsumerConfig,
        running_untracked: bool,
    ) -> Option<ConsumerStatusSnapshot> {
        let name = consumer.name.clone();

        // Held until the probe below has dropped its consumer, so a start waits for it:
        // the probe must not hold a source only one consumer can open (a listening socket).
        let handles = self.ui_handles.read().await;
        let tracked = handles.get(&consumer_runtime_key(consumer)).map(|handle| {
            (
                handle.status(),
                handle.outcome().map(RouteOutcomeSnapshot::from),
            )
        });

        let running = match &tracked {
            Some((_, outcome)) => outcome.is_none(),
            None => running_untracked,
        };
        let outcome = tracked.as_ref().and_then(|(_, outcome)| *outcome);

        let status = if let Some((handle_status, _)) = tracked {
            // Report from the handle whether the route is running or finished.
            // Running: prefer its live health so a consumer that connected then
            // dropped (or is stuck reconnecting) shows unhealthy with the last
            // error instead of a hardcoded green badge (issue #12). Finished: the
            // last health it recorded, and never the probe below — that would
            // open a fresh connection to a source the route already drained.
            //
            // Take live healthy/error/pending/capacity from the handle, but keep the
            // consumer's display name as `target` (the handle's target is the internal
            // collector route id, which should not leak to the UI).
            mq_bridge::traits::EndpointStatus {
                target: name.clone(),
                ..handle_status
            }
        } else if running {
            // Running as an internal collector route (e.g. after a restart)
            // with no live handle to inspect; best effort is healthy.
            mq_bridge::traits::EndpointStatus {
                healthy: true,
                target: name.clone(),
                ..Default::default()
            }
        } else if matches!(consumer.endpoint.endpoint_type, EndpointType::Http(_)) {
            mq_bridge::traits::EndpointStatus {
                healthy: false,
                target: name.clone(),
                ..Default::default()
            }
        } else if name.trim().is_empty() {
            mq_bridge::traits::EndpointStatus {
                healthy: false,
                target: "Unnamed Consumer".to_string(),
                ..Default::default()
            }
        } else {
            let status_future = consumer.endpoint.create_consumer(&name);
            match tokio::time::timeout(Duration::from_secs(2), status_future).await {
                Ok(Ok(endpoint)) => endpoint.status().await,
                Ok(Err(e)) => mq_bridge::traits::EndpointStatus {
                    healthy: false,
                    target: name.clone(),
                    error: Some(format!("Creation failed: {e}")),
                    ..Default::default()
                },
                Err(_) => mq_bridge::traits::EndpointStatus {
                    healthy: false,
                    target: name.clone(),
                    error: Some("Status check timed out".to_string()),
                    ..Default::default()
                },
            }
        };

        Some(ConsumerStatusSnapshot {
            running,
            status: status.into(),
            throughput: 0.0,
            message_sequence: 0,
            capture_enabled: consumer.message_capture.enabled,
            capture_keep_last: consumer.message_capture.keep_last,
            outcome,
        })
    }

    pub(super) async fn start_ui_collector_routes(
        &self,
        consumers: &[(ConsumerConfig, Vec<PublisherClient>)],
    ) -> Result<()> {
        let mut handles = self.ui_handles.write().await;
        for (consumer, publishers) in consumers {
            if matches!(consumer.endpoint.endpoint_type, EndpointType::Null) {
                continue;
            }
            let consumer_key = consumer_runtime_key(consumer);
            // Starting a consumer that is already running is a no-op. Inserting a
            // second handle would drop the first, and `RouteHandle` has no `Drop`,
            // so the route behind it would keep consuming the same source
            // untracked — invisible to the UI and impossible to stop. A handle
            // whose task has ended is kept only so its outcome stays queryable,
            // and may be replaced by a restart.
            if handles
                .get(&consumer_key)
                .is_some_and(|handle| handle.outcome().is_none())
            {
                continue;
            }
            let topic = format!("ui_collector_{consumer_key}");
            let capture_enabled = consumer.message_capture.enabled;
            let capture = MessageCapture::with_capacity(&topic, consumer.message_capture.keep_last);
            // Published after a successful start, so a failed restart keeps the
            // completed run's metrics.
            let sequence_counter = Arc::new(AtomicU64::new(0));
            let started_at = Instant::now();

            let resolved_output =
                resolve_consumer_output(consumer, publishers).map_err(anyhow::Error::msg)?;
            let output_for_route = match &resolved_output {
                ResolvedConsumerOutput::None => Endpoint::null(),
                ResolvedConsumerOutput::Publisher { endpoint, .. } => (*endpoint).as_ref().clone(),
                // A `Static` output endpoint emits the configured payload as the
                // route response, attaching `metadata` as response headers. This
                // replaces the previous hand-built response message.
                ResolvedConsumerOutput::Response { response } => match response {
                    Some(r) => Endpoint::new(EndpointType::Static(StaticConfig {
                        body: r.payload.clone(),
                        raw: true,
                        metadata: r.headers.clone(),
                    })),
                    None => Endpoint::null(),
                },
            };

            let context = CollectorContext {
                source_key: consumer_key.clone(),
                capture,
                counter: Arc::clone(&sequence_counter),
                output: resolved_output,
                capture_enabled,
                packed: Default::default(),
            };

            let route = Route::new(consumer.endpoint.clone(), output_for_route)
                .with_options(consumer.options.clone())
                .with_handler(context);
            let route_name = claim_collector_route_name(consumer, &consumer_key, |key| {
                handles
                    .get(key)
                    .is_some_and(|handle| handle.outcome().is_none())
            });
            if route_name != collector_route_base(consumer, &consumer_key) {
                tracing::info!(
                    "Route '{}' runs as '{route_name}', because another route has its name",
                    consumer.name
                );
            }
            let handle = match route.run(&route_name).await {
                Ok(handle) => handle,
                Err(e) => {
                    // Not running: the name must not point at this consumer.
                    release_collector_route(&consumer_key);
                    return Err(e);
                }
            };
            self.metrics
                .replace(&consumer_key, sequence_counter, started_at)
                .await;
            handles.insert(consumer_key, handle);
        }
        Ok(())
    }
}
