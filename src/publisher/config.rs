//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Creates a [`Publisher`] from an endpoint configuration.

use super::Publisher;
use crate::{endpoints, models};

pub use crate::middleware::apply_middlewares_to_publisher as apply_middlewares;

impl Publisher {
    /// Creates a new publisher for the given endpoint configuration.
    pub async fn new(endpoint: models::Endpoint) -> anyhow::Result<Self> {
        let publisher = endpoints::create_publisher_from_route("publisher", &endpoint).await?;
        Ok(Self {
            publisher,
            runtime: tokio::runtime::Handle::try_current().ok(),
            label: crate::route::endpoint_label(&endpoint).into(),
        })
    }

    /// Creates a publisher from a JSON endpoint configuration.
    ///
    /// Convenience over [`Publisher::new`] for callers that hold a
    /// `serde_json::Value` (e.g. loaded from a config file or built at runtime),
    /// mirroring the `from_config` constructor exposed by the language bindings.
    /// The value is the endpoint body keyed by type, e.g. `{"kafka": { ... }}`.
    pub async fn from_config(config: serde_json::Value) -> anyhow::Result<Self> {
        let endpoint: models::Endpoint = serde_json::from_value(config)?;
        Self::new(endpoint).await
    }
}
