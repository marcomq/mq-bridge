//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Everything that reads a route's configuration. The rest of `route/` only gets finished parts.

use super::*;
use crate::endpoints::delivery::*;
use crate::endpoints::{
    check_source_position_available, create_consumer_from_route_with_policy,
    create_publisher_from_route_with_source_position, output_has_write_time_named_object_store,
    output_keys_on_source_position, output_passes_through_http_status,
    output_requires_source_metadata, relax_object_naming, resolve_endpoint,
    supports_source_metadata,
};
use crate::models::Middleware;

mod checks;
mod connect;
mod replay;
#[cfg(test)]
mod tests;
mod topology;

pub use connect::schema_transform_to_output;
pub(super) use connect::{
    check_load_mode, forget_caller, is_auth_failure, prepare_start, run_attempt,
};
pub(crate) use topology::endpoint_label;
pub use topology::{DeployedTopology, Topology, TopologyError};
