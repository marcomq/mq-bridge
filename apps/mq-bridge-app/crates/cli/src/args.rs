//! The command line: flags, subcommands and their arguments.

use super::*;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub(super) struct Args {
    /// Path to configuration file for loading and saving.
    #[arg(short, long)]
    pub(crate) config: Option<String>,

    /// Path to a template configuration file to initialize from on first run if the main config file doesn't exist.
    #[arg(short, long)]
    pub(crate) init_config: Option<String>,

    /// A string containing configuration (e.g., YAML or JSON) to initialize from if the main config file doesn't exist.
    #[arg(long)]
    pub(crate) init_config_str: Option<String>,

    /// A string containing configuration (e.g., YAML or JSON) to override the config file.
    #[arg(long)]
    pub(crate) config_str: Option<String>,

    /// Path to a native plugin library to load before starting (repeatable).
    ///
    /// The plugin registers an endpoint — and possibly a middleware — under its
    /// own name, usable in routes like any built-in one. It cannot replace an
    /// endpoint this binary already has (pulsar, meilisearch): install the
    /// plugin and set `MQB_PLUGIN_OVERRIDE=<name>` instead. Also loadable from the
    /// config file's `plugins:` list. Either way the paths are read only at
    /// startup: changing them needs a restart, and the UI rejects a config that
    /// asks for a different set.
    #[arg(long = "plugin", value_name = "PATH", global = true)]
    pub(crate) plugins: Vec<String>,

    /// Generate JSON schema to the specified path
    #[arg(long)]
    pub(crate) schema: Option<String>,

    /// When to colorize log output: `auto` (default), `always` or `never`.
    ///
    /// `auto` colors a terminal but writes plain text to a pipe or file, so a
    /// redirected log does not collect escape sequences. Also honors `NO_COLOR`.
    #[arg(long, value_enum, value_name = "WHEN", default_value_t = ColorChoice::Auto, global = true)]
    pub(crate) color: ColorChoice,

    /// Start the web UI on the default port without asking.
    ///
    /// Only relevant when no config file sets `ui_addr`: that case asks for
    /// confirmation on a terminal and starts nothing anywhere else, so an
    /// unattended run never opens the port by itself.
    #[arg(long)]
    pub(crate) ui: bool,

    /// Never start the web UI, and do not ask.
    #[arg(long, conflicts_with = "ui")]
    pub(crate) no_ui: bool,

    /// Serve the Prometheus endpoint on ADDR (default `127.0.0.1:9090`).
    ///
    /// Overrides `metrics_addr` from the config. Use `0.0.0.0:<port>` to allow
    /// scraping from another host.
    #[arg(long, value_name = "ADDR", conflicts_with = "no_metrics")]
    pub(crate) metrics_addr: Option<String>,

    /// Do not serve the Prometheus endpoint on its own port.
    ///
    /// Metrics are still collected, and still reachable at `/metrics` on the
    /// web UI when that is running.
    #[arg(long)]
    pub(crate) no_metrics: bool,

    /// Run every enabled route with `exit_on_empty` and exit once all have drained.
    ///
    /// The config-file counterpart of `copy --drain`; the file is not changed.
    /// Implies `--no-ui`, and exits non-zero if any route fails or does not start.
    #[arg(long, conflicts_with = "ui")]
    pub(crate) drain: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    /// Whether to emit SGR escapes, given whether the log writer is a terminal
    /// and whether the environment asked for no color.
    ///
    /// `NO_COLOR` applies only under `auto`: an explicit `--color always` is a
    /// direct instruction and outranks the environment.
    pub(crate) fn enabled(self, writer_is_terminal: bool, no_color: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => writer_is_terminal && !no_color,
        }
    }
}

/// `NO_COLOR` (https://no-color.org): set to any non-empty value.
pub(super) fn no_color_requested() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

#[derive(Subcommand, Debug)]
pub(super) enum Command {
    /// Copy data from one endpoint to another as a headless one-route job.
    ///
    /// With `--drain` the job exits once the source is empty; otherwise it runs
    /// as a continuous bridge until Ctrl-C. No web UI is started.
    Copy(CopyArgs),

    /// Run as an MCP (Model Context Protocol) server exposing the bridge as tools.
    ///
    /// A universal, protocol-agnostic message/data bridge driven from natural
    /// language: publish messages to any endpoint and run routes between any two
    /// endpoints, all supplied ad hoc as endpoint JSON. No web UI is started.
    Mcp(McpArgs),

    /// Wait for mail in this machine's agent inbox, write it out, and exit.
    ///
    /// The inbox is `$MQB_AGENTS_DIR/<NAME>` (default `~/.mqb-agents/<NAME>`) —
    /// the same mailbox the MCP server's `agent_listen` and `agent_send` tools
    /// use, so an agent with no MCP client can join in with one command.
    ///
    /// The inbox is held for the whole wait, so a second listener on the same
    /// name is refused rather than quietly splitting the mail.
    ///
    /// Exiting *is* the notification: run it as a background job and its
    /// completion is what tells the agent mail arrived.
    AgentListen(AgentListenArgs),

    /// Print a copyable, self-contained command for the loaded YAML/JSON config.
    /// Credential values are replaced by environment-variable placeholders.
    ToCli,

    /// Show, reset, or set the resume checkpoint of a configured route or of a
    /// `copy --resume` job.
    Checkpoint(checkpoint_cmd::CheckpointArgs),

    /// Show what every mq-bridge process of this user is running on this machine.
    ///
    /// Reads the local status registry that the CLI, MCP server, web UI and
    /// desktop app publish to. Starts nothing and loads no config.
    Status(status_cmd::StatusArgs),

    /// List every endpoint scheme and middleware a URI can name.
    List(catalog_cmd::ListArgs),

    /// Show how to write one endpoint or middleware: URI form, example, params.
    Describe(catalog_cmd::DescribeArgs),
}

#[derive(clap::Args, Debug)]
pub(super) struct AgentListenArgs {
    /// Inbox to read: this agent's own name.
    #[arg(value_name = "NAME")]
    pub(crate) name: String,

    /// Seconds to wait for the first message before giving up. `0` does not wait
    /// at all: it takes whatever is already queued and exits.
    #[arg(long, value_name = "SECS", default_value_t = 3600)]
    pub(crate) wait: u64,

    /// Where to write what arrives. Defaults to a file named after the inbox
    /// under the system temp directory, whose path is printed on exit.
    #[arg(long, value_name = "TARGET")]
    pub(crate) to: Option<String>,

    /// Log what the listen is doing. Without it only warnings and errors are
    /// logged.
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

#[derive(clap::Args, Debug)]
pub(super) struct McpArgs {
    /// Transport: `stdio` (default, for local clients like Claude Desktop/Code) or
    /// `http` (streamable HTTP served over hyper).
    #[arg(long, default_value = "stdio")]
    pub(crate) transport: String,

    /// Bind address for `--transport http` (defaults to 127.0.0.1:9092).
    #[arg(long)]
    pub(crate) bind: Option<String>,

    /// Publish this process's sanitized status to the same-user local status
    /// registry (on by default).
    ///
    /// Bare `--report-to-ui` is a no-op kept for MCP client configurations
    /// written by older `mcp install` runs, which baked the flag in while
    /// reporting was still opt-in. Use `--report-to-ui=false` or
    /// `--no-report-to-ui` to turn publication off.
    #[arg(
        long,
        global = true,
        num_args = 0..=1,
        default_value_t = true,
        default_missing_value = "true",
        action = clap::ArgAction::Set,
    )]
    pub(crate) report_to_ui: bool,

    /// Do not publish this process's status to the local status registry.
    #[arg(long, global = true, conflicts_with = "report_to_ui")]
    pub(crate) no_report_to_ui: bool,

    /// Offer the agent bus: the `agent_listen` and `agent_send` tools for
    /// messaging other agents on this machine. Off by default — without it
    /// neither tool is registered.
    ///
    /// Even with the flag, this server's own inbox stays closed until
    /// `agent_listen` is called.
    #[arg(long)]
    pub(crate) agent_bus: bool,

    /// Register/unregister this binary with local MCP clients instead of serving.
    #[command(subcommand)]
    pub(crate) action: Option<McpAction>,
}

#[derive(Subcommand, Debug)]
pub(super) enum McpAction {
    /// Register this binary as a stdio MCP server with local MCP clients.
    ///
    /// Without `--client`, every client detected on this machine is configured.
    /// The absolute path of the running binary is what gets registered.
    Install {
        /// Client to configure (all detected clients if omitted).
        #[arg(long, value_enum)]
        client: Option<mcp_install::Client>,

        /// Register in the current project's config instead of the user's
        /// global one. Not supported by Claude Desktop.
        #[arg(long)]
        local: bool,

        /// Print the config snippet for a client we don't write directly,
        /// instead of installing anything.
        #[arg(long)]
        print_config: bool,

        /// Bake `--agent-bus` into the registered command, so the client gets
        /// the agent-messaging tools.
        #[arg(long)]
        agent_bus: bool,
    },

    /// Remove this server from local MCP clients.
    Uninstall {
        /// Client to clean up (all detected clients if omitted).
        #[arg(long, value_enum)]
        client: Option<mcp_install::Client>,

        /// Remove the project-scoped registration instead of the global one.
        #[arg(long)]
        local: bool,
    },

    /// Show where this server is registered, and whether it still points here.
    Status {
        /// Inspect project-scoped configs instead of the global ones.
        #[arg(long)]
        local: bool,
    },
}

#[derive(clap::Args, Debug)]
pub(super) struct CopyArgs {
    /// Source endpoint URI. The scheme selects the endpoint and query params set
    /// its config, e.g. `postgres://user:pass@host/db?table=src&sslmode=disable`,
    /// `nats://host:4222?subject=orders` or `file:///path/to/file?format=json`.
    ///
    /// Append `|`-separated middlewares to wrap the endpoint, applied in order:
    /// `...?table=src|retry?max_attempts=5|metrics`. Middleware params are that
    /// middleware's config fields. A literal `|` inside the URI must be written
    /// as `%7C`.
    ///
    /// `mqb list` shows every scheme and middleware, `mqb describe <name>` its params.
    #[arg(
        long,
        value_name = "SOURCE",
        conflicts_with = "source",
        allow_hyphen_values = true
    )]
    pub(crate) from: Option<String>,

    /// Destination endpoint URI (same URI and middleware forms as `--from`), e.g.
    /// `postgres://user:pass@host/db?table=dst&insert_query=<url-encoded SQL>`.
    #[arg(
        long,
        value_name = "TARGET",
        conflicts_with = "target",
        allow_hyphen_values = true
    )]
    pub(crate) to: Option<String>,

    /// Source endpoint URI in the positional `copy SOURCE TARGET` form. `-` is
    /// stdin (and stdout as TARGET); the copy ends when the input does.
    #[arg(
        value_name = "SOURCE",
        index = 1,
        conflicts_with = "from",
        allow_hyphen_values = true
    )]
    pub(crate) source: Option<String>,

    /// Destination endpoint URI in the positional `copy SOURCE TARGET` form.
    #[arg(
        value_name = "TARGET",
        index = 2,
        conflicts_with = "to",
        allow_hyphen_values = true
    )]
    pub(crate) target: Option<String>,

    /// Only copy messages for which EXPR evaluates to true.
    ///
    /// Expressions address top-level JSON fields directly, for example
    /// `amount > 100` or `country == "DE" && amount >= 50`.
    #[arg(long, value_name = "EXPR")]
    pub(crate) filter: Option<String>,

    /// Stop after N rows reached the destination; with `--filter`, N matching rows.
    ///
    /// The copy ends there, with or without `--drain`. Meant for a preview: a
    /// queue source may have handed out a few more messages than were copied.
    #[arg(long, value_name = "N", conflicts_with = "resume")]
    pub(crate) limit: Option<u64>,

    /// Resume from the last successfully processed position.
    ///
    /// The source's native cursor, offset, slot, or checkpoint mechanism is used.
    /// Fails before starting when the source cannot resume safely.
    #[arg(long, conflicts_with = "no_resume")]
    pub(crate) resume: bool,

    /// Ignore optional resume/checkpoint configuration.
    ///
    /// This suppresses resume warnings and errors for cursor-based sources. It
    /// is a no-op for native queue and CDC offsets.
    #[arg(long, conflicts_with = "resume")]
    pub(crate) no_resume: bool,

    /// Exit once the source yields an empty batch (drain-then-exit). Without it,
    /// `copy` keeps running like a continuous bridge until Ctrl-C.
    ///
    /// A drain does not wait for an endpoint: it fails on the first error while
    /// nothing has been delivered yet.
    #[arg(long)]
    pub(crate) drain: bool,

    /// Wait up to SECS for the source to produce something (long polling).
    ///
    /// Implies `--drain`: the job still drains and exits, this only governs how
    /// long it looks for the first message. It returns as soon as one arrives,
    /// so this is a ceiling, not a delay. `0` waits not at all, which is plain
    /// `--drain`.
    ///
    /// Use it when another process fills the source: a drain that starts too
    /// early sees an empty source and exits reporting nothing to do.
    #[arg(long, value_name = "SECS")]
    pub(crate) wait: Option<u64>,

    /// Load a SQL destination as one unit, committed when the copy completes:
    /// `atomic_append` adds the rows, `replace` first deletes the old ones.
    /// MongoDB takes `replace`: a staging collection swapped in at the end.
    ///
    /// Readers keep seeing the old rows until then, and a failed or interrupted
    /// copy leaves the table unchanged. Implies `--drain`; the same as
    /// `?load_mode=` on the destination URI.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = parse_load_mode,
        conflicts_with = "resume"
    )]
    pub(crate) load_mode: Option<mq_bridge::models::SqlLoadMode>,

    /// Route concurrency (defaults to 4).
    #[arg(long)]
    pub(crate) concurrency: Option<usize>,

    /// Batch size (defaults to 1024, or to what the destination asks for).
    #[arg(long)]
    pub(crate) batch_size: Option<usize>,

    /// Log what the copy is doing: endpoints, connections, shutdown. Without it
    /// only warnings and errors are logged.
    ///
    /// The `copied …` summary prints either way — it goes to stdout directly
    /// rather than through the logger. `RUST_LOG` still wins when set.
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

/// When a copy stops.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum StopWhen {
    /// What `copy` does: the source running dry, or Ctrl-C without `--drain`.
    SourceDrained,
    /// What `agent-listen` does: the first message to arrive. The route runs as a
    /// continuous bridge, so the source is never let go of while waiting and an
    /// exclusive claim (`dir_spool`) stays held throughout. Anything that lands
    /// after the decision to stop simply waits for the next run.
    FirstMessage,
}

/// Whether this copy is drain-then-exit.
///
/// `--wait` is long polling over a drain: it governs only how long we look for
/// the first message, so it implies `--drain` rather than competing with it.
pub(super) fn drains(args: &CopyArgs) -> bool {
    args.drain || args.wait.is_some() || args.load_mode.is_some()
}

pub(super) fn parse_load_mode(value: &str) -> Result<mq_bridge::models::SqlLoadMode, String> {
    serde_json::from_value(serde_json::Value::from(value))
        .map_err(|_| format!("expected `atomic_append` or `replace`, got `{value}`"))
}

#[cfg(test)]
mod ui_flag_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn the_ui_is_opt_in() {
        let bare = Args::try_parse_from(["mqb"]).expect("arguments should parse");
        assert!(!bare.ui && !bare.no_ui);
        assert!(Args::try_parse_from(["mqb", "--ui"]).unwrap().ui);
        assert!(Args::try_parse_from(["mqb", "--no-ui"]).unwrap().no_ui);
    }

    // Opting in and out at once has no sensible reading, so it is rejected
    // rather than silently resolved one way.
    #[test]
    fn ui_and_no_ui_cannot_be_combined() {
        assert!(Args::try_parse_from(["mqb", "--ui", "--no-ui"]).is_err());
    }

    // A routes-only bridge has no consumers, and must not be mistaken for an
    // empty config — that would stop a deployment at an interactive prompt.
    #[test]
    fn a_routes_only_config_counts_as_configured() {
        assert!(nothing_to_run(&AppConfig::default()));

        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "routes": {
                "file_to_file": {
                    "input": { "file": { "path": "input.log" } },
                    "output": { "file": { "path": "output.log" } }
                }
            }
        }))
        .expect("a minimal routes-only config should deserialize");
        assert!(config.consumers.is_empty());
        assert!(!nothing_to_run(&config));
    }
}

#[cfg(test)]
mod report_to_ui_flag_tests {
    use super::*;
    use clap::Parser;

    fn reporting_enabled(argv: &[&str]) -> bool {
        let args = Args::try_parse_from(argv).expect("arguments should parse");
        let Some(Command::Mcp(mcp)) = args.command else {
            panic!("expected the mcp subcommand")
        };
        mcp.report_to_ui && !mcp.no_report_to_ui
    }

    // Older `mcp install` runs baked `--report-to-ui` into client configs while
    // reporting was still opt-in. Those configs must keep working, so the bare
    // flag asks for what is now the default rather than inverting it.
    #[test]
    fn the_bare_legacy_flag_is_a_no_op() {
        assert!(reporting_enabled(&["mqb", "mcp"]));
        assert!(reporting_enabled(&["mqb", "mcp", "--report-to-ui"]));
        assert!(reporting_enabled(&["mqb", "mcp", "--report-to-ui=true"]));
    }

    #[test]
    fn both_disable_spellings_turn_reporting_off() {
        assert!(!reporting_enabled(&["mqb", "mcp", "--report-to-ui=false"]));
        assert!(!reporting_enabled(&["mqb", "mcp", "--no-report-to-ui"]));
    }
}

#[cfg(test)]
mod wait_flag_tests {
    use super::*;
    use clap::Parser;

    fn copy_args(argv: &[&str]) -> CopyArgs {
        let args = Args::try_parse_from(argv).expect("arguments should parse");
        match args.command {
            Some(Command::Copy(copy)) => copy,
            _ => panic!("expected the copy subcommand"),
        }
    }

    // A source another process is still filling drains empty on the first look,
    // so `--wait` has to keep the drain alive rather than start a bridge.
    #[test]
    fn wait_implies_drain() {
        assert!(!drains(&copy_args(&["mqb", "copy", "a://b", "c://d"])));
        assert!(drains(&copy_args(&[
            "mqb", "copy", "a://b", "c://d", "--drain"
        ])));
        assert!(drains(&copy_args(&[
            "mqb", "copy", "a://b", "c://d", "--wait", "30"
        ])));
    }

    // `--wait 0` is the SQS reading: a ceiling of zero waits not at all. It still
    // drains, so it stays equivalent to a bare `--drain` rather than becoming a
    // continuous bridge.
    #[test]
    fn a_zero_wait_still_drains() {
        let args = copy_args(&["mqb", "copy", "a://b", "c://d", "--wait", "0"]);
        assert_eq!(args.wait, Some(0));
        assert!(drains(&args));
    }

    #[test]
    fn agent_listen_defaults_to_an_hour() {
        let args =
            Args::try_parse_from(["mqb", "agent-listen", "bob"]).expect("arguments should parse");
        let Some(Command::AgentListen(listen)) = args.command else {
            panic!("expected the agent-listen subcommand")
        };
        assert_eq!(listen.name, "bob");
        assert_eq!(listen.wait, 3600);
        assert!(listen.to.is_none());
    }
}
