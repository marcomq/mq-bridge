//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Everything that reads a route's configuration. The rest of `route/` only gets finished parts.

use super::*;
use crate::endpoints::delivery::*;
use crate::endpoints::{
    check_source_position_available, create_consumer_from_route,
    create_consumer_from_route_with_policy, create_publisher_from_route_with_source_position,
    output_has_write_time_named_object_store, output_keys_on_source_position,
    output_passes_through_http_status, output_requires_source_metadata, relax_object_naming,
    resolve_endpoint, supports_source_metadata,
};
pub use crate::models::Route;
use crate::models::{Endpoint, EndpointType, Middleware};
use crate::traits::{Handler, HandlerError};
use serde::de::DeserializeOwned;

mod builder;
mod checks;
mod connect;
mod registry;
mod replay;
#[cfg(test)]
mod tests;
mod topology;

pub use registry::{
    get_endpoint, get_route, list_routes, register_endpoint, route_outcome, route_status,
    stop_all_routes, stop_route, unregister_endpoint, with_endpoint_overrides,
};
pub(crate) use topology::endpoint_label;
pub use topology::{DeployedTopology, Topology, TopologyError};
