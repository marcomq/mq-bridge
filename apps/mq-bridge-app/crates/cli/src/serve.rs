//! Running the configured routes and consumers, headless or with the web UI.

use super::*;

/// Whether this config has nothing to run, and so exists only to be filled in.
///
/// Deliberately checks both collections: a bridge configured purely with
/// `routes:` has no `consumers`, and treating that as unconfigured would stop a
/// real deployment at the UI prompt.
pub(super) fn nothing_to_run(config: &AppConfig) -> bool {
    config.consumers.is_empty() && config.routes.is_empty()
}

/// Asks whether to open the web UI on `addr`, defaulting to no.
///
/// Only a terminal is asked. An unattended run — a shell script, a service
/// unit, CI — answers nothing, and the safe reading of silence is to leave the
/// port closed rather than expose a control surface nobody meant to start.
pub(super) fn ui_prompt(addr: &str) -> bool {
    use std::io::{BufRead, IsTerminal, Write};

    let mut stdin = std::io::stdin().lock();
    if !stdin.is_terminal() {
        println!("      Web UI not started (pass --ui to start it on {addr})");
        return false;
    }
    print!("      Start the web UI on {addr}? [y/N] ");
    // The prompt has no trailing newline, so it sits in the line buffer until flushed.
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if stdin.read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `--drain`: every enabled route needs a source and exits once it is empty.
pub(super) fn drain_all_routes(config: &mut AppConfig) -> anyhow::Result<()> {
    if !config.consumers.iter().any(|consumer| consumer.enabled) {
        anyhow::bail!("--drain: the configuration defines no enabled routes");
    }
    if let Some(consumer) = config.consumers.iter().find(|consumer| {
        consumer.enabled
            && matches!(
                consumer.endpoint.endpoint_type,
                mq_bridge::models::EndpointType::Null
            )
    }) {
        anyhow::bail!("--drain: enabled route '{}' has no source", consumer.name);
    }
    for consumer in &mut config.consumers {
        consumer.options.exit_on_empty = true;
    }
    Ok(())
}

/// Settles the metrics and UI addresses from the flags, the config and the defaults.
pub(super) fn resolve_listen_addrs(config: &mut AppConfig, args: &Args, config_file_path: &str) {
    // When no persisted config file exists (common in http/no-tauri dev mode), ensure
    // UI + metrics are reachable with sane defaults.
    let has_persisted_config = std::path::Path::new(config_file_path).exists();
    let unconfigured = !has_persisted_config || config.consumers.is_empty();
    let mut implicit_metrics_addr = false;
    if let Some(addr) = &args.metrics_addr {
        config.metrics_addr = addr.clone();
    } else if args.no_metrics {
        config.metrics_addr = String::new();
    } else if unconfigured && config.metrics_addr.is_empty() {
        config.metrics_addr = DEFAULT_METRICS_ADDR.to_string();
        implicit_metrics_addr = true;
    }
    // Nobody asked for this port, so a second instance must not fail on it.
    if implicit_metrics_addr && std::net::TcpListener::bind(DEFAULT_METRICS_ADDR).is_err() {
        warn!(
            "{DEFAULT_METRICS_ADDR} is in use, so the Prometheus endpoint is not served; pass --metrics-addr to serve it elsewhere"
        );
        config.metrics_addr = String::new();
    }
    // The UI is a control surface, so its port is the one address never opened
    // implicitly: a `ui_addr` in the config counts as consent, an accidental
    // bare run does not. `--ui` opts in even when a config leaves the address
    // empty; `--no-ui` withdraws that consent even when the config gives one;
    // otherwise the previously automatic default has to be confirmed.
    //
    // The prompt is offered only when there is nothing to run, which is the
    // "start empty and build a config in the UI" case. A config that defines
    // routes or consumers is a deployment: it must never stop at a question.
    if args.no_ui || args.drain {
        config.ui_addr = String::new();
    } else if config.ui_addr.is_empty() {
        // The container image sets this to every interface; a host stays on loopback.
        let default_addr = std::env::var(DEFAULT_UI_ADDR_ENV)
            .ok()
            .filter(|addr| !addr.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_UI_ADDR.to_string());
        if args.ui || (nothing_to_run(config) && ui_prompt(&default_addr)) {
            config.ui_addr = default_addr;
        }
    }
}

pub(super) struct Metrics {
    pub(crate) prom_addr: Option<SocketAddr>,
    pub(crate) handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    /// The exporter's own HTTP listener, when it serves on a separate port.
    pub(crate) task: Option<tokio::task::AbortHandle>,
}

/// Installs the Prometheus recorder when a metrics port or the UI will read it.
pub(super) fn install_metrics(config: &AppConfig) -> anyhow::Result<Metrics> {
    let mut prom_addr = None;
    // Without a metrics port or UI nobody reads the recorder, and building one
    // costs up to 200 ms of `quanta` clock calibration; the macros stay no-ops.
    let builder = metrics_exporter_prometheus::PrometheusBuilder::new();
    let (recorder, task) =
        if !config.metrics_addr.is_empty() && config.metrics_addr != config.ui_addr {
            let addr: SocketAddr = config.metrics_addr.parse().context(format!(
                "Failed to parse metrics listen address: {}",
                config.metrics_addr
            ))?;
            let (recorder, server_future) = builder.with_http_listener(addr).build()?;
            prom_addr = Some(addr);
            (
                Some(recorder),
                Some(tokio::spawn(server_future).abort_handle()),
            )
        } else if !config.ui_addr.is_empty() {
            (Some(builder.build_recorder()), None)
        } else {
            (None, None)
        };
    let handle = recorder.as_ref().map(|recorder| recorder.handle());
    if let Some(recorder) = recorder {
        metrics::set_global_recorder(recorder).context("Failed to install Prometheus recorder")?;
    }
    Ok(Metrics {
        prom_addr,
        handle,
        task,
    })
}

impl Metrics {
    pub(crate) fn start_upkeep(&self) {
        // `metrics-exporter-prometheus` only drains its histogram buckets during
        // upkeep. The `build()` (http-listener) branch in `install_metrics` spawns its own upkeep
        // task, but `build_recorder()` does not, so without this the per-message
        // `queue_message_processing_duration_seconds` samples recorded by mq-bridge
        // accumulate in an unbounded AtomicBucket and slowly leak memory. Drive
        // upkeep manually whenever we built the recorder without a listener.
        if let (Some(upkeep_handle), None) = (self.handle.clone(), &self.task) {
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    upkeep_handle.run_upkeep();
                }
            });
        }

        metrics::describe_gauge!(
            "mq_bridge_app_info",
            "Information about the mq-bridge-app application"
        );
        // Standard Prometheus pattern: use a fixed value of 1.0 for info metrics,
        // encoding the actual data (version, etc.) in the labels.
        metrics::gauge!("mq_bridge_app_info", "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    }
}

pub(super) fn spawn_web_ui(
    config: &AppConfig,
    plugins: &[String],
    prometheus_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    config_file_path: String,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let addr = &config.ui_addr;
    let socket_addr: SocketAddr = addr
        .parse()
        .with_context(|| format!("Failed to parse UI listen address: {}", addr))?;
    let port = socket_addr.port();
    let host = if socket_addr.ip().is_unspecified() {
        "localhost".to_string()
    } else {
        socket_addr.ip().to_string()
    };
    println!(
        r#"      Web UI: http://{}:{}
"#,
        host, port
    );
    info!(
        "Prometheus metrics enabled on Web UI (http://{}/metrics)",
        config.ui_addr
    );
    if !socket_addr.ip().is_loopback() {
        warn!(
            "The web UI has no login and listens on {}: anyone who can reach that address can read and change the configuration, secrets included",
            config.ui_addr
        );
    }

    let web_ui_server = web_ui::start_web_server(
        addr.into(),
        config.clone(),
        plugins.to_vec(),
        prometheus_handle,
        config_file_path,
    );
    Ok(tokio::spawn(web_ui_server))
}

pub(super) struct Headless {
    pub(crate) app: UiApp,
    pub(crate) status: Option<StatusLease>,
    /// Set when every enabled route drains: how many of them failed to start.
    pub(crate) drain_job: Option<usize>,
}

/// Without a UI nobody else owns what the config describes, so the consumers start here.
pub(super) async fn start_headless(
    config: &AppConfig,
    prometheus_handle: Option<metrics_exporter_prometheus::PrometheusHandle>,
    config_file_path: String,
    plugins: &[String],
) -> anyhow::Result<Headless> {
    println!(
        r#"        Starting without UI server
"#
    );
    let workspace_path = config_file_path.clone();
    let app = UiApp::new_with_startup_plugins(
        config.clone(),
        prometheus_handle,
        config_file_path,
        plugins,
    )?
    .with_instance_kind(InstanceKind::Cli);
    let status = cli_status_lease(workspace_path, config.clone(), app.clone());
    let enabled_consumers = config
        .consumers
        .iter()
        .filter(|consumer| consumer.enabled)
        .count();
    let started_consumers = app.start_configured_consumers().await;
    if started_consumers < enabled_consumers {
        warn!("Started {started_consumers} of {enabled_consumers} enabled consumers");
    }
    if enabled_consumers > 0 && started_consumers == 0 {
        anyhow::bail!("none of the {enabled_consumers} enabled consumers could be started");
    }
    // Every enabled route drains, so the run is a batch job that ends with them.
    let all_drain = config
        .consumers
        .iter()
        .filter(|consumer| consumer.enabled)
        .all(|consumer| consumer.options.exit_on_empty);
    let drain_job =
        (enabled_consumers > 0 && all_drain).then(|| enabled_consumers - started_consumers);
    Ok(Headless {
        app,
        status,
        drain_job,
    })
}

pub(super) async fn stop_all_routes(
    app: Option<&UiApp>,
    web_ui: Option<&mut tokio::task::JoinHandle<anyhow::Result<()>>>,
) {
    let shutdown_task = async {
        let consumers = match app {
            Some(app) => app.stop_all_consumers().await,
            None => 0,
        };
        // The web UI stops its own consumers on the shutdown signal, then ends.
        if let Some(web_ui) = web_ui {
            let _ = web_ui.await;
        }
        let stopped = consumers + mq_bridge::shutdown::stop_all_routes().await.len();
        if stopped > 0 {
            info!("Stopped {stopped} routes.");
        }
    };

    if tokio::time::timeout(Duration::from_secs(10), shutdown_task)
        .await
        .is_err()
    {
        warn!("Graceful shutdown timed out after 10 seconds. Forcing shutdown.");
    } else {
        info!("All routes stopped gracefully.");
    }
}

/// Waits until every started headless route has ended, then judges the run the
/// way `copy --drain` does.
pub(super) async fn routes_drained(app: &UiApp, unstarted: usize) -> anyhow::Result<()> {
    loop {
        let outcomes = app.consumer_outcomes().await;
        if outcomes.iter().all(|(_, outcome, _)| outcome.is_some()) {
            return drain_result(&outcomes, unstarted);
        }
        tokio::time::sleep(COPY_POLL_INTERVAL).await;
    }
}

/// A drained run failed if a route failed, did not start, or left an error behind.
pub(super) fn drain_result(
    outcomes: &[(
        String,
        Option<mq_bridge::route::RouteOutcome>,
        Option<String>,
    )],
    unstarted: usize,
) -> anyhow::Result<()> {
    use mq_bridge::route::RouteOutcome;

    let mut problems: Vec<String> = outcomes
        .iter()
        .filter_map(|(name, outcome, error)| match (outcome, error) {
            (_, Some(error)) => Some(format!("route '{name}': {error}")),
            (Some(RouteOutcome::Failed), None) => {
                Some(format!("route '{name}' failed: no error reported"))
            }
            _ => None,
        })
        .collect();
    if unstarted > 0 {
        problems.push(format!("{unstarted} route(s) did not start"));
    }
    if !problems.is_empty() {
        anyhow::bail!("not every route drained cleanly: {}", problems.join("; "));
    }
    Ok(())
}

/// Advertises a headless run: the configured entities, with running state read
/// from the live route registry rather than assumed.
pub(super) fn cli_status_lease(
    workspace_path: String,
    config: AppConfig,
    app: UiApp,
) -> Option<StatusLease> {
    let heartbeat_config = config.clone();
    StatusLease::spawn(
        InstanceKind::Cli,
        env!("CARGO_PKG_VERSION"),
        &workspace_path,
        move || {
            let config = heartbeat_config.clone();
            let app = app.clone();
            async move {
                let running = mq_bridge::list_routes();
                let is_running = |name: &str| running.iter().any(|route| route == name);
                let mut tracked = app.tracked_consumer_summaries().await;
                StatusSnapshot {
                    consumers: config
                        .consumers
                        .iter()
                        .map(|consumer| {
                            let id = consumer_runtime_key(consumer);
                            // No handle (not started here): the route registry decides.
                            let summary = tracked.remove(&id).unwrap_or_else(|| {
                                let running =
                                    collector_route_name(&id).is_some_and(|name| is_running(&name));
                                StatusSummary {
                                    running,
                                    healthy: running,
                                    ..Default::default()
                                }
                            });
                            StatusEntity {
                                label: consumer.name.clone(),
                                endpoint: endpoint_type_label(&consumer.endpoint.endpoint_type)
                                    .to_string(),
                                summary,
                                id,
                            }
                        })
                        .collect(),
                    publishers: config
                        .publishers
                        .iter()
                        .map(|publisher| StatusEntity {
                            id: publisher.id.clone(),
                            label: publisher.name.clone(),
                            endpoint: endpoint_type_label(&publisher.endpoint.endpoint_type)
                                .to_string(),
                            summary: StatusSummary::default(),
                        })
                        .collect(),
                    routes: running
                        .iter()
                        // Collector routes are already listed as consumers above.
                        .filter(|name| collector_consumer_key(name).is_none())
                        .map(|name| route_entity(name, &config))
                        .collect(),
                }
            }
        },
    )
}

/// A running route as a linked input/output pair.
pub(super) fn route_entity(name: &str, config: &AppConfig) -> StatusRoute {
    let summary = StatusSummary {
        running: true,
        healthy: true,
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
        id: name.to_string(),
        label: name.to_string(),
        input: StatusEntity {
            id: format!("{name}:input"),
            label: name.to_string(),
            endpoint: input.to_string(),
            summary: summary.clone(),
        },
        output: StatusEntity {
            id: format!("{name}:output"),
            label: name.to_string(),
            endpoint: output.to_string(),
            summary: summary.clone(),
        },
        summary,
    }
}
