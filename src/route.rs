//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Running a [`Route`]: read batches from the input, send them to the output, commit them.
//!
//! # One batch
//!
//! ```text
//! batch = reader.next()               // consumer.receive_batch: input middlewares run here
//! sent  = publisher.send_batch(batch) // output middlewares and the handler run here
//! dispositions = ack, nack or reply per message, by `sent` and the failure policy
//! commit(dispositions)                // back to the source, in its order if it needs one
//! ```
//!
//! `Reader` (`run.rs`) and `send_batch_and_commit` (`send.rs`) hold these steps. The one run loop
//! around them (`RouteParts::run`) only decides when to read and when to stop; `Senders`
//! (`senders.rs`) decides how many sends overlap.
//!
//! # Lifecycle
//!
//! 1. **Check** (`config/checks.rs`): before anything connects, `check_with_resume` loads named
//!    plugins, rejects `random_panic` unless `allow_fault_injection` is set, and refuses replay setups that would
//!    duplicate or lose data. `config/replay.rs` decides where the source resumes and which
//!    [`DeliveryGuarantee`] the route has.
//! 2. **Start** (`config/connect.rs`, `reconnect.rs`, `run.rs`): [`Route::run`] spawns one task holding the reconnect
//!    loop and waits until the first connection is ready. Each attempt runs `run_attempt`:
//!    - a fast path for endpoint pairs that copy without the batch loop
//!      (`endpoints::try_run_fast_path_route`), otherwise `connect` builds the publisher and
//!      consumer, and `RouteParts::run` runs the loop without knowing the configuration. It
//!      hands each batch to `Senders`, unless the consumer takes the output itself
//!      (`MessageConsumer::offer_direct`):
//!    - `Inline` for `concurrency: 1`: one send at a time in source order, while the next
//!      batch is read, with no channel in between;
//!    - `Pool` otherwise: a worker pool, with an `OrderTicket` when the sink must see
//!      batches in order.
//! 3. **Send and commit** (`send.rs`, `commit.rs`): `send_batch_and_commit` sends one batch,
//!    maps the responses to per-message dispositions, applies the failure policy (retry,
//!    drop with a record, stop the route), then commits through the `CommitRouter`:
//!    in order through a sequencer for cumulative-ack sources (Kafka, AMQP), concurrently
//!    otherwise. A publisher with deferred commits holds them in a `FlushGate` until
//!    its next flush.
//! 4. **Stop**: the shutdown channel ends the loop; in-flight sends finish, held commits
//!    flush, unpicked batches are nacked. `hooks.rs` runs the endpoints' connect and
//!    disconnect hooks around each attempt. [`RouteOutcome`] (`handle.rs`) says why it ended.
//!
//! An error inside an attempt reconnects after `reconnect_interval_ms`; an `exit_on_empty`
//! route gives up after a bounded number of reconnects.
//!
//! # State
//!
//! | What | Where | Holds |
//! |---|---|---|
//! | deployed routes | `ROUTE_REGISTRY` (`config/registry.rs`) | name → route + [`RouteHandle`], filled by [`Route::deploy`] |
//! | named endpoints | `ENDPOINT_REF_REGISTRY` (`config/registry.rs`) | name → endpoint for `ref:`, see [`register_endpoint`] |
//! | ref overlay | `ENDPOINT_REF_OVERLAY` (`config/registry.rs`, thread-local) | see [`with_endpoint_overrides`] |
//! | display names | `ROUTE_DISPLAY_NAMES` (`names.rs`) | key → name shown in logs and errors |
//! | read positions | `RUN_POSITIONS` (`reconnect.rs`, task-local) | per run: where a source without a checkpoint resumes after a reconnect; sinks that connected once |
//! | per-route status | [`RouteHandle`] | health, outcome, dropped messages, sends in flight |
//!
//! [`Route::run`] does not register the route; only [`Route::deploy`] does.
//!
//! # Files
//!
//! | File | Does |
//! |---|---|
//! | `reconnect.rs`, `run.rs`, `senders.rs` | reconnect loop; run loop and reader; `Inline` and `Pool` senders |
//! | `send.rs`, `order.rs` | one batch: send and failure policy; publish order for an ordered sink |
//! | `commit.rs`, `flush_gate.rs` | ordered or concurrent commit; deferred commits |
//! | `options.rs`, `handle.rs` | settings of a run; its handle and outcome |
//! | `hooks.rs`, `names.rs` | connect hooks; display names |
//!
//! Only `config/` reads a route's configuration:
//!
//! | File | Does |
//! |---|---|
//! | `builder.rs` | `with_*` options and handlers |
//! | `checks.rs`, `replay.rs` | pre-start checks; resume position and delivery guarantee |
//! | `connect.rs` | start from the configuration: output settings, publisher and consumer |
//! | `registry.rs` | deployed routes and named endpoints |
//! | `topology.rs` | several routes declared, started and stopped from one place |

use crate::errors::ProcessingError;
use crate::traits::{
    BatchCommitFunc, ConsumerError, DisconnectOutcome, EndpointStatus, MessageConsumer,
    MessageDisposition, MessagePublisher, PublisherError, SentBatch, with_disconnect_outcome,
};
use async_channel::{Sender, bounded};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::{
    select,
    task::{JoinHandle, JoinSet},
};
use tracing::{debug, error, info, trace, warn};

mod builder;
mod commit;
#[cfg(feature = "config")]
mod config;
mod flush_gate;
mod handle;
mod hooks;
mod listener;
mod names;
mod options;
mod order;
mod reconnect;
mod registry;
mod run;
mod send;
mod senders;
mod start;
#[cfg(not(feature = "config"))]
mod untyped;

use commit::*;
use flush_gate::FlushGate;
use listener::KeptListener;
use names::*;
use order::*;
#[cfg(test)]
use reconnect::{STABLE_RUN, forward_buffered_ready};
use run::*;
use send::*;
use senders::Senders;

pub use crate::models::Route;
use crate::models::{Endpoint, EndpointType, MAX_ENDPOINT_DEPTH};
use crate::traits::Handler;
#[cfg(feature = "config")]
pub use config::*;
#[cfg(feature = "config")]
use config::{check_load_mode, forget_caller, is_auth_failure, prepare_start, run_attempt};
use handle::OutcomeGuard;
pub(crate) use handle::{DropReport, PendingSends};
pub use handle::{DroppedMessages, RouteHandle, RouteOutcome};
use hooks::{consumer_disconnect_result, disconnect_outcome};
pub(crate) use hooks::{
    publisher_disconnect_result, run_consumer_connect_hook, run_consumer_disconnect_hook,
    run_publisher_connect_hook, run_publisher_disconnect_hook,
};
pub(crate) use names::route_display_name;
pub use names::set_route_display_name;
pub use options::{DeliveryGuarantee, RouteOptions};
#[cfg(feature = "plugin-host")]
pub(crate) use order::LentTurn;
#[cfg(test)]
pub(crate) use order::PublishTurn;
#[cfg(test)]
pub(crate) use order::with_publish_turn;
pub(crate) use order::{OrderTicket, TURN, Turn, send_in_turn};
pub(crate) use reconnect::RUN_POSITIONS;
#[cfg(any(feature = "sqlite", feature = "sqlx", feature = "file"))]
pub(crate) use reconnect::RunPositions;
#[cfg(test)]
pub(crate) use reconnect::run_with_connect;
pub use registry::{
    get_endpoint, get_route, list_routes, register_endpoint, route_outcome, route_status,
    stop_all_routes, stop_route, unregister_endpoint, with_endpoint_overrides,
};
pub(crate) use registry::{resolve_endpoint, resolve_output};
pub(crate) use send::TransientPublishFailurePolicy;
#[cfg(not(feature = "config"))]
use untyped::{check_load_mode, forget_caller, is_auth_failure, prepare_start, run_attempt};

// Re-export extensions for backward compatibility and internal usage
pub use crate::extensions::{
    get_endpoint_factory, get_middleware_factory, register_endpoint_factory,
    register_middleware_factory,
};
