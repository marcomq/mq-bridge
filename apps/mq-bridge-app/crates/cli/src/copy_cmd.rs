//! `mqb copy`: one route from `--from` to `--to`, with progress and a summary.

use super::*;

/// How often `copy --drain` checks whether the route task has ended. The engine
/// exposes completion as a poll, not a notification; see [`run_copy`].
pub(super) const COPY_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// How long `copy --wait` pauses between drain attempts. An empty source drains
/// instantly, so without this the wait would spin.
pub(super) const COPY_WAIT_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// How long a stopped route is given to publish what it already read. `stop` only
/// signals; the tally is a source-side count, so reporting before the task ends
/// can claim rows the destination never saw. Matches the budget `Route::stop`
/// gives a route it owns, so the two ways of stopping wait the same.
pub(super) const COPY_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Stops a route and waits for its task to actually end, reporting how it ended.
///
/// `RouteHandle::stop` only signals shutdown: it returns while the route is still
/// publishing what it has already read. Every caller here reports a tally taken
/// on the source side, so settling first is what keeps the summary from claiming
/// rows the destination never received.
pub(super) async fn stop_and_settle(
    handle: &mq_bridge::route::RouteHandle,
) -> Option<mq_bridge::route::RouteOutcome> {
    handle.stop().await;
    tokio::time::timeout(COPY_STOP_TIMEOUT, async {
        loop {
            if let Some(outcome) = handle.outcome() {
                break outcome;
            }
            tokio::time::sleep(COPY_POLL_INTERVAL).await;
        }
    })
    .await
    .inspect_err(|_| warn!("route did not finish stopping; the summary may overcount"))
    .ok()
}

/// As `shutdown_requested`, and also once the reader of stdout is gone.
pub(super) async fn copy_interrupted() {
    tokio::select! {
        _ = shutdown_requested() => {}
        _ = async {
            while !STDOUT_CLOSED.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(COPY_POLL_INTERVAL).await;
            }
        } => {}
    }
}

/// Runs the `copy` subcommand: builds a single in-memory route from the `--from`
/// and `--to` URIs and awaits its completion. With `--drain` the underlying route
/// exits once the source is empty; otherwise it runs until Ctrl-C.
pub(super) async fn run_copy(args: CopyArgs, stop_when: StopWhen) -> anyhow::Result<()> {
    use mq_bridge::models::{Route, RouteOptions};
    use mq_bridge::route::RouteOutcome;

    let (from, to) = copy_endpoints(&args)?;
    let (mut input, mut output) = copy_route_endpoints(from, to)?;
    if let Some(mode) = args.load_mode {
        copy_pipeline::configure_load_mode(&mut output, mode)?;
    }
    warn_about_surprising_copy(&input, &output);
    let copy_id = copy_pipeline::checkpoint_identity(&input, &output, args.filter.as_deref())?;
    let resume = if args.resume {
        Some(copy_pipeline::configure_resume(
            &mut input,
            &output,
            args.filter.as_deref(),
        )?)
    } else {
        None
    };
    // After `configure_resume`, which derives its id from the endpoints as given.
    copy_pipeline::name_dedup_tables(&mut input, &copy_id);
    // The label names the steady-state source, not the `sequence` wrapper below.
    let input_endpoint_label = endpoint_type_label(&input.endpoint_type);
    // Before the counters wrap it, which would hide it from the route; after the ids above,
    // which name the copy as written. `--limit` counts rows that passed it, so it stays.
    if args.limit.is_none() {
        mq_bridge::route::schema_transform_to_output(&mut input, &mut output);
    }
    // Attached outside every other source middleware, so it sees only what the
    // whole chain let through — past the filter below and past any URI-configured
    // `transform` that rejects rows: what was copied.
    let copied = copy_pipeline::configure_delivered_counter(&mut input, args.limit)?;
    if let Some(expression) = &args.filter {
        copy_pipeline::configure_filter(&mut input, expression);
    }
    // Innermost, so it tallies everything the source produced. The rate is derived
    // from this: a selective filter reduces what lands at the destination without
    // making the copy any slower, and rating the surviving rows against the time
    // spent reading every row reports that as a slowdown.
    let read = copy_pipeline::configure_counter(&mut input)?;
    let output_endpoint_label = endpoint_type_label(&output.endpoint_type);
    // `FirstMessage` deliberately does not drain: a drained route releases the
    // source, and reacquiring it between polls is what opens the window a second
    // listener can slip through.
    // A load commits when the drain completes, so `?load_mode=` drains like `--load-mode`.
    let atomic_load = copy_pipeline::loads_atomically(&output);
    // Stdin ends with its input. Redirected from a regular file (`< data.csv`) it reads
    // like that file, which a continuous copy would keep tailing.
    let stdin = dash_rest(from).is_some();
    let drain = (drains(&args) || atomic_load || stdin) && stop_when == StopWhen::SourceDrained;
    let options = RouteOptions {
        concurrency: args.concurrency.unwrap_or(default_concurrency()),
        batch_size: args
            .batch_size
            .unwrap_or_else(|| default_batch_size(&output)),
        exit_on_empty: drain,
        ..Default::default()
    };

    let route = Route::new(input, output).with_options(options);
    let run_id = format!("copy-{}", uuid::Uuid::new_v4());
    let started = std::time::Instant::now();
    // An empty source drains instantly, so waiting for one means retrying that
    // drain until an attempt finds something or the budget is spent.
    let wait_until = args.wait.map(|secs| started + Duration::from_secs(secs));
    let _progress = CopyProgress::start(Arc::clone(&copied), args.verbose);
    let rate = || throughput(&copied, &read, started);
    let finish = |outcome, handle: &mq_bridge::route::RouteHandle| {
        let mut moved = rate();
        moved.dropped = handle.dropped();
        copy_result(outcome, handle.status().error, &moved)
    };

    info!(
        // Redacted: this line is the one that reaches journald, Docker logs and CI.
        from = %copy_pipeline::redact_uri(from),
        to = %copy_pipeline::redact_uri(to),
        filtered = args.filter.is_some(),
        // Names the mechanism, not just the flag: which one the source picked
        // is what tells you where a restart will actually pick up from.
        resume = resume.map_or("off", copy_pipeline::ResumeCapability::as_str),
        drain,
        wait_secs = args.wait,
        "copy route started"
    );

    loop {
        let handle = if args.no_resume {
            route.run_without_resume(&run_id).await
        } else {
            route.run(&run_id).await
        };
        let handle = Arc::new(handle.context("failed to start copy route")?);
        let copy_status = copy_status_lease(
            run_id.clone(),
            input_endpoint_label.to_string(),
            output_endpoint_label.to_string(),
            handle.clone(),
            Arc::clone(&copied),
            started,
        );

        if stop_when == StopWhen::FirstMessage {
            // Stop on whichever comes first: mail, the budget running out, or
            // Ctrl-C. All three end the same way, since the rows already copied
            // are the answer in every case.
            tokio::select! {
                _ = first_copied(&copied) => {}
                _ = sleep_until(wait_until) => info!("nothing arrived within the wait budget"),
                _ = copy_interrupted() => info!("Shutdown requested; stopping listen"),
            }
            return finish(stop_and_settle(&handle).await, &handle);
        }

        if !drain {
            // Continuous bridge: run until Ctrl-C, then stop gracefully. A source
            // that ends by itself (stdin at end of input) ends the copy too.
            tokio::select! {
                _ = copy_interrupted() => info!("Shutdown requested; stopping copy"),
                _ = route_outcome(&handle) => {}
            }
            // Through the same reporting as the drained branch: a bridge that dropped
            // rows did not run clean either, and a supervisor restarting it needs to
            // hear that from the exit status.
            return finish(stop_and_settle(&handle).await, &handle);
        }

        // One-shot: run until the source is drained, or abort on Ctrl-C.
        //
        // The route task ends on a permanent error just as it does on a real drain, so
        // joining it alone cannot tell a succeeded batch job from a failed one — and
        // `join` consumes the handle, making the outcome unreadable afterwards. Poll
        // `outcome()` instead (the same completion signal `wait_route` uses) so a cron
        // or systemd-timer invocation gets a non-zero exit when nothing was copied.
        let outcome = tokio::select! {
            outcome = route_outcome(&handle) => Some(outcome),
            _ = copy_interrupted() => {
                info!("Shutdown requested; aborting copy");
                None
            }
        };

        // Interrupted: shut the route down the same way the continuous branch does,
        // so the source connection and any checkpoint are released before we exit.
        // A route that had already failed under the Ctrl-C says so through the
        // settled outcome; a healthy one reports the same `Stopped` either way.
        if outcome.is_none() {
            let settled = stop_and_settle(&handle).await;
            if atomic_load && matches!(settled, Some(RouteOutcome::Stopped)) {
                anyhow::bail!(
                    "copy interrupted: the load was rolled back, the table is unchanged (read {})",
                    rate().rows_display()
                );
            }
            if atomic_load && settled.is_none() {
                anyhow::bail!(
                    "copy interrupted: the route did not finish stopping, so whether the load \
                     was committed or rolled back is unknown (read {})",
                    rate().rows_display()
                );
            }
            return finish(settled, &handle);
        }

        // Drained with nothing to show and budget left: drop this route and look
        // again. The tally is registered globally, so a later attempt keeps adding
        // to the same counter rather than starting over.
        if copied.load(std::sync::atomic::Ordering::Relaxed) == 0
            && matches!(outcome, Some(RouteOutcome::Completed))
            && handle.status().error.is_none()
            && wait_until.is_some_and(|deadline| std::time::Instant::now() < deadline)
        {
            drop(copy_status);
            tokio::select! {
                _ = tokio::time::sleep(COPY_WAIT_RETRY_INTERVAL) => continue,
                _ = copy_interrupted() => {
                    info!("Shutdown requested; aborting copy");
                    return finish(None, &handle);
                }
            }
        }

        return finish(outcome, &handle);
    }
}

/// The outcome of a route, once its task has ended.
async fn route_outcome(handle: &mq_bridge::route::RouteHandle) -> mq_bridge::route::RouteOutcome {
    loop {
        if let Some(outcome) = handle.outcome() {
            return outcome;
        }
        tokio::time::sleep(COPY_POLL_INTERVAL).await;
    }
}

async fn first_copied(copied: &std::sync::atomic::AtomicU64) {
    while copied.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        tokio::time::sleep(COPY_POLL_INTERVAL).await;
    }
}

/// Never returns without a deadline.
async fn sleep_until(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep(deadline.saturating_duration_since(std::time::Instant::now())).await
        }
        None => std::future::pending().await,
    }
}

/// Warns about two combinations that run without an error and move less than expected.
pub(super) fn warn_about_surprising_copy(
    input: &mq_bridge::models::Endpoint,
    output: &mq_bridge::models::Endpoint,
) {
    let source = input.endpoint_type.name();
    if output.endpoint_type.name() == "response"
        && matches!(
            source,
            "file" | "sqlx" | "object_store" | "static" | "clickhouse" | "dir_spool"
        )
    {
        warn!(
            "`response:` replies to the source, and a {source} source takes no replies: every row is read and discarded"
        );
    }
    if source == "sqlx" {
        let config = serde_json::to_value(&input.endpoint_type).unwrap_or_default();
        let sqlx = &config["sqlx"];
        let unset = |field: &str| {
            matches!(
                &sqlx[field],
                serde_json::Value::Null | serde_json::Value::Bool(false)
            )
        };
        if unset("cursor_column") && unset("delete_after_read") && unset("select_query") {
            warn!(
                "the source table is read as a work queue: rows are leased and left in place, so a repeated copy first finds nothing and later copies them again. Set `cursor_column` or `delete_after_read=true`"
            );
        }
    }
}

/// Builds a copy's source and destination. `checkpoint` shares it, so both derive
/// the same resume identity from the same URIs.
pub(super) fn copy_route_endpoints(
    from: &str,
    to: &str,
) -> anyhow::Result<(mq_bridge::models::Endpoint, mq_bridge::models::Endpoint)> {
    // Expanded here rather than by the shell, so a single-quoted URI can name a
    // credential without it ever appearing in the history or in `argv`.
    let from = copy_pipeline::expand_uri_variables(&dash_as_stream(from, "/dev/stdin"))
        .context("invalid copy source endpoint")?;
    let to = copy_pipeline::expand_uri_variables(&dash_as_stream(to, "/dev/stdout"))
        .context("invalid copy destination endpoint")?;
    if to.starts_with("file:///dev/stdout") {
        SUMMARY_TO_STDERR.store(true, std::sync::atomic::Ordering::Relaxed);
        stdout_file_to_append_mode();
    }
    let mut input = endpoint_from_uri(&from).context("invalid copy source endpoint")?;
    make_listen_address(&mut input).context("invalid copy source endpoint")?;
    let output = endpoint_from_uri(&to).context("invalid copy destination endpoint")?;
    Ok((input, output))
}

/// How often a copy on a terminal redraws its running count.
pub(super) const COPY_PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

/// How often a copy whose stderr is a log file or a pipe writes a progress line.
pub(super) const COPY_PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// A running row count on stderr while a copy is in flight: one redrawn line on a terminal,
/// a plain line every 10 s otherwise. A terminal's line is cleared before the summary.
pub(super) struct CopyProgress(pub(crate) Option<tokio::task::JoinHandle<()>>);

impl CopyProgress {
    pub(crate) fn start(copied: Arc<std::sync::atomic::AtomicU64>, verbose: bool) -> Self {
        use std::io::IsTerminal;
        if verbose {
            return Self(None);
        }
        let terminal = std::io::stderr().is_terminal();
        let interval = if terminal {
            COPY_PROGRESS_INTERVAL
        } else {
            COPY_PROGRESS_LOG_INTERVAL
        };
        Self(Some(tokio::spawn(async move {
            let mut before = 0;
            loop {
                tokio::time::sleep(interval).await;
                let rows = copied.load(std::sync::atomic::Ordering::Relaxed);
                let rate = (rows - before) as f64 / interval.as_secs_f64();
                before = rows;
                let line = format!("{} rows ({} rows/s)", grouped(rows), grouped(rate as u64));
                if terminal {
                    PROGRESS_DRAWN.store(true, std::sync::atomic::Ordering::Relaxed);
                    eprint!("\r\x1b[2K{line}");
                } else {
                    eprintln!("{line}");
                }
            }
        })))
    }
}

impl Drop for CopyProgress {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            clear_progress();
        }
    }
}

pub(super) static PROGRESS_DRAWN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Wipes the progress line, so the summary or an error starts on a clean line.
pub(super) fn clear_progress() {
    if PROGRESS_DRAWN.swap(false, std::sync::atomic::Ordering::Relaxed) {
        eprint!("\r\x1b[2K");
    }
}

/// On Linux the file sink's open of `/dev/stdout` gives a regular file a second description
/// that appends, while fd 1, often shared with stderr by `> out 2>&1`, keeps writing from where
/// the shell left it and overwrites the rows. Append mode on fd 1 sends every write to the end.
#[cfg(unix)]
fn stdout_file_to_append_mode() {
    use std::os::fd::{AsFd, AsRawFd};
    let stdout = std::io::stdout();
    let is_file = stdout
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| std::fs::File::from(fd).metadata())
        .is_ok_and(|m| m.is_file());
    if !is_file {
        return;
    }
    let fd = stdout.as_raw_fd();
    // SAFETY: `fcntl` with F_GETFL/F_SETFL only reads and sets status flags of fd 1, which
    // stays open for the whole process; no memory is passed. `atexit` registers a plain
    // function that touches nothing but fd 1 and an atomic.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 && flags & libc::O_APPEND == 0 {
            ORIGINAL_STDOUT_FLAGS.store(flags, std::sync::atomic::Ordering::Relaxed);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND);
            libc::atexit(restore_stdout_flags);
        }
    }
}

/// The flags fd 1 had before append mode, or -1. A parent that passed its own file as stdout
/// shares the open file description, so the flags are put back when `mqb` exits.
#[cfg(unix)]
static ORIGINAL_STDOUT_FLAGS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn restore_stdout_flags() {
    let flags = ORIGINAL_STDOUT_FLAGS.load(std::sync::atomic::Ordering::Relaxed);
    if flags >= 0 {
        // SAFETY: only sets the status flags of fd 1; no memory is passed.
        unsafe {
            libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, flags);
        }
    }
}

#[cfg(not(unix))]
fn stdout_file_to_append_mode() {}

/// Set when the rows themselves go to stdout, so the summary does not land among them.
pub(super) static SUMMARY_TO_STDERR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `-`, alone or followed by `?params` or `|middleware`, names stdin or stdout. Without a
/// `format` it carries the bare payload, one line each, so `mqb` sits in a pipe like `cat`.
pub(super) fn dash_as_stream(uri: &str, device: &str) -> String {
    let Some(rest) = dash_rest(uri) else {
        return uri.to_string();
    };
    let (query, middleware) = rest.split_at(rest.find('|').unwrap_or(rest.len()));
    // Decoded as the URI parser decodes it, so `%66ormat` counts too.
    let has_format = url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes())
        .any(|(key, _)| key == "format");
    let query = match (has_format, query.is_empty()) {
        (true, _) => query.to_string(),
        (false, true) => "?format=payload".to_string(),
        (false, false) => format!("{query}&format=payload"),
    };
    format!("file://{device}{query}{middleware}")
}

fn dash_rest(uri: &str) -> Option<&str> {
    uri.strip_prefix('-')
        .filter(|rest| rest.is_empty() || rest.starts_with(['?', '|']))
}

pub(super) fn copy_endpoints(args: &CopyArgs) -> anyhow::Result<(&str, &str)> {
    match (
        args.from.as_deref(),
        args.to.as_deref(),
        args.source.as_deref(),
        args.target.as_deref(),
    ) {
        (Some(from), Some(to), None, None) => Ok((from, to)),
        (None, None, Some(source), Some(target)) => Ok((source, target)),
        (None, None, None, None) => anyhow::bail!(
            "copy requires SOURCE and TARGET, either positionally or with --from and --to"
        ),
        (Some(_), None, None, None) | (None, Some(_), None, None) => {
            anyhow::bail!("copy requires both --from and --to")
        }
        (None, None, Some(_), None) | (None, None, None, Some(_)) => {
            anyhow::bail!("copy positional syntax requires both SOURCE and TARGET")
        }
        _ => anyhow::bail!("do not mix positional SOURCE/TARGET with --from/--to"),
    }
}

pub(super) fn copy_status_lease(
    run_id: String,
    input_endpoint: String,
    output_endpoint: String,
    handle: Arc<mq_bridge::route::RouteHandle>,
    copied: Arc<std::sync::atomic::AtomicU64>,
    started: std::time::Instant,
) -> Option<StatusLease> {
    let started_at_ms = now_ms().saturating_sub(started.elapsed().as_millis() as u64);
    let mut sample = None;
    StatusLease::spawn(
        InstanceKind::Cli,
        env!("CARGO_PKG_VERSION"),
        "copy",
        move || {
            let handle = Arc::clone(&handle);
            let run_id = run_id.clone();
            let input_endpoint = input_endpoint.clone();
            let output_endpoint = output_endpoint.clone();
            let messages = copied.load(std::sync::atomic::Ordering::Relaxed);
            let now = std::time::Instant::now();
            let current = next_route_metric_sample(sample, messages as f64, now);
            sample = Some(current);
            // Up to the last growth, so an idle route keeps its achieved rate.
            let elapsed = current
                .last_change_at
                .saturating_duration_since(started)
                .as_secs_f64();
            async move {
                let status = handle.status();
                let summary = StatusSummary {
                    running: handle.outcome().is_none(),
                    healthy: status.healthy,
                    error: status.error.clone(),
                    throughput: current.smoothed_throughput,
                    message_sequence: messages,
                    started_at_ms: Some(started_at_ms),
                    outcome: handle.outcome().map(Into::into),
                    average_throughput: if elapsed > 0.0 {
                        messages as f64 / elapsed
                    } else {
                        0.0
                    },
                    ..Default::default()
                };
                StatusSnapshot {
                    routes: vec![StatusRoute {
                        id: run_id.clone(),
                        label: "copy".to_string(),
                        input: StatusEntity {
                            id: format!("{}:input", run_id),
                            label: "copy".to_string(),
                            endpoint: input_endpoint,
                            summary: summary.clone(),
                        },
                        output: StatusEntity {
                            id: format!("{}:output", run_id),
                            label: "copy".to_string(),
                            endpoint: output_endpoint,
                            summary: summary.clone(),
                        },
                        summary,
                    }],
                    ..Default::default()
                }
            }
        },
    )
}

/// What a finished copy moved, as reported on the last line of the run.
pub(super) struct Throughput {
    /// Messages that reached the destination — what a filter left behind.
    pub(crate) rows: u64,
    /// Messages taken off the source, filtered or not. The rate is derived from
    /// this, since the elapsed time covers reading all of them.
    pub(crate) read: u64,
    /// Rows the source could not decrypt.
    pub(crate) rejected: u64,
    /// Rows a `dlq` middleware diverted to its dead-letter target.
    pub(crate) dead_lettered: u64,
    /// Rows the sink refused permanently with no `dlq` to catch them.
    pub(crate) dropped: mq_bridge::route::DroppedMessages,
    pub(crate) elapsed_s: f64,
    pub(crate) rows_per_second: u64,
}

impl Throughput {
    /// `copied 333_495 of 1_000_000 rows` when a filter dropped some, plain
    /// `copied 1_000_000 rows` when nothing was dropped.
    pub(crate) fn rows_display(&self) -> String {
        // Dropped rows count as not copied, like filtered ones. Dead-lettered rows left the
        // source like any other but did not reach the target; they are named on their own.
        let reached = self.rows.saturating_sub(self.dropped.rows);
        let rows = reached.saturating_sub(self.dead_lettered);
        let mut display = if self.read > reached {
            format!("{} of {} rows", grouped(rows), grouped(self.read))
        } else {
            format!("{} rows", grouped(rows))
        };
        if self.dead_lettered > 0 {
            display.push_str(&format!(", dead-lettered {}", grouped(self.dead_lettered)));
        }
        display
    }

    /// Sub-second runs read as milliseconds: `0.07s` hides whether a copy took
    /// 65 ms or 5 ms, and `0.00s` looks like a broken measurement.
    pub(crate) fn elapsed_display(&self) -> String {
        if self.elapsed_s < 1.0 {
            format!("{:.0}ms", self.elapsed_s * 1000.0)
        } else {
            format!("{:.2}s", self.elapsed_s)
        }
    }

    pub(crate) fn rate_display(&self) -> String {
        grouped(self.rows_per_second)
    }

    /// The one line every `copy` prints, whatever the log level. Written to stdout
    /// directly rather than through `tracing`, so silencing the bridge's logging
    /// never silences the answer the user ran the command for.
    pub(crate) fn report(&self, verb: &str) {
        let line = format!(
            "{verb} {} in {} ({} rows/s)",
            self.rows_display(),
            self.elapsed_display(),
            self.rate_display()
        );
        if SUMMARY_TO_STDERR.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

/// Groups digits in threes so a rate stays legible at a glance: `703871` reads as
/// `703_871`.
///
/// Underscore rather than a comma, which half the world reads as a decimal point,
/// or a thin space, which would split the field for anything parsing this line on
/// whitespace.
pub(super) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('_');
        }
        out.push(digit);
    }
    out
}

/// Rates a finished copy. A run too short to time is reported as no rate rather
/// than a number divided by an elapsed time that rounds to zero.
///
/// The rate is rounded to whole rows: the elapsed time includes connection setup,
/// so it approximates a whole run rather than benchmarking the transfer.
pub(super) fn throughput(
    copied: &std::sync::atomic::AtomicU64,
    read: &std::sync::atomic::AtomicU64,
    started: std::time::Instant,
) -> Throughput {
    let rows = copied.load(std::sync::atomic::Ordering::Relaxed);
    let read = read.load(std::sync::atomic::Ordering::Relaxed);
    let elapsed_s = started.elapsed().as_secs_f64();
    // `unpack` delivers more rows than it reads, so rate the larger count.
    let rows_per_second = if elapsed_s > 0.0 {
        (read.max(rows) as f64 / elapsed_s).round() as u64
    } else {
        0
    };
    Throughput {
        rows,
        read,
        rejected: mq_bridge::middleware::rejected_input_messages(),
        dead_lettered: mq_bridge::middleware::dead_lettered_messages(),
        dropped: Default::default(),
        elapsed_s,
        rows_per_second,
    }
}

/// Maps a finished `copy` route to the process result: a route killed by a
/// permanent error must not exit 0, or a cron/timer job reports success while having
/// copied nothing. `None` means the route did not end: Ctrl-C interrupted the wait, or
/// it outlasted `COPY_STOP_TIMEOUT`.
///
/// A route that reached its end can *also* have thrown data away, and that case
/// does not arrive as `Failed`: a sink that rejects a message permanently with no
/// `dlq` middleware to catch it drops the message and the route keeps going, by
/// design — one poison message must not wedge a bridge. mq-bridge tallies those
/// drops and publishes them as the route's error when it ends, precisely so the
/// caller can tell a clean run from a lossy one. Rows that were dropped never
/// reached the destination, so that has to reach the exit status too.
pub(super) fn copy_result(
    outcome: Option<mq_bridge::route::RouteOutcome>,
    error: Option<String>,
    moved: &Throughput,
) -> anyhow::Result<()> {
    use mq_bridge::route::RouteOutcome;

    clear_progress();
    if STDOUT_CLOSED.load(std::sync::atomic::Ordering::Relaxed) {
        anyhow::bail!("stdout was closed; stopped after {}", moved.rows_display());
    }
    if matches!(outcome, Some(RouteOutcome::Failed)) {
        let cause = error.unwrap_or_else(|| "no error reported".to_string());
        anyhow::bail!("copy failed after {}: {cause}", moved.rows_display());
    }
    // A row a `transform` schema rejected before the sink counts as not copied, as on the
    // source side; any other cause, even a recovered transient fault, fails the copy: a
    // non-zero exit is the safe side when the alternative is calling a lossy copy a success.
    // Only a route that ended has replaced its status error with the drop report.
    let only_invalid = outcome.is_some()
        && moved.dropped.total > 0
        && moved.dropped.total == moved.dropped.invalid;
    if let Some(cause) = error.filter(|_| !only_invalid) {
        anyhow::bail!(
            "copy did not deliver every row it read ({}): {cause}",
            moved.rows_display()
        );
    }

    if moved.rejected > 0 {
        anyhow::bail!(
            "copy could not decrypt {} of the rows it read ({}): see the errors above",
            grouped(moved.rejected),
            moved.rows_display()
        );
    }

    match outcome {
        Some(RouteOutcome::Stopped) => moved.report("stopped after copying"),
        Some(RouteOutcome::Completed) => moved.report("copied"),
        // The route did not end: the rows already copied are the answer.
        None => moved.report("stopped after copying"),
        // Already returned above.
        Some(RouteOutcome::Failed) => {}
    }
    Ok(())
}

#[cfg(test)]
mod copy_result_tests {
    use super::mq_bridge::route::RouteOutcome;
    use super::{ColorChoice, Throughput, copy_result};

    // Piping a run into a log file must not fill it with escape sequences, but a
    // terminal keeps its color, and an explicit `always` overrides both signals.
    #[test]
    fn color_follows_the_writer_unless_told_otherwise() {
        assert!(ColorChoice::Auto.enabled(true, false));
        assert!(!ColorChoice::Auto.enabled(false, false));

        // NO_COLOR only speaks for `auto`.
        assert!(!ColorChoice::Auto.enabled(true, true));
        assert!(ColorChoice::Always.enabled(false, true));
        assert!(!ColorChoice::Never.enabled(true, false));
    }

    fn moved(rows: u64) -> Throughput {
        Throughput {
            rows,
            read: rows,
            rejected: 0,
            dead_lettered: 0,
            dropped: Default::default(),
            elapsed_s: 1.0,
            rows_per_second: rows,
        }
    }

    /// A bare `703871` is the number a reader has to count digits on; the summary
    /// line is the one piece of `copy` output that gets read by a human every run.
    #[test]
    fn large_counts_are_grouped_and_short_runs_read_in_milliseconds() {
        assert_eq!(moved(703_871).rate_display(), "703_871");
        assert_eq!(moved(1_167_428).rows_display(), "1_167_428 rows");
        assert_eq!(moved(0).rows_display(), "0 rows");
        assert_eq!(moved(999).rows_display(), "999 rows");

        let mut brief = moved(2);
        brief.elapsed_s = 0.0654;
        assert_eq!(brief.elapsed_display(), "65ms");
        assert_eq!(moved(2).elapsed_display(), "1.00s");
    }

    /// A selective filter must not read as a slowdown: it reduces what lands at the
    /// destination while the copy still reads — and is timed against — every row.
    #[test]
    fn a_filtered_run_reports_both_counts_and_rates_the_rows_it_read() {
        let filtered = Throughput {
            rows: 333_495,
            read: 1_000_000,
            rejected: 0,
            dead_lettered: 0,
            dropped: Default::default(),
            elapsed_s: 1.05,
            rows_per_second: 952_380,
        };
        assert_eq!(filtered.rows_display(), "333_495 of 1_000_000 rows");
        assert_eq!(filtered.rate_display(), "952_380");
        // Nothing dropped: no second number to explain.
        assert_eq!(moved(1_000).rows_display(), "1_000 rows");
    }

    /// Rows the sink dropped did not arrive, so they leave the copied count.
    #[test]
    fn dropped_rows_are_not_counted_as_copied() {
        let mut lossy = moved(4);
        lossy.dropped.total = 1;
        lossy.dropped.rows = 2;
        assert_eq!(lossy.rows_display(), "2 of 4 rows");
        let only_invalid = super::mq_bridge::route::DroppedMessages {
            total: 1,
            invalid: 1,
            rows: 1,
        };
        lossy.dropped = only_invalid;
        assert!(
            copy_result(
                Some(RouteOutcome::Completed),
                Some("dropped".into()),
                &lossy
            )
            .is_ok()
        );
        // A route that did not end still reports its own error, such as a pending send.
        assert!(copy_result(None, Some("send pending".into()), &lossy).is_err());
        lossy.dropped.invalid = 0;
        assert!(
            copy_result(
                Some(RouteOutcome::Completed),
                Some("dropped".into()),
                &lossy
            )
            .is_err()
        );
    }

    /// A route killed by a permanent error ends its task exactly like a real drain
    /// does, so `copy --drain` used to exit 0 and log "source drained" after copying
    /// nothing — silent success for a cron job. The cause must reach the exit status.
    #[test]
    fn failed_outcome_is_an_error_carrying_the_cause() {
        let err = copy_result(
            Some(RouteOutcome::Failed),
            Some("Any driver does not support MySql type Timestamp".to_string()),
            &moved(0),
        )
        .expect_err("a failed route must not report success");
        assert!(
            err.to_string()
                .contains("Any driver does not support MySql type Timestamp"),
            "the permanent error must be surfaced, got: {err}"
        );
    }

    #[test]
    fn failed_outcome_without_a_recorded_error_still_fails() {
        assert!(copy_result(Some(RouteOutcome::Failed), None, &moved(0)).is_err());
    }

    #[test]
    fn drained_and_stopped_and_interrupted_succeed() {
        assert!(copy_result(Some(RouteOutcome::Completed), None, &moved(7)).is_ok());
        assert!(copy_result(Some(RouteOutcome::Stopped), None, &moved(7)).is_ok());
        // Ctrl-C before the route finished.
        assert!(copy_result(None, None, &moved(0)).is_ok());
    }

    /// A sink that permanently rejects a message drops it and the route runs on to
    /// a normal end — by design, so one poison message cannot wedge a bridge. The
    /// rows are gone, so the copy is not a success: pointing a `sql` sink at a
    /// misspelled table used to log a `Dropping message` line per row and then
    /// print `copied 3 rows` and exit 0, which no scheduled job would ever notice.
    #[test]
    fn a_route_that_dropped_rows_is_not_a_successful_copy() {
        let dropped = Some(
            "dropped 3 message(s): sink rejected them permanently and no dlq middleware \
             is configured: no such table: orders"
                .to_string(),
        );

        for outcome in [RouteOutcome::Completed, RouteOutcome::Stopped] {
            let err = copy_result(Some(outcome), dropped.clone(), &moved(3))
                .expect_err("a lossy copy must not report success");
            assert!(
                err.to_string().contains("no such table: orders"),
                "the drop cause must reach the exit status, got: {err}"
            );
        }
    }

    // A headless drain exits non-zero on the same grounds as `copy --drain`.
    #[test]
    fn a_headless_drain_fails_on_any_failed_unstarted_or_lossy_route() {
        use super::drain_result;
        let done = |name: &str, outcome, error: Option<&str>| {
            (name.to_string(), Some(outcome), error.map(str::to_string))
        };

        let clean = [
            done("a", RouteOutcome::Completed, None),
            done("b", RouteOutcome::Completed, None),
        ];
        assert!(drain_result(&clean, 0).is_ok());

        let failed = [
            done("a", RouteOutcome::Completed, None),
            done("b", RouteOutcome::Failed, Some("boom")),
        ];
        let err = drain_result(&failed, 0).unwrap_err().to_string();
        assert!(err.contains("route 'b': boom"), "got: {err}");

        let lossy = [done("a", RouteOutcome::Completed, Some("dropped 2 rows"))];
        assert!(drain_result(&lossy, 0).is_err());

        let err = drain_result(&clean, 1).unwrap_err().to_string();
        assert!(err.contains("1 route(s) did not start"), "got: {err}");
    }
}

#[cfg(test)]
mod dash_tests {
    use super::dash_as_stream;

    #[test]
    fn a_dash_carries_the_bare_payload_unless_a_format_is_named() {
        let stdin = |uri| dash_as_stream(uri, "/dev/stdin");
        assert_eq!(stdin("-"), "file:///dev/stdin?format=payload");
        assert_eq!(
            stdin("-?skip=1|limiter"),
            "file:///dev/stdin?skip=1&format=payload|limiter"
        );
        assert_eq!(
            stdin("-|limiter"),
            "file:///dev/stdin?format=payload|limiter"
        );
        assert_eq!(stdin("-?format=csv"), "file:///dev/stdin?format=csv");
        assert_eq!(stdin("-?%66ormat=csv"), "file:///dev/stdin?%66ormat=csv");
        assert_eq!(
            stdin("-?a=1&format=normal"),
            "file:///dev/stdin?a=1&format=normal"
        );
        assert_eq!(stdin("-x"), "-x");
    }
}
