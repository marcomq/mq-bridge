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

    /// Path to a native plugin library to load at startup (repeatable).
    ///
    /// It adds an endpoint, and maybe a middleware, under its own name. To replace
    /// a built-in one (e.g. meilisearch), set `MQB_PLUGIN_OVERRIDE=<name>`.
    /// The config's `plugins:` list works too; a change needs a restart.
    #[arg(long = "plugin", value_name = "PATH", global = true)]
    pub(crate) plugins: Vec<String>,

    /// Generate JSON schema to the specified path
    #[arg(long)]
    pub(crate) schema: Option<String>,

    /// When to colorize log output: `auto` (default), `always` or `never`.
    ///
    /// `auto` colors only a terminal and honors `NO_COLOR`.
    #[arg(long, value_enum, value_name = "WHEN", default_value_t = ColorChoice::Auto, global = true)]
    pub(crate) color: ColorChoice,

    /// Start the web UI on the default port without asking.
    ///
    /// Without it, a config without `ui_addr` asks on a terminal and starts no UI
    /// elsewhere.
    #[arg(long)]
    pub(crate) ui: bool,

    /// Never start the web UI, and do not ask.
    #[arg(long, conflicts_with = "ui")]
    pub(crate) no_ui: bool,

    /// Serve Prometheus metrics on ADDR (default `127.0.0.1:9090`).
    ///
    /// Overrides the config's `metrics_addr`. `0.0.0.0:<port>` allows other hosts.
    #[arg(long, value_name = "ADDR", conflicts_with = "no_metrics")]
    pub(crate) metrics_addr: Option<String>,

    /// Do not serve Prometheus metrics on their own port.
    ///
    /// They stay reachable at `/metrics` on the web UI.
    #[arg(long)]
    pub(crate) no_metrics: bool,

    /// Run every enabled route until its source is empty, then exit.
    ///
    /// `copy --drain` for a config file. Implies `--no-ui`; exits non-zero if a
    /// route fails or does not start.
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
    /// Whether to emit SGR escapes. `NO_COLOR` applies only under `auto`.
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
    /// Runs until Ctrl-C, or with `--drain` until the source is empty.
    Copy(CopyArgs),

    /// Run as an MCP (Model Context Protocol) server exposing the bridge as tools.
    ///
    /// Publish to any endpoint and run routes between any two, given as endpoint JSON.
    Mcp(McpArgs),

    /// Wait for mail in this machine's agent inbox, write it out, and exit.
    ///
    /// The inbox is `$MQB_AGENTS_DIR/<NAME>` (default `~/.mqb-agents/<NAME>`), the
    /// one the MCP tools `agent_listen` and `agent_send` use. A second listener on
    /// the same name is refused. Run it in the background: its exit is the notice.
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

    /// Install a native plugin library.
    #[cfg(feature = "plugin-install")]
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
}

#[cfg(feature = "plugin-install")]
#[derive(Subcommand, Debug)]
pub(super) enum PluginAction {
    /// Download a plugin from its GitHub release into this user's plugin directory.
    ///
    /// The archive must match the SHA-256 that GitHub lists for it. An installed copy
    /// is replaced. `GITHUB_TOKEN`, if set, raises GitHub's request limit.
    Install {
        /// `pulsar`, `pulsar@0.3.0`, or `owner/repo[@version]` for any other plugin on GitHub.
        #[arg(value_name = "PLUGIN")]
        plugin: plugin_install::PluginSpec,
    },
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
    /// under the system temp directory, whose path is printed on exit. On Unix
    /// only you can read that file.
    #[arg(long, value_name = "TARGET")]
    pub(crate) to: Option<String>,

    /// Log what the listen is doing; otherwise only warnings and errors.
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
    ///
    /// On any other address, set `MQB_MCP_TOKEN`: clients then have to send it as
    /// `Authorization: Bearer <token>`.
    #[arg(long)]
    pub(crate) bind: Option<String>,

    /// Also accept requests to this `Host`, as `name` or `name:port`. Repeatable; without it
    /// `--transport http` only answers to localhost, 127.0.0.1 and [::1].
    #[arg(long = "allowed-host", value_name = "HOST")]
    pub(crate) allowed_hosts: Vec<String>,

    /// Publish this process's sanitized status to the local status registry (default).
    ///
    /// A bare `--report-to-ui` from older `mcp install` runs changes nothing.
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

    /// Offer the `agent_listen` and `agent_send` tools to message other agents here.
    ///
    /// The inbox stays closed until `agent_listen` is called.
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
    /// Source endpoint URI, e.g. `postgres://user:pass@host/db?table=src`,
    /// `nats://host:4222?subject=orders` or `file:///path/to/file?format=json`.
    ///
    /// Middlewares follow after `|`: `...?table=src|retry?max_attempts=5|metrics`;
    /// write a literal `|` as `%7C`. `mqb list` shows every scheme and middleware,
    /// `mqb describe <name>` its params.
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
    /// Meant for a preview: a queue source may have handed out a few more.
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

    /// Exit once the source is empty. Without it, `copy` runs until Ctrl-C.
    ///
    /// Fails on the first error while nothing has been delivered yet.
    #[arg(long)]
    pub(crate) drain: bool,

    /// Wait up to SECS for the first message, then drain (implies `--drain`).
    ///
    /// Goes on as soon as one arrives; `0` is plain `--drain`. Use it when another
    /// process is still filling the source.
    #[arg(long, value_name = "SECS")]
    pub(crate) wait: Option<u64>,

    /// Load the destination as one unit, committed when the copy completes:
    /// `atomic_append` adds rows, `replace` swaps the old ones out (MongoDB: `replace`).
    ///
    /// A failed copy leaves it unchanged. Implies `--drain`; same as `?load_mode=`.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = parse_load_mode,
        conflicts_with = "resume"
    )]
    pub(crate) load_mode: Option<mq_bridge::models::SqlLoadMode>,

    /// Route concurrency (defaults to the number of CPU cores).
    #[arg(long)]
    pub(crate) concurrency: Option<usize>,

    /// Batch size (defaults to 1024, or to what the destination asks for).
    #[arg(long)]
    pub(crate) batch_size: Option<usize>,

    /// Log endpoints, connections and shutdown; otherwise only warnings and errors.
    ///
    /// The `copied …` summary prints either way. `RUST_LOG` wins when set.
    #[arg(short, long)]
    pub(crate) verbose: bool,
}

/// When a copy stops.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum StopWhen {
    /// What `copy` does: the source running dry, or Ctrl-C without `--drain`.
    SourceDrained,
    /// What `agent-listen` does: the first message to arrive. The source, and a
    /// `dir_spool` claim, stay held while waiting.
    FirstMessage,
}

/// Whether this copy is drain-then-exit (`--wait` and `--load-mode` imply it).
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
