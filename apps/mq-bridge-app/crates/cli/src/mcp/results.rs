//! Tool results: route entries, captured messages and send outcomes as JSON.

use super::*;

/// Capture buffer topic for an MCP-started route.
///
/// Deliberately distinct from the UI's `ui_collector_` prefix: an MCP route is an
/// ad-hoc, unpersisted thing and must never be confused with a configured
/// consumer or publisher.
pub(super) fn capture_topic(route_name: &str) -> String {
    format!("mcp_collector_{route_name}")
}

pub(super) fn pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

pub(super) fn ok_json(value: serde_json::Value) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(pretty(&value))])
}

/// A tool result flagged as an error (`is_error = true`) so the client/LLM does
/// not mistake a (partial) failure for success.
pub(super) fn err_json(value: serde_json::Value) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(pretty(&value))])
}

/// Every fresh lease in `registry`, for the `bridge_status` tool.
pub(super) async fn bridge_status_json(registry: &LocalStatusRegistry) -> serde_json::Value {
    serde_json::json!({
        "current_pid": std::process::id(),
        "instances": list_off_thread(registry).await,
    })
}

/// Whether a route's task has ended, or `None` when that cannot be determined.
///
/// `RouteHandle::outcome` is `Some` exactly when the task is done, so its
/// presence is the completion signal; [`route_outcome`] reports *how* it ended.
pub(super) fn route_finished(handle: &RouteHandle) -> Option<bool> {
    Some(handle.outcome().is_some())
}

/// How a route terminated (`completed` / `stopped` / `failed`), or `None` while
/// it is still running.
///
/// `finished` alone cannot tell a drained `exit_on_empty` job from one that died
/// on a permanent error — both stop the task — so the outcome is reported
/// alongside it. On `failed`, the cause is in the entry's `status.error`.
pub(super) fn route_outcome(handle: &RouteHandle) -> Option<RouteOutcome> {
    handle.outcome()
}

/// One entry describing a running route: its connection health plus the live
/// message counters the web UI reports for its own consumers.
///
/// `finished` says whether the route's task has ended; `outcome` says how
/// (`completed` / `stopped` / `failed`, `null` while running). A route started
/// with `exit_on_empty` reports `finished: true, outcome: "completed"` once it
/// has drained.
///
/// Two rates are reported, because they answer different questions.
/// `messages_per_second` is instantaneous and decays to ~0 within seconds of a
/// drain finishing, so it only describes a route that is running *now*.
/// `average_messages_per_second` over `elapsed_s` is the rate the route actually
/// achieved, and it stays put once the route goes idle — that is the one to quote
/// for a completed job. Both are absent until the sampler has observed the route.
pub(super) fn route_entry_json(
    name: &str,
    handle: &RouteHandle,
    messages: u64,
    messages_per_second: f64,
    timing: Option<RouteTiming>,
) -> serde_json::Value {
    let (elapsed_s, average_messages_per_second) = elapsed_and_average(messages, timing);
    serde_json::json!({
        "name": name,
        "source": "mcp",
        "status": serde_json::to_value(handle.status()).unwrap_or_default(),
        "finished": route_finished(handle),
        "outcome": route_outcome(handle),
        "messages": messages,
        "dropped": handle.dropped().rows,
        "messages_per_second": round2(messages_per_second),
        "elapsed_s": elapsed_s,
        // Averaged over the authoritative counter rather than `t.average_throughput`,
        // whose numerator is the sampler's own total. A route that finishes between
        // two sampler ticks leaves that total at 0 while `elapsed` is already set,
        // which reported 0.0 rows/s for a job that had just moved 100.
        "average_messages_per_second": average_messages_per_second,
    })
}

pub(super) fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub(super) fn elapsed_and_average(
    messages: u64,
    timing: Option<RouteTiming>,
) -> (Option<f64>, Option<f64>) {
    let elapsed_s = timing.map(|timing| round2(timing.elapsed.as_secs_f64()));
    let average_messages_per_second = timing.map(|timing| {
        let seconds = timing.elapsed.as_secs_f64();
        round2(if seconds > 0.0 {
            messages as f64 / seconds
        } else {
            0.0
        })
    });
    (elapsed_s, average_messages_per_second)
}

/// Renders one captured message in the same shape the web UI's `/messages`
/// endpoint returns, so both surfaces describe a message identically.
pub(super) fn captured_message_json(mut m: CanonicalMessage) -> serde_json::Value {
    m.remove_metadata(CAPTURE_SOURCE_KEY);
    let time = format_capture_time(m.remove_metadata(CAPTURE_TIME_KEY).as_deref());
    let metadata: HashMap<&str, &str> = m.metadata_iter().collect();

    // Structured payloads are returned as JSON; anything else as a string.
    let payload: serde_json::Value = serde_json::from_slice(&m.payload)
        .unwrap_or_else(|_| serde_json::Value::String(m.get_payload_str().to_string()));

    serde_json::json!({
        "time": time,
        "metadata": metadata,
        "payload": payload,
    })
}

pub(super) fn invalid(msg: impl Into<String>) -> McpError {
    McpError::invalid_params(msg.into(), None)
}

pub(super) fn internal(msg: impl Into<String>) -> McpError {
    McpError::internal_error(msg.into(), None)
}

pub(super) fn describe_sent(sent: Sent) -> serde_json::Value {
    match sent {
        Sent::Ack => serde_json::json!({ "status": "Ack" }),
        Sent::Response(msg) => serde_json::json!({
            "status": "Response",
            "payload": msg.get_payload_str(),
            "metadata": msg.metadata_iter().collect::<HashMap<_, _>>(),
        }),
    }
}

/// Describes a batch send outcome. Returns the JSON summary and whether any
/// message failed (so the caller can flag the tool result as an error).
pub(super) fn describe_sent_batch(sent: SentBatch, count: usize) -> (serde_json::Value, bool) {
    match sent {
        SentBatch::Ack => (serde_json::json!({ "status": "Ack", "sent": count }), false),
        SentBatch::Partial { responses, failed } => {
            let failed_count = failed.len();
            let sent_ok = count.saturating_sub(failed_count);
            let value = serde_json::json!({
                "status": if failed_count == 0 { "Ack" } else { "Partial" },
                "sent": sent_ok,
                "failed": failed_count,
                "errors": failed.iter().map(|(_, e)| e.to_string()).collect::<Vec<_>>(),
                "responses": responses.map(|r| {
                    r.iter().map(|m| m.get_payload_str().to_string()).collect::<Vec<_>>()
                }),
            });
            (value, failed_count > 0)
        }
    }
}
