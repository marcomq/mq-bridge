//! HttpArena WebSocket echo server for mq-bridge (Rust).
//!
//! Accepts WebSocket upgrades on `0.0.0.0:8080` at path `/ws` and echoes each
//! inbound frame back on the same connection (the `echo-ws` profiles).
//!
//! The route is `websocket -> response`: mq-bridge's direct WebSocket path
//! echoes each inbound text/binary frame back on the originating socket. On
//! Linux the library serves each connection on one of its per-core threads.

use mq_bridge::models::{Endpoint, EndpointType, WebSocketConfig, WebSocketExecutionMode};
use mq_bridge::Route;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let listen = std::env::var("MQB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let ws = WebSocketConfig::new(listen)
        .with_path("/ws")
        .with_execution_mode(WebSocketExecutionMode::DirectOnly);
    let route = Route::new(
        Endpoint::new(EndpointType::WebSocket(ws)),
        Endpoint::new_response(),
    );
    route.run("httparena-ws").await?.join().await?;
    Ok(())
}
