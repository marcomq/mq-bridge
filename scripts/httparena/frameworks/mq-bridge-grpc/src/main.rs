//! HttpArena gRPC entry for mq-bridge (Rust).
//!
//! A `grpc -> response` route per listener serves the unary
//! `benchmark.BenchmarkService/GetSum` from a compiled descriptor: the library
//! decodes each call to canonical proto3 JSON (`{"a":1,"b":2}`), the handler
//! replies `{"result":3}`, and the library encodes that back to `SumReply`.
//!
//! Listeners: 8080 h2c (unary-grpc), 8443 h2-over-TLS (unary-grpc-tls, only
//! when certs are mounted at /certs).

use mq_bridge::models::{Endpoint, EndpointType, GrpcConfig, TlsConfig};
use mq_bridge::{CanonicalMessage, Handled, HandlerError, Route};
use serde::Deserialize;
use std::path::Path;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const DESCRIPTOR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/benchmark.bin"));

/// proto3 JSON omits zero-valued fields, hence the defaults.
#[derive(Deserialize)]
struct SumRequest {
    #[serde(default)]
    a: i32,
    #[serde(default)]
    b: i32,
}

async fn get_sum(msg: CanonicalMessage) -> Result<Handled, HandlerError> {
    let req: SumRequest =
        serde_json::from_slice(&msg.payload).map_err(|e| HandlerError::NonRetryable(e.into()))?;
    let reply = format!(r#"{{"result":{}}}"#, req.a.wrapping_add(req.b));
    Ok(Handled::Publish(CanonicalMessage::new(
        reply.into_bytes(),
        None,
    )))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut handles = vec![
        route(grpc_config(env_addr("MQB_LISTEN", 8080), None))
            .run("grpc")
            .await?,
    ];
    if let Some(tls) = tls_config() {
        handles.push(
            route(grpc_config(env_addr("MQB_TLS_LISTEN", 8443), Some(tls)))
                .run("grpc-tls")
                .await?,
        );
    }
    println!("Application started.");
    for handle in handles {
        handle.join().await?;
    }
    Ok(())
}

fn env_addr(var: &str, default_port: u16) -> String {
    std::env::var(var).unwrap_or_else(|_| format!("0.0.0.0:{default_port}"))
}

fn grpc_config(listen: String, tls: Option<TlsConfig>) -> GrpcConfig {
    let mut grpc = GrpcConfig::new(listen)
        .with_server_mode(true)
        .with_descriptor_set_bytes(DESCRIPTOR.to_vec());
    grpc.service_name = Some("benchmark.BenchmarkService".into());
    grpc.method_name = Some("GetSum".into());
    if let Some(tls) = tls {
        grpc.tls = tls;
    }
    grpc
}

/// `None` (and a log) when certs aren't mounted, so a plaintext-only run works.
fn tls_config() -> Option<TlsConfig> {
    let cert = std::env::var("TLS_CERT").unwrap_or_else(|_| "/certs/server.crt".to_string());
    let key = std::env::var("TLS_KEY").unwrap_or_else(|_| "/certs/server.key".to_string());
    if !Path::new(&cert).is_file() || !Path::new(&key).is_file() {
        eprintln!("TLS certs not found ({cert} / {key}); serving h2c only");
        return None;
    }
    if let Err(provider) = rustls::crypto::aws_lc_rs::default_provider().install_default() {
        eprintln!("rustls aws-lc provider not installed; a default is already set ({provider:?})");
    }
    let mut tls = TlsConfig::new();
    tls.required = true;
    tls.cert_file = Some(cert);
    tls.key_file = Some(key);
    Some(tls)
}

fn route(grpc: GrpcConfig) -> Route {
    Route::new(
        Endpoint::new(EndpointType::Grpc(grpc)),
        Endpoint::new_response(),
    )
    .with_handler(get_sum)
}
