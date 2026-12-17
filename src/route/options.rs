//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The settings of a run that don't depend on its endpoints.

use serde::{Deserialize, Serialize};

/// Fine-tuning options for a route's execution.
///
/// These options control concurrency, batching, and commit behavior for message processing.
///
/// # Examples
///
/// ```
/// use mq_bridge::route::RouteOptions;
///
/// let options = RouteOptions {
///     description: "My Route".to_string(),
///     concurrency: 10,
///     batch_size: 5,
///     commit_concurrency_limit: 1024,
///     ..Default::default()
/// };
/// ```
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RouteOptions {
    /// A human-readable description of the route's purpose. Defaults to an empty string.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// (Optional) Number of concurrent processing tasks for this route. While it improves throughput for high-latency
    /// handlers, it adds synchronization overhead for ordered commits and may lead to out-of-order processing
    /// in the handler. Above 1, whole batches may also reach the sink out of source order (rows keep their order
    /// within a batch) unless the sink declares itself order-sensitive, as `file` does.
    /// Defaults to 1.
    #[serde(default = "default_concurrency")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub concurrency: usize,
    /// (Optional) Maximum number of messages to process in a single batch. The consumer waits for at least one message
    /// and then attempts to fetch more if available. Increasing this improves throughput but also increases
    /// the potential impact of a single batch processing failure. Defaults to 512.
    #[serde(default = "default_batch_size")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub batch_size: usize,
    /// (Optional) The maximum number of batch commits queued or running at once. Once reached,
    /// the route stops reading until a commit finishes. Defaults to 4096.
    #[serde(default = "default_commit_concurrency_limit")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub commit_concurrency_limit: usize,
    /// Time to wait for a route to establish connections before startup fails. Defaults to 5000ms.
    #[serde(default = "default_startup_timeout_ms")]
    pub startup_timeout_ms: u64,
    /// Time to wait before reconnecting after a transient route failure. Defaults to 5000ms.
    #[serde(default = "default_reconnect_interval_ms")]
    pub reconnect_interval_ms: u64,
    /// Delay after an empty receive batch to avoid hot polling. Set to 0 to only yield. Defaults to 10ms.
    #[serde(default = "default_empty_batch_delay_ms")]
    pub empty_batch_delay_ms: u64,
    /// Allows fault-injection middleware such as random_panic. Disabled by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "schema", schemars(default = "bool::default"))]
    pub allow_fault_injection: bool,
    /// If true, the route exits gracefully once the source yields an empty batch
    /// (drain-then-exit). Off by default — routes normally poll indefinitely.
    /// A drain that fails before it delivered anything ends at once; later after ten reconnects without a commit between.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "schema", schemars(default = "bool::default"))]
    pub exit_on_empty: bool,
    /// Fail the route at startup unless its inferred delivery guarantee is at least this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_delivery: Option<DeliveryGuarantee>,
}

/// What a route guarantees about its sink effect, as inferred from its configuration.
///
/// Ordered weakest to strongest, so a requirement is met by any guarantee `>=` it.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeliveryGuarantee {
    /// The source forgets a message once it hands it over; a crash can lose it.
    AtMostOnce,
    /// Acked only after the sink accepted it; a crash or retry can repeat the write.
    AtLeastOnce,
    /// At-least-once delivery absorbed by an idempotent sink write: the effect lands once.
    EffectivelyOnce,
}

impl std::fmt::Display for DeliveryGuarantee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AtMostOnce => "at-most-once",
            Self::AtLeastOnce => "at-least-once",
            Self::EffectivelyOnce => "effectively-once",
        })
    }
}

impl RouteOptions {
    /// Fail the route at startup unless it can deliver at least `guarantee`.
    pub fn with_required_delivery(mut self, guarantee: DeliveryGuarantee) -> Self {
        self.required_delivery = Some(guarantee);
        self
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.concurrency == 0 {
            return Err(anyhow::anyhow!("route concurrency must be at least 1"));
        }
        if self.batch_size == 0 {
            return Err(anyhow::anyhow!("route batch_size must be at least 1"));
        }
        if self.commit_concurrency_limit == 0 {
            return Err(anyhow::anyhow!(
                "route commit_concurrency_limit must be at least 1"
            ));
        }
        if self.batch_size > Self::MAX_BATCH_SIZE {
            return Err(anyhow::anyhow!(
                "route batch_size {} is above the limit of {}",
                self.batch_size,
                Self::MAX_BATCH_SIZE
            ));
        }
        if self.concurrency > Self::MAX_CONCURRENCY {
            return Err(anyhow::anyhow!(
                "route concurrency {} is above the limit of {}",
                self.concurrency,
                Self::MAX_CONCURRENCY
            ));
        }
        if self.reconnect_interval_ms == 0 {
            return Err(anyhow::anyhow!(
                "route reconnect_interval_ms must be at least 1"
            ));
        }
        if self.startup_timeout_ms == 0 {
            return Err(anyhow::anyhow!(
                "route startup_timeout_ms must be at least 1"
            ));
        }
        Ok(())
    }

    /// Largest `batch_size` a route accepts; above it the batch buffers cannot be allocated.
    pub const MAX_BATCH_SIZE: usize = 100_000_000;
    /// Largest `concurrency` a route accepts; each unit is a worker task.
    pub const MAX_CONCURRENCY: usize = 1_000_000;
    /// Messages in flight above which [`Self::in_flight_warning`] reports.
    pub const IN_FLIGHT_WARN_THRESHOLD: usize = 100_000_000;

    /// Warns when the route may hold more messages in memory than is usually intended. A
    /// sequential route holds the batch being sent and the one read ahead; a concurrent one
    /// holds one batch per worker, a full work queue and the batch waiting to enter it.
    pub fn in_flight_warning(&self) -> Option<String> {
        let batches = match self.concurrency {
            0 | 1 => 2,
            n => n.saturating_mul(2).saturating_add(1),
        };
        let in_flight = self.batch_size.saturating_mul(batches);
        (in_flight > Self::IN_FLIGHT_WARN_THRESHOLD).then(|| {
            format!(
                "batch_size {} with concurrency {} lets {in_flight} messages or more be in memory \
                 at once. Lower one of them unless the host has the memory for it.",
                self.batch_size, self.concurrency
            )
        })
    }

    /// Whether nothing but the description is set.
    pub(crate) fn are_default(&self) -> bool {
        let description = self.description.clone();
        *self
            == Self {
                description,
                ..Self::default()
            }
    }
}

impl Default for RouteOptions {
    fn default() -> Self {
        Self {
            description: String::new(),
            concurrency: default_concurrency(),
            batch_size: default_batch_size(),
            commit_concurrency_limit: default_commit_concurrency_limit(),
            startup_timeout_ms: default_startup_timeout_ms(),
            reconnect_interval_ms: default_reconnect_interval_ms(),
            empty_batch_delay_ms: default_empty_batch_delay_ms(),
            allow_fault_injection: false,
            exit_on_empty: false,
            required_delivery: None,
        }
    }
}

fn default_concurrency() -> usize {
    1
}

fn default_batch_size() -> usize {
    512
}

fn default_commit_concurrency_limit() -> usize {
    4096
}

fn default_startup_timeout_ms() -> u64 {
    5000
}

fn default_reconnect_interval_ms() -> u64 {
    5000
}

fn default_empty_batch_delay_ms() -> u64 {
    10
}
