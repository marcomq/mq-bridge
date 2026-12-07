//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Redis Streams endpoint.
//!
//! Publishers `XADD` each message to a stream key. Consumers read through a
//! consumer group (`XREADGROUP` + per-message `XACK`) by default, or ephemerally
//! via `XREAD` from new messages when `subscriber_mode` is set.
//!
//! The payload is stored under the `payload` field and the mq-bridge message id
//! under `mqb_message_id`; every remaining metadata entry becomes its own field,
//! so messages stay readable by any other Redis client.

use crate::APP_NAME;
use crate::CanonicalMessage;
use crate::canonical_message::tracing_support::LazyMessageIds;
use crate::models::{CaRoots, RedisStreamsConfig};
use crate::traits::{
    BoxFuture, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, SentBatch,
};
use anyhow::anyhow;
use async_channel::{Receiver, Sender, bounded};
use async_trait::async_trait;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::streams::{
    StreamAutoClaimOptions, StreamAutoClaimReply, StreamReadOptions, StreamReadReply,
};
use redis::{AsyncCommands, IntoConnectionInfo};
use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{trace, warn};

/// The stream field used to carry the raw message payload.
const PAYLOAD_FIELD: &str = "payload";
/// The stream field used to carry the mq-bridge message id (hex).
const MESSAGE_ID_FIELD: &str = "mqb_message_id";

const DEFAULT_BLOCK_MS: u64 = 5000;
const DEFAULT_BUFFER: usize = 128;
/// Default idle time before a pending entry is reclaimed and redelivered.
const DEFAULT_REDELIVERY_MS: u64 = 60_000;
/// How long past `block_ms` the client waits for the reply to a blocking read.
const READ_GRACE: Duration = Duration::from_secs(5);

/// A blocking read answers after `block_ms`, far past redis-rs' 500 ms default. A read given
/// up client-side stays parked on the server and takes the next entries for nobody.
fn read_connection_config(block_ms: usize) -> ConnectionManagerConfig {
    let timeout = (block_ms > 0).then(|| Duration::from_millis(block_ms as u64) + READ_GRACE);
    ConnectionManagerConfig::new().set_response_timeout(timeout)
}

/// Ids of the entries this consumer holds, queued or in flight: the reclaim pass skips them.
type HeldIds = Arc<std::sync::Mutex<HashSet<String>>>;

/// The ids of one batch; gives them back to the reclaim pass once settled or dropped.
struct BatchIds {
    ids: Vec<String>,
    held: HeldIds,
}

impl Drop for BatchIds {
    fn drop(&mut self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        for id in &self.ids {
            held.remove(id);
        }
    }
}

fn open_client(config: &RedisStreamsConfig) -> anyhow::Result<redis::Client> {
    // redis 1.3's ConnectionInfo has no public auth setter, so credentials are
    // injected into the URL's userinfo when provided as separate config fields.
    let mut url = url_with_credentials(config);
    let tls = &config.tls;
    if tls.required {
        if let Some(rest) = url.strip_prefix("redis://") {
            url = format!("rediss://{rest}");
        }
    }
    let encrypted = url.starts_with("rediss://");
    crate::support::tls_check::warn_plaintext_credentials("redis_streams", &url, false, encrypted);
    let info = url
        .as_str()
        .into_connection_info()
        .map_err(|e| anyhow!("Invalid Redis URL: {}", e))?;
    if !encrypted {
        return redis::Client::open(info)
            .map_err(|e| anyhow!("Failed to open Redis client: {}", e));
    }

    if tls.accept_invalid_certs {
        tracing::warn!(
            "redis_streams ignores tls.accept_invalid_certs: the server certificate is always checked"
        );
    }
    let read = |field: &str, path: &str| {
        std::fs::read(path)
            .map_err(|e| anyhow!("Failed to read redis_streams tls.{field} '{path}': {e}"))
    };
    let root_cert = match tls.ca_roots() {
        CaRoots::Default | CaRoots::Bundled => None,
        CaRoots::Os => Some(crate::support::os_roots::os_roots_pem()?.into_bytes()),
        CaRoots::File(path) => Some(read("ca_file", path)?),
    };
    let client_tls = match (&tls.cert_file, &tls.key_file) {
        (Some(cert), Some(key)) => {
            let client_key = read("key_file", key)?;
            // The driver parses the key without a password.
            if client_key.windows(9).any(|window| window == b"ENCRYPTED") {
                return Err(anyhow!(
                    "redis_streams tls.key_file '{key}' is encrypted: tls.cert_password is not supported, decrypt the key first"
                ));
            }
            Some(redis::ClientTlsConfig {
                client_cert: read("cert_file", cert)?,
                client_key,
            })
        }
        (None, None) => None,
        _ => {
            return Err(anyhow!(
                "redis_streams tls needs both cert_file and key_file for a client certificate"
            ));
        }
    };
    redis::Client::build_with_tls(
        info,
        redis::TlsCertificates {
            client_tls,
            root_cert,
        },
    )
    .map_err(|e| anyhow!("Failed to open Redis client: {}", e))
}

/// Percent-encodes a userinfo component per RFC 3986, escaping every character
/// outside the unreserved set so reserved characters (`@`, `:`, `/`, ...) in
/// credentials can't corrupt URL parsing.
fn encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Injects `config.username`/`config.password` into the URL's userinfo. If the
/// URL already carries userinfo, or no credentials are configured, it is
/// returned unchanged. Credentials are percent-encoded so reserved characters
/// don't break URL parsing.
fn url_with_credentials(config: &RedisStreamsConfig) -> String {
    if config.username.is_none() && config.password.is_none() {
        return config.url.clone();
    }
    let Some(scheme_end) = config.url.find("://") else {
        return config.url.clone();
    };
    let (scheme, rest) = config.url.split_at(scheme_end + 3);
    let authority_end = rest.find('/').unwrap_or(rest.len());
    if rest[..authority_end].contains('@') {
        // Userinfo already present in the URL; leave it as the source of truth.
        return config.url.clone();
    }
    let user = config
        .username
        .as_deref()
        .map(encode_userinfo)
        .unwrap_or_default();
    let userinfo = match &config.password {
        Some(password) => format!("{}:{}@", user, encode_userinfo(password)),
        None => format!("{}@", user),
    };
    format!("{}{}{}", scheme, userinfo, rest)
}

// --- Publisher ---

pub struct RedisStreamsPublisher {
    conn: ConnectionManager,
    stream: String,
    maxlen: Option<usize>,
    approx_trim: bool,
}

impl RedisStreamsPublisher {
    pub async fn new(config: &RedisStreamsConfig) -> anyhow::Result<Self> {
        let stream = config
            .stream
            .clone()
            .ok_or_else(|| anyhow!("Stream key is required for Redis Streams publisher"))?;
        let client = open_client(config)?;
        let conn = ConnectionManager::new(client)
            .await
            .map_err(|e| anyhow!("Failed to connect to Redis: {}", e))?;
        Ok(Self {
            conn,
            stream,
            maxlen: config.maxlen,
            approx_trim: config.approx_trim.unwrap_or(true),
        })
    }
}

#[async_trait]
impl MessagePublisher for RedisStreamsPublisher {
    async fn send_batch(
        &self,
        mut messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        trace!(stream = %self.stream, count = messages.len(), message_ids = ?LazyMessageIds(&messages), "Publishing batch of Redis Streams messages");
        if messages.is_empty() {
            return Ok(SentBatch::Ack);
        }

        // XADD each message in one pipeline round trip.
        let mut pipe = redis::pipe();
        for message in &mut messages {
            // Source/provenance keys are per-hop context and must not be forwarded.
            message.strip_source_metadata();
            pipe.cmd("XADD").arg(&self.stream);
            if let Some(maxlen) = self.maxlen {
                pipe.arg("MAXLEN");
                if self.approx_trim {
                    pipe.arg("~");
                }
                pipe.arg(maxlen);
            }
            pipe.arg("*")
                .arg(PAYLOAD_FIELD)
                .arg(message.payload.as_ref())
                .arg(MESSAGE_ID_FIELD)
                .arg(format!("{:032x}", message.message_id));
            for (key, value) in message.metadata_iter() {
                // Never let a metadata key shadow the reserved fields; a duplicate
                // XADD field would overwrite the payload/id on read (last wins).
                if key == PAYLOAD_FIELD || key == MESSAGE_ID_FIELD {
                    continue;
                }
                pipe.arg(key).arg(value);
            }
        }

        let mut conn = self.conn.clone();
        pipe.query_async::<()>(&mut conn)
            .await
            .map_err(|e| PublisherError::Retryable(anyhow!("Redis XADD failed: {}", e)))?;
        Ok(SentBatch::Ack)
    }

    async fn status(&self) -> EndpointStatus {
        let mut conn = self.conn.clone();
        let healthy = redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .is_ok();
        EndpointStatus {
            healthy,
            target: self.stream.clone(),
            error: if healthy {
                None
            } else {
                Some("Redis PING failed".to_string())
            },
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// --- Consumer ---

struct StreamEntry {
    /// The native Redis stream entry id, used for `XACK` in group mode.
    id: String,
    msg: CanonicalMessage,
}

pub struct RedisStreamsConsumer {
    rx: Receiver<Result<StreamEntry, ConsumerError>>,
    ack_conn: ConnectionManager,
    stream: String,
    /// `Some` in consumer-group mode (entries are acked); `None` in subscriber mode.
    group: Option<String>,
    buffer: VecDeque<StreamEntry>,
    /// A read error met while filling a batch, returned by the next read.
    deferred_error: Option<ConsumerError>,
    held: HeldIds,
    /// Set by the route when `exit_on_empty`/`--drain` is active. Only then does an
    /// idle read time out into an empty batch; otherwise it blocks indefinitely
    /// (event-driven, no added latency) as a streaming source should.
    exit_on_empty: bool,
    /// Every consumer name this instance reads under, for the own-PEL health probe.
    consumer_names: Vec<String>,
    redelivery_ms: u64,
    /// Entries handed to the route, and entries the route has since settled
    /// (acked or nacked). Equal means nothing is in flight downstream.
    delivered: Arc<AtomicU64>,
    settled: Arc<AtomicU64>,
    /// When the "own PEL non-empty with nothing in flight" state was first seen.
    stuck_since: std::sync::Mutex<Option<Instant>>,
    /// While draining, the entries the route nacked: they stay pending until the reclaim
    /// pass redelivers them.
    nacked: Nacked,
    block_ms: u64,
}

/// Each nacked entry's latest nack and how often it was nacked.
type Nacked = Arc<std::sync::Mutex<HashMap<String, (Instant, u32)>>>;

/// How often a drain lets one entry be nacked before it fails, as the route's drain passes.
const DRAIN_MAX_NACKS: u32 = 10;

impl RedisStreamsConsumer {
    pub async fn new(config: &RedisStreamsConfig) -> anyhow::Result<Self> {
        let stream = config
            .stream
            .clone()
            .ok_or_else(|| anyhow!("Stream key is required for Redis Streams consumer"))?;
        let client = open_client(config)?;

        // A dedicated connection for the (blocking) reads, plus a separate one for
        // acks so an in-flight XREAD BLOCK never stalls XACK. Extra reader
        // connections (see `reader_connections`) are opened below from `client`.
        let block_ms = config.block_ms.unwrap_or(DEFAULT_BLOCK_MS) as usize;
        let read_config = read_connection_config(block_ms);
        let mut read_conn = ConnectionManager::new_with_config(client.clone(), read_config.clone())
            .await
            .map_err(|e| anyhow!("Failed to connect to Redis: {}", e))?;
        let ack_conn = ConnectionManager::new(client.clone())
            .await
            .map_err(|e| anyhow!("Failed to connect to Redis: {}", e))?;

        let count = config.internal_buffer_size.unwrap_or(DEFAULT_BUFFER).max(1);
        // 0 disables reclaiming; otherwise redeliver entries idle past this long.
        let redelivery_ms = config
            .redelivery_timeout_ms
            .unwrap_or(DEFAULT_REDELIVERY_MS);

        let group = if config.subscriber_mode {
            None
        } else {
            let group = config
                .group
                .clone()
                .unwrap_or_else(|| format!("{}-{}", APP_NAME, stream));
            // "$" reads only new messages; "0" replays the whole stream. Only takes
            // effect when the group is first created (BUSYGROUP is ignored below).
            let start_id = if config.read_from_start { "0" } else { "$" };
            let created: redis::RedisResult<()> = read_conn
                .xgroup_create_mkstream(&stream, &group, start_id)
                .await;
            match created {
                // BUSYGROUP: the group already exists, which is expected on restart.
                Err(e) if e.code() == Some("BUSYGROUP") => {}
                Err(e) => return Err(anyhow!("Failed to create Redis consumer group: {}", e)),
                Ok(()) if !config.read_from_start => {
                    let held: redis::RedisResult<u64> = redis::cmd("XLEN")
                        .arg(&stream)
                        .query_async(&mut read_conn)
                        .await;
                    if let Ok(entries @ 1..) = held {
                        warn!(
                            stream = %stream,
                            group = %group,
                            entries,
                            "The new Redis consumer group starts after the entries the stream already holds; set `read_from_start: true` to read them"
                        );
                    }
                }
                Ok(()) => {}
            }
            Some(group)
        };

        // A unique per-instance name by default. Entries stranded under an old
        // name (e.g. after a restart) are recovered by the XAUTOCLAIM pass below,
        // which reclaims idle pending entries across the whole group.
        let consumer_name = config.consumer_name.clone().unwrap_or_else(|| {
            format!("{}-{:032x}", APP_NAME, fast_uuid_v7::gen_id_with_sub_ms_4())
        });

        // Consumer-group mode can fan the reads out across several connections in
        // the same group: Redis load-balances `>` deliveries across the distinct
        // per-connection consumer names, and per-entry XACK stays order-independent.
        // Subscriber mode reads via XREAD from a shared cursor, which every
        // connection would see identically, so it stays single-connection.
        let readers = if group.is_some() {
            config.reader_connections.unwrap_or(1).max(1)
        } else {
            1
        };
        // Give each reader room to stage a full COUNT batch without stalling on a
        // slow drain, so the connections actually make progress in parallel.
        let (tx, rx) =
            bounded::<Result<StreamEntry, ConsumerError>>(count.saturating_mul(readers).max(count));

        let held = HeldIds::default();
        let mut consumer_names = Vec::with_capacity(readers);
        for i in 0..readers {
            // Reader 0 reuses the connection the group was created on; the rest get
            // their own so one reader's blocking XREAD never stalls a sibling.
            let read_conn = if i == 0 {
                read_conn.clone()
            } else {
                ConnectionManager::new_with_config(client.clone(), read_config.clone())
                    .await
                    .map_err(|e| anyhow!("Failed to connect to Redis: {}", e))?
            };
            // Distinct names per connection so the group load-balances across them.
            let consumer_name = if readers == 1 {
                consumer_name.clone()
            } else {
                format!("{}-{}", consumer_name, i)
            };
            consumer_names.push(consumer_name.clone());
            // Only one reader runs the reclaim pass, to avoid N-way XAUTOCLAIM contention.
            // It gets its own connection: XAUTOCLAIM must not share the multiplexed
            // connection that is parked in `XREAD BLOCK`, or the claim can succeed
            // server-side while the reply times out client-side, stranding the entries
            // in this consumer's PEL with their idle time reset on every retry.
            let reclaim_conn = if i == 0 && group.is_some() && redelivery_ms > 0 {
                Some(
                    ConnectionManager::new(client.clone())
                        .await
                        .map_err(|e| anyhow!("Failed to connect to Redis: {}", e))?,
                )
            } else {
                None
            };
            spawn_stream_reader(ReaderCtx {
                read_conn,
                reclaim_conn,
                stream: stream.clone(),
                group: group.clone(),
                consumer_name,
                count,
                block_ms,
                redelivery_ms,
                held: held.clone(),
                tx: tx.clone(),
            });
        }
        drop(tx);

        Ok(Self {
            rx,
            ack_conn,
            stream,
            group,
            buffer: VecDeque::new(),
            deferred_error: None,
            held,
            exit_on_empty: false,
            consumer_names,
            redelivery_ms,
            delivered: Arc::new(AtomicU64::new(0)),
            settled: Arc::new(AtomicU64::new(0)),
            stuck_since: std::sync::Mutex::new(None),
            nacked: Nacked::default(),
            block_ms: block_ms as u64,
        })
    }
}

impl RedisStreamsConsumer {
    /// Detects entries stuck in *this* consumer's own PEL: claimed from the group but
    /// never delivered onward. That state is unreachable in normal operation — every
    /// entry we own is either buffered here, in flight downstream, or waiting to be
    /// reclaimed — so once it persists it means the reader has wedged. It used to be
    /// invisible, with the route reporting a healthy idle consumer forever.
    ///
    /// Returns the error message when stalled. Requires reclaiming to be enabled;
    /// with `redelivery_timeout_ms: 0` a permanently pending entry is the configured
    /// behaviour, not a fault.
    async fn stalled_own_pending(&self, conn: &mut ConnectionManager) -> Option<String> {
        let clear = || *self.stuck_since.lock().unwrap() = None;
        let Some(group) = &self.group else {
            return None;
        };
        // Anything queued locally, or still unsettled downstream, is progress.
        if self.redelivery_ms == 0
            || !self.buffer.is_empty()
            || !self.rx.is_empty()
            || self.delivered.load(Ordering::Relaxed) != self.settled.load(Ordering::Relaxed)
        {
            clear();
            return None;
        }

        let mut pending = 0usize;
        for name in &self.consumer_names {
            let reply: redis::RedisResult<redis::streams::StreamPendingCountReply> = conn
                .xpending_consumer_count(&self.stream, group, "-", "+", 1, name)
                .await;
            match reply {
                Ok(reply) => pending += reply.ids.len(),
                // Can't tell; leave the verdict to the next poll.
                Err(_) => return None,
            }
        }
        if pending == 0 {
            clear();
            return None;
        }

        // Grace period: a nacked entry legitimately sits in our PEL until the
        // reclaim pass redelivers it, which takes up to redelivery_ms.
        let grace = Duration::from_millis(self.redelivery_ms.saturating_mul(2)).max(TEN_SECONDS);
        let mut stuck_since = self.stuck_since.lock().unwrap();
        let since = stuck_since.get_or_insert_with(Instant::now);
        if since.elapsed() < grace {
            return None;
        }
        Some(format!(
            "Redis consumer stalled: entries pending under this consumer's own name in group '{}' \
             with nothing in flight for {:?}",
            group,
            since.elapsed()
        ))
    }
}

const TEN_SECONDS: Duration = Duration::from_secs(10);

impl RedisStreamsConsumer {
    /// An idle drain is only empty once no entry it nacked is still pending under its own
    /// name. The reclaim pass redelivers one only after `redelivery_ms` idle, between two
    /// blocking reads, so the drain waits that long after the latest nack. It fails when an
    /// entry does not come back, or keeps coming back only to be nacked again.
    async fn drain_must_wait(&mut self) -> Result<bool, ConsumerError> {
        let Some(group) = self.group.as_deref() else {
            return Ok(false);
        };
        let (latest, most) = {
            let nacked = self.nacked.lock().unwrap_or_else(|e| e.into_inner());
            let Some(latest) = nacked.values().map(|(at, _)| *at).max() else {
                return Ok(false);
            };
            (latest, nacked.values().map(|(_, n)| *n).max().unwrap_or(0))
        };
        if most >= DRAIN_MAX_NACKS {
            return Err(ConsumerError::Permanent(anyhow!(
                "Redis drain of '{}' gave up on an entry nacked {most} times",
                self.stream
            )));
        }
        // A batch still in flight may nack more; the wait starts once it settled.
        if self.delivered.load(Ordering::Relaxed) != self.settled.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let mut conn = self.ack_conn.clone();
        let mut pending = false;
        for name in &self.consumer_names {
            let reply: redis::RedisResult<redis::streams::StreamPendingCountReply> = conn
                .xpending_consumer_count(&self.stream, group, "-", "+", 1, name)
                .await;
            // Can't tell: wait, up to the deadline.
            if reply.map_or(true, |reply| !reply.ids.is_empty()) {
                pending = true;
                break;
            }
        }
        if !pending {
            self.nacked.lock().unwrap_or_else(|e| e.into_inner()).clear();
            return Ok(false);
        }
        if self.redelivery_ms == 0 {
            return Err(ConsumerError::Permanent(anyhow!(
                "Redis drain of '{}' ends with nacked entries pending, which \
                 `redelivery_timeout_ms: 0` never redelivers",
                self.stream
            )));
        }
        let interval = self.redelivery_ms.min(self.block_ms).max(1000);
        let wait = Duration::from_millis(self.redelivery_ms + interval + self.block_ms) + READ_GRACE;
        if latest.elapsed() < wait {
            trace!(stream = %self.stream, "Redis drain idle, waiting for nacked entries to be reclaimed");
            return Ok(true);
        }
        Err(ConsumerError::Permanent(anyhow!(
            "Redis drain of '{}' ends with nacked entries still pending {wait:?} after the last nack",
            self.stream
        )))
    }
}

/// Parameters for a single background stream-reader task.
struct ReaderCtx {
    read_conn: ConnectionManager,
    /// Dedicated connection for the XAUTOCLAIM reclaim pass; `Some` on the one
    /// reader that runs it. Never shared with the blocking read connection.
    reclaim_conn: Option<ConnectionManager>,
    stream: String,
    /// `Some` in consumer-group mode; `None` in subscriber mode.
    group: Option<String>,
    consumer_name: String,
    count: usize,
    block_ms: usize,
    redelivery_ms: u64,
    held: HeldIds,
    tx: Sender<Result<StreamEntry, ConsumerError>>,
}

/// Spawns a background task that reads stream entries (via `XREADGROUP` in group
/// mode, or `XREAD` in subscriber mode) and forwards them to the consumer channel.
fn spawn_stream_reader(ctx: ReaderCtx) {
    let ReaderCtx {
        mut read_conn,
        mut reclaim_conn,
        stream: task_stream,
        group: task_group,
        consumer_name,
        count,
        block_ms,
        redelivery_ms,
        held,
        tx,
    } = ctx;
    tokio::spawn(async move {
        // In subscriber mode we track the last delivered id ("$" = new only).
        let mut last_id = String::from("$");
        // Check for reclaimable entries on the read cadence; eligibility is
        // still gated by redelivery_ms of idleness on the server side.
        let reclaim_interval = Duration::from_millis(redelivery_ms.min(block_ms as u64).max(1000));
        let mut last_reclaim: Option<Instant> = None;
        // XAUTOCLAIM cursor, carried across passes so we don't rescan the
        // same pending entries each time; "0-0" restarts a full scan.
        let mut reclaim_cursor = String::from("0-0");
        loop {
            if tx.is_closed() {
                return; // consumer dropped
            }
            // Redeliver entries left pending past redelivery_ms (Nacked, or
            // orphaned by a crashed/renamed consumer) via XAUTOCLAIM.
            if last_reclaim.is_none_or(|t| t.elapsed() >= reclaim_interval) {
                last_reclaim = Some(Instant::now());
                if let (Some(group), Some(conn)) = (&task_group, reclaim_conn.as_mut()) {
                    // Page until the scan is through, or a drain ends with entries left pending.
                    loop {
                        let claim_opts = StreamAutoClaimOptions::default().count(count);
                        let claimed: redis::RedisResult<StreamAutoClaimReply> = conn
                            .xautoclaim_options(
                                &task_stream,
                                group,
                                &consumer_name,
                                redelivery_ms as usize,
                                &reclaim_cursor,
                                claim_opts,
                            )
                            .await;
                        match claimed {
                            Ok(reply) => {
                                // Advance the cursor; the server returns "0-0"
                                // once the pending set has been fully scanned.
                                reclaim_cursor = reply.next_stream_id;
                                // An entry a slow sink still holds is not delivered twice.
                                let mut claimed = reply.claimed;
                                {
                                    let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
                                    claimed.retain(|entry| held.insert(entry.id.clone()));
                                }
                                for entry in claimed {
                                    let stream_entry = parse_entry(entry.id, entry.map);
                                    if tx.send(Ok(stream_entry)).await.is_err() {
                                        return; // consumer dropped
                                    }
                                }
                                if reclaim_cursor == "0-0" {
                                    break;
                                }
                            }
                            // Transient; a hard error surfaces on the read below. Warn
                            // anyway: a claim that fails after the server applied it
                            // leaves entries pending under this consumer, and silence
                            // makes that indistinguishable from an idle stream.
                            Err(e) => {
                                warn!(stream = %task_stream, error = %e, "Redis XAUTOCLAIM failed");
                                break;
                            }
                        }
                    }
                }
            }

            let mut opts = StreamReadOptions::default().count(count).block(block_ms);
            let read_ids: Vec<&str> = match &task_group {
                Some(group) => {
                    opts = opts.group(group, &consumer_name);
                    vec![">"]
                }
                None => vec![last_id.as_str()],
            };

            // Dropping the read with the consumer closes the connection, so the server
            // gives no entries to a reader nobody listens to.
            let streams = [&task_stream];
            let reply: redis::RedisResult<Option<StreamReadReply>> = tokio::select! {
                biased;
                _ = tx.closed() => return,
                reply = read_conn.xread_options(&streams, read_ids.as_slice(), &opts) => reply,
            };

            match reply {
                Ok(Some(reply)) => {
                    if task_group.is_some() {
                        let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
                        for key in &reply.keys {
                            held.extend(key.ids.iter().map(|entry| entry.id.clone()));
                        }
                    }
                    for key in reply.keys {
                        for entry in key.ids {
                            if task_group.is_none() {
                                last_id = entry.id.clone();
                            }
                            let stream_entry = parse_entry(entry.id, entry.map);
                            if tx.send(Ok(stream_entry)).await.is_err() {
                                return; // consumer dropped
                            }
                        }
                    }
                }
                // BLOCK timeout with no data — just poll again.
                Ok(None) => {}
                Err(e) => {
                    if tx
                        .send(Err(ConsumerError::Connection(anyhow!(
                            "Redis XREAD failed: {}",
                            e
                        ))))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    // Avoid a hot error loop while disconnected.
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }
    });
}

/// Reconstructs a [`CanonicalMessage`] from a Redis stream entry's field map.
fn parse_entry(id: String, map: HashMap<String, redis::Value>) -> StreamEntry {
    let mut payload = Vec::new();
    let mut message_id = None;
    let mut metadata = Vec::new();

    for (key, value) in map {
        if key == PAYLOAD_FIELD {
            payload = redis::from_redis_value::<Vec<u8>>(value).unwrap_or_default();
        } else if key == MESSAGE_ID_FIELD {
            if let Ok(s) = redis::from_redis_value::<String>(value) {
                if let Ok(n) = u128::from_str_radix(&s, 16) {
                    message_id = Some(n);
                }
            }
        } else if let Ok(s) = redis::from_redis_value::<String>(value) {
            metadata.push((key, s));
        }
    }

    let mut msg = CanonicalMessage::new(payload, message_id);
    msg.extend_received_metadata(metadata);
    // Opt-in via the MQB_SOURCE_METADATA env var; off by default.
    if crate::canonical_message::source_metadata_enabled() {
        msg.set_metadata("mqb.src.redis_stream_id", &id);
    }
    StreamEntry { id, msg }
}

#[async_trait]
impl MessageConsumer for RedisStreamsConsumer {
    // Redis acks each entry individually via XACK, so commits are order-independent.
    fn commit_requires_order(&self) -> bool {
        false
    }

    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        if max_messages == 0 {
            return Ok(ReceivedBatch {
                messages: Vec::new(),
                commit: Box::new(|_| Box::pin(async { Ok(()) })),
            });
        }

        if self.buffer.is_empty() {
            if let Some(error) = self.deferred_error.take() {
                return Err(error);
            }
            // Drain mode times out into an empty batch (async_channel recv is cancel-safe,
            // so no entry is lost); streaming blocks indefinitely for the first entry.
            let res = loop {
                match crate::traits::drain_gated(self.exit_on_empty, self.rx.recv()).await {
                    Some(res) => break res,
                    None if self.drain_must_wait().await? => {}
                    None => return Ok(ReceivedBatch::empty()),
                }
            };
            let entry = res.map_err(|_| ConsumerError::EndOfStream)??;
            self.buffer.push_back(entry);
        }

        // Greedily drain whatever else is already buffered, up to max_messages.
        while self.buffer.len() < max_messages {
            match self.rx.try_recv() {
                Ok(Ok(entry)) => self.buffer.push_back(entry),
                Ok(Err(error)) => {
                    self.deferred_error = Some(error);
                    break;
                }
                Err(_) => break,
            }
        }

        let mut messages = Vec::with_capacity(max_messages);
        let mut ids = Vec::with_capacity(max_messages);
        while messages.len() < max_messages {
            if let Some(entry) = self.buffer.pop_front() {
                ids.push(entry.id);
                messages.push(entry.msg);
            } else {
                break;
            }
        }

        trace!(stream = %self.stream, count = messages.len(), message_ids = ?LazyMessageIds(&messages), "Received batch of Redis Streams messages");

        self.delivered
            .fetch_add(messages.len() as u64, Ordering::Relaxed);

        let group = self.group.clone();
        let stream = self.stream.clone();
        let mut ack_conn = self.ack_conn.clone();
        let settled = self.settled.clone();
        let nacked = self.exit_on_empty.then(|| self.nacked.clone());
        let batch_ids = BatchIds {
            ids,
            held: self.held.clone(),
        };
        let commit = Box::new(move |dispositions: Vec<MessageDisposition>| {
            Box::pin(async move {
                let batch_ids = batch_ids;
                settled.fetch_add(dispositions.len() as u64, Ordering::Relaxed);
                // Subscriber mode has no group and therefore nothing to ack.
                let Some(group) = group else {
                    return Ok(());
                };
                if let Some(nacked) = &nacked {
                    let now = Instant::now();
                    let mut nacked = nacked.lock().unwrap_or_else(|e| e.into_inner());
                    for (id, disposition) in batch_ids.ids.iter().zip(&dispositions) {
                        if matches!(disposition, MessageDisposition::Nack) {
                            let (at, count) = nacked.entry(id.clone()).or_insert((now, 0));
                            (*at, *count) = (now, *count + 1);
                        } else {
                            nacked.remove(id);
                        }
                    }
                }
                // Ack successfully handled entries; Nacked ones stay pending so the
                // group can redeliver them (e.g. via XAUTOCLAIM) later.
                let ack_ids: Vec<&str> = batch_ids
                    .ids
                    .iter()
                    .map(String::as_str)
                    .zip(dispositions)
                    .filter_map(|(id, disposition)| match disposition {
                        MessageDisposition::Ack | MessageDisposition::Reply(_) => Some(id),
                        MessageDisposition::Nack => None,
                    })
                    .collect();
                if !ack_ids.is_empty() {
                    ack_conn
                        .xack::<_, _, _, ()>(&stream, &group, &ack_ids)
                        .await
                        .map_err(|e| anyhow!("Redis XACK failed: {}", e))?;
                }
                Ok(())
            }) as BoxFuture<'static, anyhow::Result<()>>
        });

        Ok(ReceivedBatch { messages, commit })
    }

    async fn status(&self) -> EndpointStatus {
        let mut conn = self.ack_conn.clone();
        let healthy = redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .is_ok();
        if !healthy {
            return EndpointStatus {
                healthy,
                target: self.stream.clone(),
                pending: Some(self.buffer.len() + self.rx.len()),
                error: Some("Redis PING failed".to_string()),
                ..Default::default()
            };
        }
        let stalled = self.stalled_own_pending(&mut conn).await;
        EndpointStatus {
            healthy: stalled.is_none(),
            target: self.stream.clone(),
            pending: Some(self.buffer.len() + self.rx.len()),
            error: stalled,
            ..Default::default()
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TlsConfig;

    fn is_tls(client: &redis::Client) -> bool {
        matches!(
            client.get_connection_info().addr(),
            redis::ConnectionAddr::TcpTls { .. }
        )
    }

    #[test]
    fn tls_required_turns_a_redis_url_into_a_tls_connection() {
        let plain = RedisStreamsConfig::new("redis://localhost:6379");
        assert!(!is_tls(&open_client(&plain).unwrap()));

        let required = plain.with_tls(TlsConfig {
            required: true,
            ..TlsConfig::new()
        });
        assert!(is_tls(&open_client(&required).unwrap()));
    }

    #[test]
    fn a_ca_file_that_cannot_be_read_is_reported_with_its_path() {
        let config = RedisStreamsConfig::new("rediss://localhost:6379")
            .with_tls(TlsConfig::new().with_ca_file("/nonexistent/ca.pem"));
        let error = open_client(&config).unwrap_err().to_string();
        assert!(
            error.contains("tls.ca_file '/nonexistent/ca.pem'"),
            "{error}"
        );
    }

    #[test]
    fn a_client_certificate_needs_its_key() {
        let mut tls = TlsConfig::new();
        tls.cert_file = Some("/client.pem".to_string());
        let config = RedisStreamsConfig::new("rediss://localhost:6379").with_tls(tls);
        let error = open_client(&config).unwrap_err().to_string();
        assert!(error.contains("both cert_file and key_file"), "{error}");
    }

    #[test]
    fn an_encrypted_client_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("client.key");
        std::fs::write(&key, "-----BEGIN ENCRYPTED PRIVATE KEY-----\n").unwrap();
        let mut tls = TlsConfig::new();
        tls.cert_file = Some("/client.pem".to_string());
        tls.key_file = Some(key.to_string_lossy().into_owned());
        let config = RedisStreamsConfig::new("rediss://localhost:6379").with_tls(tls);
        let error = open_client(&config).unwrap_err().to_string();
        assert!(error.contains("is encrypted"), "{error}");
    }

    fn bulk(s: &str) -> redis::Value {
        redis::Value::BulkString(s.as_bytes().to_vec())
    }

    #[test]
    fn parse_entry_reads_payload_and_message_id() {
        let mut map = HashMap::new();
        map.insert(PAYLOAD_FIELD.to_string(), bulk("hello"));
        map.insert(
            MESSAGE_ID_FIELD.to_string(),
            bulk("0000000000000000000000000000002a"),
        );
        map.insert("user_key".to_string(), bulk("kept"));

        let entry = parse_entry("1-0".to_string(), map);
        assert_eq!(entry.msg.payload.as_ref(), b"hello");
        assert_eq!(entry.msg.message_id, 0x2a);
        assert_eq!(entry.msg.get_metadata("user_key"), Some("kept"));
        // Reserved fields never leak into user metadata.
        assert!(!entry.msg.has_metadata(PAYLOAD_FIELD));
        assert!(!entry.msg.has_metadata(MESSAGE_ID_FIELD));
    }

    #[test]
    fn parse_entry_strips_spoofed_source_metadata() {
        let mut map = HashMap::new();
        map.insert(PAYLOAD_FIELD.to_string(), bulk("body"));
        map.insert("mqb.src.kafka_offset".to_string(), bulk("999"));
        map.insert("user_key".to_string(), bulk("kept"));

        let entry = parse_entry("2-0".to_string(), map);
        assert!(!entry.msg.has_metadata("mqb.src.kafka_offset"));
        assert_eq!(entry.msg.get_metadata("user_key"), Some("kept"));
    }

    #[test]
    fn parse_entry_without_message_id_gets_generated_id() {
        let mut map = HashMap::new();
        map.insert(PAYLOAD_FIELD.to_string(), bulk("body"));
        let entry = parse_entry("3-0".to_string(), map);
        // CanonicalMessage::new assigns a uuid v7 when none is provided.
        assert_ne!(entry.msg.message_id, 0);
    }
}
