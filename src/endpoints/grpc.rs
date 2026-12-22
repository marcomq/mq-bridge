//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! gRPC endpoint shared protocol and transport support.

mod consumer;
mod dynamic;
mod publisher;
mod server;

pub use consumer::GrpcConsumer;
pub use publisher::{GrpcPublisher, create_grpc_publisher};

use crate::CanonicalMessage;
use crate::models::{CaRoots, GrpcConfig};
use anyhow::Result;
use bytes::{Buf, BufMut};
use futures::FutureExt as _;
use std::collections::HashMap;
use std::time::Duration;
use tonic::Status;
use tonic::metadata::MetadataMap;
use tonic::transport::Channel;
use tonic::transport::{Certificate, ClientTlsConfig, Identity};

pub mod proto {
    #![allow(clippy::all)]
    tonic::include_proto!("mqbridge");

    /// Encoded descriptors for the stable `mqbridge` public API.
    pub const FILE_DESCRIPTOR_SET: &[u8] =
        tonic::include_file_descriptor_set!("mqbridge_descriptor");
}

use proto::BridgeMessage;
use proto::bridge_client::BridgeClient;

/// Structured failure returned by descriptor-driven gRPC calls.
///
/// `Display` and `Debug` intentionally omit trailing metadata values so credentials
/// returned by a peer cannot leak through ordinary error logging. Callers that need
/// protocol details can inspect [`Self::trailing_metadata`] explicitly.
pub struct GrpcStatusError {
    code: tonic::Code,
    message: String,
    trailing_metadata: MetadataMap,
}

impl GrpcStatusError {
    pub fn code(&self) -> tonic::Code {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn trailing_metadata(&self) -> &MetadataMap {
        &self.trailing_metadata
    }
}

impl From<Status> for GrpcStatusError {
    fn from(status: Status) -> Self {
        Self {
            code: status.code(),
            message: status.message().to_owned(),
            trailing_metadata: status.metadata().clone(),
        }
    }
}

impl std::fmt::Display for GrpcStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "gRPC status {:?}: {}", self.code, self.message)
    }
}

impl std::fmt::Debug for GrpcStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GrpcStatusError")
            .field("code", &self.code)
            .field("message", &self.message)
            .field("trailing_metadata_entries", &self.trailing_metadata.len())
            .finish()
    }
}

impl std::error::Error for GrpcStatusError {}

/// The code of the gRPC status in `error`, if there is one.
pub(crate) fn status_code(error: &anyhow::Error) -> Option<tonic::Code> {
    let mut statuses = error.chain().filter_map(|cause| cause.downcast_ref());
    statuses.next().map(GrpcStatusError::code)
}

/// The next message if the stream already has it: fills a batch without waiting for more.
fn next_ready<T>(stream: &mut tonic::Streaming<T>) -> Option<Result<Option<T>, tonic::Status>> {
    // `unconstrained`: tokio's coop budget would otherwise end large batches early.
    tokio::task::unconstrained(stream.message()).now_or_never()
}
/// Acks for one committed batch that may be in flight at once.
pub(super) const GRPC_ACK_CONCURRENCY: usize = 64;

#[derive(Clone, Default)]
pub(super) struct RawProtobufCodec;

#[derive(Clone, Default)]
pub(super) struct RawProtobufEncoder;

#[derive(Clone, Default)]
pub(super) struct RawProtobufDecoder;

impl tonic::codec::Codec for RawProtobufCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = RawProtobufEncoder;
    type Decoder = RawProtobufDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        RawProtobufEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawProtobufDecoder
    }
}

impl tonic::codec::Encoder for RawProtobufEncoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> std::result::Result<(), Self::Error> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl tonic::codec::Decoder for RawProtobufDecoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> std::result::Result<Option<Self::Item>, Self::Error> {
        Ok(Some(src.copy_to_bytes(src.remaining()).to_vec()))
    }
}

pub(super) fn canonical_to_bridge(message: CanonicalMessage, topic: Option<&str>) -> BridgeMessage {
    let mut metadata: HashMap<String, String> = message
        .forwarded_metadata()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    if let Some(topic) = topic {
        metadata
            .entry("mq_bridge.topic".to_string())
            .or_insert_with(|| topic.to_string());
    }
    BridgeMessage {
        payload: message.payload.to_vec(),
        id: fast_uuid_v7::format_uuid(message.message_id).to_string(),
        metadata,
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(super) fn bridge_to_canonical(msg: BridgeMessage) -> CanonicalMessage {
    let message_id = crate::canonical_message::parse_message_id(&msg.id);
    CanonicalMessage::new(msg.payload, message_id).with_metadata(msg.metadata)
}

pub(super) async fn make_endpoint(
    config: &GrpcConfig,
    url: &str,
) -> Result<tonic::transport::Endpoint> {
    if config.tls.accept_invalid_certs {
        return Err(anyhow::anyhow!(
            "gRPC clients do not support tls.accept_invalid_certs"
        ));
    }
    // tonic picks TLS by the scheme alone and would send an `http://` url in the clear.
    let https = url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
    if config.tls.required && !https {
        anyhow::bail!("gRPC tls.required needs an https:// url, got '{}'", crate::support::redact::url_password(url));
    }
    if config.tls.cert_file.is_some() != config.tls.key_file.is_some() {
        anyhow::bail!("gRPC tls.cert_file and tls.key_file must be set together");
    }
    if config.tls.cert_password.is_some() {
        anyhow::bail!("gRPC does not support tls.cert_password; use an unencrypted PEM key");
    }
    if https {
        // Without a provider tonic panics instead of returning an error.
        crate::endpoints::get_crypto_provider()?;
    }
    let mut endpoint = tonic::transport::Endpoint::from_shared(url.to_string())?;

    if https {
        let mut tls_config = match config.tls.ca_roots() {
            CaRoots::Os => ClientTlsConfig::new().ca_certificate(Certificate::from_pem(
                crate::support::os_roots::os_roots_pem()?,
            )),
            CaRoots::Default | CaRoots::Bundled => ClientTlsConfig::new().with_enabled_roots(),
            CaRoots::File(ca_path) => {
                let ca_pem = tokio::fs::read(ca_path).await?;
                ClientTlsConfig::new()
                    .with_enabled_roots()
                    .ca_certificate(Certificate::from_pem(ca_pem))
            }
        };
        if let (Some(cert_path), Some(key_path)) = (&config.tls.cert_file, &config.tls.key_file) {
            let cert_pem = tokio::fs::read(cert_path).await?;
            let key_pem = tokio::fs::read(key_path).await?;
            let identity = Identity::from_pem(cert_pem, key_pem);
            tls_config = tls_config.identity(identity);
        }
        endpoint = endpoint.tls_config(tls_config)?;
    }

    if let Some(ms) = config.connect_timeout_ms.or(config.timeout_ms) {
        endpoint = endpoint.connect_timeout(Duration::from_millis(ms));
    }
    if let Some(v) = config.initial_stream_window_size {
        endpoint = endpoint.initial_stream_window_size(v);
    }
    if let Some(v) = config.initial_connection_window_size {
        endpoint = endpoint.initial_connection_window_size(v);
    }
    if let Some(ms) = config.http2_keepalive_interval_ms {
        endpoint = endpoint.http2_keep_alive_interval(Duration::from_millis(ms));
    }
    if let Some(ms) = config.http2_keepalive_timeout_ms {
        endpoint = endpoint.keep_alive_timeout(Duration::from_millis(ms));
    }

    Ok(endpoint)
}

pub(super) fn configured_client(config: &GrpcConfig, channel: Channel) -> BridgeClient<Channel> {
    let mut client = BridgeClient::new(channel);
    if let Some(max) = config.max_decoding_message_size {
        client = client.max_decoding_message_size(max);
    }
    if let Some(max) = config.max_encoding_message_size {
        client = client.max_encoding_message_size(max);
    }
    client
}

pub(super) fn parse_addr(url: &str) -> Result<std::net::SocketAddr> {
    let stripped = url.find("://").map(|p| &url[p + 3..]).unwrap_or(url);
    let host = stripped
        .find('/')
        .map(|p| &stripped[..p])
        .unwrap_or(stripped);
    host.parse()
        .map_err(|e| anyhow::anyhow!("Invalid gRPC server address '{}': {}", host, e))
}

#[cfg(test)]
mod tests;
