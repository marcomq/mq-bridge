//! What the MCP server reports to the shared status registry and the UI.

use super::*;

#[derive(Default)]
pub(super) struct McpStatusSnapshot {
    pub(super) routes: HashMap<String, McpRouteStatus>,
    pub(super) publishers: HashMap<String, ConsumerStatusSnapshot>,
}

pub(super) struct McpRouteStatus {
    pub(super) snapshot: ConsumerStatusSnapshot,
    pub(super) input: String,
    pub(super) output: String,
    pub(super) started_at_ms: Option<u64>,
    pub(super) average_throughput: f64,
}

impl McpRouteStatus {
    pub(super) fn summary(&self) -> StatusSummary {
        StatusSummary {
            started_at_ms: self.started_at_ms,
            average_throughput: self.average_throughput,
            ..StatusSummary::from(&self.snapshot)
        }
    }
}

/// The connector type of an endpoint, e.g. `"kafka"`, with no config attached.
///
/// `EndpointType` serializes as a single-key object keyed by connector name, so
/// the key alone is the label. Anything unexpected degrades to `"unknown"`
/// rather than risking a serialized config reaching the UI.
pub(super) fn endpoint_type_label(endpoint_type: &EndpointType) -> String {
    match serde_json::to_value(endpoint_type) {
        Ok(serde_json::Value::Object(map)) => map
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| "unknown".to_string()),
        Ok(serde_json::Value::String(s)) => s,
        _ => "unknown".to_string(),
    }
}

/// Builds the status snapshot reported to the UI for one route or publisher.
///
/// Deliberately constructs [`EndpointStatusSnapshot`] field by field instead of
/// converting from `EndpointStatus`: `target` is replaced with the local name and
/// `details` is dropped, because both are free-form and could otherwise carry a
/// connection string to the UI. `error` is kept — it is what makes a failing
/// route diagnosable — so it must stay a message, never a rendered config.
///
/// `capture_*` are always reported as off: the capture buffer lives in this
/// process's memory and the UI cannot read it, so advertising it would promise
/// messages the UI can never fetch.
pub(super) fn report_snapshot(
    name: &str,
    healthy: bool,
    error: Option<String>,
    running: bool,
    outcome: Option<RouteOutcomeSnapshot>,
    messages: u64,
    throughput: f64,
) -> ConsumerStatusSnapshot {
    ConsumerStatusSnapshot {
        running,
        status: EndpointStatusSnapshot {
            healthy,
            target: name.to_string(),
            pending: None,
            capacity: None,
            error,
            details: serde_json::Value::Null,
        },
        throughput,
        message_sequence: messages,
        capture_enabled: false,
        capture_keep_last: 0,
        outcome,
    }
}

/// `endpoint` is the connector type, never a name: `sanitize_endpoint` would let
/// a route name through as if it were one. Callers with no type pass `"unknown"`.
pub(super) fn status_entity(
    name: &str,
    endpoint: &str,
    snapshot: &ConsumerStatusSnapshot,
) -> StatusEntity {
    StatusEntity {
        id: name.to_string(),
        label: name.to_string(),
        endpoint: endpoint.to_string(),
        summary: StatusSummary::from(snapshot),
    }
}
