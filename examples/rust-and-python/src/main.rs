//! The `pricing` service in Rust. `python/pricing.py` is the same service in Python.

use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route, anyhow, plugin};
use serde_json::{Value, json};

async fn price(message: CanonicalMessage) -> Result<Handled, HandlerError> {
    let mut order: Value = message
        .parse()
        .map_err(|error| HandlerError::NonRetryable(error.into()))?;
    let Some(total) = order["quantity"]
        .as_u64()
        .and_then(|quantity| quantity.checked_mul(250))
    else {
        // A reply, not an error: an error would fail the whole gRPC call of `orders`.
        let rejection = CanonicalMessage::from(json!({ "error": "invalid quantity" }))
            .with_metadata_kv("http_status_code", "400");
        return Ok(Handled::Publish(rejection));
    };
    order["total_cents"] = total.into();
    order["priced_by"] = "rust".into();
    Ok(Handled::Publish(CanonicalMessage::from(order)))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Provides the gRPC endpoint. With the feature `grpc` instead of `plugin`, remove this line
    // and the `plugin` import.
    plugin::load_installed_plugin("full")?;

    let route = Route::from_file("routes.yaml", "pricing")?.with_handler(price);
    let service = route.run("pricing").await?;
    tokio::signal::ctrl_c().await?;
    service.stop().await;
    service.join().await?;
    Ok(())
}
