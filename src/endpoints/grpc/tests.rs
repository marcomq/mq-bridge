mod config {
    use crate::models::GrpcConfig;

    #[test]
    fn legacy_grpc_config_keys_still_deserialize() {
        let config: GrpcConfig = serde_json::from_value(serde_json::json!({
            "url": "http://127.0.0.1:50051",
            "timeout_ms": 250,
            "server_streaming": true
        }))
        .unwrap();

        assert_eq!(config.timeout_ms, Some(250));
        assert!(config.server_streaming);
    }
}

mod consumer {
    use super::super::consumer::*;
    use super::super::publisher::GrpcPublisher;
    use super::super::{BridgeMessage, CanonicalMessage, proto};
    use crate::models::{Endpoint, EndpointType, GrpcConfig, Route};
    use crate::traits::{MessageConsumer, MessageDisposition, MessagePublisher, SentBatch};
    use proto::bridge_client::BridgeClient;
    use proto::bridge_server::{Bridge, BridgeServer};
    use proto::{PublishResponse, SubscribeRequest};
    use std::time::Duration;
    use tokio::sync::{broadcast, mpsc};
    use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
    use tonic::transport::Server as TonicServer;
    use tonic::{Request, Response, Status};

    struct MockBridge {
        tx: broadcast::Sender<BridgeMessage>,
    }

    #[tonic::async_trait]
    impl Bridge for MockBridge {
        async fn publish(
            &self,
            request: Request<BridgeMessage>,
        ) -> Result<Response<PublishResponse>, Status> {
            // The receiver can be dropped if no subscriber is active. We can ignore the error.
            let msg = request.into_inner();
            let msg_id = msg.id.clone();
            let _ = self.tx.send(msg);
            Ok(Response::new(PublishResponse {
                result: Some(proto::publish_response::Result::Ack(proto::Ack {
                    id: msg_id,
                    status: 0,
                    reason: String::new(),
                    metadata: Default::default(),
                })),
            }))
        }

        async fn acknowledge(
            &self,
            request: Request<proto::Ack>,
        ) -> Result<Response<proto::AckResponse>, Status> {
            let _ = request.into_inner();
            Ok(Response::new(proto::AckResponse {
                success: true,
                error: String::new(),
            }))
        }

        type PublishBatchStream = ReceiverStream<Result<PublishResponse, Status>>;

        async fn publish_batch(
            &self,
            request: Request<tonic::Streaming<BridgeMessage>>,
        ) -> Result<Response<Self::PublishBatchStream>, Status> {
            let mut stream = request.into_inner();
            let (tx, rx) = mpsc::channel(32);
            let sender = self.tx.clone();

            tokio::spawn(async move {
                while let Ok(Some(msg_result)) = stream.message().await {
                    let msg_id = msg_result.id.clone();
                    let _ = sender.send(msg_result);
                    let resp = PublishResponse {
                        result: Some(proto::publish_response::Result::Ack(proto::Ack {
                            id: msg_id,
                            status: 0,
                            reason: String::new(),
                            metadata: Default::default(),
                        })),
                    };
                    if tx.send(Ok(resp)).await.is_err() {
                        break;
                    }
                }
            });

            Ok(Response::new(ReceiverStream::new(rx)))
        }

        type SubscribeStream = ReceiverStream<Result<BridgeMessage, Status>>;

        async fn subscribe(
            &self,
            _request: Request<SubscribeRequest>,
        ) -> Result<Response<Self::SubscribeStream>, Status> {
            let mut rx = self.tx.subscribe();
            let (tx_stream, rx_stream) = mpsc::channel(10);

            // Spawn a task to bridge broadcast::Receiver to mpsc::Sender for the tonic stream
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(msg) => {
                            if tx_stream.send(Ok(msg)).await.is_err() {
                                // Downstream consumer has disconnected, so we stop.
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // This means the consumer is slow, and we skipped some messages.
                            // In a real-world scenario, you might want to log this.
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            // The sender is gone, no more messages will come.
                            break;
                        }
                    }
                }
            });

            Ok(Response::new(ReceiverStream::new(rx_stream)))
        }
    }

    #[tokio::test]
    async fn test_grpc_publisher_and_consumer() {
        // Bind an ephemeral port and start the server using that listener so tests
        // don't rely on a hardcoded port.
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let (tx, _) = broadcast::channel(16);
        let mut rx_for_pub_test = tx.subscribe();
        let bridge = MockBridge { tx: tx.clone() };

        let incoming: TcpListenerStream = TcpListenerStream::new(listener);
        let server_handle = tokio::spawn(async move {
            TonicServer::builder()
                .serve_with_incoming(BridgeServer::new(bridge), incoming)
                .await
                .unwrap();
        });

        // Give server time to start
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let config = GrpcConfig {
            url: format!("http://{}", local),
            timeout_ms: None,
            topic: Some("test_topic".to_string()),
            ..Default::default()
        };

        let publisher_ep = Endpoint {
            endpoint_type: EndpointType::Grpc(config.clone()),
            middlewares: vec![],
            handler: None,
        };
        let publisher = Route::new(Endpoint::new_memory("in", 10), publisher_ep)
            .create_publisher()
            .await
            .expect("Failed to create publisher");

        let sent_payload = "hello_grpc";
        publisher
            .send(sent_payload.into())
            .await
            .expect("Failed to send");

        // Verify the mock server received the message from the publisher
        let received_msg = rx_for_pub_test.recv().await.unwrap();
        assert_eq!(received_msg.payload, sent_payload.as_bytes());

        let consumer_ep = Endpoint {
            endpoint_type: EndpointType::Grpc(config),
            middlewares: vec![],
            handler: None,
        };
        // Create the consumer first. This will establish the subscription inside `new()`.
        let mut consumer = consumer_ep.create_consumer("test_route").await.unwrap();

        tx.send(BridgeMessage {
            payload: b"grpc_payload_1".to_vec(),
            id: "0190163d-8694-739b-aea5-966c26f8ad90".to_string(),
            metadata: Default::default(),
        })
        .unwrap();
        tx.send(BridgeMessage {
            payload: b"grpc_payload_2".to_vec(),
            id: "0190163d-8694-739b-aea5-966c26f8ad91".to_string(),
            metadata: Default::default(),
        })
        .unwrap();

        let batch = consumer.receive_batch(5).await.unwrap();
        assert_eq!(batch.messages.len(), 2);
        assert_eq!(batch.messages[0].get_payload_str(), "grpc_payload_1");
        assert_eq!(batch.messages[1].get_payload_str(), "grpc_payload_2");

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_grpc_route_end_to_end() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let (tx, _) = broadcast::channel(32);
        let bridge = MockBridge { tx };

        let incoming = TcpListenerStream::new(listener);
        let server_handle = tokio::spawn(async move {
            TonicServer::builder()
                .serve_with_incoming(BridgeServer::new(bridge), incoming)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let config = GrpcConfig {
            url: format!("http://{}", local),
            timeout_ms: None,
            topic: Some("e2e_test_topic".to_string()),
            ..Default::default()
        };

        // Source for sending messages into the system
        let mem_source_topic = format!("e2e_in_{}", fast_uuid_v7::gen_id_str());
        let mem_dest_topic = format!("e2e_out_{}", fast_uuid_v7::gen_id_str());
        let mem_source_ep = Endpoint::new_memory(&mem_source_topic, 10);
        let mem_source_publisher = mem_source_ep.create_publisher("mem_source").await.unwrap();

        // The gRPC endpoint that will publish messages to our mock server
        let grpc_publisher_ep = Endpoint {
            endpoint_type: EndpointType::Grpc(config.clone()),
            middlewares: vec![],
            handler: None,
        };

        // The gRPC endpoint that will consume messages from our mock server
        let grpc_consumer_ep = Endpoint {
            endpoint_type: EndpointType::Grpc(config),
            middlewares: vec![],
            handler: None,
        };

        // The final destination for messages
        let mem_dest_ep = Endpoint::new_memory(&mem_dest_topic, 10);
        let mut mem_dest_consumer = mem_dest_ep.create_consumer("test_route").await.unwrap();

        // Setup and run routes using deploy()
        // Route 1: Memory -> gRPC (tests GrpcPublisher::send_batch)
        let route_to_grpc = Route::new(mem_source_ep, grpc_publisher_ep);
        route_to_grpc.deploy("route_to_grpc").await.unwrap();

        // Route 2: gRPC -> Memory (tests GrpcConsumer::receive_batch)
        let route_from_grpc = Route::new(grpc_consumer_ep, mem_dest_ep);
        route_from_grpc.deploy("route_from_grpc").await.unwrap();

        // Execute test: Send a batch of messages into the first route
        let messages_to_send = vec![
            CanonicalMessage::new("e2e_payload_1".into(), None),
            CanonicalMessage::new("e2e_payload_2".into(), None),
        ];
        mem_source_publisher
            .send_batch(messages_to_send.clone())
            .await
            .unwrap();

        // Verify: Receive the batch from the second route's destination
        let mut received_messages = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while received_messages.len() < messages_to_send.len() {
                let batch = mem_dest_consumer.receive_batch(5).await.unwrap();
                received_messages.extend(batch.messages);
            }
        })
        .await
        .expect("gRPC route did not deliver the expected messages");

        assert_eq!(received_messages.len(), messages_to_send.len());
        assert_eq!(
            received_messages[0].get_payload_str(),
            messages_to_send[0].get_payload_str()
        );
        assert_eq!(
            received_messages[1].get_payload_str(),
            messages_to_send[1].get_payload_str()
        );

        server_handle.abort();
    }
    #[tokio::test]
    async fn acknowledge_and_batch_streaming_round_trip() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let (tx, _) = broadcast::channel(16);
        let bridge = MockBridge { tx: tx.clone() };

        let incoming = TcpListenerStream::new(listener);
        let server_handle = tokio::spawn(async move {
            TonicServer::builder()
                .serve_with_incoming(BridgeServer::new(bridge), incoming)
                .await
                .unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let config = GrpcConfig {
            url: format!("http://{}", local),
            timeout_ms: None,
            topic: Some("batch_test_topic".to_string()),
            ..Default::default()
        };

        let mut consumer = ClientModeConsumer::new(&config, &config.url)
            .await
            .expect("Failed to create ClientModeConsumer");
        let publisher = GrpcPublisher::new(&config)
            .await
            .expect("Failed to create GrpcPublisher");

        let msgs = vec![
            CanonicalMessage::new("batch_1".into(), None),
            CanonicalMessage::new("batch_2".into(), None),
        ];

        // The mock answers with an Ack variant, which maps to SentBatch::Ack.
        let sent_result = publisher.send_batch(msgs).await;
        assert!(matches!(sent_result, Ok(SentBatch::Ack)));

        let received = tokio::time::timeout(Duration::from_secs(1), consumer.receive_batch(2))
            .await
            .expect("subscription timed out")
            .expect("subscription failed");
        assert_eq!(received.messages.len(), 2);
        (received.commit)(vec![MessageDisposition::Ack; 2])
            .await
            .expect("acknowledge failed");

        // Explicit Acknowledge, outside the route commit path.
        let mut client = BridgeClient::new(
            tonic::transport::Endpoint::from_shared(config.url.clone())
                .unwrap()
                .connect()
                .await
                .unwrap(),
        );
        let ack_req = tonic::Request::new(proto::Ack {
            id: fast_uuid_v7::gen_id_str().to_string(),
            status: 0,
            reason: String::new(),
            metadata: Default::default(),
        });

        let ack_resp = client.acknowledge(ack_req).await;
        assert!(ack_resp.is_ok());
        assert!(ack_resp.unwrap().into_inner().success);

        server_handle.abort();
    }
}

mod dynamic {
    use super::super::GrpcStatusError;
    use super::super::consumer::ClientModeConsumer;
    use super::super::dynamic::*;
    use super::super::publisher::GrpcPublisher;
    use super::super::server::{PrefixRouter, REFLECTION_V1_PREFIX, ServerModeConsumer};
    use crate::CanonicalMessage;
    use crate::models::{GrpcConfig, SecretExtractor, TlsConfig};
    use crate::traits::{
        ConsumerError, MessageConsumer, MessageDisposition, MessagePublisher, PublisherError,
        SentBatch,
    };
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::metadata::MetadataMap;
    use tonic::transport::{Identity, Server as TonicServer, ServerTlsConfig};
    use tonic::{Request, Response, Status};

    mod dynamic_fixture {
        tonic::include_proto!("mqbridge.test.v1");
        pub const FILE_DESCRIPTOR_SET: &[u8] =
            tonic::include_file_descriptor_set!("grpc_dynamic_test_descriptor");
    }

    #[derive(Default)]
    struct DynamicFixtureService;

    #[tonic::async_trait]
    impl dynamic_fixture::dynamic_fixture_server::DynamicFixture for DynamicFixtureService {
        async fn unary(
            &self,
            request: Request<dynamic_fixture::DynamicRequest>,
        ) -> Result<Response<dynamic_fixture::DynamicResponse>, Status> {
            if request.get_ref().sequence == 98 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if request.get_ref().sequence == -1 {
                let mut metadata = tonic::metadata::MetadataMap::new();
                metadata.insert("error-detail", "secret-trailer".parse().unwrap());
                return Err(Status::with_metadata(
                    tonic::Code::InvalidArgument,
                    "invalid fixture request",
                    metadata,
                ));
            }
            let auth = request
                .metadata()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            Ok(Response::new(dynamic_fixture::DynamicResponse {
                data: request.get_ref().data.clone(),
                sequence: request.get_ref().sequence,
                auth,
            }))
        }

        type StreamStream = std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<dynamic_fixture::DynamicResponse, Status>> + Send,
            >,
        >;

        async fn stream(
            &self,
            request: Request<dynamic_fixture::DynamicRequest>,
        ) -> Result<Response<Self::StreamStream>, Status> {
            let input = request.into_inner();
            if input.sequence == 99 {
                let response = dynamic_fixture::DynamicResponse {
                    data: input.data,
                    sequence: input.sequence,
                    auth: String::new(),
                };
                return Ok(Response::new(Box::pin(futures::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok(response)
                }))));
            }
            let responses = (0..2).map(move |offset| {
                Ok(dynamic_fixture::DynamicResponse {
                    data: input.data.clone(),
                    sequence: input.sequence + offset,
                    auth: String::new(),
                })
            });
            Ok(Response::new(Box::pin(tokio_stream::iter(responses))))
        }

        /// Sums the sequences it received and echoes the count via `data`, so a test can
        /// prove every streamed request arrived in one RPC.
        async fn client_stream(
            &self,
            request: Request<tonic::Streaming<dynamic_fixture::DynamicRequest>>,
        ) -> Result<Response<dynamic_fixture::DynamicResponse>, Status> {
            let auth = request
                .metadata()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let mut stream = request.into_inner();
            let mut total = 0_i64;
            let mut count = 0_u8;
            while let Some(message) = stream.message().await? {
                if message.sequence == -1 {
                    return Err(Status::invalid_argument("fixture rejects sequence -1"));
                }
                total += message.sequence;
                count += 1;
            }
            Ok(Response::new(dynamic_fixture::DynamicResponse {
                data: vec![count],
                sequence: total,
                auth,
            }))
        }

        type BidiStream = std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<dynamic_fixture::DynamicResponse, Status>> + Send,
            >,
        >;

        async fn bidi(
            &self,
            _request: Request<tonic::Streaming<dynamic_fixture::DynamicRequest>>,
        ) -> Result<Response<Self::BidiStream>, Status> {
            Err(Status::unimplemented("fixture"))
        }
    }

    /// The gRPC certs are generated in-process: these are unit tests, so they must not
    /// depend on `gen_certs.sh` (the Windows runner has no bash/openssl).
    pub(super) fn grpc_cert_dir() -> &'static std::path::Path {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            use rcgen::{
                BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer,
                KeyPair, KeyUsagePurpose,
            };
            let hosts = vec!["localhost".to_string(), "127.0.0.1".to_string()];

            let mut ca_params = CertificateParams::new(hosts.clone()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let ca_key = KeyPair::generate().unwrap();
            let ca = ca_params.self_signed(&ca_key).unwrap();
            let issuer = Issuer::new(ca_params, ca_key);

            let mut server_params = CertificateParams::new(hosts).unwrap();
            server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let server_key = KeyPair::generate().unwrap();
            let server = server_params.signed_by(&server_key, &issuer).unwrap();

            let dir =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/grpc-test-certs");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
            std::fs::write(dir.join("server.crt"), server.pem()).unwrap();
            std::fs::write(dir.join("server.key"), server_key.serialize_pem()).unwrap();
            dir
        })
    }

    async fn dynamic_fixture_server_with_tls(
        tls: bool,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        if tls {
            #[cfg(feature = "rustls-aws-lc")]
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let incoming = TcpListenerStream::new(listener);
        let reflection = tonic_reflection::server::Builder::configure()
            .register_encoded_file_descriptor_set(dynamic_fixture::FILE_DESCRIPTOR_SET)
            .build_v1()
            .unwrap();
        let mut builder = TonicServer::builder();
        if tls {
            let certs = grpc_cert_dir();
            let identity = Identity::from_pem(
                std::fs::read(certs.join("server.crt")).unwrap(),
                std::fs::read(certs.join("server.key")).unwrap(),
            );
            builder = builder
                .tls_config(ServerTlsConfig::new().identity(identity))
                .unwrap();
        }
        let handle = tokio::spawn(async move {
            builder
                .serve_with_incoming(
                    PrefixRouter {
                        fallback:
                            dynamic_fixture::dynamic_fixture_server::DynamicFixtureServer::new(
                                DynamicFixtureService,
                            ),
                        prefix: REFLECTION_V1_PREFIX,
                        matched: reflection,
                    },
                    incoming,
                )
                .await
                .unwrap();
        });
        (address, handle)
    }

    async fn dynamic_fixture_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        dynamic_fixture_server_with_tls(false).await
    }

    async fn dynamic_tls_fixture_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        dynamic_fixture_server_with_tls(true).await
    }

    fn dynamic_config(address: std::net::SocketAddr, method: &str) -> GrpcConfig {
        GrpcConfig::new(format!("http://{address}"))
            .with_descriptor_set_bytes(dynamic_fixture::FILE_DESCRIPTOR_SET.to_vec())
            .with_service_name("mqbridge.test.v1.DynamicFixture")
            .with_method_name(method)
            .with_request(serde_json::json!({
                "data": "aGVsbG8=",
                "sequence": "7"
            }))
    }

    fn dynamic_tls_config(address: std::net::SocketAddr, method: &str) -> GrpcConfig {
        let mut config = dynamic_config(address, method);
        config.url = format!("https://{address}");
        config.tls =
            TlsConfig::new().with_ca_file(grpc_cert_dir().join("ca.pem").to_string_lossy());
        config
    }

    #[tokio::test]
    async fn dynamic_unary_uses_canonical_json_metadata_and_stable_ids() {
        let (address, handle) = dynamic_tls_fixture_server().await;
        let mut config = dynamic_tls_config(address, "Unary")
            .with_bearer_token("test-token")
            .with_metadata(HashMap::from([("x-static".into(), "value".into())]));
        config.server_streaming = true; // Deprecated hint must not override the descriptor.

        let mut first = DynamicConsumer::new(&config, &config.url).await.unwrap();
        let first_batch = first.receive_batch(1).await.unwrap();
        let first_message = &first_batch.messages[0];
        let json: serde_json::Value = serde_json::from_slice(&first_message.payload).unwrap();
        assert_eq!(json["data"], "aGVsbG8=");
        assert_eq!(json["sequence"], "7");
        assert_eq!(json["auth"], "Bearer test-token");
        assert_eq!(
            first_message.get_metadata("grpc.ack_guarantee").unwrap(),
            "none"
        );
        assert_eq!(
            first_message.get_metadata("grpc.response_index").unwrap(),
            "0"
        );

        let mut second = DynamicConsumer::new(&config, &config.url).await.unwrap();
        let second_batch = second.receive_batch(1).await.unwrap();
        assert_eq!(
            first_message.message_id, second_batch.messages[0].message_id,
            "the same RPC response must have a deterministic id"
        );
        handle.abort();
    }

    fn served_config(method: &str) -> GrpcConfig {
        GrpcConfig::new("127.0.0.1:0")
            .with_server_mode(true)
            .with_descriptor_set_bytes(dynamic_fixture::FILE_DESCRIPTOR_SET.to_vec())
            .with_service_name("mqbridge.test.v1.DynamicFixture")
            .with_method_name(method)
    }

    #[tokio::test]
    async fn server_mode_serves_a_descriptor_defined_unary_method() {
        let config = served_config("Unary");
        let mut server = ServerModeConsumer::new(&config, &config.url).await.unwrap();
        let address = server.bound_addr();
        let route = tokio::spawn(async move {
            for _ in 0..2 {
                let batch = server.receive_batch(16).await.unwrap();
                let replies = batch
                    .messages
                    .iter()
                    .map(|msg| {
                        let request: serde_json::Value =
                            serde_json::from_slice(&msg.payload).unwrap();
                        assert_eq!(
                            msg.get_metadata("mq_bridge.topic").unwrap(),
                            "/mqbridge.test.v1.DynamicFixture/Unary"
                        );
                        let sequence: i64 = request["sequence"].as_str().unwrap().parse().unwrap();
                        let reply = serde_json::json!({
                            "data": request["data"],
                            "sequence": (sequence + 1).to_string(),
                        });
                        MessageDisposition::Reply(CanonicalMessage::from_json(reply).unwrap())
                    })
                    .collect();
                (batch.commit)(replies).await.unwrap();
            }
            server
        });

        let client_config = dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&client_config, &client_config.url)
            .await
            .unwrap();
        for sequence in [41, 99] {
            let payload = format!(r#"{{"data":"aGk=","sequence":"{sequence}"}}"#);
            let sent = publisher
                .send_batch(vec![CanonicalMessage::new(payload.into_bytes(), None)])
                .await
                .unwrap();
            let SentBatch::Partial { responses, failed } = sent else {
                panic!("a unary call replies");
            };
            assert!(failed.is_empty(), "{failed:?}");
            let json: serde_json::Value =
                serde_json::from_slice(&responses.unwrap()[0].payload).unwrap();
            assert_eq!(json["sequence"], (sequence + 1).to_string());
            assert_eq!(json["data"], "aGk=");
        }
        drop(route.await.unwrap());
    }

    #[tokio::test]
    async fn a_route_replies_through_a_served_unary_method() {
        use crate::models::{Endpoint, EndpointType, Route};
        use crate::outcomes::Handled;
        let mut config = served_config("Unary");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let address = config.url.parse().unwrap();
        let route = Route::new(
            Endpoint::new(EndpointType::Grpc(config)),
            Endpoint::new_response(),
        )
        .with_handler(|msg: CanonicalMessage| async move {
            let request: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
            let sequence: i64 = request["sequence"].as_str().unwrap().parse().unwrap();
            let reply = serde_json::json!({ "sequence": (sequence * 2).to_string() });
            Ok(Handled::Publish(
                CanonicalMessage::from_json(reply).unwrap(),
            ))
        });
        let handle = route.run("grpc-served-unary").await.unwrap();

        let client_config = dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&client_config, &client_config.url)
            .await
            .unwrap();
        let sent = publisher
            .send_batch(vec![CanonicalMessage::new(
                br#"{"sequence":"21"}"#.to_vec(),
                None,
            )])
            .await
            .unwrap();
        let SentBatch::Partial { responses, .. } = sent else {
            panic!("a unary call replies");
        };
        let json: serde_json::Value =
            serde_json::from_slice(&responses.unwrap()[0].payload).unwrap();
        assert_eq!(json["sequence"], "42");
        handle.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn a_waiting_or_failing_request_holds_up_no_other() {
        use crate::models::{Endpoint, EndpointType, Route};
        use crate::outcomes::Handled;
        let mut config = served_config("Unary");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let address = config.url.parse().unwrap();
        let (started, starts) = tokio::sync::oneshot::channel();
        let started = std::sync::Arc::new(std::sync::Mutex::new(Some(started)));
        let route = Route::new(
            Endpoint::new(EndpointType::Grpc(config)),
            Endpoint::new_response(),
        )
        .with_handler(move |msg: CanonicalMessage| {
            let started = started.clone();
            async move {
                let request: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap();
                match request["sequence"].as_str() {
                    Some("1") => {
                        let started = started.lock().unwrap().take();
                        started.expect("called once").send(()).unwrap();
                        std::future::pending().await
                    }
                    Some("2") => Err(crate::HandlerError::Retryable(anyhow::anyhow!(
                        "not this one"
                    ))),
                    _ => Ok(Handled::Publish(msg)),
                }
            }
        });
        let handle = route.run("grpc-direct-independent").await.unwrap();

        let client_config = dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&client_config, &client_config.url)
            .await
            .unwrap();
        let request = |sequence: u32| {
            let payload = format!(r#"{{"sequence":"{sequence}"}}"#);
            publisher.send_batch(vec![CanonicalMessage::new(payload.into_bytes(), None)])
        };
        let mut waiting = Box::pin(request(1));
        tokio::select! {
            _ = &mut waiting => panic!("its handler never answers"),
            _ = async {
                starts.await.unwrap();
                let failed = request(2).await;
                let error = match failed {
                    Err(error) => error.to_string(),
                    Ok(SentBatch::Partial { failed, .. }) => failed[0].1.to_string(),
                    Ok(sent) => panic!("a failed handler is an error: {sent:?}"),
                };
                assert!(error.contains("the route failed the request"), "{error}");
                let answered = request(3).await.unwrap();
                assert!(matches!(answered, SentBatch::Partial { responses: Some(r), .. } if r.len() == 1));
            } => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("held up"),
        }
        // Its handler is cancelled, so the route can stop.
        drop(waiting);
        handle.stop().await;
        handle.join().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_whose_body_never_ends_does_not_hold_up_the_stop() {
        use super::super::RawProtobufCodec;
        use crate::models::{Endpoint, EndpointType, Route};
        let mut config = served_config("Unary");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let url = format!("http://{}", config.url);
        let route = Route::new(
            Endpoint::new(EndpointType::Grpc(config)),
            Endpoint::new_response(),
        );
        let handle = route.run("grpc-unfinished-body").await.unwrap();

        let channel = tonic::transport::Endpoint::from_shared(url).unwrap();
        let mut client = tonic::client::Grpc::new(channel.connect().await.unwrap());
        let path = || "/mqbridge.test.v1.DynamicFixture/Unary".parse().unwrap();
        let mut unfinished_client = client.clone();
        unfinished_client.ready().await.unwrap();
        let body = tonic::Request::new(futures::stream::pending::<Vec<u8>>());
        let mut unfinished =
            Box::pin(unfinished_client.client_streaming(body, path(), RawProtobufCodec));
        assert!(futures::poll!(&mut unfinished).is_pending());
        // On the same connection, so the server has seen the unfinished call when this is answered.
        client.ready().await.unwrap();
        let request = tonic::Request::new(Vec::new());
        let answered = client.unary(request, path(), RawProtobufCodec).await;
        let _: tonic::Response<Vec<u8>> = answered.unwrap();

        handle.stop().await;
        tokio::time::timeout(Duration::from_secs(5), handle.join())
            .await
            .expect("the unfinished request holds up the stop")
            .unwrap();
    }

    /// A subscriber gets each request once, whether it was a unary call or a `Publish`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_subscriber_sees_the_requests_of_a_served_method() {
        use super::super::proto::{BridgeMessage, SubscribeRequest, bridge_client::BridgeClient};
        use crate::models::{Endpoint, EndpointType, Route};
        use crate::outcomes::Handled;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let topic = "/mqbridge.test.v1.DynamicFixture/Unary".to_string();
        let mut config = served_config("Unary");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let address = config.url.parse().unwrap();
        let url = format!("http://{}", config.url);
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let route = Route::new(
            Endpoint::new(EndpointType::Grpc(config)),
            Endpoint::new_response(),
        )
        .with_handler(move |msg: CanonicalMessage| {
            handler_calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(Handled::Publish(msg)) }
        });
        let handle = route.run("grpc-direct-subscribe").await.unwrap();

        let mut client = BridgeClient::connect(url).await.unwrap();
        let subscribe = || SubscribeRequest {
            topic: topic.clone(),
            consumer_id: "durable".to_string(),
        };
        let mut requests = client.subscribe(subscribe()).await.unwrap().into_inner();

        let client_config = dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&client_config, &client_config.url)
            .await
            .unwrap();
        let request = CanonicalMessage::new(br#"{"sequence":"1"}"#.to_vec(), None);
        let answered = publisher.send_batch(vec![request]).await.unwrap();
        assert!(matches!(answered, SentBatch::Partial { responses: Some(r), .. } if r.len() == 1));
        let published = BridgeMessage {
            payload: b"published".to_vec(),
            id: "p1".to_string(),
            metadata: HashMap::from([("mq_bridge.topic".to_string(), topic.clone())]),
        };
        client.publish(published).await.unwrap();

        let within = Duration::from_secs(5);
        let next = tokio::time::timeout(within, requests.message()).await;
        let unary = next.expect("the unary call").unwrap().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&unary.payload).unwrap();
        assert_eq!(json["sequence"], "1");
        let next = tokio::time::timeout(within, requests.message()).await;
        assert_eq!(next.expect("the publish").unwrap().unwrap().id, "p1");
        let more = tokio::time::timeout(Duration::from_millis(100), requests.message()).await;
        assert!(more.is_err(), "each request comes once");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Unacknowledged, so the same consumer gets it again.
        drop(requests);
        let mut replayed = loop {
            match client.subscribe(subscribe()).await {
                Ok(stream) => break stream.into_inner(),
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        let next = tokio::time::timeout(within, replayed.message()).await;
        assert_eq!(next.expect("the replay").unwrap().unwrap().id, unary.id);
        drop(replayed);
        handle.stop().await;
        handle.join().await.unwrap();
    }

    /// The other listener keeps the shared runtimes, and so the old connection, alive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_reaches_the_restarted_route_beside_another_listener() {
        use super::super::RawProtobufCodec;
        use crate::models::{Endpoint, EndpointType, Route};
        let route = |url: &str| {
            let mut config = served_config("Unary");
            config.url = url.to_string();
            Route::new(
                Endpoint::new(EndpointType::Grpc(config)),
                Endpoint::new_response(),
            )
        };
        let address = || format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let url = address();
        let other = route(&address()).run("grpc-other").await.unwrap();
        let handle = route(&url).run("grpc-restarted").await.unwrap();

        let channel = tonic::transport::Endpoint::from_shared(format!("http://{url}")).unwrap();
        let mut client = tonic::client::Grpc::new(channel.connect().await.unwrap());
        let path = || "/mqbridge.test.v1.DynamicFixture/Unary".parse().unwrap();
        client.ready().await.unwrap();
        let request = tonic::Request::new(Vec::new());
        let answered = client.unary(request, path(), RawProtobufCodec).await;
        let _: tonic::Response<Vec<u8>> = answered.unwrap();

        handle.stop().await;
        handle.join().await.unwrap();
        let handle = route(&url).run("grpc-restarted").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.ready().await.unwrap();
        let request = tonic::Request::new(Vec::new());
        let answered = client.unary(request, path(), RawProtobufCodec).await;
        let _: tonic::Response<Vec<u8>> = answered.unwrap();

        for handle in [handle, other] {
            handle.stop().await;
            handle.join().await.unwrap();
        }
    }

    /// The `Subscribe` stream ends with its route, so the client can subscribe to the next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_subscription_ends_with_its_route_beside_another_listener() {
        use super::super::proto::{SubscribeRequest, bridge_client::BridgeClient};
        use crate::models::{Endpoint, EndpointType, Route};
        let route = |url: &str| {
            let mut config = served_config("Unary");
            config.url = url.to_string();
            Route::new(
                Endpoint::new(EndpointType::Grpc(config)),
                Endpoint::new_response(),
            )
        };
        let address = || format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let url = address();
        let other = route(&address()).run("grpc-sub-other").await.unwrap();
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{url}")).unwrap();
        let mut client = BridgeClient::new(channel.connect_lazy());
        for _ in 0..2 {
            let handle = route(&url).run("grpc-sub-stopped").await.unwrap();
            let request = SubscribeRequest {
                topic: "/mqbridge.test.v1.DynamicFixture/Unary".to_string(),
                consumer_id: "c".to_string(),
            };
            let mut requests = client.subscribe(request).await.unwrap().into_inner();
            handle.stop().await;
            handle.join().await.unwrap();
            let end = tokio::time::timeout(Duration::from_secs(5), requests.message()).await;
            let end = end.expect("the stream stays open");
            assert!(matches!(end, Ok(None) | Err(_)), "{end:?}");
        }
        other.stop().await;
        other.join().await.unwrap();
    }

    #[test]
    fn a_secret_metadata_name_is_decoded_after_the_env_round_trip() {
        let mut config = dynamic_config("127.0.0.1:1".parse().unwrap(), "Unary");
        config.url = "https://localhost:1".to_string();
        // `authorization` as `extract_secrets` encodes it.
        let name = "617574686F72697A6174696F6E".to_string();
        config.metadata = HashMap::from([(name, "Bearer x".to_string())]);
        let mut metadata = tonic::metadata::MetadataMap::new();
        super::super::dynamic::apply_call_metadata(&config, &mut metadata).unwrap();
        assert_eq!(metadata.get("authorization").unwrap(), "Bearer x");
        assert_eq!(metadata.len(), 1);
    }

    #[tokio::test]
    async fn a_full_queue_passes_its_turn_to_the_next() {
        use super::super::server::hand_over;
        let (first, mut first_rx) = tokio::sync::mpsc::channel(1);
        let (second, mut second_rx) = tokio::sync::mpsc::channel(1);
        let queues = [first, second];
        assert!(hand_over(1, &queues, 0).await);
        assert!(hand_over(2, &queues, 0).await);
        assert_eq!(second_rx.recv().await, Some(2));
        assert!(hand_over(3, &queues, 1).await);

        let mut waiting = Box::pin(hand_over(4, &queues, 1));
        assert!(futures::poll!(&mut waiting).is_pending(), "both are full");
        assert_eq!(first_rx.recv().await, Some(1));
        assert!(waiting.await, "any of them will do");
        assert_eq!(first_rx.recv().await, Some(4));
        drop(first_rx);
        assert!(!hand_over(5, &queues, 0).await);
    }

    /// Stopping waits for the call that runs, whether the route reads in a loop or not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stopping_route_answers_the_running_call() {
        use crate::models::{Endpoint, EndpointType, Route};
        use crate::outcomes::Handled;
        use std::sync::atomic::{AtomicBool, Ordering};
        for concurrency in [1, 2] {
            let mut config = served_config("Unary");
            config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
            let address = config.url.parse().unwrap();
            let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
            let done = std::sync::Arc::new(AtomicBool::new(false));
            let handler_done = done.clone();
            let mut route = Route::new(
                Endpoint::new(EndpointType::Grpc(config)),
                Endpoint::new_response(),
            )
            .with_handler(move |msg: CanonicalMessage| {
                let (started, done) = (started.clone(), handler_done.clone());
                async move {
                    started.send(()).unwrap();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    done.store(true, Ordering::SeqCst);
                    Ok(Handled::Publish(msg))
                }
            });
            route.options.concurrency = concurrency;
            let name = format!("grpc-stop-{concurrency}");
            let handle = route.run(&name).await.unwrap();

            let client_config =
                dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
            let publisher = DynamicPublisher::new(&client_config, &client_config.url)
                .await
                .unwrap();
            let request = CanonicalMessage::new(br#"{"sequence":"1"}"#.to_vec(), None);
            let call = tokio::spawn(async move { publisher.send_batch(vec![request]).await });
            starts.recv().await.unwrap();
            handle.stop().await;
            handle.join().await.unwrap();
            assert!(done.load(Ordering::SeqCst), "concurrency {concurrency}");
            let answered = call.await.unwrap().unwrap();
            assert!(
                matches!(answered, SentBatch::Partial { responses: Some(r), .. } if r.len() == 1)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_panicking_or_waiting_publish_holds_up_no_other() {
        use super::super::proto::{BridgeMessage, bridge_client::BridgeClient};
        use crate::models::{Endpoint, EndpointType, Route};
        use crate::outcomes::Handled;
        let mut config = served_config("Unary");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let url = format!("http://{}", config.url);
        let route = Route::new(
            Endpoint::new(EndpointType::Grpc(config)),
            Endpoint::new_response(),
        )
        .with_handler(|msg: CanonicalMessage| async move {
            match &msg.payload[..] {
                b"panic" => panic!("expected by the test"),
                b"wait" => std::future::pending().await,
                _ => Ok(Handled::Publish(msg)),
            }
        });
        let handle = route.run("grpc-direct-publish").await.unwrap();

        let client = BridgeClient::connect(url).await.unwrap();
        let publish = |payload: &str| {
            let mut client = client.clone();
            let topic = "/mqbridge.test.v1.DynamicFixture/Unary".to_string();
            let message = BridgeMessage {
                payload: payload.as_bytes().to_vec(),
                id: String::new(),
                metadata: HashMap::from([("mq_bridge.topic".to_string(), topic)]),
            };
            async move {
                let published =
                    tokio::time::timeout(Duration::from_secs(5), client.publish(message));
                let response = published.await.expect("held up");
                let result = response.map(|response| response.into_inner().result);
                matches!(
                    result,
                    Ok(Some(super::super::proto::publish_response::Result::Reply(
                        _
                    )))
                )
            }
        };
        let waiting = tokio::spawn(publish("wait"));
        // More than there are queues, so that each one gets some of both.
        for _ in 0..20 {
            assert!(!publish("panic").await);
        }
        for _ in 0..20 {
            assert!(publish("fine").await);
        }
        waiting.abort();
        handle.stop().await;
        let joined = tokio::time::timeout(Duration::from_secs(5), handle.join()).await;
        joined
            .expect("a call without a caller is cancelled")
            .unwrap();
    }

    #[tokio::test]
    async fn server_mode_rejects_unservable_method_configs() {
        let err = ServerModeConsumer::new(&served_config("Stream"), "127.0.0.1:0")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("unary methods only"), "{err}");

        let mut half = served_config("Unary");
        half.service_name = None;
        let err = ServerModeConsumer::new(&half, "127.0.0.1:0")
            .await
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("both service_name and method_name"),
            "{err}"
        );

        let mut no_descriptor = served_config("Unary");
        no_descriptor.descriptor_set_bytes = None;
        let err = ServerModeConsumer::new(&no_descriptor, "127.0.0.1:0")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("descriptor_set"), "{err}");
    }

    #[tokio::test]
    async fn dynamic_server_streaming_is_descriptor_derived() {
        let (address, handle) = dynamic_fixture_server().await;
        let config = dynamic_config(address, "Stream");
        let mut consumer = DynamicConsumer::new(&config, &config.url).await.unwrap();
        let batch = consumer.receive_batch(8).await.unwrap();
        assert_eq!(batch.messages.len(), 2);
        let first: serde_json::Value = serde_json::from_slice(&batch.messages[0].payload).unwrap();
        let second: serde_json::Value = serde_json::from_slice(&batch.messages[1].payload).unwrap();
        assert_eq!(first["sequence"], "7");
        assert_eq!(second["sequence"], "8");
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_unary_output_calls_once_per_message_and_returns_replies() {
        let (address, handle) = dynamic_tls_fixture_server().await;
        let config = dynamic_tls_config(address, "Unary")
            .with_bearer_token("sink-token")
            .with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&config, &config.url).await.unwrap();

        let sent = publisher
            .send_batch(vec![
                CanonicalMessage::new(br#"{"data":"aGk=","sequence":"1"}"#.to_vec(), Some(11)),
                CanonicalMessage::new(br#"{"data":"aGk=","sequence":"2"}"#.to_vec(), Some(22)),
            ])
            .await
            .unwrap();

        let SentBatch::Partial { responses, failed } = sent else {
            panic!("a unary sink replies per message");
        };
        assert!(failed.is_empty(), "{failed:?}");
        let responses = responses.unwrap();
        assert_eq!(responses.len(), 2);
        // Replies carry the originating id so the route can correlate them.
        let mut ids: Vec<_> = responses.iter().map(|reply| reply.message_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![11, 22]);
        for reply in &responses {
            let json: serde_json::Value = serde_json::from_slice(&reply.payload).unwrap();
            assert_eq!(json["auth"], "Bearer sink-token");
        }
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_client_streaming_output_sends_one_batch_per_rpc() {
        let (address, handle) = dynamic_fixture_server().await;
        let config = dynamic_config(address, "ClientStream").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&config, &config.url).await.unwrap();

        let sent = publisher
            .send_batch(vec![
                CanonicalMessage::new(br#"{"data":"","sequence":"3"}"#.to_vec(), Some(7)),
                CanonicalMessage::new(br#"{"data":"","sequence":"4"}"#.to_vec(), Some(8)),
                CanonicalMessage::new(br#"{"data":"","sequence":"5"}"#.to_vec(), Some(9)),
            ])
            .await
            .unwrap();

        let SentBatch::Partial { responses, failed } = sent else {
            panic!("a client-streaming sink replies once per batch");
        };
        assert!(failed.is_empty(), "{failed:?}");
        let responses = responses.unwrap();
        assert_eq!(responses.len(), 1, "one reply covers the whole batch");
        let json: serde_json::Value = serde_json::from_slice(&responses[0].payload).unwrap();
        // The fixture sums sequences and reports how many requests one RPC carried.
        assert_eq!(json["sequence"], "12");
        assert_eq!(json["data"], "Aw==", "one RPC carried all three requests");
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_output_failures_are_classified_and_scoped() {
        let (address, handle) = dynamic_fixture_server().await;

        // A payload that does not match the descriptor fails permanently, on its own,
        // without stopping the messages around it.
        let unary = dynamic_config(address, "Unary").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&unary, &unary.url).await.unwrap();
        let sent = publisher
            .send_batch(vec![
                CanonicalMessage::new(br#"{"nope":1}"#.to_vec(), Some(1)),
                CanonicalMessage::new(br#"{"data":"","sequence":"5"}"#.to_vec(), Some(2)),
            ])
            .await
            .unwrap();
        let SentBatch::Partial { responses, failed } = sent else {
            panic!("expected per-message outcomes");
        };
        assert_eq!(responses.unwrap().len(), 1, "the good message still went");
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0].1, PublisherError::NonRetryable(_)));

        // INVALID_ARGUMENT is permanent, and on a client-streaming RPC the one reply
        // covers the batch, so every streamed message fails with it.
        let streaming =
            dynamic_config(address, "ClientStream").with_request(serde_json::Value::Null);
        let publisher = DynamicPublisher::new(&streaming, &streaming.url)
            .await
            .unwrap();
        let sent = publisher
            .send_batch(vec![
                CanonicalMessage::new(br#"{"data":"","sequence":"1"}"#.to_vec(), Some(3)),
                CanonicalMessage::new(br#"{"data":"","sequence":"-1"}"#.to_vec(), Some(4)),
            ])
            .await
            .unwrap();
        let SentBatch::Partial { failed, .. } = sent else {
            panic!("expected a failed batch");
        };
        assert_eq!(failed.len(), 2, "batch granularity fails the whole stream");
        assert!(
            failed
                .iter()
                .all(|(_, error)| matches!(error, PublisherError::NonRetryable(_)))
        );
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_output_rejects_source_shaped_methods_and_request() {
        let (address, handle) = dynamic_fixture_server().await;

        for method in ["Stream", "Bidi"] {
            let config = dynamic_config(address, method).with_request(serde_json::Value::Null);
            let error = DynamicPublisher::new(&config, &config.url)
                .await
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("use it as the route's input"),
                "{error:#}"
            );
        }

        // `request` belongs to a source; on a sink the messages are the requests.
        let config = dynamic_config(address, "Unary");
        let error = DynamicPublisher::new(&config, &config.url)
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("does not use `request`"),
            "{error:#}"
        );

        // The mirror image: a client-streaming method used as an input.
        let config = dynamic_config(address, "ClientStream");
        let error = DynamicConsumer::new(&config, &config.url)
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("use it as the route's output"),
            "{error:#}"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_reflection_and_capability_errors_are_explicit() {
        let (address, handle) = dynamic_fixture_server().await;
        let mut reflected = dynamic_config(address, "Unary");
        reflected.descriptor_set_bytes = None;
        reflected.reflection = true;
        DynamicConsumer::new(&reflected, &reflected.url)
            .await
            .expect("reflection should discover the fixture");

        for (method, shape) in [
            ("ClientStream", "client-streaming"),
            ("Bidi", "bidirectional-streaming"),
        ] {
            let config = dynamic_config(address, method);
            let error = DynamicConsumer::new(&config, &config.url)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains(shape), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("supports unary and server-streaming")
            );
        }
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_status_preserves_code_message_and_trailing_metadata() {
        let (address, handle) = dynamic_fixture_server().await;
        let mut config = dynamic_config(address, "Unary");
        config.request = Some(serde_json::json!({"data": "", "sequence": "-1"}));
        let error = DynamicConsumer::new(&config, &config.url)
            .await
            .err()
            .unwrap();
        let status = error
            .downcast_ref::<GrpcStatusError>()
            .expect("structured gRPC status");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "invalid fixture request");
        assert_eq!(
            status
                .trailing_metadata()
                .get("error-detail")
                .unwrap()
                .to_str()
                .unwrap(),
            "secret-trailer"
        );
        assert!(!format!("{status:?}").contains("secret-trailer"));
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_request_and_idle_stream_deadlines_are_separate() {
        let (address, handle) = dynamic_fixture_server().await;

        let mut request_timeout = dynamic_config(address, "Unary");
        request_timeout.request = Some(serde_json::json!({"data": "", "sequence": "98"}));
        request_timeout.request_timeout_ms = Some(10);
        let error = DynamicConsumer::new(&request_timeout, &request_timeout.url)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("call timed out"), "{error:#}");

        let mut idle_timeout = dynamic_config(address, "Stream");
        idle_timeout.request = Some(serde_json::json!({"data": "", "sequence": "99"}));
        idle_timeout.request_timeout_ms = Some(1_000);
        idle_timeout.idle_stream_timeout_ms = Some(10);
        let mut consumer = DynamicConsumer::new(&idle_timeout, &idle_timeout.url)
            .await
            .unwrap();
        let error = consumer.receive_batch(1).await.err().unwrap();
        assert!(error.to_string().contains("idle timeout"), "{error}");

        let mut legacy_timeout = dynamic_config(address, "Stream");
        legacy_timeout.request = Some(serde_json::json!({"data": "", "sequence": "99"}));
        legacy_timeout.timeout_ms = Some(10);
        legacy_timeout.request_timeout_ms = Some(1_000);
        let mut consumer = DynamicConsumer::new(&legacy_timeout, &legacy_timeout.url)
            .await
            .unwrap();
        let batch = consumer.receive_batch(1).await.unwrap();
        assert_eq!(batch.messages.len(), 1);
        handle.abort();
    }

    #[tokio::test]
    async fn dynamic_overall_deadline_stops_the_route_instead_of_reconnecting() {
        let (address, handle) = dynamic_fixture_server().await;
        let mut config = dynamic_config(address, "Stream");
        config.request = Some(serde_json::json!({"data": "", "sequence": "99"}));
        config.overall_timeout_ms = Some(10);

        let mut consumer = DynamicConsumer::new(&config, &config.url).await.unwrap();
        let error = consumer.receive_batch(1).await.err().unwrap();
        // Connection would make the route reconnect, restarting the RPC and resetting the
        // very cap that just fired.
        assert!(
            matches!(error, ConsumerError::Permanent(_)),
            "overall deadline must be terminal, got {error:?}"
        );
        assert!(error.to_string().contains("overall deadline exceeded"));
        handle.abort();
    }

    #[tokio::test]
    async fn bridge_modes_reject_dynamic_only_credentials() {
        let base = GrpcConfig::new("http://127.0.0.1:1".to_string()).with_topic("orders");

        for (label, config) in [
            ("bearer_token", base.clone().with_bearer_token("token")),
            ("api_key", base.clone().with_api_key("key")),
            (
                "metadata",
                base.clone()
                    .with_metadata(HashMap::from([("x-tenant".into(), "acme".into())])),
            ),
            (
                "binary_metadata",
                base.clone()
                    .with_binary_metadata(HashMap::from([("x-trace-bin".into(), vec![1_u8])])),
            ),
        ] {
            let publisher = GrpcPublisher::new(&config).await.err().unwrap();
            assert!(publisher.to_string().contains(label), "{publisher:#}");

            let consumer = ClientModeConsumer::new(&config, &config.url).await.err();
            assert!(
                consumer.is_some_and(|error| error.to_string().contains(label)),
                "Bridge client must reject {label} rather than connect unauthenticated"
            );

            let mut server = config.clone();
            server.server_mode = true;
            server.url = "http://127.0.0.1:0".to_string();
            let error = ServerModeConsumer::new(&server, &server.url).await.err();
            assert!(error.is_some_and(|error| error.to_string().contains(label)));
        }
    }

    #[tokio::test]
    async fn dynamic_construction_rejects_invalid_descriptors_names_and_json() {
        let (address, handle) = dynamic_fixture_server().await;

        let mut invalid_descriptor = dynamic_config(address, "Unary");
        invalid_descriptor.descriptor_set_bytes = Some(vec![0xff]);
        assert!(
            DynamicConsumer::new(&invalid_descriptor, &invalid_descriptor.url)
                .await
                .is_err()
        );

        let mut invalid_service = dynamic_config(address, "Unary");
        invalid_service.service_name = Some("missing.Service".into());
        let error = DynamicConsumer::new(&invalid_service, &invalid_service.url)
            .await
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("service 'missing.Service' not found")
        );

        let invalid_method = dynamic_config(address, "Missing");
        let error = DynamicConsumer::new(&invalid_method, &invalid_method.url)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("method"));
        assert!(error.to_string().contains("Missing"));

        let mut invalid_json = dynamic_config(address, "Unary");
        invalid_json.request = Some(serde_json::json!({"sequence": {"not": "an integer"}}));
        assert!(
            DynamicConsumer::new(&invalid_json, &invalid_json.url)
                .await
                .is_err()
        );

        handle.abort();
    }

    /// `extract_secrets` hex-encodes map keys so they survive as environment variable
    /// names, and the config crate rebuilds the map from those names. The call site has
    /// to undo that, or the header goes out under the encoded name.
    #[test]
    fn binary_metadata_keys_survive_the_secret_env_round_trip() {
        let mut config = GrpcConfig::new("https://localhost:50051");
        config
            .binary_metadata
            .insert("x-trace-bin".to_string(), vec![1, 2, 3]);

        let mut secrets = HashMap::new();
        config.extract_secrets("MQB__ROUTE__OUTPUT__GRPC", &mut secrets);
        assert!(config.binary_metadata.is_empty());
        assert_eq!(secrets.len(), 1);

        // The reload lowercases the env name and keeps only its trailing segment as key.
        let (env_key, env_value) = secrets.iter().next().unwrap();
        config.binary_metadata.insert(
            env_key.rsplit("__").next().unwrap().to_ascii_lowercase(),
            serde_json::from_str(env_value).unwrap(),
        );

        let mut metadata = MetadataMap::new();
        apply_call_metadata(&config, &mut metadata).unwrap();
        assert_eq!(
            metadata.get_bin("x-trace-bin").unwrap().to_bytes().unwrap(),
            bytes::Bytes::from_static(&[1, 2, 3])
        );
    }

    #[test]
    fn binary_metadata_rejects_a_key_that_is_neither_usable_nor_encoded() {
        let mut config = GrpcConfig::new("https://localhost:50051");
        config
            .binary_metadata
            .insert("x-trace".to_string(), vec![1]);
        let error = apply_call_metadata(&config, &mut MetadataMap::new())
            .err()
            .unwrap();
        assert!(error.to_string().contains("x-trace"), "{error:#}");
    }

    #[test]
    fn credentials_require_a_tls_endpoint() {
        let mut authorization_metadata = GrpcConfig::new("http://localhost:50051");
        authorization_metadata
            .metadata
            .insert("Authorization".to_string(), "Bearer token".to_string());
        let mut api_key_metadata = GrpcConfig::new("http://localhost:50051");
        api_key_metadata
            .metadata
            .insert("x-api-key".to_string(), "key".to_string());
        // `authorization` as `extract_secrets` encodes it.
        let mut encoded_authorization = GrpcConfig::new("http://localhost:50051");
        encoded_authorization.metadata.insert(
            "617574686F72697A6174696F6E".to_string(),
            "Bearer token".to_string(),
        );
        let mut authorization_bin = GrpcConfig::new("http://localhost:50051");
        authorization_bin
            .binary_metadata
            .insert("authorization-bin".to_string(), vec![1, 2, 3]);
        // An `api_key_name` that is itself a `-bin` key, carried as binary metadata.
        let mut binary_api_key_name = GrpcConfig::new("http://localhost:50051");
        binary_api_key_name.api_key_name = Some("x-tenant-bin".to_string());
        binary_api_key_name
            .binary_metadata
            .insert("x-tenant-bin".to_string(), vec![1, 2, 3]);
        for config in [
            GrpcConfig::new("http://localhost:50051").with_bearer_token("token"),
            GrpcConfig::new("http://localhost:50051").with_api_key("key"),
            authorization_metadata,
            api_key_metadata,
            encoded_authorization,
            authorization_bin,
            binary_api_key_name,
        ] {
            let error = apply_call_metadata(&config, &mut MetadataMap::new()).unwrap_err();
            assert!(error.to_string().contains("https://"), "{error:#}");
        }
    }
}

mod server {
    use super::super::dynamic::reflected_descriptor_pool;
    use super::super::publisher::GrpcPublisher;
    use super::super::server::*;
    use super::super::{BridgeMessage, proto};
    use crate::CanonicalMessage;
    use crate::endpoints::grpc::GrpcConsumer;
    use crate::models::GrpcConfig;
    use crate::traits::{MessageConsumer, MessageDisposition, MessagePublisher};
    use futures::StreamExt;
    use proto::SubscribeRequest;
    use proto::bridge_server::Bridge;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{broadcast, mpsc, oneshot};
    use tonic::Request;

    /// `publish_batch` must dispatch without waiting for each message to commit. Awaiting
    /// receipts inline prevents later messages from reaching the consumer until the first
    /// has committed, so every batch holds exactly one message and the stream is serialized.
    ///
    /// Uses the real `BridgeService`, not `MockBridge` — the mock answers immediately and
    /// cannot catch this.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn publish_batch_does_not_serialize_on_commits() {
        const COUNT: usize = 200;

        let mut consumer = GrpcConsumer::new(&GrpcConfig {
            url: "http://127.0.0.1:0".into(),
            topic: Some("batching".into()),
            server_mode: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let url = format!("http://{}", consumer.bound_addr.unwrap());

        let drain = tokio::spawn(async move {
            let first = consumer.receive_batch(512).await.expect("first receive");
            let first_count = first.messages.len();
            // A slow runner may deliver everything in the first batch; that proves it too.
            let mut total = first_count;
            if first_count < COUNT {
                let second =
                    tokio::time::timeout(Duration::from_secs(1), consumer.receive_batch(512))
                        .await
                        .expect("dispatch waited for the first batch to commit")
                        .expect("second receive");
                let second_count = second.messages.len();
                total += second_count;
                (first.commit)(vec![MessageDisposition::Ack; first_count])
                    .await
                    .expect("first commit");
                (second.commit)(vec![MessageDisposition::Ack; second_count])
                    .await
                    .expect("second commit");
            } else {
                (first.commit)(vec![MessageDisposition::Ack; first_count])
                    .await
                    .expect("first commit");
            }

            while total < COUNT {
                let batch = consumer.receive_batch(512).await.expect("receive");
                let n = batch.messages.len();
                if n == 0 {
                    continue;
                }
                total += n;
                (batch.commit)(vec![MessageDisposition::Ack; n])
                    .await
                    .expect("commit");
            }
            total
        });

        let publisher = GrpcPublisher::new(&GrpcConfig {
            url,
            topic: Some("batching".into()),
            ..Default::default()
        })
        .await
        .unwrap();

        let messages = (0..COUNT)
            .map(|i| CanonicalMessage::from(format!("m{i}")))
            .collect();
        publisher.send_batch(messages).await.unwrap();

        let total = tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .expect("route did not drain")
            .unwrap();

        assert_eq!(total, COUNT, "every message must arrive");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_id_fails_only_the_refused_message() {
        use crate::traits::SentBatch;

        let mut consumer = GrpcConsumer::new(&GrpcConfig {
            url: "http://127.0.0.1:0".into(),
            topic: Some("repeated".into()),
            server_mode: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let publisher = GrpcPublisher::new(&GrpcConfig {
            url: format!("http://{}", consumer.bound_addr.unwrap()),
            topic: Some("repeated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut send = async |refused: &[&str]| {
            let messages = ["a", "b", "c"].map(|text| CanonicalMessage {
                message_id: 7,
                ..CanonicalMessage::from(text)
            });
            let serve = async {
                let mut left = messages.len();
                while left > 0 {
                    let batch = consumer.receive_batch(8).await.unwrap();
                    left -= batch.messages.len();
                    let settle = |m: &CanonicalMessage| match refused.contains(&&*m.get_payload_str())
                    {
                        true => MessageDisposition::Nack,
                        false => MessageDisposition::Ack,
                    };
                    let dispositions = batch.messages.iter().map(settle).collect();
                    // A nack may end the commit with an error; the client gets it either way.
                    let _ = (batch.commit)(dispositions).await;
                }
            };
            tokio::join!(publisher.send_batch(messages.to_vec()), serve).0
        };

        let Ok(SentBatch::Partial { failed, .. }) = send(&["b"]).await else {
            panic!("not a partial failure");
        };
        let failed: Vec<_> = failed.iter().map(|(m, _)| m.get_payload_str()).collect();
        assert_eq!(failed, ["b"]);
        let error = send(&["a", "b", "c"]).await.err().unwrap().to_string();
        assert!(error.contains("All messages in batch failed"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn server_mode_partial_batch_does_not_linger_before_commit() {
        let (tx, rx) = mpsc::channel(1);
        let shared_server = Arc::new(SharedGrpcServer {
            router: Arc::new(SharedGrpcRouter::new(1)),
            handle: tokio::spawn(std::future::pending()),
            bound_addr: "127.0.0.1:0".parse().unwrap(),
            runtimes: crate::support::io_runtimes::IoRuntimes::caller_only(),
        });
        let mut consumer = ServerModeConsumer {
            route_id: GRPC_ROUTE_ID.fetch_add(1, Ordering::Relaxed),
            shared_server,
            bound_addr: "127.0.0.1:0".parse().unwrap(),
            rxs: vec![rx],
            drain_start: 0,
            exit_on_empty: false,
            served_path: None,
            direct: None,
        };
        let (completion, receipt) = oneshot::channel();
        tx.send(InboundDelivery {
            message: bridge_msg("prompt-commit"),
            completion,
        })
        .await
        .unwrap();

        let batch = tokio::time::timeout(Duration::from_millis(1), consumer.receive_batch(128))
            .await
            .expect("server-mode receive must not linger for a partial batch")
            .expect("receive");
        assert_eq!(batch.messages.len(), 1);
        (batch.commit)(vec![MessageDisposition::Ack])
            .await
            .expect("commit");
        assert!(matches!(receipt.await, Ok(MessageDisposition::Ack)));
    }

    fn bridge_msg(id: &str) -> BridgeMessage {
        BridgeMessage {
            payload: id.as_bytes().to_vec(),
            id: id.to_string(),
            metadata: Default::default(),
        }
    }

    #[test]
    fn reply_preserves_the_request_id() {
        let response = publish_response_for_disposition(
            "request-id".to_string(),
            MessageDisposition::Reply(CanonicalMessage::from("reply")),
        );
        let Some(proto::publish_response::Result::Reply(reply)) = response.result else {
            panic!("expected a reply response");
        };
        assert_eq!(reply.id, "request-id");
    }

    #[test]
    fn pending_messages_replays_only_unacknowledged() {
        let mut pending = PendingMessages::default();
        for id in ["a", "b", "c"] {
            pending.retain(&bridge_msg(id));
        }
        // Retaining the same id twice must not duplicate it.
        pending.retain(&bridge_msg("b"));

        assert!(pending.acknowledge("b"));
        assert!(!pending.acknowledge("b"), "a second ack finds nothing");
        assert!(!pending.is_unacked("b"));

        let replayed: Vec<String> = pending.replay().into_iter().map(|msg| msg.id).collect();
        assert_eq!(replayed, vec!["a".to_string(), "c".to_string()]);
    }

    #[test]
    fn pending_messages_caps_retention_and_drops_the_oldest() {
        let mut pending = PendingMessages::default();
        for i in 0..MAX_PENDING_PER_CONSUMER + 10 {
            pending.retain(&bridge_msg(&format!("m{i}")));
        }
        assert_eq!(pending.replay().len(), MAX_PENDING_PER_CONSUMER);
        assert!(!pending.is_unacked("m0"), "the oldest is evicted");
        assert!(pending.is_unacked(&format!("m{}", MAX_PENDING_PER_CONSUMER + 9)));
    }

    fn service_with_topic(topic: &str) -> BridgeService {
        let router = Arc::new(SharedGrpcRouter::new(1));
        let (tx, _rx) = mpsc::channel::<InboundDelivery>(8);
        router
            .register_route(1, topic.to_string(), vec![tx])
            .unwrap();
        BridgeService {
            router,
            commit_timeout: None,
        }
    }

    /// Two live subscriptions under one id would be fanned the same broadcast messages
    /// while sharing a single retention set, so the first ack would remove the entry and
    /// the second consumer's ack would come back rejected.
    #[tokio::test]
    async fn subscribe_rejects_a_duplicate_active_consumer_id() {
        let service = service_with_topic("dup");
        let subscribe = |consumer_id: &str| {
            service.subscribe(Request::new(SubscribeRequest {
                topic: "dup".to_string(),
                consumer_id: consumer_id.to_string(),
            }))
        };

        let _first = subscribe("shared").await.expect("first subscription");
        let err = subscribe("shared")
            .await
            .expect_err("duplicate is rejected");
        assert_eq!(err.code(), tonic::Code::AlreadyExists);
        assert!(
            err.message().contains("shared"),
            "the error should name the id: {}",
            err.message()
        );

        subscribe("other").await.expect("a distinct id still works");
    }

    #[tokio::test]
    async fn subscriber_lag_closes_the_stream_and_reconnect_replays_retained_messages() {
        let router = Arc::new(SharedGrpcRouter::new(1));
        let (tx, _rx) = mpsc::channel::<InboundDelivery>(8);
        let (broadcast_tx, _) = broadcast::channel(2);
        router.routes.write().unwrap().insert(
            1,
            SharedGrpcRoute {
                topic: "default".to_string(),
                txs: vec![tx],
                cursor: Arc::new(AtomicUsize::new(0)),
                broadcast_tx,
                subscriber_pending: Arc::new(Mutex::new(SubscriberPending::default())),
                active_subscribers: Arc::new(Mutex::new(HashSet::new())),
                subscribers: Arc::default(),
            },
        );
        let service = BridgeService {
            router: router.clone(),
            commit_timeout: None,
        };
        let request = || {
            Request::new(SubscribeRequest {
                topic: "default".to_string(),
                consumer_id: "durable".to_string(),
            })
        };

        let mut first = service.subscribe(request()).await.unwrap().into_inner();
        for id in ["a", "b", "c"] {
            router.dispatch(bridge_msg(id)).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(1), first.next())
                .await
                .expect("lagged stream should terminate")
                .is_none()
        );

        let mut replay = service.subscribe(request()).await.unwrap().into_inner();
        for id in ["a", "b", "c"] {
            assert_eq!(replay.next().await.unwrap().unwrap().id, id);
        }
    }

    /// Without the id there is no retention set to resolve the ack against, so reporting
    /// success would claim a commit that never tracked anything.
    #[tokio::test]
    async fn acknowledge_without_a_consumer_id_reports_failure() {
        let service = service_with_topic("acks");
        let response = service
            .acknowledge(Request::new(proto::Ack {
                id: "m1".to_string(),
                status: proto::ack::Status::Ack as i32,
                reason: String::new(),
                metadata: Default::default(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!response.success);
        assert!(response.error.contains("mq_bridge.consumer_id"));
    }

    #[test]
    fn subscriber_pending_caps_the_number_of_subscribers() {
        let mut subscribers = SubscriberPending::default();
        for i in 0..MAX_PENDING_CONSUMERS + 5 {
            subscribers.entry(&format!("c{i}")).retain(&bridge_msg("x"));
        }
        assert!(subscribers.get("c0").is_none(), "the oldest is evicted");
        assert!(
            subscribers
                .get(&format!("c{}", MAX_PENDING_CONSUMERS + 4))
                .is_some()
        );
    }

    /// A concrete free port, so each embedded server gets its own registry entry:
    /// `GrpcServerKey` keys on the literal address, so two `127.0.0.1:0` consumers share
    /// one server and the first of them to drop tears it down under the other.
    async fn free_server_url() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        format!("http://127.0.0.1:{port}")
    }

    async fn server_consumer_on_free_port(mut config: GrpcConfig) -> GrpcConsumer {
        let mut last_error = None;
        for _ in 0..10 {
            config.url = free_server_url().await;
            match GrpcConsumer::new(&config).await {
                Ok(consumer) => return consumer,
                Err(error)
                    if error.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
                    }) =>
                {
                    last_error = Some(error);
                }
                Err(error) => panic!("failed to start gRPC test server: {error:#}"),
            }
        }
        panic!(
            "failed to bind a reserved gRPC test port after 10 attempts: {:#}",
            last_error.unwrap()
        );
    }

    /// `PrefixRouter` replaces tonic's axum router, so every branch it dispatches has to
    /// be exercised: the Bridge service, reflection v1, and reflection v1alpha.
    #[tokio::test]
    async fn prefix_router_dispatches_bridge_and_both_reflection_versions() {
        use tonic_reflection::pb::v1alpha::ServerReflectionRequest;
        use tonic_reflection::pb::v1alpha::server_reflection_client::ServerReflectionClient;
        use tonic_reflection::pb::v1alpha::server_reflection_request::MessageRequest;
        use tonic_reflection::pb::v1alpha::server_reflection_response::MessageResponse;

        let mut consumer = server_consumer_on_free_port(GrpcConfig {
            topic: Some("router".into()),
            server_mode: true,
            ..Default::default()
        })
        .await;
        let address = consumer.bound_addr.unwrap();
        let url = format!("http://{address}");

        // v1: the descriptor-discovery path a dynamic source uses.
        let channel = tonic::transport::Endpoint::from_shared(url.clone())
            .unwrap()
            .connect()
            .await
            .unwrap();
        let pool = reflected_descriptor_pool(
            &GrpcConfig::new(url.clone()),
            channel.clone(),
            "mqbridge.Bridge",
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("v1 reflection must route to the reflection service");
        assert!(pool.get_service_by_name("mqbridge.Bridge").is_some());

        // v1alpha: same descriptors over the older path older tooling still uses.
        let mut v1alpha = ServerReflectionClient::new(channel);
        let response = v1alpha
            .server_reflection_info(tokio_stream::iter([ServerReflectionRequest {
                host: String::new(),
                message_request: Some(MessageRequest::FileContainingSymbol(
                    "mqbridge.Bridge".to_owned(),
                )),
            }]))
            .await
            .expect("v1alpha reflection must route to the reflection service")
            .into_inner()
            .message()
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            response.message_response,
            Some(MessageResponse::FileDescriptorResponse(_))
        ));

        // Fallback branch: a Bridge RPC must still reach the Bridge service.
        let publisher = GrpcPublisher::new(&GrpcConfig {
            url: url.clone(),
            topic: Some("router".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let sent = tokio::spawn(async move {
            publisher
                .send_batch(vec![CanonicalMessage::new("routed".into(), None)])
                .await
        });
        let batch = tokio::time::timeout(Duration::from_secs(5), consumer.receive_batch(1))
            .await
            .expect("Bridge publish did not reach the fallback branch")
            .unwrap();
        assert_eq!(batch.messages[0].payload.as_ref(), b"routed");
        (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        sent.await.unwrap().expect("Bridge publish failed");
    }

    #[tokio::test]
    async fn generated_python_client_interoperates_with_bridge_server_mode() {
        let python = std::process::Command::new("python3")
            .args(["-c", "import grpc, grpc_tools.protoc"])
            .status();
        if !python.is_ok_and(|status| status.success()) {
            eprintln!("skipping Python gRPC compatibility test: grpcio-tools is unavailable");
            return;
        }

        let generated = tempfile::tempdir().unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let generation = std::process::Command::new("python3")
            .current_dir(root)
            .args([
                "-m",
                "grpc_tools.protoc",
                "-I",
                "src/endpoints/grpc/proto",
                "--python_out",
                generated.path().to_str().unwrap(),
                "--grpc_python_out",
                generated.path().to_str().unwrap(),
                "src/endpoints/grpc/proto/mqbridge/bridge.proto",
            ])
            .status()
            .unwrap();
        assert!(generation.success(), "Python client generation failed");

        let mut consumer = server_consumer_on_free_port(GrpcConfig {
            topic: Some("compat".into()),
            server_mode: true,
            request_timeout_ms: Some(5_000),
            ..Default::default()
        })
        .await;
        let address = consumer.bound_addr.unwrap();

        struct ChildGuard(std::process::Child);

        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if !matches!(self.0.try_wait(), Ok(Some(_))) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        let mut child = ChildGuard(
            std::process::Command::new("python3")
                .current_dir(root)
                .env("PYTHONPATH", generated.path())
                .arg("tests/compat/python/bridge_client.py")
                .arg(address.to_string())
                .spawn()
                .unwrap(),
        );

        let batch = tokio::time::timeout(Duration::from_secs(5), consumer.receive_batch(1))
            .await
            .expect("Python client did not publish")
            .expect("Bridge server did not receive Python publish");
        assert_eq!(
            batch.messages[0].payload.as_ref(),
            b"python-generated-client"
        );
        (batch.commit)(vec![MessageDisposition::Ack])
            .await
            .expect("commit Python publish");

        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Python compatibility client timed out");
        assert!(status.success(), "Python compatibility client failed");
    }

    #[tokio::test]
    async fn a_consumer_id_is_free_again_once_its_client_is_gone() {
        let service = service_with_topic("gone");
        let subscribe = || {
            service.subscribe(Request::new(SubscribeRequest {
                topic: "gone".to_string(),
                consumer_id: "durable".to_string(),
            }))
        };
        drop(subscribe().await.expect("first subscription"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        subscribe()
            .await
            .expect("the id is free without a message having to arrive first");
    }

    /// The server closes the stream of a subscriber that fell too far behind and expects
    /// it back under the same id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_subscriber_the_server_closed_for_lagging_subscribes_again() {
        const COUNT: usize = 3000;
        let mut server = server_consumer_on_free_port(GrpcConfig {
            topic: Some("lag".into()),
            server_mode: true,
            ..Default::default()
        })
        .await;
        let url = format!("http://{}", server.bound_addr.unwrap());
        let drain = tokio::spawn(async move {
            loop {
                let batch = server.receive_batch(512).await.expect("server receive");
                let n = batch.messages.len();
                (batch.commit)(vec![MessageDisposition::Ack; n])
                    .await
                    .expect("server commit");
            }
        });
        let client_config = GrpcConfig {
            url,
            topic: Some("lag".into()),
            consumer_id: Some("slow".into()),
            ..Default::default()
        };
        let mut subscriber = GrpcConsumer::new(&client_config).await.unwrap();
        let publisher = GrpcPublisher::new(&client_config).await.unwrap();

        // Large enough that the unread stream stalls on flow control and the server's
        // buffer for this subscriber overflows.
        let payload = "x".repeat(8 * 1024);
        for _ in 0..COUNT / 500 {
            let batch = (0..500)
                .map(|_| CanonicalMessage::from(payload.clone()))
                .collect();
            publisher.send_batch(batch).await.unwrap();
        }
        publisher
            .send_batch(vec![CanonicalMessage::from("after the lag")])
            .await
            .unwrap();

        let read = async {
            loop {
                let batch = subscriber
                    .receive_batch(512)
                    .await
                    .expect("a closed subscription is opened again, not the end of the route");
                let n = batch.messages.len();
                let done = batch
                    .messages
                    .iter()
                    .any(|m| m.payload.as_ref() == b"after the lag");
                (batch.commit)(vec![MessageDisposition::Ack; n])
                    .await
                    .expect("ack");
                if done {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), read)
            .await
            .expect("the message published last is retained and replayed");
        drain.abort();
    }

    #[tokio::test]
    async fn tls_options_that_cannot_be_honoured_are_refused() {
        use crate::models::TlsConfig;
        #[cfg(feature = "rustls-aws-lc")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let refused = |url: &str, tls: TlsConfig| {
            let config = GrpcConfig {
                url: url.to_string(),
                tls,
                ..Default::default()
            };
            async move {
                super::super::make_endpoint(&config, &config.url)
                    .await
                    .err()
                    .map(|e| e.to_string())
            }
        };
        let plain = TlsConfig {
            required: true,
            ..Default::default()
        };
        let error = refused("http://127.0.0.1:1", plain).await;
        assert!(
            error.as_deref().is_some_and(|e| e.contains("https://")),
            "tls.required with an http:// url must not connect in the clear: {error:?}"
        );
        let half = TlsConfig {
            cert_file: Some("client.pem".into()),
            ..Default::default()
        };
        assert!(refused("https://127.0.0.1:1", half).await.is_some());
        let encrypted = TlsConfig {
            cert_password: Some("secret".into()),
            ..Default::default()
        };
        assert!(refused("https://127.0.0.1:1", encrypted).await.is_some());
        assert_eq!(
            refused("https://127.0.0.1:1", TlsConfig::default()).await,
            None
        );
    }

    /// A peer that accepts the connection and never answers.
    #[tokio::test]
    async fn an_ack_the_server_never_answers_ends_with_the_request_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .unwrap()
            .connect_lazy();
        let commit = super::super::consumer::grpc_client_commit(
            proto::bridge_client::BridgeClient::new(channel),
            "c".to_string(),
            vec!["1".to_string()],
            Some(Duration::from_millis(200)),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            commit(vec![MessageDisposition::Ack]),
        )
        .await
        .expect("the commit is bounded by the request timeout");
        assert!(result.is_err());
        silent.abort();
    }

    fn tls_server_config(topic: &str) -> GrpcConfig {
        #[cfg(feature = "rustls-aws-lc")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let certs = super::dynamic::grpc_cert_dir();
        GrpcConfig {
            topic: Some(topic.into()),
            server_mode: true,
            tls: crate::models::TlsConfig {
                required: true,
                cert_file: Some(certs.join("server.crt").to_string_lossy().into_owned()),
                key_file: Some(certs.join("server.key").to_string_lossy().into_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_server_with_a_ca_file_takes_only_clients_with_a_known_certificate() {
        use crate::models::TlsConfig;
        let dir = tempfile::tempdir().unwrap();
        let certificate = |name: &str| {
            let made = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
            let file = |extension| dir.path().join(format!("{name}.{extension}"));
            std::fs::write(file("pem"), made.cert.pem()).unwrap();
            std::fs::write(file("key"), made.signing_key.serialize_pem()).unwrap();
            let text = |extension| file(extension).to_string_lossy().into_owned();
            (text("pem"), text("key"))
        };
        let (client_cert, client_key) = certificate("client");
        let (stranger_cert, stranger_key) = certificate("stranger");

        let mut config = tls_server_config("mtls");
        config.tls.ca_file = Some(client_cert.clone());
        let mut server = server_consumer_on_free_port(config).await;
        let url = format!("https://{}", server.bound_addr.unwrap());
        let send = |tls: TlsConfig, payload: &'static str| {
            let config = GrpcConfig {
                url: url.clone(),
                topic: Some("mtls".into()),
                tls,
                ..Default::default()
            };
            async move {
                let publisher = GrpcPublisher::new(&config).await?;
                let sent = publisher.send_batch(vec![CanonicalMessage::from(payload)]).await?;
                anyhow::ensure!(!matches!(sent, crate::traits::SentBatch::Partial { .. }), "not delivered");
                anyhow::Ok(())
            }
        };

        let ca = super::dynamic::grpc_cert_dir().join("ca.pem");
        let anonymous = TlsConfig::new().with_ca_file(ca.to_string_lossy());
        let stranger = anonymous
            .clone()
            .with_client_cert(stranger_cert, stranger_key);
        for (client, tls) in [("anonymous", anonymous.clone()), ("stranger", stranger)] {
            let sent = tokio::time::timeout(Duration::from_secs(10), send(tls, client))
                .await
                .expect("a refused client gets an answer");
            assert!(sent.is_err(), "{client} got through");
        }

        let known = tokio::spawn(send(
            anonymous.with_client_cert(client_cert, client_key),
            "known",
        ));
        let batch = tokio::time::timeout(Duration::from_secs(10), server.receive_batch(1))
            .await
            .expect("the known client delivers")
            .unwrap();
        assert_eq!(batch.messages[0].payload.as_ref(), b"known");
        (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        known.await.unwrap().expect("publish with a certificate");
    }

    /// The client names no `tls.required`: an `https://` url with `tls.ca_file` is enough.
    #[tokio::test]
    async fn an_https_url_uses_the_configured_ca() {
        let mut server = server_consumer_on_free_port(tls_server_config("tls")).await;
        let ca = super::dynamic::grpc_cert_dir().join("ca.pem");
        let publisher = GrpcPublisher::new(&GrpcConfig {
            url: format!("https://{}", server.bound_addr.unwrap()),
            topic: Some("tls".into()),
            tls: crate::models::TlsConfig {
                ca_file: Some(ca.to_string_lossy().into_owned()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let send = tokio::spawn(async move {
            publisher
                .send_batch(vec![CanonicalMessage::from("over tls")])
                .await
        });
        let batch = tokio::time::timeout(Duration::from_secs(10), server.receive_batch(1))
            .await
            .expect("the message arrives over TLS")
            .unwrap();
        assert_eq!(batch.messages[0].payload.as_ref(), b"over tls");
        (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        send.await.unwrap().expect("publish over TLS");
    }

    #[tokio::test]
    async fn two_routes_starting_together_share_one_listener() {
        let mut first = tls_server_config("one");
        first.url = free_server_url().await;
        let mut second = tls_server_config("two");
        second.url = first.url.clone();
        let (first, second) = tokio::join!(GrpcConsumer::new(&first), GrpcConsumer::new(&second));
        let first = first.expect("first route");
        let second = second.expect("the second route joins the listener the first one opened");
        assert_eq!(first.bound_addr, second.bound_addr);
    }

    /// Publishes over a connection of its own, so that each call needs the port to be open.
    /// False if the route failed the message.
    async fn publish_anew(url: &str) -> bool {
        let client = proto::bridge_client::BridgeClient::connect(url.to_string()).await;
        let message = BridgeMessage {
            payload: b"x".to_vec(),
            id: fast_uuid_v7::gen_id().to_string(),
            metadata: Default::default(),
        };
        let response = client.expect("the port is open").publish(message).await;
        match response.expect("an answer").into_inner().result {
            Some(proto::publish_response::Result::Ack(ack)) => {
                let failed = ack.status() == proto::ack::Status::Nack;
                // Any other reason means that the message never got to the route.
                assert!(
                    !failed || ack.reason == "Downstream processing failed",
                    "{ack:?}"
                );
                !failed
            }
            other => panic!("no ack: {other:?}"),
        }
    }

    /// What an output or one of its middlewares does with a message reaches the Bridge client:
    /// a failure is a NACK, a `dlq` that takes it is an ACK, and so is a message an input
    /// middleware drops. The same with the default options, behind workers and in batches.
    #[cfg(feature = "filter")]
    #[tokio::test]
    async fn output_failures_reach_the_client_on_every_path() {
        use crate::models::{Endpoint, Middleware, Route};
        let fault = |mode: &str| serde_json::json!({ "random_panic": { "mode": mode } });
        let dlq = serde_json::json!({ "dlq": { "endpoint": { "null": null } } });
        let keep = serde_json::json!({ "filter": "keep" });
        let cases = [
            ("refused", vec![], vec![fault("json_format_error")], false),
            ("retryable", vec![], vec![fault("timeout")], false),
            ("disconnected", vec![], vec![fault("disconnect")], false),
            ("panicked", vec![], vec![fault("panic")], false),
            (
                "refused into a dlq",
                vec![],
                vec![fault("json_format_error"), dlq],
                true,
            ),
            ("dropped by the input", vec![keep], vec![], true),
        ];
        let paths = [
            ("default", None, None),
            ("workers", Some(4), None),
            ("batched", Some(2), Some(8)),
        ];
        let mut wrong = Vec::new();
        for (case, input_middlewares, output_middlewares, acked) in &cases {
            for (path, concurrency, batch_size) in paths {
                let url = free_server_url().await;
                let mut input = Endpoint::new(served(&url));
                input.middlewares =
                    serde_json::from_value::<Vec<Middleware>>(input_middlewares.clone().into())
                        .unwrap();
                let mut output = Endpoint::new(crate::models::EndpointType::Null);
                output.middlewares =
                    serde_json::from_value::<Vec<Middleware>>(output_middlewares.clone().into())
                        .unwrap();
                let mut route = Route::new(input, output);
                route.options.allow_fault_injection = true;
                route.options.reconnect_interval_ms = 60_000;
                if let Some(concurrency) = concurrency {
                    route.options.concurrency = concurrency;
                }
                if let Some(batch_size) = batch_size {
                    route.options.batch_size = batch_size;
                }
                let handle = route.run(&format!("grpc_matrix_{url}")).await.unwrap();
                let publish = || async {
                    let client = proto::bridge_client::BridgeClient::connect(url.clone()).await;
                    let message = BridgeMessage {
                        payload: br#"{"keep":false}"#.to_vec(),
                        id: fast_uuid_v7::gen_id().to_string(),
                        metadata: Default::default(),
                    };
                    let response = client.expect("the port is open").publish(message).await;
                    match response.map(|r| r.into_inner().result) {
                        Ok(Some(proto::publish_response::Result::Ack(ack))) => {
                            Ok(ack.status() != proto::ack::Status::Nack)
                        }
                        other => Err(format!("{case} with {path}: {other:?}")),
                    }
                };
                // Batched: sent at once, so the route gets more than one in a batch.
                let results = if batch_size.is_some() {
                    futures::future::join_all((0..6).map(|_| publish())).await
                } else {
                    let mut results = Vec::new();
                    for _ in 0..6 {
                        results.push(publish().await);
                    }
                    results
                };
                let mut answers = Vec::new();
                for result in results {
                    match result {
                        Ok(answer) => answers.push(answer),
                        Err(e) => wrong.push(e),
                    }
                }
                if answers.iter().any(|answer| answer != acked) {
                    wrong.push(format!("{case} with {path}: acked {answers:?}"));
                }
                handle.stop().await;
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    fn served(url: &str) -> crate::models::EndpointType {
        crate::models::EndpointType::Grpc(GrpcConfig {
            url: url.to_string(),
            topic: Some("default".to_string()),
            server_mode: true,
            ..Default::default()
        })
    }

    /// A new output needs no new listener: clients get a NACK meanwhile, never a closed port.
    #[tokio::test]
    async fn a_lost_output_is_replaced_behind_the_open_listener() {
        use crate::test_utils::LostOnce;
        let url = free_server_url().await;
        let (output, handle) = LostOnce::start_route("grpc_lost_once", served(&url), 200).await;
        let mut refused = 0;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !publish_anew(&url).await {
                refused += 1;
                if refused == 6 {
                    output.recover();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the output must come back");
        assert!(
            refused > 5,
            "only {refused} calls while the output was away"
        );
        assert_eq!(output.connects(), 3);
        assert_eq!(output.delivered(), ["x"]);
        handle.stop().await;
    }

    /// Stopped while the output is away, the route still closes its port.
    #[tokio::test]
    async fn a_route_stopped_without_an_output_closes_its_port() {
        use crate::test_utils::LostOnce;
        let url = free_server_url().await;
        let (_, handle) = LostOnce::start_route("grpc_lost_stop", served(&url), 60_000).await;
        for _ in 0..3 {
            assert!(!publish_anew(&url).await);
        }
        handle.stop().await;
        tokio::time::timeout(Duration::from_secs(5), handle.join())
            .await
            .expect("the stop must not wait for the output")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let addr = url.trim_start_matches("http://");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }
}
