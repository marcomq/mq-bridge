//! HttpArena WebSocket echo server for mq-bridge (Rust).
//!
//! Accepts WebSocket upgrades on `0.0.0.0:8080` at path `/ws` and echoes each
//! inbound frame back on the same connection (the `echo-ws` profiles).
//!
//! The route is `websocket -> response`: mq-bridge's direct WebSocket path
//! echoes each inbound text/binary frame back on the originating socket.
//!
//! One route per core, each on its own single-threaded runtime. They share the
//! port through mq-bridge's SO_REUSEPORT listeners; without them one route serves it.

use mq_bridge::models::{Endpoint, EndpointType, WebSocketConfig, WebSocketExecutionMode};
use mq_bridge::Route;

fn main() -> anyhow::Result<()> {
    let listen = std::env::var("MQB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let workers: Vec<_> = (0..outer_workers()?)
        .map(|_| {
            let listen = listen.clone();
            std::thread::spawn(move || serve(listen))
        })
        .collect();
    for worker in workers {
        worker.join().expect("worker panicked")?;
    }
    Ok(())
}

/// One per core while the listeners share the port; with one listener, a second worker could
/// not bind it. Reads the variables mq-bridge's WebSocket listener reads.
fn outer_workers() -> std::io::Result<usize> {
    let reuseport = match std::env::var("MQ_BRIDGE_WEBSOCKET_REUSEPORT") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => cfg!(unix),
    };
    let accept_workers = std::env::var("MQ_BRIDGE_WEBSOCKET_ACCEPT_WORKERS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|workers| *workers > 0);
    if !reuseport || accept_workers == Some(1) {
        return Ok(1);
    }
    Ok(std::thread::available_parallelism()?.get())
}

#[tokio::main(flavor = "current_thread")]
async fn serve(listen: String) -> anyhow::Result<()> {
    let ws = WebSocketConfig::new(listen)
        .with_path("/ws")
        .with_execution_mode(WebSocketExecutionMode::DirectOnly);
    let input = Endpoint::new(EndpointType::WebSocket(ws));

    let output = Endpoint::new_response();

    let route = Route::new(input, output);
    let handle = route.run("httparena-ws").await?;
    handle.join().await?;
    Ok(())
}
