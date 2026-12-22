//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use crate::CanonicalMessage;
use crate::canonical_message::parse_message_id;
use crate::models::{TlsConfig, WebSocketConfig};
use crate::support::io_runtimes::{IoRuntimes, UserCode};
use crate::support::redact::url_password;
use crate::traits::{
    BoxFuture, CommitFunc, ConsumerError, Handled, Handler, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, SentBatch,
};
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use std::any::Any;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_rustls::TlsAcceptor;
use tokio_websockets::{ClientBuilder, Connector, Message, ServerBuilder, WebSocketStream};
use tracing::{debug, trace, warn};

pub(crate) mod direct_route;
mod reply_buffer;
use reply_buffer::ReplyBuffer;

type WebSocketSourceMessage = (CanonicalMessage, CommitFunc);
type WebSocketResponseTx = tokio::sync::mpsc::Sender<Message>;
type ServerWebSocketStream = WebSocketStream<ReplyBuffer<ServerStream>>;
type ClientWebSocketStream = WebSocketStream<tokio_websockets::MaybeTlsStream<TcpStream>>;

const DEFAULT_WEBSOCKET_LISTEN_BACKLOG: u32 = 4096;
/// How long a client may take to send its upgrade request.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Largest upgrade request head a listener with `basic_auth` reads.
const MAX_REQUEST_HEAD: usize = 16 * 1024;
/// How long a listener waits on a client that does not take a reply before it drops it.
#[cfg(not(test))]
const REPLY_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(test)]
const REPLY_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);
/// Refusals over `max_connections` that are answered with a 503 at once.
const MAX_REFUSALS: usize = 64;
const UNAUTHORIZED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Basic realm=\"mq-bridge\"\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
const OVER_LIMIT: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
const WEBSOCKET_REUSEPORT_ENV: &str = "MQ_BRIDGE_WEBSOCKET_REUSEPORT";
const WEBSOCKET_ACCEPT_WORKERS_ENV: &str = "MQ_BRIDGE_WEBSOCKET_ACCEPT_WORKERS";

fn bind_websocket_listener(addr: SocketAddr, backlog: Option<u32>) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.bind(addr)?;
    socket.listen(backlog.unwrap_or(DEFAULT_WEBSOCKET_LISTEN_BACKLOG))
}

fn websocket_reuseport_enabled() -> bool {
    match std::env::var(WEBSOCKET_REUSEPORT_ENV) {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => cfg!(unix),
    }
}

fn websocket_accept_workers() -> usize {
    std::env::var(WEBSOCKET_ACCEPT_WORKERS_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|workers| *workers > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(1)
        })
}

fn bind_reuseport_websocket_listener(
    addr: SocketAddr,
    backlog: Option<u32>,
) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    socket.set_reuseport(true)?;
    socket.bind(addr)?;
    socket.listen(backlog.unwrap_or(DEFAULT_WEBSOCKET_LISTEN_BACKLOG))
}

fn bind_websocket_listeners(
    addr: SocketAddr,
    backlog: Option<u32>,
) -> std::io::Result<(Vec<TcpListener>, SocketAddr)> {
    let bind_shared = || {
        let listener = bind_websocket_listener(addr, backlog)?;
        let bound_addr = listener.local_addr()?;
        Ok((vec![listener], bound_addr))
    };

    let workers = websocket_accept_workers();
    if workers <= 1 || !websocket_reuseport_enabled() {
        return bind_shared();
    }

    let first = match bind_reuseport_websocket_listener(addr, backlog) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(
                error = %error,
                "SO_REUSEPORT bind failed for WebSocket listener; using one shared listener"
            );
            return bind_shared();
        }
    };
    let bound_addr = first.local_addr()?;
    let mut listeners = Vec::with_capacity(workers);
    listeners.push(first);

    for _ in 1..workers {
        match bind_reuseport_websocket_listener(bound_addr, backlog) {
            Ok(listener) => listeners.push(listener),
            Err(error) => {
                warn!(
                    error = %error,
                    listeners = listeners.len(),
                    workers,
                    "SO_REUSEPORT sibling bind failed for WebSocket listener"
                );
                break;
            }
        }
    }

    tracing::info!(
        listeners = listeners.len(),
        workers,
        "WebSocket server using SO_REUSEPORT listener sharding"
    );
    Ok((listeners, bound_addr))
}

/// An accepted connection, in the clear or behind TLS.
enum ServerStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    /// A stream whose request head was read for `basic_auth` and is handed out again.
    Replayed {
        head: std::io::Cursor<Vec<u8>>,
        inner: Box<ServerStream>,
    },
}

impl AsyncRead for ServerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Replayed { head, inner } => {
                let position = head.position() as usize;
                let rest = &head.get_ref()[position..];
                if rest.is_empty() {
                    return Pin::new(inner.as_mut()).poll_read(cx, buf);
                }
                let len = rest.len().min(buf.remaining());
                buf.put_slice(&rest[..len]);
                head.set_position((position + len) as u64);
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl AsyncWrite for ServerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Replayed { inner, .. } => Pin::new(inner.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
            Self::Replayed { inner, .. } => Pin::new(inner.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Replayed { inner, .. } => Pin::new(inner.as_mut()).poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Self::Tls(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Self::Replayed { inner, .. } => Pin::new(inner.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.is_write_vectored(),
            Self::Tls(stream) => stream.is_write_vectored(),
            Self::Replayed { inner, .. } => inner.is_write_vectored(),
        }
    }
}

/// What a listener checks before it upgrades a connection.
#[derive(Clone, Default)]
struct Admission {
    /// The `Authorization` value a client has to send.
    authorization: Option<Arc<str>>,
    connections: Option<Arc<Semaphore>>,
    /// Bounds the refusals that are answered at once.
    refusals: Option<Arc<Semaphore>>,
}

impl Admission {
    fn new(config: &WebSocketConfig) -> Self {
        Self {
            authorization: authorization_value(config).map(Arc::from),
            connections: config
                .max_connections
                .map(|limit| Arc::new(Semaphore::new(limit))),
            refusals: config
                .max_connections
                .map(|_| Arc::new(Semaphore::new(MAX_REFUSALS))),
        }
    }

    /// Answers a connection over the limit. With `MAX_REFUSALS` in flight, and behind
    /// TLS, it is closed unanswered.
    fn refuse(&self, stream: TcpStream, tls: bool) {
        let refusals = self.refusals.as_ref().filter(|_| !tls);
        let Some(permit) = refusals.and_then(|slots| Arc::clone(slots).try_acquire_owned().ok())
        else {
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            refuse_over_limit(stream, tls).await;
        });
    }

    /// A slot for one more connection; `Err` hands the stream back over the limit.
    fn slot(
        &self,
        stream: TcpStream,
    ) -> Result<(TcpStream, Option<OwnedSemaphorePermit>), TcpStream> {
        let Some(connections) = &self.connections else {
            return Ok((stream, None));
        };
        match Arc::clone(connections).try_acquire_owned() {
            Ok(permit) => Ok((stream, Some(permit))),
            Err(_) => Err(stream),
        }
    }
}

/// `Basic <base64>` for a config with credentials; empty ones count as none.
fn authorization_value(config: &WebSocketConfig) -> Option<String> {
    use base64::Engine as _;
    let (user, password) = config.basic_auth.as_ref()?;
    if user.is_empty() && password.is_empty() {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    Some(format!("Basic {encoded}"))
}

/// Answers a connection over `max_connections`. Behind TLS it is closed unanswered,
/// so that a refused client costs no handshake.
async fn refuse_over_limit(mut stream: TcpStream, tls: bool) {
    if !tls {
        refuse(&mut stream, OVER_LIMIT).await;
        // Closing with the request unread resets the connection, and the answer is lost.
        let _ = stream.shutdown().await;
        let mut request = [0u8; 1024];
        let unread = async { while matches!(stream.read(&mut request).await, Ok(1..)) {} };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), unread).await;
    }
}

/// Writes a refusal and flushes it, best-effort.
async fn refuse<S: AsyncWrite + Unpin>(stream: &mut S, response: &[u8]) {
    let _ = stream.write_all(response).await;
    let _ = stream.flush().await;
}

/// Reads the upgrade request head, up to and including its empty line.
async fn read_request_head(stream: &mut ServerStream) -> anyhow::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let len = stream.read(&mut chunk).await?;
        if len == 0 {
            anyhow::bail!("WebSocket client closed before its upgrade request was complete");
        }
        head.extend_from_slice(&chunk[..len]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(head);
        }
        if head.len() > MAX_REQUEST_HEAD {
            anyhow::bail!("WebSocket upgrade request head is larger than {MAX_REQUEST_HEAD} bytes");
        }
    }
}

/// The value of header `name` in a request head.
fn header_value<'a>(head: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let end = head.windows(4).position(|window| window == b"\r\n\r\n")?;
    head[..end]
        .split(|byte| *byte == b'\n')
        .skip(1)
        .find_map(|line| {
            let colon = line.iter().position(|byte| *byte == b':')?;
            line[..colon]
                .eq_ignore_ascii_case(name.as_bytes())
                .then(|| line[colon + 1..].trim_ascii())
        })
}

/// Compares every byte, so timing does not tell how much of a secret matched.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Lets a client through that sent `expected` as its `Authorization`; another gets 401.
async fn authenticate(
    mut stream: ServerStream,
    expected: &str,
) -> anyhow::Result<Option<ServerStream>> {
    let head = read_request_head(&mut stream).await?;
    let sent = header_value(&head, "authorization").unwrap_or_default();
    if !constant_time_eq(sent, expected.as_bytes()) {
        refuse(&mut stream, UNAUTHORIZED).await;
        return Ok(None);
    }
    Ok(Some(ServerStream::Replayed {
        head: std::io::Cursor::new(head),
        inner: Box::new(stream),
    }))
}

/// The listen address, with or without a `ws://` or `wss://` in front.
fn listen_addr(config: &WebSocketConfig) -> anyhow::Result<SocketAddr> {
    let url = config.url.as_str();
    let address = url.strip_prefix("ws://").or(url.strip_prefix("wss://"));
    (address.map_or(url, |a| a.trim_end_matches('/')).parse())
        .with_context(|| format!("Invalid listen address: {url}"))
}

/// The acceptor of a listener with `tls.required` or a `wss://` URL, built from its certificate
/// and key.
fn tls_acceptor(config: &WebSocketConfig) -> anyhow::Result<Option<TlsAcceptor>> {
    let tls_required = config.tls.required || config.url.starts_with("wss://");
    crate::support::tls_check::warn_listener_cert_unused("WebSocket listener", &config.tls);
    if !tls_required
        && authorization_value(config).is_some()
        && !crate::support::tls_check::is_loopback(&config.url)
    {
        warn!(
            "WebSocket listener has basic_auth but tls.required is off: clients send the credentials unencrypted."
        );
    }
    if !tls_required {
        return Ok(None);
    }
    let mut server = crate::support::tls::server_config(&config.tls)
        .context("WebSocket listener needs TLS but its TLS config is not usable")?;
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Some(TlsAcceptor::from(Arc::new(server))))
}

pub struct WebSocketConsumer {
    request_rx: tokio::sync::mpsc::Receiver<WebSocketSourceMessage>,
    shutdown_tx: watch::Sender<bool>,
    queue_capacity: usize,
    url: String,
    bound_addr: SocketAddr,
    /// Drain mode: only then does an idle recv time out into an empty batch.
    exit_on_empty: bool,
}

impl WebSocketConsumer {
    pub async fn new(config: &WebSocketConfig) -> anyhow::Result<Self> {
        let queue_capacity = config.routed_queue_capacity.unwrap_or(100).max(1);
        let listen_addr = listen_addr(config)?;
        let tls = tls_acceptor(config)?;
        let (listeners, bound_addr) = bind_websocket_listeners(listen_addr, config.backlog)?;
        let path = config.path.as_deref().map(normalize_websocket_path);
        let message_id_header = config
            .message_id_header
            .clone()
            .unwrap_or_else(|| "message-id".to_string());
        let admission = Admission::new(config);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(queue_capacity);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        for listener in listeners {
            spawn_accept_loop(
                listener,
                request_tx.clone(),
                shutdown_rx.clone(),
                tls.clone(),
                admission.clone(),
                path.clone(),
                message_id_header.clone(),
                config.error_replies,
            );
        }

        let scheme = if tls.is_some() { "wss" } else { "ws" };
        let url = format!("{scheme}://{bound_addr}{}", path.as_deref().unwrap_or(""));

        Ok(Self {
            request_rx,
            shutdown_tx,
            queue_capacity,
            url,
            bound_addr,
            exit_on_empty: false,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }
}

impl Drop for WebSocketConsumer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

pub struct WebSocketPublisher {
    url: String,
    tls: TlsConfig,
    authorization: Option<String>,
    single_stream: tokio::sync::Mutex<Option<PublisherConnection>>,
}

/// The write half of a publisher's connection. A task reads the other half, so pings are
/// answered and a close by the server is seen before the next send.
struct PublisherConnection {
    sink: futures::stream::SplitSink<ClientWebSocketStream, Message>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    reader: tokio::task::JoinHandle<()>,
}

impl PublisherConnection {
    fn new(stream: ClientWebSocketStream) -> Self {
        let (sink, mut frames) = stream.split();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_closed = Arc::clone(&closed);
        let reader = tokio::spawn(async move {
            while let Some(Ok(frame)) = frames.next().await {
                if frame.is_close() {
                    break;
                }
            }
            reader_closed.store(true, std::sync::atomic::Ordering::Release);
        });
        Self {
            sink,
            closed,
            reader,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl Drop for PublisherConnection {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl WebSocketPublisher {
    /// A publisher for `config`, refusing `tls.required` on a URL that is not `wss://`.
    pub fn try_new(config: &WebSocketConfig) -> anyhow::Result<Self> {
        if config.tls.required && !config.url.starts_with("wss://") {
            anyhow::bail!(
                "WebSocket output '{}' has tls.required set but not a wss:// URL",
                url_password(&config.url)
            );
        }
        Ok(Self::new(config))
    }

    pub fn new(config: &WebSocketConfig) -> Self {
        let authorization = authorization_value(config);
        crate::support::tls_check::warn_plaintext_credentials(
            "websocket",
            &config.url,
            authorization.is_some(),
            config.url.starts_with("wss://"),
        );
        Self {
            url: config.url.clone(),
            tls: config.tls.clone(),
            authorization,
            single_stream: tokio::sync::Mutex::new(None),
        }
    }

    async fn connect_stream(&self) -> Result<PublisherConnection, PublisherError> {
        let uri = self
            .url
            .parse()
            .with_context(|| format!("Invalid WebSocket URL '{}'", url_password(&self.url)))
            .map_err(PublisherError::Connection)?;
        let connector = if self.url.starts_with("wss://") {
            let client = crate::support::tls::client_config(&self.tls)
                .context("WebSocket TLS config is not usable")
                .map_err(PublisherError::Connection)?;
            Connector::Rustls(tokio_rustls::TlsConnector::from(Arc::new(client)))
        } else {
            Connector::Plain
        };
        let mut builder = ClientBuilder::from_uri(uri).connector(&connector);
        if let Some(authorization) = &self.authorization {
            let mut value = http_crate::HeaderValue::from_str(authorization)
                .context("WebSocket basic_auth is not a valid header value")
                .map_err(PublisherError::NonRetryable)?;
            value.set_sensitive(true);
            builder = builder
                .add_header(http_crate::header::AUTHORIZATION, value)
                .map_err(|error| PublisherError::NonRetryable(anyhow!(error)))?;
        }
        let (stream, _) = tokio::time::timeout(HANDSHAKE_TIMEOUT, builder.connect())
            .await
            .map_err(|_| anyhow!("timed out after {HANDSHAKE_TIMEOUT:?}"))
            .and_then(|connected| connected.map_err(anyhow::Error::from))
            .with_context(|| {
                format!(
                    "Failed to connect to WebSocket endpoint '{}'",
                    url_password(&self.url)
                )
            })
            .map_err(PublisherError::Connection)?;
        Ok(PublisherConnection::new(stream))
    }

    async fn send_reusing_connection(
        &self,
        messages: impl IntoIterator<Item = CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let mut stream_guard = self.single_stream.lock().await;
        if stream_guard.as_ref().is_some_and(|open| open.is_closed()) {
            *stream_guard = None;
        }
        if stream_guard.is_none() {
            *stream_guard = Some(self.connect_stream().await?);
        }
        let stream = &mut stream_guard
            .as_mut()
            .expect("websocket stream was initialized above")
            .sink;

        for message in messages {
            if let Err(error) = stream.feed(canonical_to_websocket_message(&message)).await {
                *stream_guard = None;
                return Err(PublisherError::Retryable(anyhow!(error)));
            }
        }
        if let Err(error) = stream.flush().await {
            *stream_guard = None;
            return Err(PublisherError::Retryable(anyhow!(error)));
        }

        Ok(SentBatch::Ack)
    }
}

#[derive(Clone, Default)]
struct HandshakeMetadata {
    path: String,
    message_id: Option<u128>,
    headers: HashMap<String, String>,
}

#[allow(clippy::too_many_arguments)]
fn spawn_accept_loop(
    listener: TcpListener,
    request_tx: tokio::sync::mpsc::Sender<WebSocketSourceMessage>,
    mut shutdown_rx: watch::Receiver<bool>,
    tls: Option<TlsAcceptor>,
    admission: Admission,
    expected_path: Option<String>,
    message_id_header: String,
    error_replies: bool,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_result = listener.accept() => {
                    let (stream, peer_addr) = match accept_result {
                        Ok(parts) => parts,
                        Err(error) => {
                            warn!(error = %error, "WebSocket accept failed");
                            continue;
                        }
                    };
                    let _ = stream.set_nodelay(true);
                    let (stream, slot) = match admission.slot(stream) {
                        Ok(admitted) => admitted,
                        Err(stream) => {
                            admission.refuse(stream, tls.is_some());
                            continue;
                        }
                    };

                    let request_tx = request_tx.clone();
                    let tls = tls.clone();
                    let authorization = admission.authorization.clone();
                    let expected_path = expected_path.clone();
                    let message_id_header = message_id_header.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        if let Err(error) = handle_routed_connection(
                            stream,
                            peer_addr,
                            request_tx,
                            tls,
                            authorization,
                            expected_path,
                            message_id_header,
                            error_replies,
                        )
                        .await
                        {
                            debug!(error = %error, %peer_addr, "WebSocket connection closed with error");
                        }
                    });
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn handle_routed_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    request_tx: tokio::sync::mpsc::Sender<WebSocketSourceMessage>,
    tls: Option<TlsAcceptor>,
    authorization: Option<Arc<str>>,
    expected_path: Option<String>,
    message_id_header: String,
    error_replies: bool,
) -> anyhow::Result<()> {
    let Some((ws_stream, metadata)) =
        accept_websocket_connection(
            stream,
            tls,
            authorization,
            expected_path,
            message_id_header,
            true,
        )
        .await?
    else {
        return Ok(());
    };
    let (mut write_stream, mut read_stream) = ws_stream.split();
    let (response_tx, mut response_rx) = tokio::sync::mpsc::channel::<Message>(16);
    let writer_peer_addr = peer_addr;
    let mut writer_task = tokio::spawn(async move {
        while let Some(message) = response_rx.recv().await {
            // Ending here fails every reply still queued, so their commits return.
            match tokio::time::timeout(REPLY_WRITE_TIMEOUT, write_stream.send(message)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    debug!(error = %error, %writer_peer_addr, "Failed to send WebSocket response");
                    break;
                }
                Err(_) => {
                    warn!(%writer_peer_addr, "WebSocket client does not read its replies, closing the connection");
                    break;
                }
            }
        }
    });

    let mut writer_done = false;
    loop {
        let frame = tokio::select! {
            frame = read_stream.next() => frame,
            _ = request_tx.closed() => {
                let _ = response_tx.try_send(Message::close(None, "listener stopped"));
                break;
            }
            _ = &mut writer_task => {
                writer_done = true;
                break;
            }
        };
        let Some(frame) = frame else {
            break;
        };
        let frame = frame?;
        // tokio-websockets auto-queues pong/close replies for control frames and
        // flushes them on the next read poll, so we only handle data frames here.
        let Some(message) = canonical_from_websocket_frame(frame, &metadata, peer_addr) else {
            continue;
        };

        let response_tx = response_tx.clone();
        let failed_id = error_replies.then_some(message.message_id);
        let commit: CommitFunc =
            Box::new(move |disposition| websocket_commit(disposition, response_tx, failed_id));
        if request_tx.send((message, commit)).await.is_err() {
            break;
        }
    }

    drop(response_tx);
    if !writer_done {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer_task);
        if waited.await.is_err() {
            writer_task.abort();
        }
    }
    Ok(())
}

pub(crate) async fn run_direct_response_route(
    name: &str,
    config: WebSocketConfig,
    handler: Option<Arc<dyn Handler>>,
    shutdown_rx: async_channel::Receiver<()>,
    ready_tx: Option<async_channel::Sender<()>>,
) -> anyhow::Result<bool> {
    let listen_addr = listen_addr(&config)?;
    let tls = tls_acceptor(&config)?;
    let admission = Admission::new(&config);
    let (listeners, _) = bind_websocket_listeners(listen_addr, config.backlog)?;
    let expected_path = config.path.as_deref().map(normalize_websocket_path);
    let message_id_header = config
        .message_id_header
        .clone()
        .unwrap_or_else(|| "message-id".to_string());

    tracing::info!(
        route = name,
        has_output_handler = handler.is_some(),
        "Running WebSocket direct response route"
    );
    // Only Linux spreads connections evenly over SO_REUSEPORT listeners.
    let runtimes = match cfg!(any(target_os = "linux", test)) {
        true => IoRuntimes::for_current()?,
        false => IoRuntimes::caller_only(),
    };
    let server = Arc::new(DirectServer {
        route: name.to_string(),
        tls,
        admission,
        expected_path,
        message_id_header,
        error_replies: config.error_replies,
        handler,
        user_code: Arc::new(runtimes.user_code()),
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut accepting = tokio::task::JoinSet::new();
    for (index, listener) in listeners.into_iter().enumerate() {
        let (runtime, listener) = runtimes.place(index, listener)?;
        accepting.spawn_on(
            accept_direct_connections(listener, server.clone(), stop_rx.clone()),
            &runtime,
        );
    }
    if let Some(tx) = ready_tx {
        let _ = tx.send(()).await;
    }

    let _ = shutdown_rx.recv().await;
    tracing::info!(
        "Shutdown signal received in WebSocket direct response runner for route '{}'.",
        name
    );
    let _ = stop_tx.send(true);
    while accepting.join_next().await.is_some() {}
    Ok(true)
}

/// What the connections of a direct response route share.
struct DirectServer {
    route: String,
    tls: Option<TlsAcceptor>,
    admission: Admission,
    expected_path: Option<String>,
    message_id_header: String,
    error_replies: bool,
    handler: Option<Arc<dyn Handler>>,
    user_code: Arc<UserCode>,
}

/// Accepts and serves connections on the current runtime until the route stops.
async fn accept_direct_connections(
    listener: TcpListener,
    server: Arc<DirectServer>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            // The route stopped, or its task is gone.
            _ = stop_rx.changed() => break,
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(parts) => parts,
                    Err(error) => {
                        warn!(error = %error, route = %server.route, "WebSocket direct accept failed");
                        // Out of file descriptors, for example: give connections time to end.
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let (stream, slot) = match server.admission.slot(stream) {
                    Ok(admitted) => admitted,
                    Err(stream) => {
                        server.admission.refuse(stream, server.tls.is_some());
                        continue;
                    }
                };
                let server = server.clone();
                connections.spawn(async move {
                    let _slot = slot;
                    if let Err(error) = handle_direct_connection(stream, peer_addr, &server).await {
                        debug!(error = %error, %peer_addr, route = %server.route, "WebSocket direct connection closed with error");
                    }
                });
            }
            Some(join_result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = join_result {
                    warn!(error = %error, route = %server.route, "WebSocket direct connection task failed");
                }
            }
        }
    }
    connections.shutdown().await;
}

async fn handle_direct_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    server: &DirectServer,
) -> anyhow::Result<()> {
    let Some((mut ws_stream, metadata)) = accept_websocket_connection(
        stream,
        server.tls.clone(),
        server.admission.authorization.clone(),
        server.expected_path.clone(),
        server.message_id_header.clone(),
        server.handler.is_some(),
    )
    .await?
    else {
        return Ok(());
    };

    ws_stream.get_mut().hold(true);
    let answered = answer_frames(&mut ws_stream, &metadata, peer_addr, server).await;
    let released = tokio::time::timeout(REPLY_WRITE_TIMEOUT, release_replies(&mut ws_stream)).await;
    answered?;
    released.context("WebSocket client does not read its replies")?
}

/// Writes the replies held back for the next read.
async fn release_replies(ws_stream: &mut ServerWebSocketStream) -> anyhow::Result<()> {
    ws_stream.get_mut().hold(false);
    let flushed = ws_stream.flush().await;
    ws_stream.get_mut().hold(true);
    Ok(flushed?)
}

/// Answers each frame until the connection ends. The caller releases the last replies.
async fn answer_frames(
    ws_stream: &mut ServerWebSocketStream,
    metadata: &HandshakeMetadata,
    peer_addr: SocketAddr,
    server: &DirectServer,
) -> anyhow::Result<()> {
    // Cloned for each message, so count on a line that no other thread uses.
    let handler = server.handler.clone().map(Arc::new);
    while let Some(frame) = ws_stream.next().await {
        let frame = frame?;
        if frame.is_close() {
            break;
        }
        if frame.is_ping() {
            ws_stream.flush().await?;
            continue;
        }
        let Some(handler) = &handler else {
            if frame.is_text() || frame.is_binary() {
                ws_stream.send(frame).await?;
            }
            continue;
        };
        let Some(message) = canonical_from_websocket_frame(frame, metadata, peer_addr) else {
            continue;
        };

        let original_id = message.message_id;
        let inbound_correlation_id = message.get_metadata("correlation_id").map(str::to_owned);
        let handler = handler.clone();
        let handling = (server.user_code).run(async move { handler.handle(message).await });
        let mut handling = std::pin::pin!(handling);
        let handled = match futures::poll!(&mut handling) {
            Poll::Ready(handled) => handled,
            // The handler waits, so the replies before it must not.
            Poll::Pending => {
                // A client that is gone cancels it.
                let handling = async { Ok(handling.await) };
                tokio::try_join!(handling, release_replies(ws_stream))?.0
            }
        };
        match handled {
            Ok(Handled::Publish(mut reply)) => {
                reply.message_id = original_id;
                crate::command_handler::set_correlation_id(
                    &mut reply,
                    || inbound_correlation_id.as_deref(),
                    original_id,
                );
                ws_stream
                    .send(canonical_to_websocket_message(&reply))
                    .await?;
            }
            Ok(Handled::Ack) => {}
            Err(error) => {
                warn!(error = %error, %peer_addr, "WebSocket direct handler failed");
                if server.error_replies {
                    ws_stream.send(error_reply(original_id)).await?;
                }
            }
        }
    }

    Ok(())
}

/// Peeks the start of the inbound stream and extracts the request-target path
/// from the HTTP request line, without consuming any bytes. Returns `None` when
/// the request line is not yet fully buffered (caller falls back to the normal
/// handshake) or the stream is empty.
async fn peek_request_path(stream: &TcpStream) -> std::io::Result<Option<String>> {
    let mut buf = [0u8; 2048];
    let n = stream.peek(&mut buf).await?;
    let head = &buf[..n];
    let Some(line_end) = head.windows(2).position(|w| w == b"\r\n") else {
        return Ok(None);
    };
    // Request line: METHOD SP request-target SP HTTP/x.y
    let mut parts = head[..line_end].split(|&b| b == b' ');
    let target = parts.nth(1);
    Ok(target
        .and_then(|t| std::str::from_utf8(t).ok())
        .map(|t| t.split(['?', '#']).next().unwrap_or(t).to_string()))
}

/// Writes a minimal HTTP 404 response and flushes it, best-effort.
async fn respond_not_found(stream: &mut TcpStream) {
    use tokio::io::AsyncWriteExt;
    let _ = stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n")
        .await;
    let _ = stream.flush().await;
}

async fn accept_websocket_connection(
    stream: TcpStream,
    tls: Option<TlsAcceptor>,
    authorization: Option<Arc<str>>,
    expected_path: Option<String>,
    message_id_header: String,
    with_headers: bool,
) -> anyhow::Result<Option<(ServerWebSocketStream, HandshakeMetadata)>> {
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        accept_websocket_handshake(
            stream,
            tls,
            authorization,
            expected_path,
            message_id_header,
            with_headers,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("WebSocket handshake timed out"))?
}

async fn accept_websocket_handshake(
    mut stream: TcpStream,
    tls: Option<TlsAcceptor>,
    authorization: Option<Arc<str>>,
    expected_path: Option<String>,
    message_id_header: String,
    // Only a handler reads the request headers.
    with_headers: bool,
) -> anyhow::Result<Option<(ServerWebSocketStream, HandshakeMetadata)>> {
    let stream = if let Some(acceptor) = tls {
        // The request line is encrypted, so a wrong path is closed after the upgrade.
        let stream = acceptor.accept(stream).await.context("TLS handshake")?;
        ServerStream::Tls(Box::new(stream))
    } else {
        // If a specific path is required, peek the HTTP request line and reject a
        // mismatch with a real 404 before completing the upgrade handshake. `accept`
        // below re-reads the same bytes, so peeking does not consume the request.
        if let Some(expected) = expected_path.as_deref() {
            if let Some(requested) = peek_request_path(&stream).await? {
                if normalize_websocket_path(&requested) != expected {
                    respond_not_found(&mut stream).await;
                    return Ok(None);
                }
            }
        }
        ServerStream::Plain(stream)
    };
    let stream = match authorization.as_deref() {
        Some(expected) => match authenticate(stream, expected).await? {
            Some(stream) => stream,
            None => return Ok(None),
        },
        None => stream,
    };

    let (request, mut ws_stream) = ServerBuilder::new()
        .accept(ReplyBuffer::new(stream))
        .await?;
    let actual_path = normalize_websocket_path(request.uri().path());
    if let Some(expected_path) = expected_path.as_deref() {
        // Fallback for the rare case where the request line was not fully
        // buffered for the peek above: close after the upgrade instead.
        if actual_path != expected_path {
            let _ = ws_stream
                .send(Message::close(None, "unexpected websocket path"))
                .await;
            return Ok(None);
        }
    }

    let mut metadata = HandshakeMetadata {
        path: request.uri().path().to_string(),
        message_id: request
            .headers()
            .get(message_id_header.as_str())
            .and_then(|value| value.to_str().ok())
            .and_then(parse_message_id),
        headers: HashMap::new(),
    };

    for (name, value) in request.headers().iter().filter(|_| with_headers) {
        let name_str = name.as_str();
        if matches!(
            name_str,
            "authorization"
                | "cookie"
                | "set-cookie"
                | "proxy-authorization"
                | "x-api-key"
                | "session"
        ) {
            continue;
        }

        if let Ok(value) = value.to_str() {
            metadata
                .headers
                .insert(format!("ws_header.{}", name_str), value.to_string());
        }
    }

    Ok(Some((ws_stream, metadata)))
}

fn canonical_from_websocket_frame(
    frame: Message,
    metadata: &HandshakeMetadata,
    peer_addr: SocketAddr,
) -> Option<CanonicalMessage> {
    let (payload, message_type) = if let Some(text) = frame.as_text() {
        (text.as_bytes().to_vec(), "text")
    } else if frame.is_binary() {
        (frame.as_payload().to_vec(), "binary")
    } else {
        return None;
    };

    let mut message = CanonicalMessage::new(payload, metadata.message_id);
    message.set_metadata("ws_message_type", message_type);
    message.set_metadata("ws_path", &metadata.path);
    message.set_metadata("ws_peer_addr", peer_addr.to_string());
    message.metadata.extend(&metadata.headers);
    Some(message)
}

/// `failed_id` is the frame's id when a failed frame gets an [`error_reply`].
fn websocket_commit(
    disposition: MessageDisposition,
    response_tx: WebSocketResponseTx,
    failed_id: Option<u128>,
) -> futures::future::BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let frame = match (disposition, failed_id) {
            (MessageDisposition::Reply(message), _) => canonical_to_websocket_message(&message),
            (MessageDisposition::Nack, Some(id)) => error_reply(id),
            (MessageDisposition::Ack | MessageDisposition::Nack, _) => return Ok(()),
        };
        let _ = response_tx.send(frame).await;
        Ok(())
    })
}

/// What `error_replies` answers a failed frame with. Like HTTP's 500, it names no cause.
fn error_reply(message_id: u128) -> Message {
    let id = fast_uuid_v7::format_uuid(message_id);
    let id: &str = id.as_ref();
    let body = serde_json::json!({ "error": "Message processing failed", "message_id": id });
    Message::text(body.to_string())
}

fn normalize_websocket_path(path: &str) -> String {
    if path.is_empty() || path == "/" {
        "/".to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{}", path)
    }
}

fn canonical_to_websocket_message(message: &CanonicalMessage) -> Message {
    let message_type = message.get_metadata("ws_message_type");
    match message_type {
        Some("binary") => Message::binary(message.payload.clone().to_vec()),
        Some("text") => Message::text(message.get_payload_str().into_owned()),
        _ => match std::str::from_utf8(&message.payload) {
            Ok(text) => Message::text(text.to_string()),
            Err(_) => Message::binary(message.payload.clone().to_vec()),
        },
    }
}

#[async_trait]
impl MessageConsumer for WebSocketConsumer {
    // Reads from a channel, so a dropped read takes nothing.
    fn receive_is_cancel_safe(&self) -> bool {
        true
    }
    // Each frame is acked/replied independently (no shared cursor), so commits
    // can run concurrently and out of order.
    fn commit_requires_order(&self) -> bool {
        false
    }
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }
    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let max_messages = max_messages.max(1);

        let mut batch: Vec<WebSocketSourceMessage> = Vec::with_capacity(max_messages);
        let received = self.request_rx.recv_many(&mut batch, max_messages);
        // Drain mode: a brief idle timeout yields an empty batch so --drain can fire.
        let Some(count) = crate::traits::drain_gated(self.exit_on_empty, received).await else {
            return Ok(ReceivedBatch::empty());
        };
        if count == 0 {
            return Err(ConsumerError::EndOfStream);
        }

        let (messages, commits): (Vec<_>, Vec<_>) = batch.into_iter().unzip();

        let batch_commit: crate::traits::BatchCommitFunc =
            Box::new(move |dispositions: Vec<MessageDisposition>| {
                Box::pin(async move {
                    for (commit, disposition) in commits.into_iter().zip(dispositions) {
                        commit(disposition).await?;
                    }
                    Ok(())
                })
            });

        Ok(ReceivedBatch {
            messages,
            commit: batch_commit,
        })
    }

    async fn status(&self) -> crate::traits::EndpointStatus {
        crate::traits::EndpointStatus {
            healthy: true,
            target: self.url.clone(),
            pending: Some(self.request_rx.len()),
            capacity: Some(self.queue_capacity),
            details: serde_json::json!({
                "bound_addr": self.bound_addr.to_string(),
                "routed_queue_capacity": self.queue_capacity,
            }),
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[async_trait]
impl MessagePublisher for WebSocketPublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if messages.is_empty() {
            return Ok(SentBatch::Ack);
        }

        trace!(url = %url_password(&self.url), count = messages.len(), "Sending WebSocket batch");
        self.send_reusing_connection(messages).await
    }

    async fn flush(&self) -> anyhow::Result<()> {
        let mut stream_guard = self.single_stream.lock().await;
        if let Some(stream) = stream_guard.as_mut() {
            stream.sink.flush().await?;
        }
        Ok(())
    }

    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            let mut stream_guard = self.single_stream.lock().await;
            if let Some(mut stream) = stream_guard.take() {
                let _ = stream.sink.close().await;
            }
            Ok(())
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_sends_its_handshake_is_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _silent_client = TcpStream::connect(addr).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();

        let accepted = tokio::time::timeout(
            HANDSHAKE_TIMEOUT * 2,
            accept_websocket_connection(stream, None, None, None, "message-id".to_string(), true),
        )
        .await
        .expect("the handshake must not wait for ever");
        let error = accepted.err().expect("a silent client is an error");
        assert!(error.to_string().contains("handshake"), "got: {error:#}");
    }

    /// A self-signed certificate for 127.0.0.1, as (directory, cert path, key path).
    fn localhost_certificate() -> (tempfile::TempDir, String, String) {
        #[cfg(feature = "rustls-aws-lc")]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, generated.cert.pem()).unwrap();
        std::fs::write(&key, generated.signing_key.serialize_pem()).unwrap();
        (
            dir,
            cert.to_string_lossy().into_owned(),
            key.to_string_lossy().into_owned(),
        )
    }

    #[tokio::test]
    async fn a_listen_address_may_carry_its_scheme() {
        for url in ["127.0.0.1:0", "ws://127.0.0.1:0", "ws://127.0.0.1:0/"] {
            WebSocketConsumer::new(&WebSocketConfig::new(url))
                .await
                .unwrap_or_else(|e| panic!("{url}: {e:#}"));
        }
        // Never plain text behind a `wss://` URL.
        let untrusted = WebSocketConsumer::new(&WebSocketConfig::new("wss://127.0.0.1:0")).await;
        assert!(format!("{:#}", untrusted.err().unwrap()).contains("needs TLS"));
    }

    fn tls_listener_config(cert: &str, key: &str) -> WebSocketConfig {
        WebSocketConfig::new("127.0.0.1:0")
            .with_path("/secure")
            .with_tls(TlsConfig::new().with_client_cert(cert, key))
    }

    async fn listener_with(config: WebSocketConfig) -> WebSocketConsumer {
        WebSocketConsumer::new(&config)
            .await
            .expect("consumer should be created")
    }

    /// The status line a listener answers a plain upgrade request with.
    async fn upgrade_status(addr: SocketAddr, authorization: Option<&str>) -> String {
        let mut client = TcpStream::connect(addr).await.unwrap();
        let authorization = authorization
            .map(|value| format!("authorization: {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "GET / HTTP/1.1\r\nhost: {addr}\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\
             sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\
             {authorization}\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut answer = vec![0u8; 256];
        let len = client.read(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer[..len]).into_owned();
        answer.lines().next().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn a_listener_with_basic_auth_refuses_a_client_without_the_credentials() {
        let config = WebSocketConfig::new("127.0.0.1:0")
            .with_basic_auth(("app".to_string(), "secret".to_string()));
        let mut consumer = listener_with(config.clone()).await;
        let addr = consumer.bound_addr();

        assert_eq!(
            upgrade_status(addr, None).await,
            "HTTP/1.1 401 Unauthorized"
        );
        // "app:wrong"
        assert_eq!(
            upgrade_status(addr, Some("Basic YXBwOndyb25n")).await,
            "HTTP/1.1 401 Unauthorized"
        );

        let mut publisher_config = config;
        publisher_config.url = consumer.url().to_string();
        let publisher = WebSocketPublisher::new(&publisher_config);
        publisher
            .send(CanonicalMessage::new(b"hello".to_vec(), None))
            .await
            .expect("a publisher with the credentials is let in");
        let received = consumer.receive_batch(1).await.unwrap();
        assert_eq!(&received.messages[0].payload[..], b"hello");
        assert!(
            !received.messages[0]
                .metadata_iter()
                .map(|(key, _)| key)
                .any(|key| key.contains("authorization"))
        );
    }

    #[tokio::test]
    async fn a_listener_at_max_connections_answers_503_until_a_client_leaves() {
        let consumer =
            listener_with(WebSocketConfig::new("127.0.0.1:0").with_max_connections(1)).await;
        let addr = consumer.bound_addr();

        let first = TcpStream::connect(addr).await.unwrap();
        // The first connection holds its slot from the accept on.
        let mut status = String::new();
        for _ in 0..50 {
            status = upgrade_status(addr, None).await;
            if status.contains("503") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(status, "HTTP/1.1 503 Service Unavailable");

        drop(first);
        for _ in 0..50 {
            status = upgrade_status(addr, None).await;
            if status.contains("101") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(status, "HTTP/1.1 101 Switching Protocols");
    }

    #[tokio::test]
    async fn a_listener_with_tls_takes_a_wss_publisher_that_trusts_its_certificate() {
        let (_dir, cert, key) = localhost_certificate();
        let mut consumer = WebSocketConsumer::new(&tls_listener_config(&cert, &key))
            .await
            .expect("consumer should be created");
        assert!(consumer.url().starts_with("wss://"), "{}", consumer.url());

        let publisher = WebSocketPublisher::new(
            &WebSocketConfig::new(consumer.url().to_string())
                .with_tls(TlsConfig::new().with_ca_file(cert.clone())),
        );
        publisher
            .send(CanonicalMessage::from_vec("secret"))
            .await
            .expect("publisher should send over TLS");

        let batch = consumer.receive_batch(1).await.expect("receives");
        assert_eq!(batch.messages[0].get_payload_str(), "secret");
    }

    /// TLS keeps what is written until a flush, so a reply held back too long would hang here.
    #[tokio::test]
    async fn a_direct_route_answers_a_burst_over_tls_in_order() {
        let (_dir, cert, key) = localhost_certificate();
        let mut config = tls_listener_config(&cert, &key);
        let port = crate::test_utils::get_free_port();
        config.url = format!("127.0.0.1:{port}");
        let input = crate::models::EndpointType::WebSocket(config);
        let route = crate::Route::new(input.into(), crate::models::Endpoint::new_response());
        let handle = route.run("ws-tls-burst").await.unwrap();

        let url = format!("wss://127.0.0.1:{port}/secure");
        let trust = TlsConfig::new().with_ca_file(cert.clone());
        let trust = crate::support::tls::client_config(&trust).unwrap();
        let connector = Connector::Rustls(tokio_rustls::TlsConnector::from(Arc::new(trust)));
        let (mut client, _) = ClientBuilder::from_uri(url.parse().unwrap())
            .connector(&connector)
            .connect()
            .await
            .unwrap();
        let mut sent: Vec<String> = (0..300).map(|i| format!("m{i}")).collect();
        // Larger than the reply buffer, behind small replies that are still held.
        sent.push("L".repeat(100_000));
        sent.push("last".to_string());
        for text in &sent {
            client.feed(Message::text(text.clone())).await.unwrap();
        }
        client.flush().await.unwrap();
        for text in &sent {
            let reply = tokio::time::timeout(std::time::Duration::from_secs(10), client.next());
            let reply = reply.await.expect("a reply is stuck").unwrap().unwrap();
            assert_eq!(reply.as_text(), Some(text.as_str()));
        }
        handle.stop().await;
    }

    #[tokio::test]
    async fn a_wss_publisher_refuses_a_certificate_it_does_not_trust() {
        let (_dir, cert, key) = localhost_certificate();
        let consumer = WebSocketConsumer::new(&tls_listener_config(&cert, &key))
            .await
            .expect("consumer should be created");

        // No `ca_file`: only the public roots are trusted.
        let publisher = WebSocketPublisher::new(&WebSocketConfig::new(consumer.url().to_string()));
        let error = publisher
            .send(CanonicalMessage::from_vec("secret"))
            .await
            .expect_err("an unknown certificate must not be accepted");
        assert!(matches!(error, PublisherError::Connection(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_listener_with_a_ca_file_takes_only_clients_with_a_known_certificate() {
        let (_server_dir, server_cert, server_key) = localhost_certificate();
        let (_client_dir, client_cert, client_key) = localhost_certificate();
        let (_stranger_dir, stranger_cert, stranger_key) = localhost_certificate();
        let mut config = tls_listener_config(&server_cert, &server_key);
        config.tls = config.tls.with_ca_file(&client_cert);
        let mut consumer = listener_with(config).await;

        let trusting = TlsConfig::new().with_ca_file(&server_cert);
        let publisher = |tls| {
            WebSocketPublisher::new(
                &WebSocketConfig::new(consumer.url().to_string()).with_tls(tls),
            )
        };
        let stranger = trusting
            .clone()
            .with_client_cert(stranger_cert, stranger_key);
        for (client, tls) in [("anonymous", trusting.clone()), ("stranger", stranger)] {
            let sent = publisher(tls).send(CanonicalMessage::from_vec(client)).await;
            assert!(sent.is_err(), "{client} got through");
        }

        publisher(trusting.with_client_cert(client_cert, client_key))
            .send(CanonicalMessage::from_vec("known"))
            .await
            .expect("a known client is let in");
        let batch = consumer.receive_batch(10).await.expect("receives");
        assert_eq!(batch.messages.len(), 1);
        assert_eq!(batch.messages[0].get_payload_str(), "known");
    }

    #[tokio::test]
    async fn a_tls_listener_does_not_answer_a_plain_client() {
        let (_dir, cert, key) = localhost_certificate();
        let consumer = WebSocketConsumer::new(&tls_listener_config(&cert, &key))
            .await
            .expect("consumer should be created");

        let plain_url = consumer.url().replacen("wss://", "ws://", 1);
        let publisher = WebSocketPublisher::new(&WebSocketConfig::new(plain_url));
        publisher
            .send(CanonicalMessage::from_vec("clear"))
            .await
            .expect_err("a plain client must not get through a TLS listener");
    }

    #[test]
    fn a_publisher_with_tls_required_refuses_a_ws_url() {
        let config =
            WebSocketConfig::new("ws://127.0.0.1:9").with_tls(TlsConfig::new().with_required(true));
        let error = match WebSocketPublisher::try_new(&config) {
            Ok(_) => panic!("tls.required with a ws:// URL must not build"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("tls.required"), "{error}");
    }

    #[tokio::test]
    async fn a_tls_listener_without_a_certificate_does_not_start() {
        let config =
            WebSocketConfig::new("127.0.0.1:0").with_tls(TlsConfig::new().with_required(true));
        let error = match WebSocketConsumer::new(&config).await {
            Ok(_) => panic!("tls.required without a certificate must not listen"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains("cert_file"), "{error}");
    }

    #[tokio::test]
    async fn test_websocket_consumer_publisher_integration() {
        let mut consumer =
            WebSocketConsumer::new(&WebSocketConfig::new("127.0.0.1:0").with_path("/test"))
                .await
                .expect("consumer should be created");
        let publisher = WebSocketPublisher::new(&WebSocketConfig::new(consumer.url().to_string()));

        publisher
            .send(CanonicalMessage::from_vec("hello").with_metadata_kv("ws_message_type", "text"))
            .await
            .expect("publisher should send");

        let mut batch = consumer
            .receive_batch(1)
            .await
            .expect("consumer should receive");
        assert_eq!(batch.messages.len(), 1);
        let message = batch.messages.pop().expect("one message");
        assert_eq!(message.get_payload_str(), "hello");
        assert_eq!(message.get_metadata("ws_message_type"), Some("text"));
    }

    async fn raw_client(url: &str) -> ClientWebSocketStream {
        let (client, _) = ClientBuilder::from_uri(url.parse().unwrap())
            .connect()
            .await
            .expect("client connects");
        client
    }

    #[tokio::test]
    async fn a_publisher_notices_a_connection_the_server_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::channel::<String>(4);
        tokio::spawn(async move {
            // Every connection is closed after its first message.
            while let Ok((stream, _)) = listener.accept().await {
                let (_, mut server) = ServerBuilder::new().accept(stream).await.unwrap();
                while let Some(Ok(frame)) = server.next().await {
                    if let Some(text) = frame.as_text() {
                        seen_tx.send(text.to_string()).await.unwrap();
                        break;
                    }
                }
                let _ = server.close().await;
            }
        });

        let publisher = WebSocketPublisher::new(&WebSocketConfig::new(format!("ws://{addr}")));
        publisher
            .send(CanonicalMessage::from_vec("a"))
            .await
            .unwrap();
        assert_eq!(seen_rx.recv().await.as_deref(), Some("a"));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // An error is fine, the route sends again. A success has to be a delivery.
        for _ in 0..3 {
            if publisher
                .send(CanonicalMessage::from_vec("b"))
                .await
                .is_ok()
            {
                break;
            }
        }
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
            .await
            .expect("a message sent successfully reaches the server");
        assert_eq!(seen.as_deref(), Some("b"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_publisher_gives_up_on_a_server_that_never_answers_the_upgrade() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let publisher = WebSocketPublisher::new(&WebSocketConfig::new(format!("ws://{addr}")));
        let sent = tokio::time::timeout(
            HANDSHAKE_TIMEOUT * 2,
            publisher.send(CanonicalMessage::from_vec("a")),
        )
        .await
        .expect("the connect must not wait for ever");
        assert!(
            matches!(sent, Err(PublisherError::Connection(_))),
            "{sent:?}"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn a_failed_send_keeps_the_clients_connected() {
        let mut config = WebSocketConfig::new("127.0.0.1:0");
        config.url = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
        let url = format!("ws://{}", config.url);
        let input = crate::models::EndpointType::WebSocket(config);
        let route = crate::Route::new(input.into(), crate::models::Endpoint::new_response())
            .with_batch_size(1) // not the direct path; a retryable error aborts the rest of its batch
            .with_handler(|msg: CanonicalMessage| async move {
                match msg.get_payload_str().as_ref() {
                    "busy" => Err(crate::HandlerError::Retryable(anyhow!("busy"))),
                    _ => Ok(crate::Handled::Publish(msg)),
                }
            });
        let handle = route.run("websocket_failed_send").await.unwrap();
        let mut client = raw_client(&url).await;
        for _ in 0..3 {
            client.send(Message::text("busy")).await.unwrap();
            client.send(Message::text("ok")).await.unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(5), client.next()).await;
            let reply = reply.expect("no reply").expect("disconnected").unwrap();
            assert_eq!(reply.as_text(), Some("ok"));
        }
        handle.stop().await;
    }

    /// The next data frame, as the JSON object of an error reply.
    async fn error_frame(client: &mut ClientWebSocketStream) -> serde_json::Value {
        let wait = std::time::Duration::from_secs(5);
        let frame = tokio::time::timeout(wait, client.next()).await.expect("no reply");
        let frame = frame.expect("disconnected").unwrap();
        let text = frame.as_text().expect("a text frame");
        serde_json::from_str(text).expect("a JSON error frame")
    }

    fn failing_route(config: WebSocketConfig) -> crate::Route {
        let input = crate::models::EndpointType::WebSocket(config.with_error_replies(true));
        crate::Route::new(input.into(), crate::models::Endpoint::new_response()).with_handler(
            |msg: CanonicalMessage| async move {
                match msg.get_payload_str().as_ref() {
                    "busy" => Err(crate::HandlerError::Retryable(anyhow!("db down"))),
                    _ => Ok(crate::Handled::Publish(msg)),
                }
            },
        )
    }

    #[tokio::test]
    async fn error_replies_answer_a_failed_frame_on_both_paths() {
        use crate::models::WebSocketExecutionMode::{DirectOnly, Routed};
        for mode in [Routed, DirectOnly] {
            let addr = format!("127.0.0.1:{}", crate::test_utils::get_free_port());
            let config = WebSocketConfig::new(addr.clone()).with_execution_mode(mode);
            let handle = failing_route(config).run("ws_error_replies").await.unwrap();
            let mut client = raw_client(&format!("ws://{addr}")).await;
            for _ in 0..2 {
                client.send(Message::text("busy")).await.unwrap();
                let error = error_frame(&mut client).await;
                assert_eq!(error["error"], "Message processing failed", "{mode:?}");
                assert!(error["message_id"].as_str().is_some(), "{error}");
                assert!(!error.to_string().contains("db down"), "the cause leaked");
                client.send(Message::text("ok")).await.unwrap();
                let reply = tokio::time::timeout(std::time::Duration::from_secs(5), client.next());
                let reply = reply.await.expect("no reply").expect("disconnected").unwrap();
                assert_eq!(reply.as_text(), Some("ok"), "{mode:?}");
            }
            handle.stop().await;
        }
    }

    /// While the output is away, what a client sends is answered too.
    #[tokio::test]
    async fn error_replies_answer_frames_while_the_output_reconnects() {
        use crate::test_utils::{LostOnce, get_free_port};
        let addr = format!("127.0.0.1:{}", get_free_port());
        let config = WebSocketConfig::new(addr.clone()).with_error_replies(true);
        let input = crate::models::EndpointType::WebSocket(config);
        let (output, handle) = LostOnce::start_route("ws_error_lost", input, 60_000).await;
        let mut client = raw_client(&format!("ws://{addr}")).await;
        for _ in 0..3 {
            client.send(Message::text("x")).await.unwrap();
            assert_eq!(error_frame(&mut client).await["error"], "Message processing failed");
        }
        assert!(output.delivered().is_empty());
        handle.stop().await;
    }

    /// A new output needs no new listener: clients stay connected, and new ones get in.
    #[tokio::test]
    async fn a_lost_output_is_replaced_behind_the_open_listener() {
        use crate::test_utils::{LostOnce, get_free_port};
        let addr = format!("127.0.0.1:{}", get_free_port());
        let url = format!("ws://{addr}");
        let input = crate::models::EndpointType::WebSocket(WebSocketConfig::new(addr));
        let (output, handle) = LostOnce::start_route("ws_lost_once", input, 200).await;
        let mut client = raw_client(&url).await;
        let mut newcomers = 0;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while output.delivered().is_empty() {
                client.send(Message::text("x")).await.expect("disconnected");
                raw_client(&url).await;
                newcomers += 1;
                if newcomers == 6 {
                    output.recover();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the output must come back");
        assert!(newcomers > 5, "only {newcomers} while the output was away");
        assert_eq!(output.connects(), 3);
        handle.stop().await;
    }

    /// Stopped while the output is away, the route still closes its port and its connections.
    #[tokio::test]
    async fn a_route_stopped_without_an_output_closes_its_port() {
        use crate::test_utils::{LostOnce, get_free_port};
        let limit = std::time::Duration::from_secs(5);
        let addr = format!("127.0.0.1:{}", get_free_port());
        let url = format!("ws://{addr}");
        let input = crate::models::EndpointType::WebSocket(WebSocketConfig::new(addr.clone()));
        let (_, handle) = LostOnce::start_route("ws_lost_stop", input, 60_000).await;
        let mut client = raw_client(&url).await;
        client.send(Message::text("x")).await.unwrap();
        // A failed message gets no reply, so nothing tells when the output is gone.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        raw_client(&url).await;
        handle.stop().await;
        let joined = tokio::time::timeout(limit, handle.join()).await;
        joined.expect("the stop must not wait for the output").unwrap();
        let closed = tokio::time::timeout(limit, client.next()).await;
        let frame = closed.expect("still connected");
        assert!(!matches!(frame, Some(Ok(frame)) if !frame.is_close()));
        assert!(TcpStream::connect(&addr).await.is_err());
    }

    #[tokio::test]
    async fn a_dropped_listener_closes_its_idle_connections() {
        let consumer = listener_with(WebSocketConfig::new("127.0.0.1:0")).await;
        let mut client = raw_client(consumer.url()).await;
        // Let the listener finish the upgrade and wait for a frame.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(consumer);
        tokio::time::timeout(std::time::Duration::from_secs(5), client.next())
            .await
            .expect("the client is told that the listener is gone");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn a_direct_route_on_a_large_runtime_answers_and_stops() {
        use crate::{Route, models::Endpoint, models::EndpointType};
        async fn runtime_id(_: CanonicalMessage) -> Result<Handled, crate::HandlerError> {
            let id = tokio::spawn(async { tokio::runtime::Handle::current().id() });
            Ok(Handled::Publish(CanonicalMessage::from_vec(
                id.await.unwrap().to_string(),
            )))
        }
        let port = crate::test_utils::get_free_port();
        let input = EndpointType::WebSocket(WebSocketConfig::new(format!("127.0.0.1:{port}")));
        let route = Route::new(Endpoint::new(input), Endpoint::new_response());
        let handle = (route.with_handler(runtime_id).run("ws-large-runtime").await).unwrap();

        let mut client = raw_client(&format!("ws://127.0.0.1:{port}")).await;
        client.send(Message::text("ask")).await.unwrap();
        let reply = client.next().await.unwrap().unwrap();
        let caller = tokio::runtime::Handle::current().id().to_string();
        assert_eq!(reply.as_text(), Some(caller.as_str()));

        handle.stop().await;
        handle.join().await.unwrap();
        let closed = tokio::time::timeout(std::time::Duration::from_secs(5), client.next()).await;
        assert!(!matches!(closed.unwrap(), Some(Ok(_))));
        TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    }

    /// On one thread, so that both frames are there before the route reads.
    #[tokio::test]
    async fn a_failed_write_cancels_the_waiting_handler() {
        use crate::{Route, models::Endpoint, models::EndpointType};
        // However slow the machine is, the first reply is still held when the client resets.
        let hold_time = reply_buffer::TEST_HOLD_TIME.replace(std::time::Duration::MAX);
        let port = crate::test_utils::get_free_port();
        let client = Arc::new(std::sync::Mutex::new(None::<ClientWebSocketStream>));
        let (alive, cancelled) = tokio::sync::oneshot::channel::<()>();
        let alive = Arc::new(std::sync::Mutex::new(Some(alive)));
        let handler_client = client.clone();
        let handler = move |message: CanonicalMessage| {
            let (client, alive) = (handler_client.clone(), alive.clone());
            async move {
                if message.get_payload_str() == "answer" {
                    return Ok(Handled::Publish(message));
                }
                let _alive = alive.lock().unwrap().take();
                // Closed with a reset, so that writing the held reply fails.
                drop(client.lock().unwrap().take());
                std::thread::sleep(std::time::Duration::from_millis(50));
                std::future::pending().await
            }
        };
        let input = EndpointType::WebSocket(WebSocketConfig::new(format!("127.0.0.1:{port}")));
        let route = Route::new(Endpoint::new(input), Endpoint::new_response());
        let handle = (route.with_handler(handler).run("ws-failed-write").await).unwrap();

        let mut stream = raw_client(&format!("ws://127.0.0.1:{port}")).await;
        let tokio_websockets::MaybeTlsStream::Plain(tcp) = stream.get_ref() else {
            panic!("a plain connection");
        };
        tcp.set_zero_linger().unwrap();
        stream.feed(Message::text("answer")).await.unwrap();
        stream.feed(Message::text("wait")).await.unwrap();
        stream.flush().await.unwrap();
        *client.lock().unwrap() = Some(stream);

        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), cancelled).await;
        assert!(cancelled.expect("the handler is still running").is_err());
        handle.stop().await;
        handle.join().await.unwrap();
        reply_buffer::TEST_HOLD_TIME.set(hold_time);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_to_a_client_that_does_not_read_does_not_hold_the_commit() {
        const FRAMES: usize = 40;
        let mut consumer = listener_with(WebSocketConfig::new("127.0.0.1:0")).await;
        let mut client = raw_client(consumer.url()).await;
        for _ in 0..FRAMES {
            client
                .send(Message::text("ping".to_string()))
                .await
                .unwrap();
        }
        // More than the socket buffers and the reply queue hold together.
        let reply = CanonicalMessage::new(vec![0u8; 2 * 1024 * 1024], None)
            .with_metadata_kv("ws_message_type", "binary");
        let answer_all = async {
            let mut answered = 0;
            while answered < FRAMES {
                let batch = consumer.receive_batch(FRAMES).await.unwrap();
                let count = batch.messages.len();
                (batch.commit)(vec![MessageDisposition::Reply(reply.clone()); count])
                    .await
                    .unwrap();
                answered += count;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), answer_all)
            .await
            .expect("a client that does not read its replies must not stall the route");
        drop(client);
    }
}
