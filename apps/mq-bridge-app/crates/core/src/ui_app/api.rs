//! The JSON types of the UI API.

use super::*;

#[derive(Debug, Clone, Default, serde::Serialize, JsonSchema)]
pub struct RuntimeStatusResponse {
    pub active_consumers: Vec<String>,
    pub active_routes: Vec<String>,
    pub route_throughput: HashMap<String, f64>,
    pub consumers: HashMap<String, ConsumerStatusSnapshot>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct PeerStatusResponse {
    pub current_instance_id: String,
    pub instances: Vec<InstanceStatus>,
}

/// Runtime status of one configured consumer. MCP status is converted directly
/// into the separate, sanitized registry schema before it leaves that process.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct ConsumerStatusSnapshot {
    pub running: bool,
    pub status: EndpointStatusSnapshot,
    pub throughput: f64,
    pub message_sequence: u64,
    pub capture_enabled: bool,
    pub capture_keep_last: usize,
    /// How the route ended, or `None` while it is still running.
    ///
    /// `running: false` alone cannot tell a drained `exit_on_empty` job from one
    /// that was stopped by hand or died on a permanent error — all three leave a
    /// grey badge. `#[serde(default)]` so reports from an older MCP process,
    /// which never sends the field, still deserialize.
    #[serde(default)]
    pub outcome: Option<RouteOutcomeSnapshot>,
}

#[derive(Debug, Clone, serde::Serialize, JsonSchema)]
pub struct ConsumerStatusResponse {
    pub running: bool,
    pub status: EndpointStatusSnapshot,
    /// See [`ConsumerStatusSnapshot::outcome`].
    pub outcome: Option<RouteOutcomeSnapshot>,
}

/// How a route's task ended, mirroring [`mq_bridge::route::RouteOutcome`].
///
/// Mirrored rather than re-exported because this crosses the UI type generator;
/// the core enum derives neither. The wire representation is identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RouteOutcomeSnapshot {
    /// The source drained and the route exited on its own. The job succeeded.
    Completed,
    /// Terminated by an explicit stop or shutdown.
    Stopped,
    /// Terminated by a permanent error; the cause is in `status.error`.
    Failed,
}

impl From<RouteOutcome> for RouteOutcomeSnapshot {
    fn from(outcome: RouteOutcome) -> Self {
        match outcome {
            RouteOutcome::Completed => Self::Completed,
            RouteOutcome::Stopped => Self::Stopped,
            RouteOutcome::Failed => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct EndpointStatusSnapshot {
    pub healthy: bool,
    pub target: String,
    #[serde(default)]
    pub pending: Option<usize>,
    #[serde(default)]
    pub capacity: Option<usize>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub details: serde_json::Value,
}

impl From<mq_bridge::traits::EndpointStatus> for EndpointStatusSnapshot {
    fn from(status: mq_bridge::traits::EndpointStatus) -> Self {
        Self {
            healthy: status.healthy,
            target: status.target,
            pending: status.pending,
            capacity: status.capacity,
            error: status.error,
            details: status.details,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct PublishRequest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub publisher_id: Option<String>,
    pub payload: String,
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    #[serde(default)]
    pub endpoint: Option<mq_bridge::models::Endpoint>,
}

#[derive(Debug, Clone, serde::Serialize, JsonSchema)]
pub struct PublishResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct ConfigRecoveryStatusResponse {
    pub mode: Option<String>,
    pub reason: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonSchema)]
pub struct ConfigRecoveryResetResponse {
    pub backup_path: String,
}

#[derive(Debug, Clone, serde::Serialize, JsonSchema)]
pub struct StorageSecurityInfoResponse {
    pub target: String,
    pub encrypted: bool,
    pub persistent: bool,
    pub key_source: String,
    pub key_store_available: bool,
    pub encrypted_config_available: bool,
    pub persistent_messages_available: bool,
    pub config_encrypted: bool,
    pub messages_encrypted: bool,
    pub messages_persistent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_key_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, JsonSchema)]
pub struct FeatureAvailabilityResponse {
    pub ibm_mq: bool,
    pub kafka: bool,
    pub nats: bool,
    pub amqp: bool,
    pub mqtt: bool,
    pub http: bool,
    pub grpc: bool,
    pub zeromq: bool,
    pub mongodb: bool,
    pub aws: bool,
    pub sled: bool,
    pub redis_streams: bool,
    pub object_store: bool,
}

impl FeatureAvailabilityResponse {
    pub fn detect() -> Self {
        Self {
            ibm_mq: cfg!(feature = "ibm-mq"),
            kafka: cfg!(feature = "kafka") || cfg!(feature = "full"),
            nats: cfg!(feature = "nats") || cfg!(feature = "full"),
            amqp: cfg!(feature = "amqp") || cfg!(feature = "full"),
            mqtt: cfg!(feature = "mqtt") || cfg!(feature = "full"),
            http: cfg!(feature = "http") || cfg!(feature = "full"),
            grpc: cfg!(feature = "grpc") || cfg!(feature = "full"),
            zeromq: cfg!(feature = "zeromq") || cfg!(feature = "full"),
            mongodb: cfg!(feature = "mongodb") || cfg!(feature = "full"),
            aws: cfg!(feature = "aws") || cfg!(feature = "full"),
            sled: cfg!(feature = "sled") || cfg!(feature = "full"),
            redis_streams: cfg!(feature = "redis-streams") || cfg!(feature = "full"),
            object_store: cfg!(feature = "object-store") || cfg!(feature = "full"),
        }
    }
}
