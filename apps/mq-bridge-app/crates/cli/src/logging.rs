//! Log output for the server, `copy` and the MCP server.

use super::*;

/// `RUST_LOG` if set, else `level`. The AMQP client logs each returned message with its
/// whole payload at `warn`; the bridge reports the return itself, so that target is quiet.
pub(super) fn default_log_filter(level: &str) -> EnvFilter {
    EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{level},lapin::returned_messages=error")))
}

/// Minimal logging setup for the headless `copy` subcommand (no AppConfig).
///
/// A one-shot `copy` answers with its summary line, not with a log, so the
/// default is `warn` — only warnings and errors get through, because anything
/// below that is chatter about a command the user is watching run. `--verbose`
/// restores the detail.
pub(super) fn init_copy_logging(color: ColorChoice, verbose: bool) {
    use std::io::IsTerminal;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    let default = if verbose { "info" } else { "warn" };
    let env_filter = default_log_filter(default);
    // stderr, so stdout carries only the summary line; `MQB_LOG_STDOUT` restores the old stream.
    let to_stdout = std::env::var_os("MQB_LOG_STDOUT").is_some_and(|v| !v.is_empty() && v != "0");
    let (writer, is_terminal) = if to_stdout {
        (
            BoxMakeWriter::new(std::io::stdout),
            std::io::stdout().is_terminal(),
        )
    } else {
        (
            BoxMakeWriter::new(std::io::stderr),
            std::io::stderr().is_terminal(),
        )
    };
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(writer)
        .with_ansi(color.enabled(is_terminal, no_color_requested()))
        .finish()
        .with(ClosedStdoutLayer)
        .try_init();
}

/// Set once a copy to stdout hit a closed pipe (`mqb copy … - | head`).
pub(super) static STDOUT_CLOSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Drops the engine's lines about a closed stdout; `copy_result` reports it in one.
pub(super) struct ClosedStdoutLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ClosedStdoutLayer {
    fn event_enabled(
        &self,
        event: &tracing::Event<'_>,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        use std::sync::atomic::Ordering::Relaxed;

        struct BrokenPipe(bool);
        impl tracing::field::Visit for BrokenPipe {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 |= format!("{value:?}").contains("Broken pipe");
            }
        }

        if STDOUT_CLOSED.load(Relaxed) {
            return false;
        }
        if !SUMMARY_TO_STDERR.load(Relaxed) {
            return true;
        }
        let mut found = BrokenPipe(false);
        event.record(&mut found);
        if found.0 {
            STDOUT_CLOSED.store(true, Relaxed);
        }
        !found.0
    }
}

/// Logging for the `mcp` subcommand. Writes to **stderr** because the `stdio`
/// transport uses stdout as the MCP (JSON-RPC) channel — logging there would
/// corrupt the protocol stream.
pub(super) fn init_mcp_logging(color: ColorChoice) {
    use std::io::IsTerminal;

    let env_filter = default_log_filter("info");
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .with_ansi(color.enabled(std::io::stderr().is_terminal(), no_color_requested()))
        .try_init();
}

pub(super) fn init_logging(config: &AppConfig, color: ColorChoice) {
    use std::io::IsTerminal;

    // --- 1. Initialize Logging ---
    // If the TOKIO_CONSOLE env var is set, initialize the console subscriber.
    // This is an exclusive choice, as the console subscriber is a logging layer.
    if std::env::var("TOKIO_CONSOLE").is_ok() {
        // console_subscriber::init();
        warn!("Tokio console subscriber not initialized. Cannot run `tokio-console` to connect.");
        return;
    }

    let env_filter = default_log_filter(&config.log_level);

    let logger = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_span_events(FmtSpan::CLOSE) // Log entry and exit of spans
        .with_target(true)
        .with_ansi(color.enabled(std::io::stdout().is_terminal(), no_color_requested()));
    match config.logger.as_str() {
        "json" => {
            logger.json().init();
        }
        "plain" => {
            logger.init();
        }
        _ => {
            logger.init();
        }
    }
    tracing::debug!(
        "Logging initialized with level {} and logger {}",
        config.log_level,
        config.logger
    );
}
