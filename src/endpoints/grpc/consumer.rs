//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Built-in Bridge consumer: consumes from a remote `mq-bridge` gRPC server.

use super::dynamic::reject_unsupported_call_metadata;
use super::proto;
use super::{
    GRPC_ACK_CONCURRENCY, GRPC_BATCH_POLL_MS, bridge_to_canonical, configured_client, make_endpoint,
};
use crate::models::GrpcConfig;
use crate::traits::{
    BoxFuture, ConsumerError, MessageConsumer, MessageDisposition, MessagePublisher,
};
use anyhow::Result;
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use proto::bridge_client::BridgeClient;
use proto::{BridgeMessage, SubscribeRequest};
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tonic::Request;
use tonic::transport::Channel;
use tracing::{debug, error, info, trace, warn};

use super::dynamic::DynamicConsumer;
use super::server::ServerModeConsumer;

// ── Consumer ──────────────────────────────────────────────────────────────────

pub struct GrpcConsumer {
    inner: GrpcConsumerInner,
    url: String,
    pub(super) bound_addr: Option<std::net::SocketAddr>,
}

enum GrpcConsumerInner {
    Client(Box<ClientModeConsumer>),
    Dynamic(Box<DynamicConsumer>),
    Server(ServerModeConsumer),
}

impl GrpcConsumer {
    pub async fn new(config: &GrpcConfig) -> Result<Self> {
        let url = config.tls.normalize_url(&config.url);
        let (inner, bound_addr) = if config.server_mode {
            let s = ServerModeConsumer::new(config, &url).await?;
            let addr = s.bound_addr();
            (GrpcConsumerInner::Server(s), Some(addr))
        } else if config.descriptor_set_bytes.is_some()
            || config.descriptor_set_path.is_some()
            || config.reflection
        {
            (
                GrpcConsumerInner::Dynamic(Box::new(DynamicConsumer::new(config, &url).await?)),
                None,
            )
        } else {
            (
                GrpcConsumerInner::Client(Box::new(ClientModeConsumer::new(config, &url).await?)),
                None,
            )
        };
        Ok(Self {
            inner,
            url,
            bound_addr,
        })
    }
}

#[async_trait]
impl MessageConsumer for GrpcConsumer {
    // Server mode reads from a channel, so a dropped read takes nothing. Client mode reads a
    // tonic stream, where a cancelled `message()` may drop a frame.
    fn receive_is_cancel_safe(&self) -> bool {
        matches!(self.inner, GrpcConsumerInner::Server(_))
    }

    fn offer_direct(&mut self, output: &Arc<dyn MessagePublisher>) -> bool {
        match &mut self.inner {
            GrpcConsumerInner::Server(server) => server.offer_direct(output),
            _ => false,
        }
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, Result<()>>> {
        match &self.inner {
            GrpcConsumerInner::Server(server) => server.on_disconnect_hook(),
            _ => None,
        }
    }

    // Client mode sends acknowledgement RPCs and server mode resolves per-message
    // completion channels. Both operations are independent across messages.
    fn commit_requires_order(&self) -> bool {
        false
    }

    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        match &mut self.inner {
            GrpcConsumerInner::Client(c) => c.set_exit_on_empty(exit_on_empty),
            GrpcConsumerInner::Dynamic(c) => c.set_exit_on_empty(exit_on_empty),
            GrpcConsumerInner::Server(s) => s.set_exit_on_empty(exit_on_empty),
        }
    }

    async fn receive_batch(
        &mut self,
        max_messages: usize,
    ) -> Result<crate::outcomes::ReceivedBatch, ConsumerError> {
        match &mut self.inner {
            GrpcConsumerInner::Client(c) => c.receive_batch(max_messages).await,
            GrpcConsumerInner::Dynamic(c) => c.receive_batch(max_messages).await,
            GrpcConsumerInner::Server(s) => s.receive_batch(max_messages).await,
        }
    }

    async fn status(&self) -> crate::traits::EndpointStatus {
        // Server mode: healthy as long as the embedded server task is still
        // running. Client mode: a tonic client stream has no cheap liveness
        // probe, so report healthy and leave verification to the next receive.
        let (healthy, details) = match &self.inner {
            GrpcConsumerInner::Server(s) => (
                s.server_is_running(),
                serde_json::json!({ "mode": "server", "bound_addr": self.bound_addr }),
            ),
            GrpcConsumerInner::Client(_) => (true, serde_json::json!({ "mode": "client" })),
            GrpcConsumerInner::Dynamic(_) => (
                true,
                serde_json::json!({
                    "mode": "dynamic-client",
                    "acknowledgement_guarantee": "none"
                }),
            ),
        };
        crate::traits::EndpointStatus {
            healthy,
            target: self.url.clone(),
            error: if healthy {
                None
            } else {
                Some("gRPC server task stopped".to_string())
            },
            details,
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(super) struct ClientModeConsumer {
    client: BridgeClient<Channel>,
    stream: tonic::Streaming<BridgeMessage>,
    topic: String,
    consumer_id: String,
    request_timeout: Option<Duration>,
    /// Drain mode: only then does an idle first-message read time out into an empty batch.
    exit_on_empty: bool,
}

async fn subscribe(
    client: &mut BridgeClient<Channel>,
    topic: &str,
    consumer_id: &str,
    request_timeout: Option<Duration>,
) -> Result<tonic::Streaming<BridgeMessage>> {
    let request = Request::new(SubscribeRequest {
        topic: topic.to_string(),
        consumer_id: consumer_id.to_string(),
    });
    let response = match request_timeout {
        Some(timeout) => tokio::time::timeout(timeout, client.subscribe(request))
            .await
            .map_err(|_| anyhow::anyhow!("gRPC subscribe timed out"))??,
        None => client.subscribe(request).await?,
    };
    Ok(response.into_inner())
}

impl ClientModeConsumer {
    pub(super) async fn new(config: &GrpcConfig, url: &str) -> Result<Self> {
        debug!(grpc_url = %url, "Creating gRPC client consumer (client mode)");
        reject_unsupported_call_metadata(config, "Bridge client")?;
        let endpoint = make_endpoint(config, url).await?;
        let channel = endpoint.connect().await?;
        let mut client = configured_client(config, channel);
        let topic = config
            .topic
            .clone()
            .unwrap_or_else(|| "default".to_string());
        debug!(grpc_url = %config.url, subscribe_topic = %topic, "gRPC client consumer subscribing to topic");
        // A fresh id per consumer, not the topic: competing consumers on one topic would
        // otherwise share a pending set, so the first ack would remove the entry and every
        // other consumer's ack for the same message would be rejected as unknown. Set
        // `consumer_id` explicitly to keep redelivery across reconnects.
        let consumer_id = config
            .consumer_id
            .clone()
            .unwrap_or_else(|| fast_uuid_v7::gen_id().to_string());
        let request_timeout = config
            .request_timeout_ms
            .or(config.timeout_ms)
            .map(Duration::from_millis);
        let stream = subscribe(&mut client, &topic, &consumer_id, request_timeout).await?;
        info!(grpc_url = %url, "gRPC client consumer connected and subscription started");
        Ok(Self {
            client,
            stream,
            topic,
            consumer_id,
            request_timeout,
            exit_on_empty: false,
        })
    }
}

#[async_trait]
impl MessageConsumer for ClientModeConsumer {
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }

    /// Blocks on the first message; polls briefly for subsequent ones to fill the batch.
    async fn receive_batch(
        &mut self,
        max_messages: usize,
    ) -> Result<crate::outcomes::ReceivedBatch, ConsumerError> {
        let max_messages = max_messages.max(1);
        let mut messages = Vec::with_capacity(max_messages);
        let mut message_ids = Vec::with_capacity(max_messages);
        let mut resubscribed = false;
        loop {
            let result = if messages.is_empty() {
                // Drain mode: a brief idle timeout on the first message yields an empty batch.
                match crate::traits::drain_gated(self.exit_on_empty, self.stream.message()).await {
                    Some(r) => Ok(r),
                    None => return Ok(crate::outcomes::ReceivedBatch::empty()),
                }
            } else {
                tokio::time::timeout(
                    Duration::from_millis(GRPC_BATCH_POLL_MS),
                    self.stream.message(),
                )
                .await
            };
            match result {
                Ok(Ok(Some(msg))) => {
                    message_ids.push(msg.id.clone());
                    messages.push(bridge_to_canonical(msg));
                    if messages.len() >= max_messages {
                        break;
                    }
                }
                Ok(Ok(None)) if !messages.is_empty() => break,
                // The server closes a subscriber that fell behind and replays what it
                // retained to the next subscription under the same id.
                Ok(Ok(None)) if !resubscribed => {
                    debug!(consumer_id = %self.consumer_id, "gRPC stream closed by server, subscribing again");
                    self.stream = subscribe(
                        &mut self.client,
                        &self.topic,
                        &self.consumer_id,
                        self.request_timeout,
                    )
                    .await
                    .map_err(ConsumerError::Connection)?;
                    resubscribed = true;
                }
                Ok(Ok(None)) => {
                    return Err(ConsumerError::Connection(anyhow::anyhow!(
                        "gRPC server closed the subscription again right after it was opened"
                    )));
                }
                Err(_) => {
                    trace!("gRPC stream poll timed out while filling batch (normal exit)");
                    break;
                }
                Ok(Err(e)) => {
                    error!("gRPC stream returned error while receiving: {:?}", e);
                    return Err(ConsumerError::Connection(e.into()));
                }
            }
        }
        let commit = grpc_client_commit(
            self.client.clone(),
            self.consumer_id.clone(),
            message_ids,
            self.request_timeout,
        );
        Ok(crate::outcomes::ReceivedBatch { messages, commit })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(super) fn grpc_client_commit(
    client: BridgeClient<Channel>,
    consumer_id: String,
    message_ids: Vec<String>,
    ack_timeout: Option<Duration>,
) -> crate::traits::BatchCommitFunc {
    Box::new(move |dispositions| {
        Box::pin(async move {
            if dispositions.len() != message_ids.len() {
                anyhow::bail!(
                    "gRPC batch commit length mismatch: dispositions={}, messages={}",
                    dispositions.len(),
                    message_ids.len()
                );
            }
            // Acks are independent, so they go out concurrently. Awaiting them one at a
            // time would cost `batch_size` round trips per commit.
            let client = &client;
            let consumer_id = &consumer_id;
            futures::stream::iter(message_ids.into_iter().zip(dispositions))
                .map(|(id, disposition)| async move {
                    let status = match disposition {
                        MessageDisposition::Ack | MessageDisposition::Reply(_) => {
                            proto::ack::Status::Ack
                        }
                        MessageDisposition::Nack => proto::ack::Status::Nack,
                    };
                    let mut metadata = HashMap::new();
                    metadata.insert("mq_bridge.consumer_id".to_string(), consumer_id.clone());
                    let mut client = client.clone();
                    let call = client.acknowledge(Request::new(proto::Ack {
                        id: id.clone(),
                        status: status as i32,
                        reason: String::new(),
                        metadata,
                    }));
                    let response = match ack_timeout {
                        Some(limit) => {
                            tokio::time::timeout(limit, call).await.map_err(|_| {
                                tonic::Status::deadline_exceeded("gRPC ack timed out")
                            })??
                        }
                        None => call.await?,
                    }
                    .into_inner();
                    if !response.success {
                        warn!(ack_id = %id, error = %response.error, "gRPC acknowledge rejected");
                    }
                    Ok::<(), tonic::Status>(())
                })
                .buffer_unordered(GRPC_ACK_CONCURRENCY)
                .try_collect::<Vec<()>>()
                .await?;
            Ok(())
        })
    })
}
