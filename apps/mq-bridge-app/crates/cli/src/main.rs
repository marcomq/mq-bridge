//  mq-bridge-app
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use anyhow::Context;
use clap::{Parser, Subcommand};
use mq_bridge_app::{
    config::{AppConfig, config_file_path, load_config},
    copy_pipeline,
    endpoint_uri::{endpoint_from_uri, make_listen_address},
    mq_bridge,
    route_metrics::next_route_metric_sample,
    status_registry::{
        InstanceKind, StatusEntity, StatusLease, StatusRoute, StatusSnapshot, StatusSummary,
        endpoint_type_label, now_ms,
    },
    ui_app::{UiApp, collector_consumer_key, collector_route_name, consumer_runtime_key},
    web_ui,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;

mod args;
mod catalog_cmd;
mod checkpoint_cmd;
mod copy_cmd;
mod logging;
mod mcp;
mod mcp_install;
#[cfg(feature = "plugin-install")]
mod plugin_install;
mod serve;
mod status_cmd;

use args::*;
use copy_cmd::*;
use logging::*;
use serve::*;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(test)]
pub(crate) use mq_bridge_app::config::DEFAULT_BATCH_SIZE;

pub(crate) use mq_bridge_app::config::{default_batch_size, default_concurrency};

/// Address the web UI falls back to when the config names none. Only ever
/// applied after an explicit `--ui` or a `y` from [`ui_prompt`].
const DEFAULT_UI_ADDR: &str = "127.0.0.1:9091";

/// Replaces [`DEFAULT_UI_ADDR`] for `--ui` and the start prompt, not a configured `ui_addr`.
const DEFAULT_UI_ADDR_ENV: &str = "MQB_UI_DEFAULT_ADDR";

/// Address the Prometheus endpoint falls back to when the config names none.
///
/// Loopback, not `0.0.0.0`: metrics are read-only but still describe the routes
/// and endpoints in use, and a bare run on a laptop should not publish that to
/// the local network. Deployments that scrape from another host set the address
/// explicitly — the Docker image does exactly that in its `CMD`.
const DEFAULT_METRICS_ADDR: &str = "127.0.0.1:9090";

/// Loads `--plugin` libraries. Called per subcommand rather than once up front
/// so it runs after that command installed its logging — the loader logs what
/// it registered, and before a subscriber exists those lines go nowhere.
fn load_cli_plugins(paths: &[String]) -> anyhow::Result<()> {
    install_signal_handlers();
    mq_bridge_app::plugins::load_trusted_plugins(paths, &std::collections::HashMap::new())?;
    Ok(())
}

/// Registers SIGINT and SIGTERM before any plugin loads (see
/// [`mq_bridge::shutdown::install_signal_handlers`]); a second signal force-exits.
fn install_signal_handlers() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        if let Err(e) =
            mq_bridge::shutdown::install_signal_handlers(|code| std::process::exit(code))
        {
            warn!("Failed to install shutdown signal handlers: {e}");
        }
    });
}

/// Resolves once SIGINT or SIGTERM has been received, including before this call.
pub(crate) async fn shutdown_requested() {
    install_signal_handlers();
    mq_bridge::shutdown::shutdown_requested().await;
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    // Initialize the default crypto provider for rustls (required for rustls 0.23.0+)
    // This allows mq-bridge to create TLS configurations for secure endpoints.
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    mq_bridge::plugin::enable_plugin_discovery();
    mq_bridge_app::open_files::raise_open_file_limit();

    let mut args = Args::parse();
    if let Some(command) = args.command.take() {
        return run_command(command, args).await;
    }
    if let Some(schema_path) = &args.schema {
        return write_schema(schema_path);
    }

    // The UI saves to this path, and an init source fills it; otherwise a missing file is a typo.
    if let Some(path) = &args.config {
        let has_other_source = args.ui
            || args.init_config.is_some()
            || args.init_config_str.is_some()
            || args.config_str.is_some()
            || ["INIT_CONFIG_FILE", "INIT_CONFIG_STRING", "CONFIG_STRING"]
                .iter()
                .any(|name| std::env::var_os(name).is_some());
        if !has_other_source && !std::path::Path::new(path).exists() {
            anyhow::bail!("configuration file '{path}' does not exist");
        }
    }
    let (mut config, config_file_path): (AppConfig, String) = load_config(
        args.config.take(),
        args.init_config.take(),
        args.init_config_str.take(),
        args.config_str.take(),
    )
    .context("Failed to load configuration")?;
    init_logging(&config, args.color);
    load_cli_plugins(&args.plugins)?;
    mq_bridge_app::plugins::load_trusted_plugins(&config.plugins, &config.env_vars)?;
    if args.drain {
        drain_all_routes(&mut config)?;
    }
    println!(
        r#"
      ┌────── mq-bridge-app ──────┐
──────┴───────────────────────────┴──────"#
    );
    resolve_listen_addrs(&mut config, &args, &config_file_path);

    let metrics = install_metrics(&config)?;
    #[cfg(feature = "otel")]
    let otel_guard = mq_bridge_app::otel_export::init_from_env()
        .context("Failed to install OpenTelemetry OTLP exporter")?;
    metrics.start_upkeep();

    // Headless only: with a web UI running, its own `UiApp` owns the lease and
    // publishes richer state, so a second lease for the same process would just
    // duplicate every row.
    let mut cli_status = None;
    // Headless, this owns the consumers it started: dropping the app stops their
    // routes, so it has to live until shutdown. With a UI, `start_web_server`
    // owns them for as long as it serves.
    let mut headless_app = None;
    // Headless and all routes drain: how many of them failed to start.
    let mut drain_job = None;
    let web_ui_handle = if !config.ui_addr.is_empty() {
        Some(spawn_web_ui(
            &config,
            &args.plugins,
            metrics.handle,
            config_file_path,
        )?)
    } else {
        let headless =
            start_headless(&config, metrics.handle, config_file_path, &args.plugins).await?;
        cli_status = headless.status;
        drain_job = headless.drain_job;
        headless_app = Some(headless.app);
        None
    };
    if let Some(addr) = metrics.prom_addr {
        info!("Prometheus exporter listening on http://{}", addr);
    }

    if config.consumers.is_empty() {
        if config.ui_addr.is_empty() {
            warn!("Nothing to run: this config defines no routes or consumers.");
        } else {
            warn!("No consumers configured. Waiting for configuration via Web UI.");
        }
    }

    info!("Bridge running. Waiting for signal.");

    let mut drained = Ok(());
    tokio::select! {
        _ = shutdown_requested() => {},
        result = async {
            match (&headless_app, drain_job) {
                (Some(app), Some(unstarted)) => routes_drained(app, unstarted).await,
                _ => std::future::pending().await,
            }
        } => {
            info!("Every route has drained.");
            drained = result;
        },
    }

    info!("Shutdown signal received. Broadcasting to all tasks...");

    // The lease holds a clone of the app, so it goes first. The app's routes are not in
    // the library's registry: it stops them and waits for each, hooks included.
    drop(cli_status);
    let mut web_ui_handle = web_ui_handle;
    stop_all_routes(headless_app.as_ref(), web_ui_handle.as_mut()).await;
    drop(headless_app);

    // Abort the metrics task if it's running. It doesn't support graceful shutdown.
    if let Some(task) = metrics.task {
        task.abort();
    }
    if let Some(handle) = web_ui_handle {
        handle.abort();
    }

    #[cfg(feature = "otel")]
    drop(otel_guard);

    info!("Shutdown complete.");

    drained
}

/// Runs a subcommand; these load their own configuration, or none.
async fn run_command(command: Command, args: Args) -> anyhow::Result<()> {
    match command {
        Command::Copy(copy_args) => {
            init_copy_logging(args.color, copy_args.verbose);
            load_cli_plugins(&args.plugins)?;
            run_copy(copy_args, StopWhen::SourceDrained).await
        }
        Command::AgentListen(listen_args) => {
            init_copy_logging(args.color, listen_args.verbose);
            load_cli_plugins(&args.plugins)?;
            run_agent_listen(listen_args).await
        }
        Command::Mcp(mcp_args) => {
            // The install actions configure clients and exit; only the bare
            // `mcp` command actually serves.
            match mcp_args.action {
                Some(McpAction::Install {
                    client,
                    local,
                    print_config,
                    agent_bus,
                }) => {
                    return if print_config {
                        mcp_install::print_config(agent_bus)
                    } else {
                        mcp_install::install(client, local, agent_bus)
                    };
                }
                Some(McpAction::Uninstall { client, local }) => {
                    return mcp_install::uninstall(client, local);
                }
                Some(McpAction::Status { local }) => return mcp_install::status(local),
                None => {}
            }

            // stdio transport uses stdout as the MCP channel, so logs must go to stderr.
            init_mcp_logging(args.color);
            load_cli_plugins(&args.plugins)?;
            let workspace_path = config_file_path(args.config);
            mcp::run(
                mcp_args.transport,
                mcp_args.bind,
                mcp_args.allowed_hosts,
                mcp_args.report_to_ui && !mcp_args.no_report_to_ui,
                mcp_args.agent_bus,
                workspace_path,
            )
            .await
        }
        Command::Checkpoint(checkpoint_args) => {
            init_copy_logging(args.color, checkpoint_args.verbose());
            load_cli_plugins(&args.plugins)?;
            checkpoint_cmd::run(checkpoint_args, args.config, args.config_str).await
        }
        Command::Status(status_args) => status_cmd::run(status_args, args.color).await,
        Command::List(list_args) => {
            init_copy_logging(args.color, false);
            load_cli_plugins(&args.plugins)?;
            catalog_cmd::list(list_args)
        }
        Command::Describe(describe_args) => {
            init_copy_logging(args.color, false);
            load_cli_plugins(&args.plugins)?;
            catalog_cmd::describe(describe_args)
        }
        #[cfg(feature = "plugin-install")]
        Command::Plugin {
            action: PluginAction::Install { plugin },
        } => plugin_install::install(&plugin).await,
        Command::ToCli => {
            let (config, _) = load_config(
                args.config,
                args.init_config,
                args.init_config_str,
                args.config_str,
            )
            .context("Failed to load configuration")?;
            let export = mq_bridge_app::cli_command::inline_config_command(&config)?;
            println!("{}", export.command);
            if !export.required_env.is_empty() {
                eprintln!(
                    "Required environment variables: {}",
                    export.required_env.join(", ")
                );
            }
            Ok(())
        }
    }
}

/// `--schema`: writes the config JSON schema to the path, or to stdout for `-`.
fn write_schema(schema_path: &str) -> anyhow::Result<()> {
    mq_bridge_app::plugins::discover_installed_plugins();
    let schema = mq_bridge_app::config::app_config_schema();
    let schema_json =
        serde_json::to_string_pretty(&schema).context("Failed to serialize schema")?;

    if schema_path == "-" {
        println!("{}", schema_json);
        return Ok(());
    }
    let path = std::path::Path::new(schema_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).context("Failed to create parent directory for schema")?;
    }
    std::fs::write(path, schema_json).context("Failed to write schema file")?;
    Ok(())
}

/// Runs the `agent-listen` subcommand: holds this machine's agent inbox open
/// until mail arrives, writes it out and exits.
///
/// Deliberately a thin wrapper over [`run_copy`] rather than its own consumer:
/// the inbox is an ordinary `dir_spool` queue, so the only thing this adds is
/// knowing where it lives and stopping at the first message.
async fn run_agent_listen(args: AgentListenArgs) -> anyhow::Result<()> {
    let name = mcp::validate_agent_name(&args.name)?;
    let inbox = mcp::agents_root()?.join(name);
    // The inbox has to exist before a consumer can hold it, and an agent that
    // listens before anyone has written to it is the normal first run.
    mcp::create_inbox(&inbox)
        .with_context(|| format!("could not create agent inbox {}", inbox.display()))?;

    let to = match args.to {
        Some(to) => to,
        None => {
            let out = std::env::temp_dir().join(format!("mqb-agent-{name}.jsonl"));
            mcp::create_mail_file(&out).with_context(|| {
                format!("could not use {}; choose a file with --to", out.display())
            })?;
            println!("writing mail to {}", out.display());
            // `raw` writes the sender's envelope as-is; the default format would
            // wrap it in a second JSON object with the payload as a string.
            format!("file://{}?format=raw", out.display())
        }
    };

    // With no budget there is no first message to hold out for, so `--wait 0` is a
    // plain drain of what is already queued — the same reading `copy --wait 0` has.
    // Waiting for a delivery that has not happened yet is what `FirstMessage` is for.
    let take_queued_only = args.wait == 0;

    run_copy(
        CopyArgs {
            // `metadata_extension=` (empty) matches what `agent_send` writes: one
            // message is one file, with no sidecar.
            from: Some(format!("spool://{}?metadata_extension=", inbox.display())),
            to: Some(to),
            source: None,
            target: None,
            filter: None,
            limit: None,
            resume: false,
            no_resume: false,
            // Draining is what `--wait 0` means here; any other budget holds the
            // inbox open and stops at the first delivery instead.
            drain: take_queued_only,
            wait: Some(args.wait),
            load_mode: None,
            concurrency: Some(1),
            batch_size: None,
            verbose: args.verbose,
        },
        if take_queued_only {
            StopWhen::SourceDrained
        } else {
            StopWhen::FirstMessage
        },
    )
    .await
}
