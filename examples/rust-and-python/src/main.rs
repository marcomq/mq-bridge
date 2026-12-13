//! The `pricing` service in Rust. `python/pricing.py` is the same service in Python.

use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route, anyhow, plugin};
use serde_json::Value;

async fn price(message: CanonicalMessage) -> Result<Handled, HandlerError> {
    let mut order: Value = message
        .parse()
        .map_err(|error| HandlerError::NonRetryable(error.into()))?;
    let quantity = order["quantity"].as_u64().unwrap_or(0);
    order["total_cents"] = (quantity * 250).into();
    order["priced_by"] = "rust".into();
    Ok(Handled::Publish(CanonicalMessage::from(order)))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    plugin::load_installed_plugin("full")?; // provides the gRPC endpoint

    let route = Route::from_file("routes.yaml", "pricing")?.with_handler(price);
    let service = route.run("pricing").await?;
    tokio::signal::ctrl_c().await?;
    service.stop().await;
    service.join().await?;
    Ok(())
}
