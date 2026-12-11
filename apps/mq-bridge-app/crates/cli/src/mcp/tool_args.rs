//! The arguments each MCP tool takes, and the JSON Schema an agent sees for them.

use super::*;

/// A single message to publish, mapped onto mq-bridge's `CanonicalMessage`
/// (a `payload`, a `message_id`, and string `metadata` headers).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct InputMessage {
    /// The message content — a string (sent verbatim) or any JSON value
    /// (serialized to JSON bytes).
    pub(super) payload: serde_json::Value,
    /// Optional string headers. Conventional keys: `kind` — the message type,
    /// used by mq-bridge's type-based routing/handlers; `correlation_id` and
    /// `reply_to` — request/reply correlation. Any other user headers are passed
    /// through. Keys starting with `mqb.src.` are reserved (source/provenance) and
    /// are stripped, so do not set them.
    #[serde(default)]
    pub(super) metadata: HashMap<String, String>,
    /// Optional message id (string, integer, or MongoDB OID object). If omitted,
    /// a time-ordered UUIDv7 is generated.
    #[serde(default)]
    pub(super) message_id: Option<serde_json::Value>,
}

impl InputMessage {
    pub(super) fn into_canonical(self) -> Result<CanonicalMessage, McpError> {
        let mut msg = if let Some(s) = self.payload.as_str() {
            CanonicalMessage::from(s)
        } else {
            let bytes = serde_json::to_vec(&self.payload)
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            CanonicalMessage::new(bytes, None)
        };
        if let Some(id) = self.message_id {
            // Reuse CanonicalMessage's own id parsing (handles string / int / OID).
            // A malformed id is reported rather than silently replaced by the
            // generated UUID, so the caller's id is never quietly dropped.
            let parsed = CanonicalMessage::from_json(serde_json::json!({ "message_id": id }))
                .map_err(|e| McpError::invalid_params(format!("invalid message_id: {e}"), None))?;
            msg.message_id = parsed.message_id;
        }
        for (k, v) in self.metadata {
            msg.set_metadata(k, v);
        }
        Ok(msg)
    }
}

/// Lean stand-in for the full `Endpoint` schema, which inlines every
/// connector's config (~170 KB per tool). `describe` serves those fields on demand.
pub(super) fn endpoint_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "properties": {
            "middlewares": {
                "type": "array",
                "items": { "type": "object" },
                "description": "Optional middlewares, each keyed by name, e.g. {\"retry\": {\"max_attempts\": 3}}."
            }
        },
        "additionalProperties": true,
        "minProperties": 1
    })
}

/// [`endpoint_schema`] for an `Option<Endpoint>` field, which also accepts `null`.
pub(super) fn optional_endpoint_schema(
    generator: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    let mut schema = endpoint_schema(generator);
    schema.insert("type".into(), serde_json::json!(["object", "null"]));
    schema
}

/// Lean stand-in for the full `Route` schema; see [`endpoint_schema`].
pub(super) fn route_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut endpoint = endpoint_schema(generator).to_value();
    endpoint["description"] = "Endpoint keyed by connector type.".into();
    schemars::json_schema!({
        "type": "object",
        "properties": { "input": endpoint, "output": endpoint },
        "required": ["input"],
        "additionalProperties": true
    })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct PublishArgs {
    /// Target endpoint: one connector-type key with its config, e.g.
    /// `{"kafka": {"url": "localhost:9092", "topic": "orders"}}` or
    /// `{"file": {"path": "/tmp/out.jsonl"}}`, plus an optional `middlewares`
    /// array. `describe` lists the connector types and their config fields.
    #[schemars(schema_with = "endpoint_schema")]
    pub(super) publisher: Endpoint,
    /// A single message to send.
    #[serde(default)]
    pub(super) message: Option<InputMessage>,
    /// A batch of messages to send (alternative to `message`).
    #[serde(default)]
    pub(super) messages: Option<Vec<InputMessage>>,
    /// Optional label for this target, used to group sends in status reporting.
    /// Defaults to the connector type.
    #[serde(default)]
    pub(super) name: Option<String>,
}

/// The `route` argument, together with which tuning keys the caller actually
/// wrote inside it.
///
/// `RouteOptions::{concurrency,batch_size}` are plain `usize` with serde
/// defaults, so a deserialized `Route` cannot say whether the caller omitted
/// them or set them to the library's default of `1`. Going through the raw JSON
/// preserves that distinction, which is what lets `start_route` fill in the app
/// defaults *only* where the caller said nothing.
#[derive(Debug)]
pub(super) struct RouteArg {
    pub(super) route: Route,
    /// `concurrency` as written inside `route`, or `None` if the key was absent.
    pub(super) concurrency: Option<usize>,
    /// `batch_size` as written inside `route`, or `None` if the key was absent.
    pub(super) batch_size: Option<usize>,
}

impl<'de> Deserialize<'de> for RouteArg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        // A key that is present but malformed reads as `None` here and is
        // reported by `Route`'s own deserializer below, so this never has to
        // raise an error of its own.
        let written = |key: &str| value.get(key).and_then(|v| v.as_u64()).map(|v| v as usize);
        let concurrency = written("concurrency");
        let batch_size = written("batch_size");
        let route = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            route,
            concurrency,
            batch_size,
        })
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct StartRouteArgs {
    /// Optional unique route name (auto-generated if omitted).
    #[serde(default)]
    pub(super) name: Option<String>,
    /// The route to run: an `input` (source) endpoint and an `output` (sink)
    /// endpoint — each keyed by connector type, e.g.
    /// `{"input": {"nats": {"url": "localhost:4222", "subject": "orders"}},
    ///   "output": {"file": {"path": "/tmp/out.jsonl"}}}` — plus route options such
    /// as `exit_on_empty` (drain the source then exit), `concurrency` and
    /// `batch_size`. Use `{"null": null}` as the `output` to discard messages.
    /// `describe` lists the connector types and their config fields.
    ///
    /// A `file`/`object_store` source must repeat the `compression`/`encryption`
    /// its data was written with — neither is auto-detected, and a mismatch ends
    /// the route as `completed` having moved few or no messages rather than
    /// failing, so check the moved-message count.
    #[schemars(schema_with = "route_schema")]
    pub(super) route: RouteArg,
    /// Route concurrency. Overrides `concurrency` inside `route` if both are given;
    /// if neither is given the app default applies (the parallelism available to the
    /// process, 4 if unknown), not the library's 1. Higher values parallelize sink
    /// writes; sources that read serially do not speed up.
    #[serde(default)]
    pub(super) concurrency: Option<usize>,
    /// Batch size. Overrides `batch_size` inside `route` if both are given; if
    /// neither is given, the output endpoint's own schema default applies if it
    /// declares one, else the app default (1024), not the library's 512.
    #[serde(default)]
    pub(super) batch_size: Option<usize>,
    /// Keep the last N messages that flow through this route, readable with
    /// `route_messages`. Omit (or 0) to capture nothing, which is the default —
    /// captured payloads are held in memory and returned to the model verbatim.
    #[serde(default)]
    pub(super) capture_last: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct AgentListenArgs {
    /// The name other agents address this one by. Becomes a directory under
    /// `$MQB_AGENTS_DIR` (default `~/.mqb-agents`).
    pub(super) name: String,
    /// Optional source endpoint replacing the default local directory — any
    /// connector, e.g. `{"nats": {"url": "...", "stream": "AGENTS", "subject":
    /// "agents.me"}}`, to receive from agents that are not on this machine.
    #[serde(default)]
    #[schemars(schema_with = "optional_endpoint_schema")]
    pub(super) input: Option<Endpoint>,
    /// How many messages to hold for `route_messages`. Defaults to 200.
    #[serde(default)]
    pub(super) capture_last: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct AgentSendArgs {
    /// The recipient agent's name. Required unless `output` names the target
    /// explicitly.
    #[serde(default)]
    pub(super) to: Option<String>,
    /// The message to deliver — a string, or any JSON value.
    pub(super) message: serde_json::Value,
    /// Optional sink endpoint replacing the recipient's local inbox directory,
    /// for an agent reachable over a broker rather than this filesystem.
    #[serde(default)]
    #[schemars(schema_with = "optional_endpoint_schema")]
    pub(super) output: Option<Endpoint>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct GenerateCliCommandArgs {
    /// Optional route name in the generated configuration.
    #[serde(default)]
    pub(super) name: Option<String>,
    /// The same route JSON accepted by `start_route`.
    #[schemars(schema_with = "route_schema")]
    pub(super) route: RouteArg,
    /// Route concurrency. Overrides a value inside `route`.
    #[serde(default)]
    pub(super) concurrency: Option<usize>,
    /// Batch size. Overrides a value inside `route`.
    #[serde(default)]
    pub(super) batch_size: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct DescribeArgs {
    /// A scheme (`kafka`), alias, endpoint type (`sqlx`) or middleware (`retry`).
    /// Omit it for the whole catalog.
    #[serde(default)]
    pub(super) name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct RouteNameArg {
    /// The route name, as returned by `start_route` or listed by `list_routes`.
    pub(super) name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct WaitRouteArgs {
    /// The route name.
    pub(super) name: String,
    /// How long to wait before giving up and returning `finished: false`, in
    /// milliseconds. Defaults to 60000; values above 18000000 are clamped. The
    /// route keeps running when the wait times out.
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(super) struct RouteStatusArgs {
    /// A specific route name; omit to report every running route.
    #[serde(default)]
    pub(super) name: Option<String>,
}
