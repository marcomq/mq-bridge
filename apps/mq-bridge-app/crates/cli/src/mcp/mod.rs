//  mq-bridge-app — MCP server mode (`mqb mcp`).
//
//  A lean, protocol-agnostic MCP server built directly on the `mq_bridge`
//  library. Unlike a fixed-config server, every tool takes the source/target
//  endpoint as JSON, so the model can publish to, and run routes between, any of
//  the supported connectors ad hoc.
//
//  Tools: `publish`, `start_route`, `list_routes`, `route_status`, `stop_route`,
//  `bridge_status`.

use mq_bridge_app::mq_bridge::{
    CanonicalMessage, Passthrough, Publisher, Sent, SentBatch,
    models::{Endpoint, EndpointType, Route},
    route::{RouteHandle, RouteOutcome},
};
use mq_bridge_app::route_metrics::{
    CAPTURE_SOURCE_KEY, CAPTURE_TIME_KEY, CountingObserver, MessageCapture, RouteMetrics,
    RouteTiming, format_capture_time,
};
use mq_bridge_app::status_registry::{
    InstanceKind, LocalStatusRegistry, StatusEntity, StatusLease, StatusRoute, StatusSnapshot,
    StatusSummary, list_off_thread,
};
use mq_bridge_app::ui_app::{ConsumerStatusSnapshot, EndpointStatusSnapshot, RouteOutcomeSnapshot};
use rmcp::schemars;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

mod agents;
#[cfg(test)]
mod e2e_tests;
mod results;
mod status;
#[cfg(test)]
mod tests;
mod tool_args;

pub(crate) use agents::*;
use results::*;
use status::*;
use tool_args::*;

/// The MCP server. Holds the routes it has started so it can report and stop them.
#[derive(Clone)]
pub struct BridgeMcp {
    routes: Arc<Mutex<HashMap<String, RunningRoute>>>,
    /// Names that are being started but have no handle yet. A name is reserved
    /// here before the route runs, so two concurrent starts can never both bring
    /// up a route that consumes the same source. Always locked *while holding
    /// the `routes` lock*, so the two together are a single decision.
    starting: Arc<Mutex<HashSet<String>>>,
    /// Publish targets used so far, so they can be reported to the UI's publisher
    /// bar. Holds names and connector types only.
    publishers: PublisherMap,
    /// Message counters and smoothed throughput for the routes and publishers
    /// above. This is the same machinery the web UI uses for its consumers, so
    /// `messages_per_second` means the same thing on both surfaces.
    metrics: RouteMetrics,
    // The router the handler serves; without `--agent-bus` it lacks the agent tools.
    tool_router: ToolRouter<BridgeMcp>,
    /// This server's agent-bus name, claimed by `agent_listen` once its inbox is
    /// actually open. `None` means the inbox was never opened: this process can
    /// still send to other agents, but nothing can reach it.
    agent: Arc<Mutex<Option<String>>>,
    /// Whether `mcp --agent-bus` was given. Off by default: the agent tools are
    /// then not registered at all, so a client that never asked for the bus does
    /// not see it.
    agent_bus: bool,
}

/// A route started via this server. The connector types of its endpoints are
/// kept alongside the handle so status can label the rows it contributes; only
/// the type labels are kept, never the endpoint config.
pub(crate) struct RunningRoute {
    handle: RouteHandle,
    input: String,
    output: String,
    /// How many messages this route was asked to keep. Zero means no capture
    /// buffer was ever created for it, so none must be opened on its behalf.
    capture_last: usize,
}

/// Shared map of routes started via this server, keyed by route name.
type RouteMap = Arc<Mutex<HashMap<String, RunningRoute>>>;

/// Publish targets used via this server, keyed by name, holding the connector
/// type. Only the type is kept — never the endpoint config, which carries URLs
/// and credentials.
type PublisherMap = Arc<Mutex<HashMap<String, String>>>;

#[tool_router]
impl BridgeMcp {
    pub fn new() -> Self {
        Self::with_routes(Arc::new(Mutex::new(HashMap::new())))
    }

    /// Builds a server that shares an existing route map. Used by the HTTP
    /// transport so every session sees (and can stop) the same routes.
    pub fn with_routes(routes: RouteMap) -> Self {
        let metrics = RouteMetrics::new();
        // Start sampling immediately so a route's rate is available as soon as it
        // runs, rather than only after the first status call.
        metrics.ensure_updater();
        Self {
            routes,
            starting: Arc::new(Mutex::new(HashSet::new())),
            publishers: Arc::new(Mutex::new(HashMap::new())),
            agent: Arc::new(Mutex::new(None)),
            agent_bus: false,
            metrics,
            tool_router: Self::agent_aware_router(false),
        }
    }

    /// Turns the agent bus on, registering `agent_listen` and `agent_send`.
    /// Without it neither tool exists and `server_info` reports no bus.
    pub fn with_agent_bus(mut self, enabled: bool) -> Self {
        self.tool_router = Self::agent_aware_router(enabled);
        self.agent_bus = enabled;
        self
    }

    /// The macro-generated router, minus the agent-bus tools unless asked for.
    fn agent_aware_router(agent_bus: bool) -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        if !agent_bus {
            for tool in AGENT_TOOLS {
                router.remove_route(tool);
            }
        }
        router
    }

    /// Metric keys are shared between routes and publishers, so publishers are
    /// namespaced to keep a publisher from colliding with a same-named route.
    fn publisher_metric_key(name: &str) -> String {
        format!("publisher:{name}")
    }

    /// The current status of every route and publisher, in the shape the UI
    /// expects. Used by the reporting task.
    async fn status_report(&self) -> McpStatusSnapshot {
        let mut routes = HashMap::new();
        for (name, route) in self.routes.lock().await.iter() {
            let handle = &route.handle;
            let status = handle.status();
            let messages = self.metrics.sequence(name).await;
            let (_, average) = elapsed_and_average(messages, self.metrics.timing(name).await);
            routes.insert(
                name.clone(),
                McpRouteStatus {
                    snapshot: report_snapshot(
                        name,
                        status.healthy,
                        status.error.clone(),
                        // Unknown completion reads as "still running": a route we
                        // still hold a handle for was never stopped from here.
                        !route_finished(handle).unwrap_or(false),
                        route_outcome(handle).map(RouteOutcomeSnapshot::from),
                        messages,
                        self.metrics.throughput(name).await,
                    ),
                    input: route.input.clone(),
                    output: route.output.clone(),
                    started_at_ms: self.metrics.started_at_ms(name).await,
                    average_throughput: average.unwrap_or(0.0),
                },
            );
        }

        let mut publishers = HashMap::new();
        for (name, endpoint_type) in self.publishers.lock().await.iter() {
            let key = Self::publisher_metric_key(name);
            publishers.insert(
                name.clone(),
                report_snapshot(
                    endpoint_type,
                    true,
                    None,
                    true,
                    // Publishers have no route task, so nothing ever ends.
                    None,
                    self.metrics.sequence(&key).await,
                    self.metrics.throughput(&key).await,
                ),
            );
        }

        McpStatusSnapshot { routes, publishers }
    }

    /// The same status in registry terms: each route contributes a consumer row
    /// for its input and a publisher row for its output.
    async fn status_snapshot(&self) -> StatusSnapshot {
        let report = self.status_report().await;
        let publisher_endpoints = self.publishers.lock().await.clone();
        let mut consumers: Vec<StatusEntity> = report
            .routes
            .iter()
            .map(|(name, route)| StatusEntity {
                summary: route.summary(),
                ..status_entity(name, &route.input, &route.snapshot)
            })
            .collect();
        let mut publishers: Vec<StatusEntity> = report
            .publishers
            .iter()
            .filter_map(|(name, snapshot)| {
                publisher_endpoints
                    .get(name)
                    .map(|endpoint| status_entity(name, endpoint, snapshot))
            })
            .collect();
        let mut routes: Vec<StatusRoute> = report
            .routes
            .iter()
            .map(|(name, route)| StatusRoute {
                id: name.clone(),
                label: name.clone(),
                input: status_entity(&format!("{name}:input"), &route.input, &route.snapshot),
                output: status_entity(&format!("{name}:output"), &route.output, &route.snapshot),
                summary: route.summary(),
            })
            .collect();
        // The maps above iterate in hash order, so sort: a peer's rows must not
        // reshuffle on every heartbeat.
        consumers.sort_by(|left, right| left.id.cmp(&right.id));
        publishers.sort_by(|left, right| left.id.cmp(&right.id));
        routes.sort_by(|left, right| left.id.cmp(&right.id));
        StatusSnapshot {
            consumers,
            publishers,
            routes,
        }
    }

    #[tool(
        description = "Publish one message or a batch of messages to any endpoint. \
            The endpoint is supplied inline in `publisher` as JSON keyed by type (e.g. \
            {\"kafka\": {\"url\": \"...\", \"topic\": \"...\"}}); this is independent of routes. \
            Provide either `message` or `messages`; each message has a `payload` and optional \
            `metadata` headers (e.g. `kind` for the message type, `correlation_id`). Returns the \
            send outcome (an acknowledgement, or the endpoint's reply for request/reply endpoints). \
            Use it for ad-hoc sends; to move data from a source endpoint, use `start_route`. \
            Messages are written to the external system and cannot be recalled.",
        annotations(read_only_hint = false, open_world_hint = true)
    )]
    async fn publish(
        &self,
        Parameters(args): Parameters<PublishArgs>,
    ) -> Result<CallToolResult, McpError> {
        let endpoint_type = endpoint_type_label(&args.publisher.endpoint_type);
        let target_name = args
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| endpoint_type.clone());

        let publisher = Publisher::new(args.publisher)
            .await
            .map_err(|e| invalid(format!("invalid publisher endpoint: {e}")))?;

        // Register the target and count what goes through it, so the UI's
        // publisher bar can show MCP publish activity the same way it shows
        // consumer throughput.
        self.publishers
            .lock()
            .await
            .entry(target_name.clone())
            .or_insert(endpoint_type);
        let counter = self
            .metrics
            .counter_for(&Self::publisher_metric_key(&target_name))
            .await;

        match (args.message, args.messages) {
            (None, None) => Err(invalid("provide either `message` or `messages`")),
            (Some(_), Some(_)) => Err(invalid("provide only one of `message` or `messages`")),
            (Some(message), None) => {
                let canonical = message.into_canonical()?;
                let sent = publisher
                    .send(canonical)
                    .await
                    .map_err(|e| internal(format!("publish failed: {e}")))?;
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(ok_json(describe_sent(sent)))
            }
            (None, Some(messages)) => {
                if messages.is_empty() {
                    return Err(invalid("`messages` must not be empty"));
                }
                let canonical: Vec<CanonicalMessage> = messages
                    .into_iter()
                    .map(InputMessage::into_canonical)
                    .collect::<Result<_, _>>()?;
                let count = canonical.len();
                let sent = publisher
                    .send_batch(canonical)
                    .await
                    .map_err(|e| internal(format!("batch publish failed: {e}")))?;
                let (summary, had_failures) = describe_sent_batch(sent, count);
                // Count what actually left, not what was offered.
                let delivered = summary
                    .get("sent")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(count as u64);
                counter.fetch_add(delivered, Ordering::Relaxed);
                Ok(if had_failures {
                    err_json(summary)
                } else {
                    ok_json(summary)
                })
            }
        }
    }

    #[tool(
        description = "Generate a copyable, headless `mqb` command for a route. Accepts the same \
            route JSON and tuning overrides as `start_route`, but does not start anything. The \
            command embeds canonical JSON with POSIX shell quoting so fields that have no compact \
            copy-URI representation are preserved. Credential values are replaced by environment \
            variable placeholders and the required variable names are returned separately.",
        annotations(read_only_hint = true)
    )]
    async fn generate_cli_command(
        &self,
        Parameters(args): Parameters<GenerateCliCommandArgs>,
    ) -> Result<CallToolResult, McpError> {
        let name = args
            .name
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "route".to_string());
        let RouteArg {
            mut route,
            concurrency: in_route_concurrency,
            batch_size: in_route_batch_size,
        } = args.route;
        route.options.concurrency = args
            .concurrency
            .or(in_route_concurrency)
            .unwrap_or(crate::default_concurrency());
        route.options.batch_size = args
            .batch_size
            .or(in_route_batch_size)
            .unwrap_or_else(|| crate::default_batch_size(&route.output));

        let mut route = serde_json::to_value(route)
            .map_err(|error| internal(format!("failed to serialize route: {error}")))?;
        route
            .as_object_mut()
            .ok_or_else(|| internal("serialized route is not an object"))?
            .insert("enabled".to_string(), serde_json::Value::Bool(true));
        let config: mq_bridge_app::config::AppConfig =
            serde_json::from_value(serde_json::json!({ "routes": { (name): route } }))
                .map_err(|error| internal(format!("failed to build route config: {error}")))?;
        let export = mq_bridge_app::cli_command::inline_config_command(&config)
            .map_err(|error| internal(error.to_string()))?;
        Ok(ok_json(serde_json::json!({
            "command": export.command,
            "required_env": export.required_env,
        })))
    }

    #[tool(
        description = "Describe the endpoints and middlewares this build supports, the same data as \
            `mqb list --json` / `mqb describe <name> --json`: each endpoint's `endpoint` type (the \
            JSON key `publish`/`start_route` take), URI form, example and typed `params` (also its \
            config fields), and each middleware's params. Pass `name` to narrow it to one entry. \
            Call it before writing `publisher` or `route` JSON for a connector you have not used yet.",
        annotations(read_only_hint = true)
    )]
    async fn describe(
        &self,
        Parameters(args): Parameters<DescribeArgs>,
    ) -> Result<CallToolResult, McpError> {
        tokio::task::spawn_blocking(mq_bridge_app::plugins::discover_installed_plugins)
            .await
            .map_err(|error| internal(error.to_string()))?;
        let catalog = mq_bridge_app::endpoint_catalog::catalog()
            .map_err(|error| internal(error.to_string()))?;
        let catalog = match args.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => {
                let found = mq_bridge_app::endpoint_catalog::matching(catalog, name);
                if found.endpoints.is_empty() && found.middlewares.is_empty() {
                    return Err(invalid(format!(
                        "no endpoint or middleware named '{name}'; omit `name` to list all"
                    )));
                }
                found
            }
            _ => catalog,
        };
        let json = serde_json::to_value(catalog).map_err(|error| internal(error.to_string()))?;
        Ok(ok_json(json))
    }

    #[tool(
        description = "Create and run a route that moves messages from its `input` (source) \
            endpoint to its `output` (sink) endpoint, each keyed by connector type. Supports \
            route options like `concurrency`, `batch_size`, and `exit_on_empty` (drain the source \
            then exit; otherwise the route runs continuously until stopped). Either endpoint may \
            carry a `middlewares` array — `retry`, `dlq`, `deduplication`, `limiter`, `transform`, \
            `compression`, `encryption`, `pack`/`unpack`, `buffer`, `delay`, `timeout`, `weak_join`, `cookie_jar`, `metadata`, `metrics` — \
            e.g. `{\"sqlx\": {...}, \"middlewares\": [{\"retry\": {\"max_attempts\": 3}}]}`. \
            `concurrency`/`batch_size` may be given inside `route` or as top-level arguments \
            — the top-level argument wins, and an unset value becomes the app default: \
            concurrency is the host's available parallelism (4 if unknown), batch_size the one \
            the output endpoint's schema declares, else 1024. Returns the route name for use with wait_route / route_status / \
            stop_route, plus the tuning that took effect.",
        annotations(destructive_hint = true, read_only_hint = false)
    )]
    async fn start_route(
        &self,
        Parameters(args): Parameters<StartRouteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let name = args
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(auto_route_name);
        let capture_last = args.capture_last.unwrap_or(0);

        // Both spellings are accepted, so resolve them in one place, most
        // specific first: the dedicated argument, else the same key written
        // inside `route`, else the app default. Only a value the caller never
        // wrote is replaced — an explicit `1` in either position survives, which
        // it could not if these were read off the deserialized `RouteOptions`
        // (see `RouteArg`).
        let RouteArg {
            mut route,
            concurrency: in_route_concurrency,
            batch_size: in_route_batch_size,
        } = args.route;
        let concurrency = args
            .concurrency
            .or(in_route_concurrency)
            .unwrap_or(crate::default_concurrency());
        let batch_size = args
            .batch_size
            .or(in_route_batch_size)
            .unwrap_or_else(|| crate::default_batch_size(&route.output));
        route.options.concurrency = concurrency;
        route.options.batch_size = batch_size;
        let exit_on_empty = route.options.exit_on_empty;

        // Claim the name before the potentially slow `run()`, then release the
        // locks so other route tools aren't blocked on startup. Reserving up
        // front means a concurrent start for the same name is rejected before it
        // can bring up a second route against the same source.
        {
            let routes = self.routes.lock().await;
            let mut starting = self.starting.lock().await;
            if routes.contains_key(&name) || !starting.insert(name.clone()) {
                return Err(invalid(format!("a route named '{name}' already exists")));
            }
        }

        // Wrap the route in the same counting/capturing handler the web UI puts on
        // its consumer routes, so `route_status` can report a live message rate.
        // The handler forwards every message unchanged unless the sink is `null`.
        let publishes = !matches!(route.output.endpoint_type, EndpointType::Null)
            || !route.output.middlewares.is_empty();
        let input_label = endpoint_type_label(&route.input.endpoint_type);
        let output_label = endpoint_type_label(&route.output.endpoint_type);
        let counter = self.metrics.counter_for(&name).await;
        let capture = (capture_last > 0)
            .then(|| MessageCapture::with_capacity(&capture_topic(&name), capture_last));
        let source_key = name.clone();

        let route = route.with_handler(CountingObserver {
            packed: Default::default(),
            counter,
            capture,
            source_key,
            passthrough: if publishes {
                Passthrough::Forward
            } else {
                Passthrough::Ack
            },
        });

        let handle = match route.run(&name).await {
            Ok(handle) => handle,
            Err(e) => {
                // Startup failed, so release the name for a later retry — and with
                // it the counter created above. Leaving it behind would keep the
                // sampler working on a key no route will ever feed, and a retry
                // under the same name would inherit the failed attempt's start
                // time, so its `elapsed_s` and average rate would cover the
                // startup that never happened. Any capture buffer is dropped for
                // the same reason: it outlives the route in a process-global
                // registry keyed by topic.
                self.metrics.forget(&name).await;
                if capture_last > 0 {
                    MessageCapture::open(&capture_topic(&name)).drain();
                }
                // Release the name last: while it is held, no concurrent `start_route`
                // can create a capture buffer for this topic that the drain above
                // would then throw away.
                self.starting.lock().await.remove(&name);
                return Err(internal(format!("failed to start route '{name}': {e}")));
            }
        };

        // Replace the reservation with the running handle under both locks, so
        // the name is never momentarily free while the route is live.
        let mut routes = self.routes.lock().await;
        self.starting.lock().await.remove(&name);
        routes.insert(
            name.clone(),
            RunningRoute {
                handle,
                input: input_label,
                output: output_label,
                capture_last,
            },
        );

        Ok(ok_json(serde_json::json!({
            "route": name,
            "exit_on_empty": exit_on_empty,
            "capture_last": capture_last,
            // Echo the resolved tuning, so the caller sees what actually took
            // effect rather than inferring it from the precedence rules.
            "concurrency": concurrency,
            "batch_size": batch_size,
        })))
    }

    #[tool(
        description = "List the routes started by this server, with their live connection health, \
            total messages moved, current message rate, and achieved average rate. For one \
            route's full status use `route_status`; for routes of other mq-bridge processes \
            use `bridge_status`.",
        annotations(read_only_hint = true)
    )]
    async fn list_routes(&self) -> Result<CallToolResult, McpError> {
        Ok(ok_json(serde_json::Value::Array(
            self.all_routes_json().await,
        )))
    }

    #[tool(
        description = "Report every mq-bridge process this user is running on this machine — CLI \
            jobs (`mqb copy`, headless configs), other MCP servers, the web UI and the desktop app — \
            with their routes and consumers: connector types, running/healthy, `outcome`, current \
            rate (`throughput`), `average_throughput`, total messages (`message_sequence`), \
            `pending` and `started_at_ms`. Read-only; routes of other processes cannot be stopped \
            from here. The entry whose `pid` equals `current_pid` is this server. Error text of \
            other processes is redacted to `error`.",
        annotations(read_only_hint = true)
    )]
    async fn bridge_status(&self) -> Result<CallToolResult, McpError> {
        let registry = LocalStatusRegistry::new()
            .map_err(|error| invalid(format!("local status registry unavailable: {error}")))?;
        Ok(ok_json(bridge_status_json(&registry).await))
    }

    #[tool(
        description = "Report this MCP server's build identity: crate `version`, `git_hash` (with a \
            `-dirty` suffix if the working tree had uncommitted changes at build time), build \
            `profile` (debug/release), and `build_time`. Use it to confirm which binary is actually \
            running before trusting throughput numbers.",
        annotations(read_only_hint = true)
    )]
    async fn server_info(&self) -> Result<CallToolResult, McpError> {
        let mut info = serde_json::json!({
            "name": "mq-bridge-app",
            "version": env!("CARGO_PKG_VERSION"),
            "git_hash": option_env!("MQB_GIT_HASH").unwrap_or("unknown"),
            "profile": option_env!("MQB_BUILD_PROFILE").unwrap_or("unknown"),
            "build_time": option_env!("MQB_BUILD_TIME").unwrap_or("unknown"),
        });
        // Without `--agent-bus` there is nothing to report and no reason to scan
        // the agents directory for peers.
        if self.agent_bus {
            let agent = self.agent.lock().await.clone();
            info["agent_bus"] = serde_json::json!({
                "listening_as": agent.clone(),
                "inbox_route": agent.as_ref().map(|_| AGENT_INBOX_ROUTE),
                "agents_dir": agents_dir().ok().map(|d| d.to_string_lossy().into_owned()),
                "peers": agent_peers(),
            });
        }
        Ok(ok_json(info))
    }

    #[tool(
        description = "Open this server's agent inbox so other agents on this machine can send it \
            messages, and tail it for the rest of the session. Only exists when the server was \
            started with `--agent-bus`, and off until called — nothing can reach this agent \
            before that. `name` is what peers address it by. Messages are then \
            collected with `route_messages` on route `agent-inbox`; reads are destructive, and \
            only the last `capture_last` (default 200) are held — the durable inbox is drained \
            into that buffer, so mail beyond it is discarded, not queued. By \
            default the inbox is a local directory under `$MQB_AGENTS_DIR` (default \
            `~/.mqb-agents`), which any process able to write a file can post to; pass `input` to \
            receive over a broker instead. Calling it twice is an error — one inbox per server.",
        annotations(destructive_hint = false, read_only_hint = false)
    )]
    async fn agent_listen(
        &self,
        Parameters(args): Parameters<AgentListenArgs>,
    ) -> Result<CallToolResult, McpError> {
        let dir = agent_dir(&args.name)?;
        // Held for the whole call, so two concurrent listens serialize rather than
        // both starting a route. The name is written only once the inbox is open:
        // claiming it up front would burn it for the session if the start failed.
        let mut claim = self.agent.lock().await;
        if let Some(existing) = claim.as_deref() {
            return Err(invalid(format!(
                "this server already listens as '{existing}'"
            )));
        }

        let custom_input = args.input.is_some();
        let input = match args.input {
            Some(endpoint) => endpoint,
            None => {
                create_inbox(&dir).map_err(|e| {
                    internal(format!("could not create inbox {}: {e}", dir.display()))
                })?;
                agent_spool_endpoint(&dir, false)?
            }
        };

        // Concurrency 1 keeps the mailbox in the order it was written; an inbox
        // is not a throughput problem.
        let start = serde_json::json!({
            "name": AGENT_INBOX_ROUTE,
            "route": { "input": input, "output": { "null": null } },
            "concurrency": 1,
            "capture_last": args.capture_last.unwrap_or(AGENT_INBOX_CAPTURE),
        });
        let start: StartRouteArgs = serde_json::from_value(start)
            .map_err(|e| internal(format!("could not build the inbox route: {e}")))?;
        let result = self.start_route(Parameters(start)).await?;
        if result.is_error.unwrap_or(false) {
            return Ok(result);
        }
        *claim = Some(args.name.trim().to_string());

        Ok(ok_json(serde_json::json!({
            "listening_as": args.name.trim(),
            "inbox_route": AGENT_INBOX_ROUTE,
            // A custom `input` is the inbox in that case; the local directory the
            // name maps to has nothing to do with where the mail comes from.
            "inbox": (!custom_input).then(|| dir.to_string_lossy()),
            "read_with": format!("route_messages {{\"name\": \"{AGENT_INBOX_ROUTE}\"}}"),
            "peers": agent_peers(),
        })))
    }

    #[tool(
        description = "Send a message to another agent's inbox on this machine. Always available: \
            sending needs no opt-in, because it only writes into a mailbox the recipient chose to \
            open with `agent_listen`. `to` is the peer's name — `server_info` lists the peers that \
            have an inbox and which are currently listening. Delivery is a single atomically \
            written file, so a peer that is not running collects the message when it next listens. \
            Pass `output` instead of `to` to reach an agent over a broker rather than this \
            filesystem. A sender that has not called `agent_listen` is delivered as \
            `from: \"unnamed\"` and cannot be replied to."
    )]
    async fn agent_send(
        &self,
        Parameters(args): Parameters<AgentSendArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (endpoint, target) = match (args.output, args.to) {
            (Some(endpoint), to) => {
                let label = to.unwrap_or_else(|| endpoint_type_label(&endpoint.endpoint_type));
                (endpoint, label)
            }
            (None, Some(to)) => {
                let dir = agent_dir(&to)?;
                if !dir.is_dir() {
                    return Err(invalid(format!(
                        "no agent '{to}' has an inbox here; `server_info` lists the ones that do"
                    )));
                }
                (agent_spool_endpoint(&dir, true)?, to)
            }
            (None, None) => return Err(invalid("provide `to` (an agent name) or `output`")),
        };

        // A sender that never opened an inbox has no name to reply to.
        let from = self.agent.lock().await.clone();
        // The envelope is the payload, so a recipient reading raw files — with no
        // mq-bridge at all — still learns who sent it and when.
        let envelope = serde_json::json!({
            "from": from.as_deref().unwrap_or("unnamed"),
            "to": target,
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            "message": args.message,
        });
        let publish = serde_json::json!({
            "publisher": endpoint,
            "message": { "payload": envelope },
            "name": format!("agent:{target}"),
        });
        let publish: PublishArgs = serde_json::from_value(publish)
            .map_err(|e| internal(format!("could not build the agent send: {e}")))?;
        self.publish(Parameters(publish)).await
    }

    #[tool(
        description = "Report the live status of one route (by `name`) or all routes: connection \
            health, whether it has finished, the total number of messages it has moved and how many \
            of them it `dropped` (see `wait_route`), its current \
            rate (`messages_per_second`), and the rate it achieved overall \
            (`average_messages_per_second` over `elapsed_s`). Quote the average for a finished job: \
            the current rate decays to ~0 once a route stops moving data. To wait for a job to \
            finish, call `wait_route` once instead of polling this.",
        annotations(read_only_hint = true)
    )]
    async fn route_status(
        &self,
        Parameters(args): Parameters<RouteStatusArgs>,
    ) -> Result<CallToolResult, McpError> {
        match args.name {
            Some(name) => {
                let routes = self.routes.lock().await;
                let Some(route) = routes.get(&name) else {
                    return Err(invalid(format!("no route named '{name}'")));
                };
                let entry = route_entry_json(
                    &name,
                    &route.handle,
                    self.metrics.sequence(&name).await,
                    self.metrics.throughput(&name).await,
                    self.metrics.timing(&name).await,
                );
                Ok(ok_json(entry))
            }
            None => Ok(ok_json(serde_json::Value::Array(
                self.all_routes_json().await,
            ))),
        }
    }

    #[tool(
        description = "Block until a route finishes, then report how it ended. Use this instead of \
            polling `route_status` for a job started with `exit_on_empty`: it costs one tool call \
            regardless of how long the job runs. Returns `finished` (false if `timeout_ms` elapsed \
            first — the route is left running), the `outcome`, the total messages moved and the \
            rate achieved. An `outcome` of `failed` carries the cause in `error`. `dropped` counts \
            the messages that never arrived (a sink refused them for good and no `dlq` took them, \
            or a `transform` schema rejected them): a `completed` route with `dropped` above 0 \
            lost them, and `error` says why. Default timeout \
            60000 ms, maximum 18000000 ms.",
        annotations(read_only_hint = true)
    )]
    async fn wait_route(
        &self,
        Parameters(args): Parameters<WaitRouteArgs>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = Duration::from_millis(
            args.timeout_ms
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
                .min(MAX_WAIT_TIMEOUT_MS),
        );

        // The engine exposes completion as a poll (`RouteHandle::outcome`), not a
        // notification, so this polls too — but server-side, at a tick the client
        // never pays for. The route lock is held only for the check, so
        // `stop_route` and the other tools stay responsive while a wait is parked.
        let started = tokio::time::Instant::now();
        let deadline = started + timeout;
        // The route's error is read under the same lock as its outcome: a bare
        // `outcome: "failed"` says nothing about *why*, and the caller would have
        // to follow up with `route_status` to find out. The CLI already prints
        // the cause on a permanent error, so dropping it here made the two
        // interfaces disagree about the same failure.
        let mut dropped_so_far;
        let (outcome, error, dropped) = loop {
            {
                let routes = self.routes.lock().await;
                let Some(route) = routes.get(&args.name) else {
                    return Err(invalid(format!("no route named '{}'", args.name)));
                };
                if let Some(outcome) = route.handle.outcome() {
                    break (
                        Some(outcome),
                        route.handle.status().error,
                        route.handle.dropped().rows,
                    );
                }
                dropped_so_far = route.handle.dropped().rows;
            }
            if tokio::time::Instant::now() >= deadline {
                break (None, None, dropped_so_far);
            }
            tokio::time::sleep(WAIT_POLL_INTERVAL.min(deadline - tokio::time::Instant::now()))
                .await;
        };

        let messages = self.metrics.sequence(&args.name).await;
        let timing = self.metrics.timing(&args.name).await;
        let (elapsed_s, average_messages_per_second) = elapsed_and_average(messages, timing);
        Ok(ok_json(serde_json::json!({
            "route": args.name,
            "finished": outcome.is_some(),
            "outcome": outcome,
            "error": error,
            "waited_ms": started.elapsed().as_millis() as u64,
            "messages": messages,
            "dropped": dropped,
            "elapsed_s": elapsed_s,
            "average_messages_per_second": average_messages_per_second,
        })))
    }

    #[tool(
        description = "Return the most recent messages captured on a route, newest last. Only \
            routes started with `capture_last` capture anything. Reads are destructive: each \
            message is returned once, so repeated calls yield only what arrived since the last \
            call.",
        // Not read-only: draining consumes the buffer, so a client must not
        // auto-approve this the way it may auto-approve a true reader.
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn route_messages(
        &self,
        Parameters(args): Parameters<RouteNameArg>,
    ) -> Result<CallToolResult, McpError> {
        let captures = match self.routes.lock().await.get(&args.name) {
            Some(route) => route.capture_last > 0,
            None => return Err(invalid(format!("no route named '{}'", args.name))),
        };

        // `MessageCapture::open` creates the buffer if it is missing, so a route
        // started without `capture_last` must not go through it at all.
        let messages: Vec<serde_json::Value> = if captures {
            MessageCapture::open(&capture_topic(&args.name))
                .drain()
                .into_iter()
                .map(captured_message_json)
                .collect()
        } else {
            Vec::new()
        };

        Ok(ok_json(serde_json::json!({
            "route": args.name,
            "count": messages.len(),
            "messages": messages,
        })))
    }

    #[tool(
        description = "Stop a route started by this server, by `name`. Use it to end a continuous \
            route or abandon a drain; a route started with `exit_on_empty` stops by itself, so \
            wait for it with `wait_route` instead. Sends the shutdown signal and returns without \
            waiting for the route to exit; the route is removed from `list_routes`, and messages \
            captured for `route_messages` but not yet read are discarded (their count is \
            returned). Returns the total messages it moved plus the rate it achieved \
            (`average_messages_per_second` over `elapsed_s`).",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn stop_route(
        &self,
        Parameters(args): Parameters<RouteNameArg>,
    ) -> Result<CallToolResult, McpError> {
        let route = self.routes.lock().await.remove(&args.name);
        match route {
            Some(route) => {
                route.handle.stop().await;
                let messages = self.metrics.sequence(&args.name).await;
                // Read the timing before forgetting the route: this is the last
                // chance to report what it achieved.
                let timing = self.metrics.timing(&args.name).await;
                let (elapsed_s, average_messages_per_second) =
                    elapsed_and_average(messages, timing);
                self.metrics.forget(&args.name).await;
                // Capture buffers live in a process-global registry keyed by
                // topic and outlive the route, so anything still buffered would
                // otherwise resurface as the first `route_messages` result of the
                // next route that reuses this name.
                let dropped = if route.capture_last > 0 {
                    MessageCapture::open(&capture_topic(&args.name))
                        .drain()
                        .len()
                } else {
                    0
                };
                Ok(ok_json(serde_json::json!({
                    "stopped": args.name,
                    "messages": messages,
                    "elapsed_s": elapsed_s,
                    "average_messages_per_second": average_messages_per_second,
                    "discarded_captured_messages": dropped,
                })))
            }
            None => Err(invalid(format!("no route named '{}'", args.name))),
        }
    }

    /// Every known route with its health and live counters, sorted by name so
    /// repeated calls are stable.
    async fn all_routes_json(&self) -> Vec<serde_json::Value> {
        let routes = self.routes.lock().await;
        let mut entries: Vec<serde_json::Value> = Vec::with_capacity(routes.len());
        for (name, route) in routes.iter() {
            entries.push(route_entry_json(
                name,
                &route.handle,
                self.metrics.sequence(name).await,
                self.metrics.throughput(name).await,
                self.metrics.timing(name).await,
            ));
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        entries
    }
}

impl Default for BridgeMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BridgeMcp {
    fn get_info(&self) -> ServerConfig {
        // `Implementation` is `#[non_exhaustive]`, so build via Default then set fields.
        let mut server_info = Implementation::default();
        server_info.name = "mq-bridge-app".to_string();
        server_info.version = env!("CARGO_PKG_VERSION").to_string();

        // The agent tools are not registered without `--agent-bus`, so describing
        // them there would advertise tools the client cannot call.
        let agent_bus = if self.agent_bus {
            AGENT_BUS_INSTRUCTIONS
        } else {
            ""
        };

        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(server_info)
            .with_instructions([INSTRUCTIONS, agent_bus].concat())
    }
}

const INSTRUCTIONS: &str = "mq-bridge: a universal, protocol-agnostic message and data bridge. Move data between \
     any of the supported endpoints (postgres, kafka, nats, mqtt, mongodb, redis, ibm-mq, \
     http, files, and more) ad hoc. `publish` and `start_route` take the endpoint(s) \
     inline as JSON keyed by type, e.g. {\"kafka\": {\"url\": \"...\", \"topic\": \
     \"...\"}}. Use `publish` to \
     send messages to the endpoint given in `publisher`; `start_route` to move messages from a source (`input`) to \
     a sink (`output`), optionally setting `exit_on_empty` to drain-then-exit; and \
     `list_routes` / `route_status` / `stop_route` to manage running routes. Prefer \
     `wait_route` over polling `route_status` for a drain-then-exit job: it is one call \
     however long the job runs. `bridge_status` shows what every mq-bridge process on \
     this machine is running, not only this server. Either endpoint may carry a `middlewares` array (retry, \
     dlq, deduplication, limiter, transform, compression, encryption, ...) to add delivery \
     behaviour without changing the route. `describe` lists each endpoint type and \
     middleware with its typed params. Apache Pulsar is available once its plugin is \
     installed (`mq-bridge-pulsar`), but is not one of the endpoint variants in the tool schema: address it as {\"custom\": {\"name\": \
     \"pulsar\", \"config\": {\"url\": \"pulsar://host:6650\", \"topic\": \"...\", \
     \"subscription\": \"...\", \"initial_position\": \"earliest\"}}}. A source needs \
     `initial_position: earliest` to read a topic's existing backlog; the default \
     (`latest`) only sees messages published after the subscription is created.";

/// A process-unique name for an auto-named route. A monotonic counter avoids the
/// collisions a timestamp can produce for near-simultaneous starts.
fn auto_route_name() -> String {
    static ROUTE_SEQ: AtomicU64 = AtomicU64::new(1);
    format!("mcp-route-{}", ROUTE_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Default and ceiling for `wait_route`'s timeout. The ceiling keeps a client's
/// own request timeout, not the server, from being what ends a long wait.
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 60_000;

const MAX_WAIT_TIMEOUT_MS: u64 = 18_000_000;

/// How often `wait_route` re-checks a route for completion. Matches the poll the
/// bench client used: fine enough not to distort a sub-second job, coarse enough
/// not to perturb the run it is observing.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Entry point for the `mcp` subcommand.
///
/// Status publication is on by default. The legacy flag is retained as a
/// disable switch for clients that need a quiet process.
pub async fn run(
    transport: String,
    bind: Option<String>,
    allowed_hosts: Vec<String>,
    report_to_ui: bool,
    agent_bus: bool,
    workspace_path: String,
) -> anyhow::Result<()> {
    let server = BridgeMcp::new().with_agent_bus(agent_bus);
    // Held for the lifetime of the transport; dropping it removes the lease,
    // including on the `bail!` below.
    let _lease = report_to_ui
        .then(|| {
            let server = server.clone();
            StatusLease::spawn(
                InstanceKind::Mcp,
                env!("CARGO_PKG_VERSION"),
                &workspace_path,
                move || {
                    let server = server.clone();
                    async move { server.status_snapshot().await }
                },
            )
        })
        .flatten();

    match transport.as_str() {
        "stdio" => run_stdio(server).await,
        "http" => {
            let bind = bind.unwrap_or_else(|| "127.0.0.1:9092".to_string());
            run_http(server, bind, allowed_hosts).await
        }
        other => anyhow::bail!("unknown --transport '{other}' (expected 'stdio' or 'http')"),
    }
}

async fn run_stdio(server: BridgeMcp) -> anyhow::Result<()> {
    info!("MCP server starting on stdio");
    let service = server.serve(rmcp::transport::stdio()).await?;
    tokio::select! {
        result = service.waiting() => { result?; }
        _ = crate::shutdown_requested() => {}
    }
    Ok(())
}

/// Origins of web pages that may call the HTTP transport; clients that aren't browsers send none.
const LOCAL_ORIGINS: [&str; 3] = ["http://localhost:*", "http://127.0.0.1:*", "http://[::1]:*"];

/// `Host` values served without `--allowed-host`.
const LOCAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// The token without surrounding whitespace. A blank one counts as none, so an empty variable
/// can't pass for protection.
fn usable_token(value: Option<String>) -> Option<String> {
    value
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// Whether others than this machine may reach the server. An allowed host counts as well: it
/// means that a proxy forwards to a local bind.
fn serves_other_hosts(address: std::net::SocketAddr, allowed_hosts: &[String]) -> bool {
    !allowed_hosts.is_empty() || !address.ip().is_loopback()
}

async fn run_http(
    server: BridgeMcp,
    bind: String,
    allowed_hosts: Vec<String>,
) -> anyhow::Result<()> {
    let token = usable_token(std::env::var("MQB_MCP_TOKEN").ok());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    info!("MCP server listening on http://{bind}/ (streamable HTTP)");
    if token.is_none() && serves_other_hosts(listener.local_addr()?, &allowed_hosts) {
        tracing::warn!(
            "MCP on {bind} has no authentication: anyone who reaches it can use its tools. \
             Set MQB_MCP_TOKEN; the next major version requires it for a non-local --bind"
        );
    }
    serve_http(server, listener, allowed_hosts, token).await
}

/// Whether the request carries `Authorization: Bearer <token>`.
fn has_bearer_token(headers: &hyper::HeaderMap, token: &str) -> bool {
    use subtle::ConstantTimeEq;
    headers
        .get(hyper::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, sent)| {
            scheme.eq_ignore_ascii_case("bearer")
                && bool::from(sent.trim().as_bytes().ct_eq(token.as_bytes()))
        })
}

async fn serve_http(
    server: BridgeMcp,
    listener: tokio::net::TcpListener,
    allowed_hosts: Vec<String>,
    token: Option<String>,
) -> anyhow::Result<()> {
    use http_body_util::{BodyExt, Empty};
    use hyper_util::{
        rt::{TokioExecutor, TokioIo},
        server::conn::auto::Builder,
        service::TowerToHyperService,
    };
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };

    // One shared server across all sessions, so routes, publishers and metrics
    // started in any session are visible to (and stoppable from) every session,
    // and the reporting task sees all of them.
    let service = TowerToHyperService::new(StreamableHttpService::new(
        move || Ok(server.clone()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_allowed_hosts(
                LOCAL_HOSTS
                    .map(String::from)
                    .into_iter()
                    .chain(allowed_hosts),
            )
            .with_allowed_origins(LOCAL_ORIGINS),
    ));
    let token: Option<Arc<str>> = token.map(Into::into);

    loop {
        let io = tokio::select! {
            _ = crate::shutdown_requested() => break,
            accept = listener.accept() => match accept {
                Ok((stream, _)) => TokioIo::new(stream),
                // An accept error must not tear down the server; a lasting one, such as no
                // free file descriptors, must not spin either.
                Err(e) => {
                    tracing::warn!("MCP http accept error: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let (service, token) = (service.clone(), token.clone());
        let service = hyper::service::service_fn(move |request: hyper::Request<_>| {
            let refused = token
                .as_deref()
                .is_some_and(|token| !has_bearer_token(request.headers(), token));
            let service = service.clone();
            async move {
                if refused {
                    let response = hyper::Response::builder()
                        .status(hyper::StatusCode::UNAUTHORIZED)
                        .header(hyper::header::WWW_AUTHENTICATE, "Bearer")
                        .body(Empty::new().boxed());
                    return Ok(response.expect("a static response is valid"));
                }
                hyper::service::Service::call(&service, request).await
            }
        });
        tokio::spawn(async move {
            let _ = Builder::new(TokioExecutor::default())
                .serve_connection(io, service)
                .await;
        });
    }

    Ok(())
}
