//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use super::*;
use crate::endpoints::{create_consumer_from_route, create_publisher_from_route};
use crate::models::{Config, Endpoint, EndpointType, StreamBufferConfig};
use crate::test_utils::{LostOnce, get_free_port};
use hyper::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn wait_for_server_ready(addr: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

fn raw_text_static_endpoint(body: &str) -> Endpoint {
    let mut metadata = HashMap::new();
    metadata.insert("content-type".to_string(), "text/plain".to_string());
    Endpoint::new(EndpointType::Static(crate::models::StaticConfig {
        body: body.to_string(),
        raw: true,
        metadata,
    }))
}

fn init_crypto() {
    #[cfg(feature = "rustls-aws-lc")]
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[test]
fn test_http_config_yaml() {
    let yaml = r#"
http_route:
  input:
    http:
      url: "127.0.0.1:8080"
  output:
    http:
      url: "http://localhost:9090"
      pass_through_status: true
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).expect("Failed to parse YAML");
    let route = config.get("http_route").expect("Route not found");

    match &route.input.endpoint_type {
        EndpointType::Http(cfg) => {
            assert_eq!(cfg.url, "127.0.0.1:8080".to_string());
        }
        _ => panic!("Expected HTTP input"),
    }

    match &route.output.endpoint_type {
        EndpointType::Http(cfg) => {
            assert_eq!(cfg.url, "http://localhost:9090".to_string());
            assert!(cfg.pass_through_status);
        }
        _ => panic!("Expected HTTP output"),
    }
}

#[test]
fn test_http_config_yaml_server_protocol() {
    let yaml = r#"
http_route:
  input:
    http:
      url: "127.0.0.1:8080"
      server_protocol: http2_only
  output:
    response: {}
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).expect("Failed to parse YAML");
    let route = config.get("http_route").expect("Route not found");

    match &route.input.endpoint_type {
        EndpointType::Http(cfg) => {
            assert_eq!(cfg.server_protocol, HttpServerProtocol::Http2Only);
        }
        _ => panic!("Expected HTTP input"),
    }
}

#[tokio::test]
async fn http_publisher_pass_through_status_is_opt_in() {
    init_crypto();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(|req: Request<Incoming>| async move {
                    let status = if req.uri().path() == "/unavailable" {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::NOT_FOUND
                    };
                    Ok::<_, anyhow::Error>(
                        Response::builder()
                            .status(status)
                            .header("x-upstream", "stub")
                            .body(full(status.as_str().to_string()))
                            .unwrap(),
                    )
                });
                AutoBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                    .unwrap();
            });
        }
    });

    let default_publisher = HttpPublisher::new(&HttpConfig {
        url: format!("http://{addr}/not-found"),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(matches!(
        default_publisher
            .send(CanonicalMessage::from_vec("request"))
            .await
            .unwrap_err(),
        PublisherError::NonRetryable(_)
    ));

    for (path, expected_status) in [("not-found", "404"), ("unavailable", "503")] {
        let publisher = HttpPublisher::new(&HttpConfig {
            url: format!("http://{addr}/{path}"),
            pass_through_status: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let Sent::Response(response) = publisher
            .send(CanonicalMessage::from_vec("request"))
            .await
            .unwrap()
        else {
            panic!("pass-through status returned Ack");
        };
        assert_eq!(
            response.get_metadata(HTTP_STATUS_CODE),
            Some(expected_status)
        );
        assert_eq!(response.get_payload_str(), expected_status);
    }
    server_task.abort();
}

#[test]
fn test_guess_content_type_from_path() {
    assert_eq!(
        guess_content_type("/assets/app.bundle.js"),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(guess_content_type("images/logo.SVG"), "image/svg+xml");
}

#[test]
fn test_guess_content_type_from_extension() {
    assert_eq!(guess_content_type("html"), "text/html; charset=utf-8");
    assert_eq!(guess_content_type(".woff2"), "font/woff2");
    assert_eq!(
        guess_content_type("JSON"),
        "application/json; charset=utf-8"
    );
}

#[test]
fn test_guess_content_type_unknown_defaults_to_octet_stream() {
    assert_eq!(guess_content_type(""), "application/octet-stream");
    assert_eq!(
        guess_content_type("unknown-ext"),
        "application/octet-stream"
    );
    assert_eq!(
        guess_content_type("archive.custombin"),
        "application/octet-stream"
    );
}

#[test]
fn test_request_accepts_text_defaults_true_without_accept_header() {
    let headers = hyper::HeaderMap::new();
    assert!(request_accepts_text(&headers));
}

#[test]
fn test_request_accepts_text_matches_text_and_wildcards() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(ACCEPT, "application/json, text/plain".parse().unwrap());
    assert!(request_accepts_text(&headers));

    headers.insert(ACCEPT, "*/*".parse().unwrap());
    assert!(request_accepts_text(&headers));
}

#[test]
fn test_request_accepts_text_rejects_binary_only_accept_header() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(ACCEPT, "application/octet-stream".parse().unwrap());
    assert!(!request_accepts_text(&headers));
}

#[test]
fn test_request_accepts_gzip_false_without_header() {
    // No Accept-Encoding => identity only, do not compress.
    let headers = hyper::HeaderMap::new();
    assert!(!request_accepts(&headers, "gzip", true));
}

#[test]
fn test_request_accepts_gzip_matches_gzip_and_wildcard() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, "gzip, deflate, br".parse().unwrap());
    assert!(request_accepts(&headers, "gzip", true));

    headers.insert(ACCEPT_ENCODING, "deflate, gzip;q=0.8".parse().unwrap());
    assert!(request_accepts(&headers, "gzip", true));

    headers.insert(ACCEPT_ENCODING, "*".parse().unwrap());
    assert!(request_accepts(&headers, "gzip", true));
}

#[test]
fn test_request_accepts_gzip_honors_q_zero_and_other_codings() {
    let mut headers = hyper::HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, "gzip;q=0".parse().unwrap());
    assert!(!request_accepts(&headers, "gzip", true));

    headers.insert(ACCEPT_ENCODING, "*;q=0".parse().unwrap());
    assert!(!request_accepts(&headers, "gzip", true));

    headers.insert(ACCEPT_ENCODING, "br, deflate".parse().unwrap());
    assert!(!request_accepts(&headers, "gzip", true));
}

#[test]
fn test_negotiate_response_compression_best_of_all() {
    let mut headers = hyper::HeaderMap::new();

    // A bare `*` accepts gzip but not lz4/zstd (a generic client can't decode those).
    headers.insert(ACCEPT_ENCODING, "*".parse().unwrap());
    assert_eq!(negotiate_response_compression(&headers), Compression::Gzip);

    // Explicit lz4 is honored when it's all the client accepts.
    headers.insert(ACCEPT_ENCODING, "lz4".parse().unwrap());
    assert_eq!(negotiate_response_compression(&headers), Compression::Lz4);

    // zstd wins over gzip when both are explicitly accepted.
    headers.insert(ACCEPT_ENCODING, "gzip, br, zstd".parse().unwrap());
    assert_eq!(negotiate_response_compression(&headers), Compression::Zstd);

    // No zstd/lz4 token => falls back to gzip.
    headers.insert(ACCEPT_ENCODING, "gzip, br".parse().unwrap());
    assert_eq!(negotiate_response_compression(&headers), Compression::Gzip);

    // Nothing acceptable => identity.
    headers.insert(ACCEPT_ENCODING, "br".parse().unwrap());
    assert_eq!(negotiate_response_compression(&headers), Compression::None);
}

#[test]
fn test_config_compression_resolution() {
    // Publisher: `compression_enabled` alone => gzip; explicit `compression` overrides it.
    let mut cfg = HttpConfig::new("http://localhost");
    cfg.compression_enabled = Some(true);
    assert_eq!(cfg.publisher_compression(), Compression::Gzip);
    assert!(cfg.consumer_compression_enabled());

    cfg.compression = Compression::Lz4;
    assert_eq!(cfg.publisher_compression(), Compression::Lz4);

    // An explicit codec drives the publisher but does NOT enable the consumer (flag-only).
    let mut only_codec = HttpConfig::new("http://localhost");
    only_codec.compression = Compression::Zstd;
    assert_eq!(only_codec.publisher_compression(), Compression::Zstd);
    assert!(!only_codec.consumer_compression_enabled());

    // Neither set => off.
    let plain = HttpConfig::new("http://localhost");
    assert_eq!(plain.publisher_compression(), Compression::None);
    assert!(!plain.consumer_compression_enabled());
}

#[test]
fn test_compress_decompress_round_trip_lz4_and_zstd() {
    for (method, token) in [(Compression::Lz4, "lz4"), (Compression::Zstd, "zstd")] {
        let data = Bytes::from(vec![b'x'; 4096]);
        let (compressed, encoding) = compress_if_needed(data.clone(), method, 16).unwrap();
        assert_eq!(encoding, Some(token));
        assert!(compressed.len() < data.len());
        let restored = decompress_if_needed(compressed, Some(token), MAX_HTTP_BODY_BYTES).unwrap();
        assert_eq!(restored, data, "method {method:?}");
    }
}

#[test]
fn test_compress_decompress_round_trip_gzip_reuses_encoder() {
    // Repeated so the thread-local encoder is exercised on a reset, not just a fresh build.
    for _ in 0..3 {
        for len in [1024usize, 4096, 200_000] {
            let data = Bytes::from((0..len).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
            let (compressed, encoding) =
                compress_if_needed(data.clone(), Compression::Gzip, 16).unwrap();
            assert_eq!(encoding, Some("gzip"), "len {len}");
            let restored =
                decompress_if_needed(compressed, Some("gzip"), MAX_HTTP_BODY_BYTES).unwrap();
            assert_eq!(restored, data, "len {len}");
        }
    }
}

// The handler answers 413 for the first and 400 for the second.
#[test]
fn test_decompress_tells_an_oversized_body_from_a_malformed_one() {
    let gzipped = Bytes::from(gzip_http(&[b'x'; 4096]).unwrap());
    let too_large = decompress_if_needed(gzipped.clone(), Some("gzip"), 4095).unwrap_err();
    assert!(
        too_large
            .downcast_ref::<DecompressedBodyTooLarge>()
            .is_some()
    );
    assert!(decompress_if_needed(gzipped, Some("gzip"), 4096).is_ok());

    let malformed =
        decompress_if_needed(Bytes::from_static(b"not gzip"), Some("gzip"), 4096).unwrap_err();
    assert!(
        malformed
            .downcast_ref::<DecompressedBodyTooLarge>()
            .is_none()
    );
}

#[test]
fn test_gzip_http_grows_output_past_initial_capacity() {
    // Incompressible input: deflate emits more than the `len / 2 + 64` the output
    // buffer starts with, so the member is only correct if the growth loop is.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let data: Vec<u8> = (0..64 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();

    for _ in 0..2 {
        let gzipped = gzip_http(&data).unwrap();
        assert!(gzipped.len() > data.len() / 2 + 64);
        let restored =
            decompress_if_needed(Bytes::from(gzipped), Some("gzip"), MAX_HTTP_BODY_BYTES).unwrap();
        assert_eq!(restored, data);
    }
}

#[test]
fn test_text_error_response_sets_text_content_type_when_accepted() {
    let response = text_error_response(StatusCode::BAD_REQUEST, "bad request", true, None);

    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
}

#[test]
fn test_text_error_response_skips_text_content_type_when_not_accepted() {
    let response = text_error_response(StatusCode::BAD_REQUEST, "bad request", false, None);

    assert!(response.headers().get(CONTENT_TYPE).is_none());
}

#[test]
fn test_text_error_response_preserves_custom_content_type() {
    let mut headers = HashMap::new();
    headers.insert(
        "content-type".to_string(),
        "application/problem+json".to_string(),
    );

    let response =
        text_error_response(StatusCode::BAD_REQUEST, "bad request", true, Some(&headers));

    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
}

#[test]
fn test_basic_auth_header_value_omits_empty_credentials() {
    let empty = (String::new(), String::new());
    assert_eq!(basic_auth_header_value(Some(&empty)), None);
    assert_eq!(basic_auth_header_value(None), None);
}

#[test]
fn test_configured_basic_auth_omits_empty_credentials() {
    let empty = (String::new(), String::new());
    assert_eq!(configured_basic_auth(Some(&empty)), None);
    assert_eq!(configured_basic_auth(None), None);
}

#[test]
fn test_configured_basic_auth_keeps_non_empty_credentials() {
    let creds = ("user".to_string(), "pass".to_string());
    assert_eq!(configured_basic_auth(Some(&creds)), Some(("user", "pass")));
}

#[test]
fn test_basic_auth_header_value_encodes_configured_credentials() {
    let creds = ("user".to_string(), "pass".to_string());
    assert_eq!(
        basic_auth_header_value(Some(&creds)).as_deref(),
        Some("Basic dXNlcjpwYXNz")
    );
}

#[tokio::test]
async fn test_http_consumer_publisher_integration() {
    init_crypto();

    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let url = format!("http://{}", addr);

    let config = HttpConfig {
        url: addr.clone(),
        ..Default::default()
    };

    let mut consumer = HttpConsumer::new(&config)
        .await
        .expect("Failed to create consumer");

    let pub_config = HttpConfig {
        url: url.clone(),
        ..Default::default()
    };
    let publisher = HttpPublisher::new(&pub_config)
        .await
        .expect("Failed to create publisher");

    let msg_payload = b"test_payload".to_vec();
    let msg = CanonicalMessage::new(msg_payload.clone(), None);

    let receive_task = tokio::spawn(async move {
        let received = consumer.receive().await.expect("Failed to receive");
        let response_msg = CanonicalMessage::new(b"response_payload".to_vec(), None);
        let _ = (received.commit)(crate::traits::MessageDisposition::Reply(response_msg)).await;
        received.message
    });

    let response = publisher.send(msg).await.expect("Failed to send");

    let received_msg = receive_task.await.expect("Receive task failed");
    assert_eq!(received_msg.payload, msg_payload);
    let response = match response {
        Sent::Response(msg) => msg,
        _ => panic!("Expected response"),
    };
    assert_eq!(response.payload, b"response_payload".to_vec());
    // The publisher exposes the response status alongside the headers/version.
    assert_eq!(response.get_metadata(HTTP_STATUS_CODE), Some("200"));
}

#[tokio::test]
async fn test_http_input_buffer_collects_requests_without_losing_any() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut consumer = crate::middleware::buffer::BufferConsumer::new(
        Box::new(consumer),
        &crate::models::BufferMiddleware {
            max_messages: 8,
            max_delay_ms: 200,
        },
    )
    .expect("buffer accepts an http input");
    let publisher = Arc::new(
        HttpPublisher::new(&HttpConfig {
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let send = |body: &'static str, after_ms: u64| {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(after_ms)).await;
            publisher.send(CanonicalMessage::from(body)).await
        })
    };
    let reply = |batch: ReceivedBatch| async move {
        let replies = (0..batch.messages.len())
            .map(|_| MessageDisposition::Reply(CanonicalMessage::from("ok")))
            .collect();
        (batch.commit)(replies).await.unwrap();
        batch.messages
    };

    let mut sends = vec![send("a", 0), send("b", 20), send("c", 40)];
    let first = reply(consumer.receive_batch(64).await.unwrap()).await;
    // The window closed on an in-flight read; cancelling it must not lose "d".
    sends.push(send("d", 0));
    let second = reply(consumer.receive_batch(64).await.unwrap()).await;

    let payloads = |msgs: Vec<CanonicalMessage>| -> Vec<Vec<u8>> {
        msgs.into_iter().map(|m| m.payload.to_vec()).collect()
    };
    assert_eq!(payloads(first), [b"a", b"b", b"c"]);
    assert_eq!(payloads(second), [b"d"]);
    for send in sends {
        match send.await.unwrap().unwrap() {
            Sent::Response(msg) => assert_eq!(&msg.payload[..], b"ok"),
            Sent::Ack => panic!("expected a reply"),
        }
    }
}

#[tokio::test]
async fn test_http_receive_streamable_sse_items_share_correlation_id() {
    init_crypto();

    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let url = format!("http://{}", addr);

    let config = HttpConfig {
        url: addr.clone(),
        receive_streamable: true,
        ..Default::default()
    };

    let mut consumer = HttpConsumer::new(&config)
        .await
        .expect("Failed to create consumer");

    let publisher = HttpPublisher::new(&HttpConfig {
        url,
        ..Default::default()
    })
    .await
    .expect("Failed to create publisher");

    let receive_task = tokio::spawn(async move {
        let first = consumer.receive().await.expect("first stream item");
        let second = consumer.receive().await.expect("second stream item");

        assert_eq!(first.message.get_payload_str(), "first");
        assert_eq!(second.message.get_payload_str(), "second");
        assert_ne!(first.message.message_id, second.message.message_id);

        let first_correlation = first
            .message
            .get_metadata("correlation_id")
            .map(str::to_owned)
            .expect("first correlation_id");
        let second_correlation = second
            .message
            .get_metadata("correlation_id")
            .map(str::to_owned)
            .expect("second correlation_id");
        assert_eq!(first_correlation, second_correlation);
        assert_eq!(first.message.get_metadata("http_stream_index"), Some("0"));
        assert_eq!(second.message.get_metadata("http_stream_index"), Some("1"));
        assert_eq!(second.message.get_metadata("sse_id"), Some("evt-2"));
        assert_eq!(second.message.get_metadata("sse_event"), Some("update"));

        let first_reply = CanonicalMessage::from_vec("reply-first");
        let second_reply = CanonicalMessage::from_vec("reply-second");
        (first.commit)(MessageDisposition::Reply(first_reply))
            .await
            .expect("commit first reply");
        (second.commit)(MessageDisposition::Reply(second_reply))
            .await
            .expect("commit second reply");
    });

    let request =
        CanonicalMessage::from_vec("data: first\n\nid: evt-2\nevent: update\ndata: second\n\n")
            .with_metadata_kv("content-type", "text/event-stream")
            .with_metadata_kv("accept", "text/event-stream")
            .with_metadata_kv("correlation_id", "shared-stream-correlation");

    let response = publisher
        .send(request)
        .await
        .expect("stream request succeeds");
    receive_task.await.expect("receive task finished");

    let response = match response {
        Sent::Response(message) => message,
        Sent::Ack => panic!("expected streamed HTTP response body"),
    };
    let body = response.get_payload_str();
    assert!(body.contains("data: reply-first"));
    assert!(body.contains("data: reply-second"));
    assert_eq!(
        response.get_metadata("content-type"),
        Some("text/event-stream")
    );
}

#[tokio::test]
async fn test_http_publisher_stream_response_to_sink() {
    init_crypto();

    let port = get_free_port();
    let bind_addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("test server addr");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept test request");
        let io = TokioIo::new(stream);
        let service = hyper::service::service_fn(|_req: Request<Incoming>| async move {
            let stream = futures::stream::iter(vec![
                Ok::<_, anyhow::Error>(Frame::data(Bytes::from_static(
                    b"id: one\ndata: alpha\n\n",
                ))),
                Ok::<_, anyhow::Error>(Frame::data(Bytes::from_static(
                    b"id: two\nevent: delta\ndata: beta\n\n",
                ))),
            ]);
            Ok::<_, anyhow::Error>(
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(streamed(stream))
                    .unwrap(),
            )
        });
        let builder = AutoBuilder::new(TokioExecutor::new());
        builder
            .serve_connection(io, service)
            .await
            .expect("serve test response");
    });

    let sink_endpoint = Endpoint::new_memory(
        &format!("http_stream_sink_{}", fast_uuid_v7::gen_id_str()),
        10,
    );
    let mut sink_consumer = create_consumer_from_route("http_stream_sink", &sink_endpoint)
        .await
        .expect("create stream sink consumer");

    let publisher_endpoint = Endpoint::new(EndpointType::Http(HttpConfig {
        url: format!("http://{}", addr),
        stream_response_to: Some(Box::new(sink_endpoint)),
        ..Default::default()
    }));
    let publisher = create_publisher_from_route("http_stream_publisher", &publisher_endpoint)
        .await
        .expect("create http publisher");

    let sent = publisher
        .send(
            CanonicalMessage::from_vec("prompt").with_metadata_kv("correlation_id", "llm-stream-1"),
        )
        .await
        .expect("publish request");
    assert!(matches!(sent, Sent::Ack));
    server_task.abort();
    let _ = server_task.await;

    let first = sink_consumer
        .receive()
        .await
        .expect("first streamed response");
    assert_eq!(first.message.get_payload_str(), "alpha");
    assert_eq!(
        first.message.get_metadata("correlation_id"),
        Some("llm-stream-1")
    );
    assert_eq!(first.message.get_metadata("http_stream_index"), Some("0"));
    assert_eq!(first.message.get_metadata("http_stream_end"), Some("false"));
    (first.commit)(MessageDisposition::Ack).await.unwrap();

    let second = sink_consumer
        .receive()
        .await
        .expect("second streamed response");
    assert_eq!(second.message.get_payload_str(), "beta");
    assert_eq!(second.message.get_metadata("sse_event"), Some("delta"));
    assert_eq!(second.message.get_metadata("http_stream_index"), Some("1"));
    (second.commit)(MessageDisposition::Ack).await.unwrap();

    let end = sink_consumer.receive().await.expect("stream end marker");
    assert!(end.message.payload.is_empty());
    assert_eq!(end.message.get_metadata("http_stream_end"), Some("true"));
    assert_eq!(end.message.get_metadata("http_stream_index"), Some("2"));
    (end.commit)(MessageDisposition::Ack).await.unwrap();
}

#[tokio::test]
async fn test_http_publisher_stream_response_to_stream_buffer_isolates_parallel_responses() {
    init_crypto();

    let port = get_free_port();
    let bind_addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("test server addr");
    let server_task = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.expect("accept test request");
            tasks.push(tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let service = hyper::service::service_fn(|req: Request<Incoming>| async move {
                    let path = req.uri().path().trim_start_matches('/').to_string();
                    let first = format!("data: {}-1\n\n", path);
                    let second = format!("data: {}-2\n\n", path);
                    let stream = futures::stream::iter(vec![
                        Ok::<_, anyhow::Error>(Frame::data(Bytes::from(first))),
                        Ok::<_, anyhow::Error>(Frame::data(Bytes::from(second))),
                    ]);
                    Ok::<_, anyhow::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(streamed(stream))
                            .unwrap(),
                    )
                });
                let builder = AutoBuilder::new(TokioExecutor::new());
                builder
                    .serve_connection(io, service)
                    .await
                    .expect("serve test response");
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    });

    let topic = format!("http_stream_buffer_parallel_{}", fast_uuid_v7::gen_id_str());
    let sink_endpoint = Endpoint::new(EndpointType::StreamBuffer(StreamBufferConfig {
        topic: topic.clone(),
        correlation_id: None,
        capacity: Some(20),
        idle_ttl_secs: None,
    }));
    let mut consumer_a = create_consumer_from_route(
        "http_stream_buffer_a",
        &Endpoint::new(EndpointType::StreamBuffer(StreamBufferConfig {
            topic: topic.clone(),
            correlation_id: Some("stream-a".to_string()),
            capacity: Some(20),
            idle_ttl_secs: None,
        })),
    )
    .await
    .expect("create stream-a consumer");
    let mut consumer_b = create_consumer_from_route(
        "http_stream_buffer_b",
        &Endpoint::new(EndpointType::StreamBuffer(StreamBufferConfig {
            topic: topic.clone(),
            correlation_id: Some("stream-b".to_string()),
            capacity: Some(20),
            idle_ttl_secs: None,
        })),
    )
    .await
    .expect("create stream-b consumer");

    let publisher_endpoint = Endpoint::new(EndpointType::Http(HttpConfig {
        url: format!("http://{}", addr),
        stream_response_to: Some(Box::new(sink_endpoint)),
        ..Default::default()
    }));
    let publisher: std::sync::Arc<dyn MessagePublisher> =
        create_publisher_from_route("http_stream_buffer_publisher", &publisher_endpoint)
            .await
            .expect("create http publisher");

    let send_a = {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            publisher
                .send(
                    CanonicalMessage::from_vec("prompt-a")
                        .with_metadata_kv("http_path", "/a")
                        .with_metadata_kv("correlation_id", "stream-a"),
                )
                .await
                .expect("send stream-a")
        })
    };
    let send_b = {
        let publisher = publisher.clone();
        tokio::spawn(async move {
            publisher
                .send(
                    CanonicalMessage::from_vec("prompt-b")
                        .with_metadata_kv("http_path", "/b")
                        .with_metadata_kv("correlation_id", "stream-b"),
                )
                .await
                .expect("send stream-b")
        })
    };

    assert!(matches!(send_a.await.expect("join stream-a"), Sent::Ack));
    assert!(matches!(send_b.await.expect("join stream-b"), Sent::Ack));
    server_task.abort();
    let _ = server_task.await;

    let mut stream_a_payloads = Vec::new();
    loop {
        let received = consumer_a.receive().await.expect("stream-a item");
        let is_end = received
            .message
            .get_metadata("http_stream_end")
            .is_some_and(|value| value == "true");
        assert_eq!(
            received.message.get_metadata("correlation_id"),
            Some("stream-a")
        );
        if !is_end {
            stream_a_payloads.push(received.message.get_payload_str().to_string());
        }
        (received.commit)(MessageDisposition::Ack).await.unwrap();
        if is_end {
            break;
        }
    }

    let mut stream_b_payloads = Vec::new();
    loop {
        let received = consumer_b.receive().await.expect("stream-b item");
        let is_end = received
            .message
            .get_metadata("http_stream_end")
            .is_some_and(|value| value == "true");
        assert_eq!(
            received.message.get_metadata("correlation_id"),
            Some("stream-b")
        );
        if !is_end {
            stream_b_payloads.push(received.message.get_payload_str().to_string());
        }
        (received.commit)(MessageDisposition::Ack).await.unwrap();
        if is_end {
            break;
        }
    }

    assert_eq!(stream_a_payloads, vec!["a-1", "a-2"]);
    assert_eq!(stream_b_payloads, vec!["b-1", "b-2"]);
}

#[tokio::test]
async fn test_http_publisher_stream_response_to_stream_buffer_uses_message_id_fallback() {
    init_crypto();

    let port = get_free_port();
    let bind_addr = format!("127.0.0.1:{}", port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("test server addr");
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept test request");
        let io = TokioIo::new(stream);
        let service = hyper::service::service_fn(|_req: Request<Incoming>| async move {
            let stream = futures::stream::iter(vec![Ok::<_, anyhow::Error>(Frame::data(
                Bytes::from_static(b"data: fallback\n\n"),
            ))]);
            Ok::<_, anyhow::Error>(
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(streamed(stream))
                    .unwrap(),
            )
        });
        let builder = AutoBuilder::new(TokioExecutor::new());
        builder
            .serve_connection(io, service)
            .await
            .expect("serve test response");
    });

    let topic = format!("http_stream_buffer_fallback_{}", fast_uuid_v7::gen_id_str());
    let sink_endpoint = Endpoint::new(EndpointType::StreamBuffer(StreamBufferConfig {
        topic: topic.clone(),
        correlation_id: None,
        capacity: Some(10),
        idle_ttl_secs: None,
    }));
    let publisher_endpoint = Endpoint::new(EndpointType::Http(HttpConfig {
        url: format!("http://{}", addr),
        stream_response_to: Some(Box::new(sink_endpoint)),
        ..Default::default()
    }));
    let publisher =
        create_publisher_from_route("http_stream_fallback_publisher", &publisher_endpoint)
            .await
            .expect("create http publisher");

    let request = CanonicalMessage::from_vec("prompt");
    let expected_correlation_id = format!("{:032x}", request.message_id);
    let mut consumer = create_consumer_from_route(
        "http_stream_fallback_consumer",
        &Endpoint::new(EndpointType::StreamBuffer(StreamBufferConfig {
            topic: topic.clone(),
            correlation_id: Some(expected_correlation_id.clone()),
            capacity: Some(10),
            idle_ttl_secs: None,
        })),
    )
    .await
    .expect("create fallback consumer");

    let sent = publisher.send(request).await.expect("send request");
    assert!(matches!(sent, Sent::Ack));
    server_task.abort();
    let _ = server_task.await;

    let item = consumer.receive().await.expect("fallback stream item");
    assert_eq!(item.message.get_payload_str(), "fallback");
    assert_eq!(
        item.message.get_metadata("correlation_id"),
        Some(expected_correlation_id.as_str())
    );
    (item.commit)(MessageDisposition::Ack).await.unwrap();

    let end = consumer.receive().await.expect("fallback end marker");
    assert_eq!(end.message.get_metadata("http_stream_end"), Some("true"));
    assert_eq!(
        end.message.get_metadata("correlation_id"),
        Some(expected_correlation_id.as_str())
    );
    (end.commit)(MessageDisposition::Ack).await.unwrap();
}

#[tokio::test]
async fn test_http_server_shutdown_on_drop() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let config = HttpConfig {
        url: addr.clone(),
        ..Default::default()
    };

    {
        let _consumer = HttpConsumer::new(&config)
            .await
            .expect("Failed to create consumer");
        assert!(tokio::net::TcpStream::connect(&addr).await.is_ok());
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tokio::net::TcpStream::connect(&addr).await.is_err());
}

#[tokio::test]
async fn test_http2_only_listener_accepts_h2c_prior_knowledge() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/h2c".to_string()),
        server_protocol: HttpServerProtocol::Http2Only,
        ..Default::default()
    }));
    let output = raw_text_static_endpoint("h2c-ok");
    let handle = crate::Route::new(input, output)
        .run("test_http2_only_h2c_prior_knowledge")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (mut client, connection) = h2::client::handshake(stream).await.unwrap();
    let connection_task = tokio::spawn(connection);

    let request = Request::builder()
        .method("GET")
        .uri(format!("http://{addr}/h2c"))
        .body(())
        .unwrap();
    let (response, _) = client.send_request(request, true).unwrap();
    let response = response.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes, b"h2c-ok");

    connection_task.abort();
    let _ = connection_task.await;
    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_reply_trailer_metadata_sent_as_h2_trailers() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        ..Default::default()
    }));
    let handle = crate::Route::new(input, Endpoint::new_response())
        .with_handler(|msg: CanonicalMessage| async move {
            Ok(crate::Handled::Publish(
                CanonicalMessage::new(msg.payload.to_vec(), None)
                    .with_metadata_kv("content-type", "application/grpc")
                    .with_metadata_kv("http_trailer.grpc-status", "0"),
            ))
        })
        .run("test_http_reply_trailers")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (mut client, connection) = h2::client::handshake(stream).await.unwrap();
    let connection_task = tokio::spawn(connection);

    let request = Request::builder()
        .method("POST")
        .uri(format!("http://{addr}/"))
        .body(())
        .unwrap();
    let (response, mut send) = client.send_request(request, false).unwrap();
    send.send_data(bytes::Bytes::from_static(b"frame"), true)
        .unwrap();
    let response = response.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/grpc");
    assert!(response.headers().get("grpc-status").is_none());

    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes, b"frame");
    let trailers = body.trailers().await.unwrap().expect("trailers");
    assert_eq!(trailers["grpc-status"], "0");

    connection_task.abort();
    let _ = connection_task.await;
    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http2_only_listener_rejects_plain_http11() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/h2c-only".to_string()),
        server_protocol: HttpServerProtocol::Http2Only,
        ..Default::default()
    }));
    let output = raw_text_static_endpoint("should-not-be-served-over-http1");
    let handle = crate::Route::new(input, output)
        .run("test_http2_only_rejects_http11")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            format!("GET /h2c-only HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let _ = stream.shutdown().await;

    let response = tokio::time::timeout(Duration::from_secs(2), async {
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.map(|_| buf)
    })
    .await
    .expect("HTTP/1.1 rejection should complete promptly");

    match response {
        Ok(buf) => {
            let text = String::from_utf8_lossy(&buf);
            assert!(
                !text.contains(" 200 ")
                    && !text.starts_with("HTTP/1.1 200")
                    && !text.starts_with("HTTP/1.0 200"),
                "Http2Only listener unexpectedly returned success: {text:?}"
            );
        }
        Err(err) => {
            assert!(
                matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                ),
                "unexpected HTTP/1.1 read error: {err}"
            );
        }
    }

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_default_auto_listener_accepts_http11() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/auto-http1".to_string()),
        ..Default::default()
    }));
    let output = raw_text_static_endpoint("auto-ok");
    let handle = crate::Route::new(input, output)
        .run("test_http_default_auto_accepts_http11")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            format!("GET /auto-http1 HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = vec![0; 1024];
    let bytes_read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut response))
        .await
        .expect("HTTP/1.1 response should arrive promptly")
        .unwrap();
    let text = String::from_utf8_lossy(&response[..bytes_read]);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "default auto listener did not serve HTTP/1.1 successfully: {text:?}"
    );
    assert!(text.contains("auto-ok"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_to_static_response() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let http_config = HttpConfig {
        url: addr.clone(),
        ..Default::default()
    };
    let mut consumer = HttpConsumer::new(&http_config).await.unwrap();

    let static_content = "This is a static response";
    let static_publisher =
        crate::endpoints::structural::static_endpoint::StaticEndpointPublisher::new(
            &crate::models::StaticConfig::from(static_content),
        )
        .unwrap();

    tokio::spawn(async move {
        if let Ok(received) = consumer.receive().await {
            let static_response_outcome = static_publisher.send(received.message).await.unwrap();
            let disposition = match static_response_outcome {
                Sent::Response(msg) => crate::traits::MessageDisposition::Reply(msg),
                Sent::Ack => crate::traits::MessageDisposition::Ack,
            };
            let _ = (received.commit)(disposition).await;
        }
    });

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            format!("GET /static HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut response = vec![0; 1024];
    let bytes_read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut response))
        .await
        .expect("static response should arrive promptly")
        .unwrap();
    let text = String::from_utf8_lossy(&response[..bytes_read]);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "static endpoint did not reply 200: {text:?}"
    );
    assert!(
        text.contains(static_content),
        "static endpoint reply missing body: {text:?}"
    );
}

#[tokio::test]
async fn test_http_to_response_endpoint() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let http_config = HttpConfig {
        url: addr.clone(),
        ..Default::default()
    };
    let mut consumer = HttpConsumer::new(&http_config).await.unwrap();

    let response_endpoint =
        crate::models::Endpoint::new(EndpointType::Response(crate::models::ResponseConfig {}));
    let publisher = create_publisher_from_route("test_response", &response_endpoint)
        .await
        .unwrap();

    tokio::spawn(async move {
        if let Ok(received) = consumer.receive().await {
            let outcome = publisher.send(received.message).await.unwrap();
            let disposition = match outcome {
                Sent::Response(msg) => crate::traits::MessageDisposition::Reply(msg),
                Sent::Ack => crate::traits::MessageDisposition::Ack,
            };
            let _ = (received.commit)(disposition).await;
        }
    });

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let body = "echo me";
    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            format!(
                "POST /echo HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = vec![0; 1024];
    let bytes_read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut response))
        .await
        .expect("response should arrive promptly")
        .unwrap();
    let text = String::from_utf8_lossy(&response[..bytes_read]);
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "response endpoint did not reply 200: {text:?}"
    );
    assert!(
        text.contains(body),
        "response endpoint did not echo the request body: {text:?}"
    );
}

#[tokio::test]
async fn test_http_route_inline_response_does_not_echo_unchanged_request_headers() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/inline".to_string()),
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));

    let route = crate::Route::new(input, output);
    let handle = route.run("test_http_inline_fast_path").await.unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/inline"))
        .header("content-type", "application/json")
        .header("accept", "application/octet-stream")
        .header("x-request-id", "req-123")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            br#"{"value":1}"#,
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // `content-type` describes the response representation and is exempt from
    // request-echo suppression: the echoed body is the JSON request body, so the
    // reply correctly carries `application/json` rather than falling back to
    // `application/octet-stream`. Arbitrary request headers such as `x-request-id`
    // are still suppressed.
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert!(response.headers().get("x-request-id").is_none());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(br#"{"value":1}"#));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn an_inline_response_keeps_headers_that_equal_the_requests_but_are_its_own() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = Endpoint::new(EndpointType::Http(HttpConfig::new(addr.clone())));
    let mut output = Endpoint::new_response();
    output.middlewares = serde_json::from_value(serde_json::json!([
        { "metadata": { "set": { "x-tenant": "acme" } } }
    ]))
    .unwrap();
    output.handler = Some(std::sync::Arc::new(|msg: CanonicalMessage| async move {
        let msg = msg.with_metadata_kv("vary", "accept-encoding");
        Ok(crate::traits::Handled::Publish(msg))
    }));
    let route = crate::Route::new(input, output);
    let handle = route.run("http_inline_own_headers").await.unwrap();

    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
        .build(HttpConnector::new());
    let request = Request::builder()
        .uri(format!("http://{addr}/"))
        .header("x-tenant", "acme")
        .header("vary", "accept-encoding")
        .header("x-request-id", "req-123")
        .body(http_body_util::Full::<Bytes>::default())
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.headers().get("x-tenant").unwrap(), "acme");
    assert_eq!(response.headers().get("vary").unwrap(), "accept-encoding");
    assert!(response.headers().get("x-request-id").is_none());

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_route_inline_response_can_be_disabled() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/inline-disabled".to_string()),
        inline_response_fast_path: Some(false),
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));

    let route = crate::Route::new(input, output);
    let handle = route
        .run("test_http_inline_fast_path_disabled")
        .await
        .unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/inline-disabled"))
        .header("content-type", "application/json")
        .header("accept", "application/octet-stream")
        .header("x-request-id", "req-123")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            br#"{"value":1}"#,
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(response.headers().get("x-request-id").unwrap(), "req-123");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(br#"{"value":1}"#));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_route_batches_for_a_handler_that_prefers_batches() {
    use crate::{Handled, HandlerError};
    struct Batching(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl crate::traits::Handler for Batching {
        async fn handle(&self, _msg: CanonicalMessage) -> Result<Handled, HandlerError> {
            unreachable!("requests should arrive through handle_many")
        }
        async fn handle_many(
            &self,
            msgs: Vec<CanonicalMessage>,
        ) -> Vec<Result<Handled, HandlerError>> {
            self.0
                .fetch_max(msgs.len(), std::sync::atomic::Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
            msgs.into_iter().map(|m| Ok(Handled::Publish(m))).collect()
        }
        fn prefers_batches(&self) -> bool {
            true
        }
    }

    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let largest = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let input = Endpoint::new(EndpointType::Http(HttpConfig::new(addr.clone())));
    let route = crate::Route::new(input, Endpoint::new_response())
        .with_concurrency(1)
        .with_handler(Batching(largest.clone()));
    let handle = route.run("test_http_route_prefers_batches").await.unwrap();

    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
        .build(HttpConnector::new());
    let requests = (0..16).map(|i| {
        let request = Request::builder()
            .method(hyper::Method::POST)
            .uri(format!("http://{addr}/"))
            .body(http_body_util::Full::<Bytes>::new(Bytes::from(
                i.to_string(),
            )))
            .unwrap();
        client.request(request)
    });
    for response in futures::future::join_all(requests).await {
        assert_eq!(response.unwrap().status(), StatusCode::OK);
    }
    assert!(largest.load(std::sync::atomic::Ordering::Relaxed) > 1);

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_to_static_raw_sets_content_type_handler_free() {
    // The handler-free fast path: `http -> static` replies inline with a raw
    // (unquoted) body and a configured content-type header. This is the
    // TechEmpower plaintext path that bypasses any handler.
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/plaintext".to_string()),
        ..Default::default()
    }));
    let mut metadata = HashMap::new();
    metadata.insert("content-type".to_string(), "text/plain".to_string());
    let output = Endpoint::new(EndpointType::Static(crate::models::StaticConfig {
        body: "Hello, World!".to_string(),
        raw: true,
        metadata,
    }));

    let route = crate::Route::new(input, output);
    let handle = route.run("test_http_to_static_raw").await.unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::GET)
        .uri(format!("http://{addr}/plaintext"))
        .body(http_body_util::Full::<Bytes>::new(Bytes::new()))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    // Raw: no JSON quoting around the body.
    assert_eq!(body, Bytes::from_static(b"Hello, World!"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_route_handler_response_uses_inline_path() {
    use crate::traits::Handled;

    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/handler".to_string()),
        ..Default::default()
    }));
    let mut output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));
    let handler = |mut msg: CanonicalMessage| async move {
        msg.payload = Bytes::from_static(b"handled-response");
        msg.set_metadata("content-type", "text/plain");
        msg.set_metadata("x-response-id", "resp-1");
        msg.set_metadata("http_status_code", "201");
        Ok(Handled::Publish(msg))
    };
    output.handler = Some(std::sync::Arc::new(handler));

    let route = crate::Route::new(input, output);
    let handle = route.run("test_http_inline_handler_path").await.unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/handler"))
        .header("content-type", "application/json")
        .header("accept", "application/octet-stream")
        .header("x-request-id", "req-123")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            br#"{"value":1}"#,
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    assert_eq!(response.headers().get("x-response-id").unwrap(), "resp-1");
    assert!(response.headers().get("x-request-id").is_none());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(b"handled-response"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_route_handler_content_type_matching_request_is_not_suppressed() {
    // Regression: a handler-set reply `content-type` whose value byte-matches the
    // request's `Content-Type` must still be sent. Request-echo suppression must
    // not drop it and fall back to `application/octet-stream`.
    use crate::traits::Handled;

    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/ct-match".to_string()),
        ..Default::default()
    }));
    let mut output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));
    let handler = |mut msg: CanonicalMessage| async move {
        msg.payload = Bytes::from_static(b"42");
        msg.set_metadata("content-type", "text/plain");
        Ok(Handled::Publish(msg))
    };
    output.handler = Some(std::sync::Arc::new(handler));

    let route = crate::Route::new(input, output);
    let handle = route.run("test_http_inline_ct_match").await.unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    // The request `Content-Type` is byte-equal to the handler's reply value.
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/ct-match"))
        .header("content-type", "text/plain")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            b"20",
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(b"42"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_route_handler_with_buffer_uses_inline_path() {
    use crate::models::{BufferMiddleware, Middleware};
    use crate::traits::Handled;

    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/handler-buffered".to_string()),
        ..Default::default()
    }));
    let mut output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));
    output
        .middlewares
        .push(Middleware::Buffer(BufferMiddleware {
            max_messages: 16,
            max_delay_ms: 0,
        }));
    let handler = |mut msg: CanonicalMessage| async move {
        msg.payload = Bytes::from_static(b"handled-buffered");
        msg.set_metadata("content-type", "text/plain");
        Ok(Handled::Publish(msg))
    };
    output.handler = Some(std::sync::Arc::new(handler));

    let route = crate::Route::new(input, output);
    let handle = route
        .run("test_http_inline_handler_buffer_path")
        .await
        .unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/handler-buffered"))
        .header("content-type", "application/json")
        .header("accept", "application/octet-stream")
        .header("x-request-id", "req-123")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            br#"{"value":1}"#,
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    assert!(response.headers().get("x-request-id").is_none());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(b"handled-buffered"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_streamable_route_handler_uses_inline_path() {
    use crate::traits::Handled;

    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/handler-stream".to_string()),
        receive_streamable: true,
        ..Default::default()
    }));
    let mut output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));
    let handler = |mut msg: CanonicalMessage| async move {
        let payload = msg.get_payload_str();
        msg.set_payload_str(format!("reply-{payload}"));
        Ok(Handled::Publish(msg))
    };
    output.handler = Some(std::sync::Arc::new(handler));

    let route = crate::Route::new(input, output);
    let handle = route
        .run("test_http_inline_streamable_handler_path")
        .await
        .unwrap();

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector);
    let request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/handler-stream"))
        .header("content-type", "application/x-ndjson")
        .header("accept", "application/x-ndjson")
        .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
            b"first\nsecond\n",
        )))
        .unwrap();
    let response = client.request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/x-ndjson"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(b"reply-first\nreply-second\n"));

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_http_consumers_share_listener_by_path() {
    init_crypto();

    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);
    let url = format!("http://{}", addr);

    let mut alpha_consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        path: Some("/alpha".to_string()),
        ..Default::default()
    })
    .await
    .unwrap();

    let mut beta_consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        path: Some("/beta".to_string()),
        ..Default::default()
    })
    .await
    .unwrap();

    let publisher = HttpPublisher::new(&HttpConfig {
        url,
        ..Default::default()
    })
    .await
    .unwrap();

    let alpha_task = tokio::spawn(async move {
        let received = consumer_receive_ack(&mut alpha_consumer).await;
        received.payload
    });
    let beta_task = tokio::spawn(async move {
        let received = consumer_receive_ack(&mut beta_consumer).await;
        received.payload
    });

    let mut alpha_message = CanonicalMessage::new(b"alpha".to_vec(), None);
    alpha_message.set_metadata("http_path", "/alpha");
    let mut beta_message = CanonicalMessage::new(b"beta".to_vec(), None);
    beta_message.set_metadata("http_path", "/beta");

    publisher.send(alpha_message).await.unwrap();
    publisher.send(beta_message).await.unwrap();

    assert_eq!(alpha_task.await.unwrap(), b"alpha".to_vec());
    assert_eq!(beta_task.await.unwrap(), b"beta".to_vec());
}

#[tokio::test]
async fn test_http_consumer_rejects_duplicate_path_registration() {
    init_crypto();

    let port = get_free_port();
    let addr = format!("127.0.0.1:{}", port);

    let _consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        path: Some("/shared".to_string()),
        ..Default::default()
    })
    .await
    .unwrap();

    let error = HttpConsumer::new(&HttpConfig {
        url: addr,
        path: Some("/shared".to_string()),
        ..Default::default()
    })
    .await
    .err()
    .expect("duplicate registration should fail");

    assert!(
        error
            .to_string()
            .contains("Conflicting HTTP consumer registration"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn test_http_consumers_on_ephemeral_ports_do_not_share_listener() {
    init_crypto();

    let first_consumer = HttpConsumer::new(&HttpConfig {
        url: "127.0.0.1:0".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    let second_consumer = HttpConsumer::new(&HttpConfig {
        url: "127.0.0.1:0".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();

    let first_addr = first_consumer.bound_addr().unwrap();
    let second_addr = second_consumer.bound_addr().unwrap();

    assert_ne!(first_addr, second_addr);
    assert_ne!(first_addr.port(), 0);
    assert_ne!(second_addr.port(), 0);
}

async fn consumer_receive_ack(consumer: &mut HttpConsumer) -> CanonicalMessage {
    let received = consumer.receive().await.unwrap();
    let message = received.message.clone();
    (received.commit)(crate::traits::MessageDisposition::Ack)
        .await
        .unwrap();
    message
}

// --- Sensitive request headers -------------------------------------------------------------
// Credential headers reach the handler verbatim, under the reserved `mqb.src.` namespace that
// every publisher strips on the way out. See `SENSITIVE_HEADER_METADATA_PREFIX`.

fn basic_credentials(user_pass: &str) -> String {
    format!("Basic {}", general_purpose::STANDARD.encode(user_pass))
}

fn test_http_client()
-> hyper_util::client::legacy::Client<HttpConnector, http_body_util::Full<Bytes>> {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(connector)
}

/// Sends one request carrying `headers` to a bare consumer and returns the metadata the
/// handler ends up seeing.
async fn handler_metadata_for_request_headers(headers: &[(&str, &str)]) -> HashMap<String, String> {
    handler_message_for_request(HttpConfig::default(), headers, Bytes::from_static(b"body"))
        .await
        .metadata
        .into()
}

/// Sends one request to a consumer built from `base` and returns the message the handler sees.
async fn handler_message_for_request(
    base: HttpConfig,
    headers: &[(&str, &str)],
    body: Bytes,
) -> CanonicalMessage {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{port}");
    let config = HttpConfig {
        url: addr.clone(),
        ..base
    };
    let mut consumer = HttpConsumer::new(&config).await.unwrap();

    let receive_task = tokio::spawn(async move {
        let received = consumer
            .receive()
            .await
            .expect("request never reached the handler");
        let _ = (received.commit)(crate::traits::MessageDisposition::Ack).await;
        received.message
    });

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let mut request = Request::builder()
        .method(hyper::Method::POST)
        .uri(format!("http://{addr}/"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = test_http_client()
        .request(
            request
                .body(http_body_util::Full::<Bytes>::new(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    receive_task.await.unwrap()
}

#[test]
fn test_sensitive_header_prefix_is_reserved_source_metadata() {
    // The design rests on this: publishers drop `mqb.src.*` when serializing metadata, so the
    // credential reaches the handler but never a sink or a response header.
    assert!(
        SENSITIVE_HEADER_METADATA_PREFIX
            .starts_with(crate::canonical_message::SOURCE_METADATA_PREFIX)
    );
    assert!(crate::canonical_message::is_source_metadata_key(&format!(
        "{SENSITIVE_HEADER_METADATA_PREFIX}authorization"
    )));
}

#[tokio::test]
async fn test_sensitive_request_headers_reach_handler_verbatim() {
    let metadata = handler_metadata_for_request_headers(&[
        ("authorization", "Basic dXNlcjpwYXNzd29yZA=="),
        ("cookie", "session=abc123"),
        ("x-api-key", "super-secret-key"),
        ("x-trace-id", "trace-42"),
    ])
    .await;

    // The handler gets what the client actually sent, so "is the client authenticating, and
    // with what" is answerable while debugging.
    assert_eq!(
        metadata
            .get("mqb.src.http_authorization")
            .map(String::as_str),
        Some("Basic dXNlcjpwYXNzd29yZA==")
    );
    assert_eq!(
        metadata.get("mqb.src.http_cookie").map(String::as_str),
        Some("session=abc123")
    );
    assert_eq!(
        metadata.get("mqb.src.http_x-api-key").map(String::as_str),
        Some("super-secret-key")
    );

    // The plain names stay absent, so nothing reading `metadata["authorization"]` today
    // suddenly starts seeing a credential, and no publisher can forward one.
    assert!(!metadata.contains_key("authorization"));
    assert!(!metadata.contains_key("cookie"));
    assert!(!metadata.contains_key("x-api-key"));

    // Ordinary headers are untouched.
    assert_eq!(
        metadata.get("x-trace-id").map(String::as_str),
        Some("trace-42")
    );

    // Every key holding a credential is reserved, hence dropped by each publisher.
    for (key, value) in &metadata {
        if value.contains("dXNlcjpwYXNzd29yZA==")
            || value.contains("abc123")
            || value.contains("super-secret-key")
        {
            assert!(
                crate::canonical_message::is_source_metadata_key(key),
                "credential sits in forwardable metadata key {key:?}"
            );
        }
    }
}

#[tokio::test]
async fn test_message_id_header_reads_decimal_before_unprefixed_hex() {
    for (header, expected) in [("42", 42), ("0x2a", 42), ("ff", 255)] {
        let message = handler_message_for_request(
            HttpConfig::default(),
            &[("message-id", header)],
            Bytes::new(),
        )
        .await;
        assert_eq!(message.message_id, expected, "message-id: {header}");
    }
}

#[tokio::test]
async fn test_forward_headers_keeps_only_listed_headers() {
    let config = HttpConfig::default()
        .with_forward_headers(vec!["X-Trace-Id".into(), "authorization".into()]);
    let metadata = handler_message_for_request(
        config,
        &[
            ("x-trace-id", "trace-42"),
            ("x-other", "dropped"),
            ("authorization", "Basic dXNlcjpwYXNzd29yZA=="),
            ("cookie", "session=abc123"),
        ],
        Bytes::from_static(b"body"),
    )
    .await
    .metadata;

    assert_eq!(metadata.get("x-trace-id"), Some("trace-42"));
    assert_eq!(
        metadata.get("mqb.src.http_authorization"),
        Some("Basic dXNlcjpwYXNzd29yZA==")
    );
    assert!(!metadata.contains_key("x-other"));
    assert!(!metadata.contains_key("mqb.src.http_cookie"));
    assert!(!metadata.contains_key("content-length"));
    assert_eq!(metadata.get(HTTP_METHOD), Some("POST"));
    assert_eq!(metadata.get(HTTP_PATH), Some("/"));
}

#[tokio::test]
async fn test_forward_headers_still_decompresses_an_unlisted_content_encoding() {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(b"hello").unwrap();
    let gzipped = Bytes::from(encoder.finish().unwrap());

    let config = HttpConfig::default().with_forward_headers(vec!["x-trace-id".into()]);
    let message =
        handler_message_for_request(config, &[("content-encoding", "gzip")], gzipped).await;

    assert_eq!(message.payload.as_ref(), b"hello");
    assert!(!message.has_metadata("content-encoding"));
}

#[tokio::test]
async fn test_forward_headers_rejects_an_invalid_name() {
    let config = HttpConfig::new(format!("127.0.0.1:{}", get_free_port()))
        .with_forward_headers(vec!["bad header".into()]);
    let error = HttpConsumer::new(&config)
        .await
        .err()
        .expect("invalid name accepted");
    assert!(error.to_string().contains("forward_headers"), "{error}");
}

#[tokio::test]
async fn test_spoofed_source_metadata_request_headers_are_dropped() {
    // A client must not be able to forge the reserved namespace and have the handler show
    // its value as if it were the real request header.
    let metadata = handler_metadata_for_request_headers(&[
        ("mqb.src.http_authorization", "Basic injected"),
        ("mqb.src.kafka_offset", "999"),
        ("x-trace-id", "trace-42"),
    ])
    .await;

    assert!(
        !metadata.keys().any(|key| key.starts_with("mqb.src.")),
        "spoofed source metadata survived: {metadata:?}"
    );
    assert_eq!(
        metadata.get("x-trace-id").map(String::as_str),
        Some("trace-42")
    );
}

#[tokio::test]
async fn test_sensitive_header_metadata_is_not_echoed_on_the_reply() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{port}");

    // The routed path applies no request-echo suppression (see
    // `test_http_route_inline_response_can_be_disabled`), so it is where a reserved-prefix key
    // would surface as a response header if it were forwardable.
    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/echo".to_string()),
        inline_response_fast_path: Some(false),
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::Response(
        crate::models::ResponseConfig::default(),
    ));
    let handle = crate::Route::new(input, output)
        .run("test_http_sensitive_header_reply")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let response = test_http_client()
        .request(
            Request::builder()
                .method(hyper::Method::POST)
                .uri(format!("http://{addr}/echo"))
                .header("authorization", "Basic dXNlcjpwYXNzd29yZA==")
                .header("cookie", "session=abc123")
                .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
                    b"echo me",
                )))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let headers: String = response
        .headers()
        .iter()
        .map(|(name, value)| format!("{name}: {}\n", value.to_str().unwrap_or("")))
        .collect();
    assert!(
        !headers.contains("mqb.src."),
        "reserved metadata leaked as a response header: {headers}"
    );
    assert!(
        !headers.contains("dXNlcjpwYXNzd29yZA==") && !headers.contains("abc123"),
        "credential echoed on the reply: {headers}"
    );
    assert!(response.headers().get("authorization").is_none());
    assert!(response.headers().get("cookie").is_none());

    handle.stop().await;
    let _ = handle.join().await;
}

#[tokio::test]
async fn test_basic_auth_enforcement_is_unaffected_by_header_capture() {
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{port}");
    let config = HttpConfig {
        url: addr.clone(),
        basic_auth: Some(("user".to_string(), "password".to_string())),
        ..Default::default()
    };
    let mut consumer = HttpConsumer::new(&config).await.unwrap();

    let receive_task = tokio::spawn(async move {
        let received = consumer
            .receive()
            .await
            .expect("authorized request never reached the handler");
        let _ = (received.commit)(crate::traits::MessageDisposition::Ack).await;
        received.message
    });

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);
    let client = test_http_client();

    let build = |auth: Option<String>| {
        let mut request = Request::builder()
            .method(hyper::Method::POST)
            .uri(format!("http://{addr}/"));
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        request
            .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
                b"body",
            )))
            .unwrap()
    };

    // Enforcement reads the request headers directly, before metadata is built.
    let missing = client.request(build(None)).await.unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

    let wrong = client
        .request(build(Some(basic_credentials("user:wrong"))))
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    let accepted = client
        .request(build(Some(basic_credentials("user:password"))))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);

    let metadata = receive_task.await.unwrap().metadata;
    assert_eq!(
        metadata.get("mqb.src.http_authorization"),
        Some(basic_credentials("user:password").as_str())
    );
}

#[tokio::test]
async fn test_sensitive_header_metadata_is_not_written_to_a_sink() {
    // End-to-end proof of the forwarding half: the `json` file sink serialises the whole
    // metadata map, so if the reserved prefix were forwardable the credential would land on
    // disk verbatim. Covers the same `strip_source_metadata` contract every other sink uses.
    init_crypto();
    let port = get_free_port();
    let addr = format!("127.0.0.1:{port}");
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("sink.jsonl");

    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        path: Some("/ingest".to_string()),
        fire_and_forget: true,
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::File(crate::models::FileConfig {
        path: out_path.to_string_lossy().to_string(),
        format: crate::models::FileFormat::Json,
        ..Default::default()
    }));
    let handle = crate::Route::new(input, output)
        .run("test_http_sensitive_header_sink")
        .await
        .unwrap();

    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);

    let response = test_http_client()
        .request(
            Request::builder()
                .method(hyper::Method::POST)
                .uri(format!("http://{addr}/ingest"))
                .header("authorization", "Basic dXNlcjpwYXNzd29yZA==")
                .header("cookie", "session=abc123")
                .header("x-api-key", "super-secret-key")
                .header("x-trace-id", "trace-42")
                .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
                    b"{\"v\":1}",
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let mut written = String::new();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        written = std::fs::read_to_string(&out_path).unwrap_or_default();
        if written.contains("trace-42") {
            break;
        }
    }
    assert!(
        written.contains("trace-42"),
        "route never reached the file sink: {written:?}"
    );

    // The ordinary header survives the hop; every credential-bearing one is gone.
    assert!(
        !written.contains("mqb.src."),
        "reserved metadata written to sink: {written}"
    );
    for secret in [
        "dXNlcjpwYXNzd29yZA==",
        "abc123",
        "super-secret-key",
        "authorization",
        "cookie",
        "x-api-key",
    ] {
        assert!(
            !written.contains(secret),
            "{secret:?} leaked to the file sink: {written}"
        );
    }

    handle.stop().await;
    let _ = handle.join().await;
}

/// What an HTTP caller is told when `aggregate` on the input cannot fold its message.
#[cfg(feature = "aggregate")]
#[tokio::test]
async fn test_http_status_for_a_message_aggregate_cannot_fold() {
    use crate::middleware::aggregate::AggregateConsumer;
    init_crypto();

    for (on_error, expected) in [("drop", 202), ("fail", 500)] {
        let addr = format!("127.0.0.1:{}", get_free_port());
        let config = HttpConfig {
            url: addr.clone(),
            ..Default::default()
        };
        let consumer = HttpConsumer::new(&config).await.unwrap();
        let aggregate = serde_json::from_value(serde_json::json!({
            "on_error": on_error,
            "consistency": "single_writer",
            "key": "${payload:card}",
            "into": "stats",
            "fields": { "avg": "ema(amount, 0.5)" },
        }))
        .unwrap();
        let mut consumer = AggregateConsumer::new(Box::new(consumer), &aggregate, "test")
            .await
            .unwrap();
        let serve = tokio::spawn(async move {
            loop {
                let Ok(batch) = consumer.receive_batch(1).await else {
                    break;
                };
                let acks = vec![crate::traits::MessageDisposition::Ack; batch.messages.len()];
                let _ = (batch.commit)(acks).await;
            }
        });

        let client = reqwest::Client::new();
        let post = |body: &'static str| client.post(format!("http://{addr}")).body(body).send();
        let folded = post(r#"{"card":"a","amount":1}"#).await.unwrap();
        assert_eq!(folded.status().as_u16(), 202, "on_error: {on_error}");
        let unfolded = post(r#"{"card":"a"}"#).await.unwrap();
        assert_eq!(unfolded.status().as_u16(), expected, "on_error: {on_error}");
        serve.abort();
    }
}

/// A self-signed certificate for 127.0.0.1, written as `cert.pem` and `key.pem`.
fn self_signed_cert(dir: &std::path::Path) -> (String, String) {
    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    std::fs::write(&cert, generated.cert.pem()).unwrap();
    std::fs::write(&key, generated.signing_key.serialize_pem()).unwrap();
    (
        cert.to_string_lossy().into_owned(),
        key.to_string_lossy().into_owned(),
    )
}

async fn tls_round_trip(
    server_tls: TlsConfig,
    client_tls: TlsConfig,
    protocol: HttpServerProtocol,
) {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let mut consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        tls: server_tls,
        server_protocol: protocol,
        ..Default::default()
    })
    .await
    .expect("TLS consumer starts");
    let publisher = HttpPublisher::new(&HttpConfig {
        url: format!("https://{addr}"),
        tls: client_tls,
        ..Default::default()
    })
    .await
    .expect("TLS publisher starts");

    let receive_task = tokio::spawn(async move {
        let received = consumer.receive().await.expect("receives over TLS");
        let reply = CanonicalMessage::new(b"pong".to_vec(), None);
        let _ = (received.commit)(crate::traits::MessageDisposition::Reply(reply)).await;
        received.message
    });
    let sent = tokio::time::timeout(
        Duration::from_secs(10),
        publisher.send(CanonicalMessage::new(b"ping".to_vec(), None)),
    )
    .await
    .expect("TLS request completes")
    .expect("TLS request succeeds");
    let received = receive_task.await.unwrap();
    assert_eq!(received.payload, b"ping".to_vec());
    let Sent::Response(response) = sent else {
        panic!("expected a response");
    };
    assert_eq!(response.payload, b"pong".to_vec());
}

#[tokio::test]
async fn https_round_trip_with_a_trusted_ca_on_every_server_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = self_signed_cert(dir.path());
    for protocol in [
        HttpServerProtocol::Auto,
        HttpServerProtocol::Http1Only,
        HttpServerProtocol::Http2Only,
    ] {
        let server = TlsConfig {
            required: true,
            cert_file: Some(cert.clone()),
            key_file: Some(key.clone()),
            ..Default::default()
        };
        let client = TlsConfig {
            required: true,
            ca_file: Some(cert.clone()),
            ..Default::default()
        };
        tls_round_trip(server, client, protocol).await;
    }
}

#[tokio::test]
async fn https_round_trip_with_client_certificates() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = self_signed_cert(dir.path());
    let both = TlsConfig {
        required: true,
        ca_file: Some(cert.clone()),
        cert_file: Some(cert),
        key_file: Some(key),
        ..Default::default()
    };
    tls_round_trip(both.clone(), both, HttpServerProtocol::Auto).await;
}

#[tokio::test]
async fn an_https_server_with_a_ca_file_refuses_clients_without_a_known_certificate() {
    init_crypto();
    let dir = tempfile::tempdir().unwrap();
    let certificate = |name: &str| {
        let dir = dir.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        self_signed_cert(&dir)
    };
    let (server_cert, server_key) = certificate("server");
    let (client_cert, client_key) = certificate("client");
    let (stranger_cert, stranger_key) = certificate("stranger");
    let server = TlsConfig::new()
        .with_client_cert(&server_cert, server_key)
        .with_ca_file(&client_cert);
    let anonymous = TlsConfig::new().with_ca_file(&server_cert);

    let addr = format!("127.0.0.1:{}", get_free_port());
    let mut consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        tls: server.clone(),
        ..Default::default()
    })
    .await
    .unwrap();
    let stranger = anonymous
        .clone()
        .with_client_cert(stranger_cert, stranger_key);
    for (client, tls) in [("anonymous", anonymous.clone()), ("stranger", stranger)] {
        let publisher = HttpPublisher::new(&HttpConfig {
            url: format!("https://{addr}"),
            tls,
            ..Default::default()
        })
        .await
        .unwrap();
        let sent = tokio::time::timeout(
            Duration::from_secs(10),
            publisher.send(CanonicalMessage::new(b"ping".to_vec(), None)),
        )
        .await
        .expect("a refused client gets an answer");
        assert!(sent.is_err(), "{client} got through");
    }
    let received = tokio::time::timeout(Duration::from_millis(200), consumer.receive()).await;
    assert!(received.is_err(), "a refused client delivered a message");

    let known = anonymous.with_client_cert(client_cert, client_key);
    tls_round_trip(server, known, HttpServerProtocol::Auto).await;
}

#[tokio::test]
async fn https_accept_invalid_certs_skips_verification() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = self_signed_cert(dir.path());
    let server = TlsConfig {
        required: true,
        cert_file: Some(cert),
        key_file: Some(key),
        ..Default::default()
    };
    let client = TlsConfig {
        required: true,
        accept_invalid_certs: true,
        ..Default::default()
    };
    tls_round_trip(server, client, HttpServerProtocol::Auto).await;
}

#[tokio::test]
async fn https_refuses_an_untrusted_server_certificate() {
    init_crypto();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = self_signed_cert(dir.path());
    let addr = format!("127.0.0.1:{}", get_free_port());
    let _consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        tls: TlsConfig {
            required: true,
            cert_file: Some(cert),
            key_file: Some(key),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let publisher = HttpPublisher::new(&HttpConfig {
        url: format!("https://{addr}"),
        tls: TlsConfig {
            required: true,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let result = publisher
        .send(CanonicalMessage::new(b"ping".to_vec(), None))
        .await;
    assert!(result.is_err(), "an unknown issuer must not be accepted");
}

#[test]
fn tls_server_config_names_the_missing_or_unreadable_file() {
    init_crypto();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = self_signed_cert(dir.path());
    let error = |tls: TlsConfig| {
        format!(
            "{:#}",
            create_rustls_server_config(&tls, HttpServerProtocol::Auto).unwrap_err()
        )
    };
    assert!(error(TlsConfig::default()).contains("cert_file not provided"));
    let no_key = TlsConfig {
        cert_file: Some(cert.clone()),
        ..Default::default()
    };
    assert!(error(no_key).contains("key_file not provided"));
    let missing = TlsConfig {
        cert_file: Some("/nonexistent/cert.pem".into()),
        key_file: Some(key.clone()),
        ..Default::default()
    };
    assert!(error(missing).contains("/nonexistent/cert.pem"));
    // A certificate file holds no private key.
    let cert_as_key = TlsConfig {
        cert_file: Some(cert.clone()),
        key_file: Some(cert.clone()),
        ..Default::default()
    };
    assert!(error(cert_as_key).contains("No private key found"));
    let missing_ca = TlsConfig {
        cert_file: Some(cert),
        key_file: Some(key),
        ca_file: Some("/nonexistent/ca.pem".into()),
        ..Default::default()
    };
    assert!(error(missing_ca).contains("/nonexistent/ca.pem"));
}

type StreamFrames = Vec<Result<&'static [u8], &'static str>>;

/// Serves `frames` as one streamed response and returns what the publisher reported
/// plus every message the stream sink received, as `(payload, is_error_marker)`.
async fn stream_response_into_sink(
    content_type: &'static str,
    frames: StreamFrames,
) -> (Result<Sent, PublisherError>, Vec<(String, bool)>) {
    init_crypto();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(move |_req: Request<Incoming>| {
            let frames = frames.clone();
            async move {
                // Fed from a task so a failing frame arrives after the headers went out.
                let (tx, stream) = async_channel::unbounded();
                tokio::spawn(async move {
                    for frame in frames {
                        let frame = match frame {
                            Ok(data) => Ok(Frame::data(Bytes::from_static(data))),
                            Err(reason) => {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                Err(anyhow::anyhow!(reason))
                            }
                        };
                        let _ = tx.send(frame).await;
                    }
                });
                Ok::<_, anyhow::Error>(
                    Response::builder()
                        .header("content-type", content_type)
                        .body(streamed(stream))
                        .unwrap(),
                )
            }
        });
        let _ = AutoBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });

    let sink_endpoint =
        Endpoint::new_memory(&format!("http_stream_{}", fast_uuid_v7::gen_id_str()), 32);
    let mut sink = create_consumer_from_route("http_stream_sink", &sink_endpoint)
        .await
        .unwrap();
    let publisher_endpoint = Endpoint::new(EndpointType::Http(HttpConfig {
        url: format!("http://{addr}"),
        stream_response_to: Some(Box::new(sink_endpoint)),
        ..Default::default()
    }));
    let publisher = create_publisher_from_route("http_stream_publisher", &publisher_endpoint)
        .await
        .unwrap();
    let sent = publisher
        .send(CanonicalMessage::from_vec("go").with_metadata_kv("correlation_id", "c1"))
        .await;
    server_task.abort();

    let mut items = Vec::new();
    // A response that was collected instead of streamed leaves the sink empty.
    if matches!(sent, Ok(Sent::Response(_))) {
        return (sent, items);
    }
    if sent.is_err() {
        let leftover = tokio::time::timeout(Duration::from_millis(200), sink.receive()).await;
        assert!(leftover.is_err(), "a failed send left items in the sink");
        return (sent, items);
    }
    loop {
        let received = tokio::time::timeout(Duration::from_secs(5), sink.receive())
            .await
            .unwrap_or_else(|_| panic!("no end marker; sent {sent:?}, got {items:?}"))
            .unwrap();
        let metadata = &received.message.metadata;
        assert_eq!(
            metadata.get("http_stream_index"),
            Some(items.len().to_string().as_str())
        );
        let is_end = metadata.get("http_stream_end") == Some("true");
        let is_error = metadata.contains_key("http_stream_error");
        let payload = received.message.get_payload_str().to_string();
        (received.commit)(MessageDisposition::Ack).await.unwrap();
        if is_end {
            assert!(payload.is_empty());
            break;
        }
        items.push((payload, is_error));
    }
    (sent, items)
}

fn stream_payloads(items: &[(String, bool)]) -> Vec<&str> {
    items.iter().map(|(payload, _)| payload.as_str()).collect()
}

#[tokio::test]
async fn ndjson_response_is_split_on_lines_across_frame_boundaries() {
    let (sent, items) = stream_response_into_sink(
        "application/x-ndjson",
        vec![
            Ok(b"{\"n\":1}\r\n{\"n\""),
            Ok(b":2}\n\n   \n"),
            Ok(b"{\"n\":3}"),
        ],
    )
    .await;
    assert!(matches!(sent, Ok(Sent::Ack)));
    assert_eq!(
        stream_payloads(&items),
        ["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"]
    );
}

#[tokio::test]
async fn a_response_that_is_neither_sse_nor_ndjson_is_returned_not_streamed() {
    let (sent, items) = stream_response_into_sink(
        "application/octet-stream",
        vec![Ok(b"first"), Ok(b"second")],
    )
    .await;
    let Ok(Sent::Response(response)) = sent else {
        panic!("expected the collected body, got {sent:?}");
    };
    assert_eq!(response.get_payload_str(), "firstsecond");
    assert!(items.is_empty());
}

#[tokio::test]
async fn an_sse_event_without_its_blank_line_is_still_delivered_at_the_end() {
    let (sent, items) = stream_response_into_sink(
        "text/event-stream",
        vec![Ok(b"data: one\r\n\r\nda"), Ok(b"ta: two\n")],
    )
    .await;
    assert!(matches!(sent, Ok(Sent::Ack)));
    assert_eq!(stream_payloads(&items), ["one", "two"]);
}

#[tokio::test]
async fn a_response_that_breaks_midway_leaves_an_error_marker_and_is_not_retried() {
    let (sent, items) = stream_response_into_sink(
        "application/x-ndjson",
        vec![Ok(b"{\"n\":1}\n"), Err("upstream went away")],
    )
    .await;
    // Items already went out, so a retry would duplicate them: the marker reports it instead.
    assert!(matches!(sent, Ok(Sent::Ack)), "{sent:?}");
    assert_eq!(items[0], ("{\"n\":1}".to_string(), false));
    let (reason, is_error) = &items[1];
    assert!(is_error);
    assert!(
        reason.contains("Failed to read HTTP response stream"),
        "{reason}"
    );
    assert_eq!(items.len(), 2);
}

#[tokio::test]
async fn a_response_that_breaks_before_its_first_item_is_retryable_and_leaves_no_marker() {
    let (sent, items) =
        stream_response_into_sink("application/x-ndjson", vec![Err("upstream went away")]).await;
    // A marker here would close the stream for its reader before the retry refills it.
    assert!(
        matches!(sent, Err(PublisherError::Retryable(_))),
        "{sent:?}"
    );
    assert!(items.is_empty());
}

#[tokio::test]
async fn client_mistakes_get_a_4xx_and_never_reach_the_route() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let mut consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        path: Some("/orders".to_string()),
        method: Some("POST".to_string()),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(wait_for_server_ready(&addr, Duration::from_secs(5)).await);
    let client = test_http_client();
    let request = |method: hyper::Method, path: &str, encoding: Option<&str>| {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("http://{addr}{path}"));
        if let Some(encoding) = encoding {
            builder = builder.header("content-encoding", encoding);
        }
        builder
            .body(http_body_util::Full::<Bytes>::new(Bytes::from_static(
                b"not gzip",
            )))
            .unwrap()
    };

    let unknown = client
        .request(request(hyper::Method::POST, "/elsewhere", None))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    let wrong_method = client
        .request(request(hyper::Method::GET, "/orders", None))
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong_method.headers().get("allow").unwrap(), "POST");

    let corrupt = client
        .request(request(hyper::Method::POST, "/orders", Some("gzip")))
        .await
        .unwrap();
    assert_eq!(corrupt.status(), StatusCode::BAD_REQUEST);
    let body = corrupt.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("Failed to decompress request body"));

    let nothing = tokio::time::timeout(Duration::from_millis(100), consumer.receive()).await;
    assert!(nothing.is_err(), "a refused request reached the route");
}

#[tokio::test]
async fn a_publisher_that_requires_tls_refuses_an_http_url() {
    let config = HttpConfig {
        url: "http://app:hunter2@localhost:1/x".to_string(),
        tls: crate::models::TlsConfig {
            required: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let error = match HttpPublisher::new(&config).await {
        Ok(_) => panic!("tls.required with an http:// URL must not build"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("tls.required"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}

/// Sends `request` over a raw socket and returns what the server answers until it closes.
async fn raw_http_exchange(addr: &str, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut answer))
        .await
        .expect("the server should close the connection")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn a_request_head_that_never_completes_is_closed_after_the_timeout() {
    let addr = format!("127.0.0.1:{}", get_free_port());
    let _consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        header_read_timeout_ms: Some(200),
        ..Default::default()
    })
    .await
    .unwrap();

    let answer = raw_http_exchange(&addr, b"POST / HTTP/1.1\r\nHost: x\r\n").await;
    assert!(answer.is_empty() || answer.contains("408"), "{answer}");
}

#[tokio::test]
async fn a_request_body_over_max_body_bytes_gets_413() {
    let addr = format!("127.0.0.1:{}", get_free_port());
    let _consumer = HttpConsumer::new(&HttpConfig {
        url: addr.clone(),
        max_body_bytes: Some(8),
        ..Default::default()
    })
    .await
    .unwrap();

    let answer = raw_http_exchange(
        &addr,
        b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 9\r\n\r\n123456789",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
}

/// An upstream that answers with the `host` it was asked for, gzipped when the request allows it.
async fn serve_host_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(|req: Request<Incoming>| async move {
                    let header = |name: &str| {
                        req.headers()
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string()
                    };
                    let mut response = Response::builder();
                    let mut body = header("host").into_bytes();
                    if header("accept-encoding").contains("gzip") {
                        body = gzip_http(&body).unwrap();
                        response = response.header("content-encoding", "gzip");
                    }
                    Ok::<_, anyhow::Error>(response.body(full(body)).unwrap())
                });
                let _ = AutoBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    addr
}

async fn proxied(
    addr: SocketAddr,
    metadata: &[(&str, &str)],
) -> Result<CanonicalMessage, PublisherError> {
    init_crypto();
    let publisher = HttpPublisher::new(&HttpConfig {
        url: format!("http://{addr}/"),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut request = CanonicalMessage::from_vec("request");
    for (key, value) in metadata {
        request.set_metadata(key, value);
    }
    match publisher.send(request).await? {
        Sent::Response(response) => Ok(response),
        Sent::Ack => panic!("the upstream answered"),
    }
}

#[tokio::test]
async fn a_forwarded_request_is_addressed_to_the_upstream() {
    let addr = serve_host_echo().await;
    let response = proxied(addr, &[("host", "bridge.example:8080")])
        .await
        .unwrap();
    assert_eq!(response.get_payload_str(), addr.to_string());
}

#[tokio::test]
async fn a_decoded_upstream_response_is_not_labelled_as_encoded() {
    let addr = serve_host_echo().await;
    let response = proxied(addr, &[("accept-encoding", "gzip")]).await.unwrap();
    assert_eq!(response.get_payload_str(), addr.to_string());
    assert_eq!(response.get_metadata("content-encoding"), None);
}

#[tokio::test]
async fn an_upstream_response_keeps_each_cookie_and_its_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(|_req: Request<Incoming>| async {
            let response = Response::builder()
                .status(StatusCode::CREATED)
                .header("set-cookie", "a=1; Path=/")
                .header("x-kept", "yes")
                .header("set-cookie", "b=2")
                .header("content-encoding", "gzip");
            Ok::<_, anyhow::Error>(response.body(full(gzip_http(b"made").unwrap())).unwrap())
        });
        let _ = AutoBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });

    let response = proxied(addr, &[]).await.unwrap();
    assert_eq!(response.get_payload_str(), "made");
    let metadata = |key: &str| response.get_metadata(key);
    assert_eq!(metadata("set-cookie"), Some("a=1; Path=/\nb=2"));
    assert_eq!(metadata("x-kept"), Some("yes"));
    assert_eq!(metadata(HTTP_STATUS_CODE), Some("201"));
    assert_eq!(metadata("content-encoding"), None);
}

#[tokio::test]
async fn metadata_that_is_no_header_does_not_fail_the_request() {
    let addr = serve_host_echo().await;
    let response = proxied(addr, &[("note", "two\nlines"), ("not a header", "x")]).await;
    assert_eq!(response.unwrap().get_payload_str(), addr.to_string());
}

#[test]
fn reply_metadata_that_is_no_header_does_not_fail_the_response() {
    let mut reply = CanonicalMessage::from_vec("reply");
    for (key, value) in [
        ("note", "two\nlines"),
        ("not a header", "x"),
        ("x-kept", "yes"),
    ] {
        reply.set_metadata(key, value);
    }
    let response = make_response(
        crate::traits::MessageDisposition::Reply(reply),
        Compression::None,
        1024,
        &HashMap::new(),
        true,
        None,
    )
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-kept").unwrap(), "yes");
}

#[test]
fn reply_status_code_sets_the_status_and_is_no_header() {
    let mut reply = CanonicalMessage::from_vec("reply");
    reply.set_metadata(HTTP_STATUS_CODE, "418");
    let response = make_response(
        crate::traits::MessageDisposition::Reply(reply),
        Compression::None,
        1024,
        &HashMap::new(),
        true,
        None,
    )
    .unwrap();
    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    assert!(response.headers().get(HTTP_STATUS_CODE).is_none());
}

/// A sink that takes two messages and refuses every later one that is no end marker.
#[derive(Default)]
struct RefusingSink {
    taken: std::sync::Mutex<Vec<CanonicalMessage>>,
}

#[async_trait::async_trait]
impl MessagePublisher for RefusingSink {
    async fn send(&self, message: CanonicalMessage) -> Result<Sent, PublisherError> {
        let mut taken = self.taken.lock().unwrap();
        let is_end = message.get_metadata("http_stream_end") == Some("true");
        if taken.len() >= 2 && !is_end {
            return Err(PublisherError::Retryable(anyhow::anyhow!("sink is full")));
        }
        taken.push(message);
        Ok(Sent::Ack)
    }

    async fn send_batch(
        &self,
        _messages: Vec<CanonicalMessage>,
    ) -> Result<crate::traits::SentBatch, PublisherError> {
        unreachable!("a response stream is published one record at a time")
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_response_stream_that_fails_half_way_is_not_sent_again() {
    init_crypto();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let service = hyper::service::service_fn(|_req: Request<Incoming>| async {
            let response = Response::builder().header("content-type", "application/x-ndjson");
            Ok::<_, anyhow::Error>(response.body(full("1\n2\n3\n4\n")).unwrap())
        });
        let _ = AutoBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });

    let sink = Arc::new(RefusingSink::default());
    let config = HttpConfig {
        url: format!("http://{addr}/"),
        ..Default::default()
    };
    let publisher = HttpPublisher::new_with_stream_response_sink(&config, Some(sink.clone()))
        .await
        .unwrap();

    // A retryable error here would send the request again and publish records 1 and 2 twice.
    let sent = publisher.send(CanonicalMessage::from_vec("request")).await;
    assert!(matches!(sent, Ok(Sent::Ack)), "{sent:?}");
    let taken = sink.taken.lock().unwrap();
    let payloads: Vec<&[u8]> = taken.iter().map(|m| m.payload.as_ref()).collect();
    assert_eq!(payloads, [b"1".as_slice(), b"2", b""]);
}

/// Reads one request with a `Content-Length` body from `stream`.
async fn read_raw_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |value| value.trim().parse().unwrap_or(0));
            if request.len() >= end + 4 + length {
                return Ok(());
            }
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        request.extend_from_slice(&chunk[..n]);
    }
}

/// Answers on keep-alive connections, closing each one after `per_connection` requests; returns
/// the address and the number of connections accepted.
async fn counting_http_server(per_connection: usize) -> (SocketAddr, Arc<AtomicU64>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                for _ in 0..per_connection {
                    if read_raw_request(&mut stream).await.is_err() {
                        return;
                    }
                    let response = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    if stream.write_all(response).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, accepted)
}

#[tokio::test]
async fn http1_connections_are_reused() {
    init_crypto();
    let (addr, accepted) = counting_http_server(usize::MAX).await;
    let config = HttpConfig {
        url: format!("http://{addr}/"),
        ..Default::default()
    };
    let publisher = HttpPublisher::new(&config).await.unwrap();
    for _ in 0..3 {
        let sent = publisher.send(CanonicalMessage::from_vec("request")).await;
        assert!(sent.is_ok(), "{sent:?}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

/// The server closes without `Connection: close`, so the client learns of it only on reuse.
#[tokio::test]
async fn a_pooled_connection_the_server_closed_is_replaced() {
    init_crypto();
    let (addr, accepted) = counting_http_server(1).await;
    let config = HttpConfig {
        url: format!("http://{addr}/"),
        ..Default::default()
    };
    let publisher = HttpPublisher::new(&config).await.unwrap();
    for _ in 0..3 {
        let sent = publisher.send(CanonicalMessage::from_vec("request")).await;
        assert!(sent.is_ok(), "{sent:?}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_secret_header_name_is_decoded_after_the_env_round_trip() {
    // `Authorization` as `extract_secrets` encodes it.
    let encoded = "417574686F72697A6174696F6E";
    let headers = [
        (encoded, "new"),
        ("Authorization", "old"),
        ("authorization", "old"),
        ("X-Trace", "t"),
    ];
    let config = HttpConfig {
        url: "127.0.0.1:0".to_string(),
        custom_headers: headers
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into(),
        ..Default::default()
    };
    let (_rx, state, _) = setup_http_state_and_channel(&config, None, Vec::new()).unwrap();
    assert_eq!(state.custom_headers.len(), 2);
    assert_eq!(state.custom_headers["Authorization"], "new");
    assert_eq!(state.custom_headers["X-Trace"], "t");
}

/// What callers see when the output fails: an error status for every failed message, and a
/// listener that stays open. Only failures without any success in between reconnect the route.
#[tokio::test]
async fn failed_sends_answer_500_and_keep_the_listener_open() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        ..Default::default()
    }));
    let output = Endpoint::new(EndpointType::Null);
    let mut route =
        crate::Route::new(input, output).with_handler(|msg: CanonicalMessage| async move {
            match msg.get_payload_str().as_ref() {
                "refused" => Err(crate::HandlerError::NonRetryable(anyhow::anyhow!(
                    "refused"
                ))),
                "busy" => Err(crate::HandlerError::Retryable(anyhow::anyhow!("busy"))),
                _ => Ok(crate::Handled::Ack),
            }
        });
    // Longer than the test: a reconnect would leave the port closed.
    route.options.reconnect_interval_ms = 60_000;
    let handle = route.run("http_failed_sends").await.unwrap();

    let client = reqwest::Client::new();
    let post = |body: &'static str| client.post(format!("http://{addr}")).body(body).send();
    let cases = [("refused", 500), ("ok", 202), ("busy", 500), ("ok", 202)];
    for round in 0..6 {
        for (body, expected) in cases {
            let status = post(body).await.unwrap().status().as_u16();
            assert_eq!(status, expected, "{body} in round {round}");
        }
    }

    // In one batch, each caller gets the answer to its own message.
    let mixed = (0..60).map(|i| cases[i % 2]).map(|(body, expected)| {
        let sent = post(body);
        async move { assert_eq!(sent.await.unwrap().status().as_u16(), expected, "{body}") }
    });
    futures::future::join_all(mixed).await;

    // A short outage under load stays below the time limit.
    for _ in 0..30 {
        assert_eq!(post("busy").await.unwrap().status().as_u16(), 500);
    }
    assert_eq!(post("ok").await.unwrap().status().as_u16(), 202);
    handle.stop().await;
}

/// A request the output refuses is answered 500 and nacked, so the route counts no drop, alone
/// in a batch or next to a retryable failure.
#[tokio::test]
async fn refused_requests_are_not_counted_as_dropped() {
    init_crypto();
    let (addr, handle) = start_fault_route(AnsweredBy::ReadLoop, "").await;
    let client = reqwest::Client::new();
    for _ in 0..3 {
        assert_eq!(post(&client, &addr, "refused").await, 500);
    }
    let mixed = (0..40).map(|i| {
        let (body, expected) = [("refused", 500), ("busy", 500), ("ok", 200)][i % 3];
        let (client, addr) = (client.clone(), addr.clone());
        async move { assert_eq!(post(&client, &addr, body).await, expected, "{body}") }
    });
    futures::future::join_all(mixed).await;
    assert_eq!(handle.dropped().total, 0);
    handle.stop().await;
}

/// Fails or answers as the request body says; a number is the status of the reply.
async fn fault_handler(msg: CanonicalMessage) -> Result<crate::Handled, crate::HandlerError> {
    let body = msg.get_payload_str().into_owned();
    match body.as_str() {
        "refused" => Err(crate::HandlerError::NonRetryable(anyhow::anyhow!(
            "refused"
        ))),
        "busy" => Err(crate::HandlerError::Retryable(anyhow::anyhow!("busy"))),
        "lost" => Err(crate::HandlerError::Connection(anyhow::anyhow!("lost"))),
        "ok" => Ok(crate::Handled::Publish(msg)),
        status => Ok(crate::Handled::Publish(
            CanonicalMessage::from("reply").with_metadata_kv(HTTP_STATUS_CODE, status),
        )),
    }
}

/// How a request gets from the listener to what answers it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AnsweredBy {
    /// The handler, from the connection's task.
    Inline,
    /// The handler, behind the route's read loop.
    ReadLoop,
    /// Another HTTP server that runs the handler.
    Upstream,
}

async fn start_fault_route(
    answered_by: AnsweredBy,
    upstream: &str,
) -> (String, crate::route::RouteHandle) {
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = Endpoint::new(EndpointType::Http(HttpConfig {
        url: addr.clone(),
        inline_response_fast_path: Some(answered_by == AnsweredBy::Inline),
        ..Default::default()
    }));
    let mut route = match answered_by {
        AnsweredBy::Upstream => crate::Route::new(
            input,
            Endpoint::new(EndpointType::Http(HttpConfig {
                url: format!("http://{upstream}"),
                ..Default::default()
            })),
        ),
        _ => crate::Route::new(input, Endpoint::new_response()).with_handler(fault_handler),
    };
    // Longer than any test: a route that reconnects stays away.
    route.options.reconnect_interval_ms = 60_000;
    let handle = route.run(&format!("http_fault_{addr}")).await.unwrap();
    (addr, handle)
}

async fn post(client: &reqwest::Client, addr: &str, body: &'static str) -> u16 {
    let sent = client.post(format!("http://{addr}")).body(body).send();
    sent.await.unwrap().status().as_u16()
}

/// Sends nothing but `body` for longer than a route tolerates failures, then checks that the
/// route never went away. `between` is sent after each one, if set.
async fn assert_stays_up(cases: &[(AnsweredBy, &'static str, u16, Option<&'static str>)]) {
    init_crypto();
    let (upstream, upstream_handle) = start_fault_route(AnsweredBy::Inline, "").await;
    let runs = cases.iter().map(|&(answered_by, body, expected, between)| {
        let upstream = upstream.clone();
        async move {
            let case = format!("{answered_by:?} {body}, then {between:?}");
            let (addr, handle) = start_fault_route(answered_by, &upstream).await;
            let client = reqwest::Client::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(6) {
                assert_eq!(post(&client, &addr, body).await, expected, "{case}");
                if let Some(between) = between {
                    assert_eq!(post(&client, &addr, between).await, 200, "{case}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(handle.status().healthy, "{case}: {:?}", handle.status());
            assert_eq!(post(&client, &addr, "ok").await, 200, "{case}");
            handle.stop().await;
        }
    });
    futures::future::join_all(runs).await;
    upstream_handle.stop().await;
}

/// What a client can cause by itself must not take the route away from the others.
#[tokio::test]
async fn error_answers_do_not_restart_the_route() {
    use AnsweredBy::*;
    assert_stays_up(&[
        (Inline, "400", 400, None),
        (Inline, "500", 500, None),
        (Inline, "refused", 500, None),
        (Inline, "busy", 500, None),
        (Inline, "lost", 500, None),
        (ReadLoop, "400", 400, None),
        (ReadLoop, "500", 500, None),
        (ReadLoop, "refused", 500, None),
        (Upstream, "400", 500, None),
        // One success in between is enough, however many requests fail.
        (ReadLoop, "busy", 500, Some("ok")),
        (Upstream, "500", 500, Some("ok")),
    ])
    .await;
}

/// A client sees a fixed text for a failure, never the handler's error or the upstream's body.
#[tokio::test]
async fn error_answers_do_not_show_the_cause() {
    use AnsweredBy::*;
    init_crypto();
    let (upstream, upstream_handle) = start_fault_route(Inline, "").await;
    let client = reqwest::Client::new();
    for answered_by in [Inline, ReadLoop, Upstream] {
        let (addr, handle) = start_fault_route(answered_by, &upstream).await;
        for body in ["refused", "busy", "lost", "500"] {
            // Below the upstream, "500" is the handler's own answer, not a failure.
            if body == "500" && answered_by != Upstream {
                continue;
            }
            let response = client
                .post(format!("http://{addr}"))
                .body(body)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let text = response.text().await.unwrap();
            let case = format!("{answered_by:?} {body}: {status} {text:?}");
            assert!(status >= 500, "{case}");
            assert!(!text.contains(body) && !text.contains("reply"), "{case}");
        }
        handle.stop().await;
    }
    upstream_handle.stop().await;
}

#[tokio::test]
async fn retryable_failures_do_not_restart_the_route() {
    use AnsweredBy::*;
    assert_stays_up(&[
        (ReadLoop, "busy", 500, None),
        (ReadLoop, "lost", 500, Some("ok")),
        (Upstream, "429", 500, None),
        (Upstream, "500", 500, None),
        (Upstream, "503", 500, None),
    ])
    .await;
}

/// 404 would tell a client not to try again, but the route may be back soon.
#[tokio::test]
async fn an_open_connection_gets_503_once_the_last_route_is_gone() {
    init_crypto();
    let (addr, handle) = start_fault_route(AnsweredBy::ReadLoop, "").await;
    let client = reqwest::Client::new();
    assert_eq!(post(&client, &addr, "ok").await, 200);
    handle.stop().await;
    handle.join().await.unwrap();
    assert_eq!(post(&client, &addr, "ok").await, 503);
}

/// A new output doesn't need a new listener: clients get 500 meanwhile, never a closed port.
#[tokio::test]
async fn a_lost_output_is_replaced_behind_the_open_listener() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = EndpointType::Http(HttpConfig::new(addr.clone()));
    let (output, handle) = LostOnce::start_route("http_lost_once", input, 200).await;
    let mut refused = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            // A client of its own, so that each request needs the port to be open.
            match post(&reqwest::Client::new(), &addr, "x").await {
                500 => refused += 1,
                status => break assert_eq!(status, 202),
            }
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
        "only {refused} requests while the output was away"
    );
    assert_eq!(output.connects(), 3);

    handle.stop().await;
}

/// Stopped while the output is away, the route still closes its port.
#[tokio::test]
async fn a_route_stopped_without_an_output_closes_its_port() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = EndpointType::Http(HttpConfig::new(addr.clone()));
    let (_, handle) = LostOnce::start_route("http_lost_stop", input, 60_000).await;
    let client = reqwest::Client::new();
    for _ in 0..3 {
        assert_eq!(post(&client, &addr, "x").await, 500);
    }
    handle.stop().await;
    tokio::time::timeout(Duration::from_secs(5), handle.join())
        .await
        .expect("the stop must not wait for the output")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(tokio::net::TcpStream::connect(&addr).await.is_err());
}

/// Requests of different clients share a batch in the read loop, but not their failures.
#[tokio::test]
async fn a_retryable_failure_fails_only_its_own_caller() {
    init_crypto();
    let addr = format!("127.0.0.1:{}", get_free_port());
    let input = Endpoint::new(EndpointType::Http(HttpConfig::new(addr.clone())));
    let route = crate::Route::new(input, Endpoint::new(EndpointType::Null)).with_handler(
        |msg: CanonicalMessage| async move {
            // Long enough for the other requests to queue up behind the first one.
            tokio::time::sleep(Duration::from_millis(5)).await;
            fault_handler(msg).await
        },
    );
    let handle = route.run("http_shared_batch").await.unwrap();
    let client = reqwest::Client::new();
    let sent = (0..60).map(|i| {
        let (body, expected) = [("busy", 500), ("ok", 202)][usize::from(i % 10 != 0)];
        let status = post(&client, &addr, body);
        async move { (body, status.await, expected) }
    });
    let wrong: Vec<_> = (futures::future::join_all(sent).await.into_iter())
        .filter(|(_, status, expected)| status != expected)
        .collect();
    assert!(wrong.is_empty(), "{} of 60: {wrong:?}", wrong.len());
    handle.stop().await;
}

/// What an output or one of its middlewares does with a message reaches the caller: a failure
/// is a 500, a `dlq` that takes it is a delivery, and a message an input middleware drops is
/// acknowledged. The same on the inline path, behind the read loop and in batches.
#[cfg(feature = "filter")]
#[tokio::test]
async fn output_failures_reach_the_caller_on_every_path() {
    init_crypto();
    let fault = |mode: &str| serde_json::json!({ "random_panic": { "mode": mode } });
    let dlq = serde_json::json!({ "dlq": { "endpoint": { "null": null } } });
    let keep = serde_json::json!({ "filter": "keep" });
    let cases = [
        ("refused", vec![], vec![fault("json_format_error")], 500),
        ("retryable", vec![], vec![fault("timeout")], 500),
        ("disconnected", vec![], vec![fault("disconnect")], 500),
        ("panicked", vec![], vec![fault("panic")], 500),
        (
            "refused into a dlq",
            vec![],
            vec![fault("json_format_error"), dlq],
            202,
        ),
        ("dropped by the input", vec![keep], vec![], 202),
    ];
    let paths = [
        ("inline", None, None),
        ("read loop", Some(4), None),
        ("batched", Some(2), Some(8)),
    ];
    let mut wrong = Vec::new();
    for (case, input_middlewares, output_middlewares, expected) in &cases {
        for (path, concurrency, batch_size) in paths {
            let addr = format!("127.0.0.1:{}", get_free_port());
            let input: Endpoint = serde_json::from_value(serde_json::json!({
                "http": { "url": addr, "inline_response_fast_path": concurrency.is_none() },
                "middlewares": input_middlewares,
            }))
            .unwrap();
            let output: Endpoint = serde_json::from_value(serde_json::json!({
                "null": null, "middlewares": output_middlewares,
            }))
            .unwrap();
            let mut route = crate::Route::new(input, output);
            route.options.allow_fault_injection = true;
            route.options.reconnect_interval_ms = 60_000;
            if let Some(concurrency) = concurrency {
                route.options.concurrency = concurrency;
            }
            if let Some(batch_size) = batch_size {
                route.options.batch_size = batch_size;
            }
            let handle = route.run(&format!("http_matrix_{addr}")).await.unwrap();
            let client = reqwest::Client::new();
            let sends = (0..12).map(|_| async {
                let sent = client
                    .post(format!("http://{addr}"))
                    .body(r#"{"keep":false}"#);
                sent.send().await.map(|r| r.status().as_u16()).unwrap_or(0)
            });
            let statuses = futures::future::join_all(sends).await;
            let after = post(&client, &addr, r#"{"keep":false}"#).await;
            if statuses.iter().any(|status| status != expected) || after != *expected {
                wrong.push(format!("{case} on the {path}: {statuses:?} then {after}"));
            }
            handle.stop().await;
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
