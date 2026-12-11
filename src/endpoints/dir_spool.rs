//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Directory spool: a crash-safe FIFO queue whose backing store is a directory.
//!
//! Each message becomes a *chunk* — a payload file holding the raw
//! [`CanonicalMessage::payload`] bytes plus an optional JSON sidecar holding its metadata.
//! Chunks are named so lexical order is queue order, written through a `.tmp` name and
//! renamed into place, and (on the reading side) deleted once acknowledged. That is enough
//! to decouple a fast producer from a slow consumer across a process or language boundary
//! with no broker and no shared memory: the producer can finish and exit while the consumer
//! is still draining, and a crash on either side leaves the directory readable.
//!
//! One directory takes one producer and one consumer *at a time*. Each side holds a pid
//! lock — `producer_file` and `consumer_file`, by default `PRODUCER` and `CONSUMER` — for as
//! long as the endpoint lives, which keeps a second instance in the same role out; a lock
//! whose owner is gone is broken by the next start, so a crash leaves a directory that is
//! readable *and* reusable. Production itself may span several producers in turn, so the end
//! of the stream is a separate signal: the `done_file` sentinel, written by the last
//! producer as it closes and cleared by any producer that opens the spool again.
//!
//! The `file` endpoint is the sibling for a *stream* of delimited records in one file; this
//! one is for a *queue* of arbitrarily large opaque blobs, where the delimiter framing and
//! the single-writer append point would both get in the way.
//!
//! None of this is new. Spooling — buffering plus a queue, so a fast producer hands work off
//! and a slow consumer drains it at its own pace — is the 1960s answer to this problem, and
//! the print spooler is its canonical form. `dir_spool` follows it in making the directory
//! the queue, in copying data into the spool rather than referencing it in place (the BSD
//! choice rather than the System V one, and what lets the producer exit while the consumer
//! drains), and in keeping control information in a file of its own — the payload/sidecar
//! split. It differs in having no privileged daemon to serialize access, which is why
//! exclusion is a pair of pid locks instead, and why a chunk's states are implicit in the
//! filesystem rather than owned by a supervisor. The vocabulary maps: a NonStop spooler's
//! *collector* is this publisher, its *print process* this consumer, its *perusal process* a
//! `drain_on_read: false` reader, and `PRINTCOMPLETE` the ack that deletes a chunk. See
//! `docs/CONFIGURATION.md` (Directory spool → Further reading) for the sources.

use crate::models::{DirSpoolConfig, SpoolFsync};
use crate::traits::{
    BoxFuture, ConsumerError, DisconnectOutcome, MessageConsumer, MessageDisposition,
    MessagePublisher, PublisherError, ReceivedBatch, SentBatch,
};
use crate::{CanonicalMessage, Metadata};
use anyhow::Context;
use async_trait::async_trait;
use std::any::Any;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tracing::{debug, trace, warn};

/// Suffix of a chunk that is still being written. Never handed to a consumer.
const STAGING_SUFFIX: &str = ".tmp";

/// How many chunk names one directory scan keeps for later batches. A backlog is drained in
/// `ceil(depth / this)` scans rather than one scan per batch, and the cache costs about a
/// name per entry — a few megabytes at this size — no matter how deep the directory is.
const READY_CACHE_CAPACITY: usize = 65_536;

/// How many times one chunk may fail to read before it is set aside. A chunk that cannot be
/// read stays at the head of the listing, so without a bound a single unreadable file holds
/// the queue there for as long as the consumer lives.
const MAX_CHUNK_READ_FAILURES: u32 = 3;

/// How long the end of the queue waits for delivered chunks to be settled.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Delivered batches whose commit has not finished.
#[derive(Debug, Default)]
struct Unsettled {
    count: AtomicUsize,
    settled: AtomicU64,
    changed: tokio::sync::Notify,
}

/// Settles one delivered batch when dropped. Chunks still in `pending` were neither acked
/// nor nacked, so they are released for redelivery.
struct SettleGuard {
    pending: VecDeque<String>,
    claimed: Arc<StdMutex<HashSet<String>>>,
    requeued: Arc<StdMutex<Vec<String>>>,
    unsettled: Arc<Unsettled>,
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            let mut claimed = self.claimed.lock().unwrap_or_else(|e| e.into_inner());
            for base in &self.pending {
                claimed.remove(base);
            }
            drop(claimed);
            self.requeued
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(self.pending.drain(..));
        }
        self.unsettled.settled.fetch_add(1, Ordering::SeqCst);
        self.unsettled.count.fetch_sub(1, Ordering::SeqCst);
        self.unsettled.changed.notify_waiters();
    }
}

/// Metadata key carrying the chunk's base name (its position in the queue).
const SRC_CHUNK_KEY: &str = "mqb.src.spool_chunk";
/// Metadata key carrying the spool directory the chunk was read from.
const SRC_PATH_KEY: &str = "mqb.src.spool_path";

// --- Naming ---

/// Renders `pattern` for one chunk. Recognises `{seq}`, `{seq:0N}` / `{seq:0Nd}`,
/// `{timestamp}` (unix millis) and `{message_id}`; anything else is copied through, so an
/// unknown placeholder shows up in the file name rather than being silently dropped.
fn render_name(pattern: &str, seq: u64, message_id: u128) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            // Unterminated brace: the rest is literal.
            out.push_str(&rest[open..]);
            return out;
        };
        let token = &after[..close];
        match render_placeholder(token, seq, message_id) {
            Some(value) => out.push_str(&value),
            None => {
                out.push('{');
                out.push_str(token);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

fn render_placeholder(token: &str, seq: u64, message_id: u128) -> Option<String> {
    let (name, spec) = match token.split_once(':') {
        Some((name, spec)) => (name, Some(spec)),
        None => (token, None),
    };
    match name {
        "seq" => Some(match spec {
            // `6`, `06` and `06d` all mean "zero-pad to six" — the leading zero is the
            // format-spec fill and the trailing `d` the printf conversion, and the issue's
            // example used both. An unparseable width pads to nothing rather than failing:
            // a bad name is easier to spot than a route that will not start.
            Some(spec) => {
                let width: usize = spec
                    .trim_end_matches('d')
                    .trim_start_matches('0')
                    .parse()
                    .unwrap_or(0);
                format!("{seq:0width$}")
            }
            None => seq.to_string(),
        }),
        "timestamp" => Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
                .to_string(),
        ),
        "message_id" => Some(crate::canonical_message::format_message_id(message_id)),
        _ => None,
    }
}

/// The leading run of digits in `name`, which is the chunk's sequence number under any
/// pattern that keeps `{seq}` first. Used to resume numbering after a restart.
///
/// Takes the chunk's whole relative path, with the shard separators stripped: sharding moves
/// the leading digits of the sequence into directory names, so `000/001/234` is chunk 1234
/// and its file name alone would read as 234.
fn leading_sequence(name: &str) -> Option<u64> {
    let digits: String = name
        .chars()
        .filter(|c| *c != '/')
        .take_while(char::is_ascii_digit)
        .collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

/// A chunk's identity: its path relative to the spool root, which is the file's base name
/// in a flat spool and `shard/.../name` in a sharded one.
fn join_base(prefix: &str, stem: &str) -> String {
    if prefix.is_empty() {
        stem.to_string()
    } else {
        format!("{prefix}/{stem}")
    }
}

// --- Sharding ---

/// How chunks are spread over subdirectories, so that no one directory holds a stream's
/// worth of files.
///
/// The leading characters of the rendered name — which the pattern guarantees are sequence
/// digits — become directory names, and the rest names the file: depth 2 width 3 turns
/// `000000001` into `000/000/001`. Lexical order over the whole relative path is unchanged,
/// so it is still queue order, and every directory holds at most `10^width` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sharding {
    depth: usize,
    width: usize,
}

impl Sharding {
    /// The configured sharding, or `None` when chunks go straight into the spool.
    fn from_config(config: &DirSpoolConfig) -> Option<Self> {
        (config.shard_depth > 0 && config.shard_width > 0).then_some(Self {
            depth: config.shard_depth,
            width: config.shard_width,
        })
    }

    /// How many leading characters of a name the directories consume.
    const fn prefix_len(self) -> usize {
        self.depth * self.width
    }

    /// Splits `name` into its shard path, e.g. `000000001` -> `000/000/001`.
    ///
    /// A name too short to shard is returned unchanged. The pattern check in
    /// [`validate_sharding`] is what keeps that from happening for real chunks; here it only
    /// means a caller cannot produce a path outside the spool.
    fn path_for(self, name: &str) -> String {
        if name.len() <= self.prefix_len() {
            return name.to_string();
        }
        let mut out = String::with_capacity(name.len() + self.depth);
        for level in 0..self.depth {
            out.push_str(&name[level * self.width..(level + 1) * self.width]);
            out.push('/');
        }
        out.push_str(&name[self.prefix_len()..]);
        out
    }
}

/// Checks that `naming_pattern` can be sharded as configured.
///
/// Sharding cuts the directory names out of the front of every rendered name, so that front
/// has to be the same width for every chunk — otherwise chunk 999 and chunk 1000 would land
/// at different depths and lexical order would stop being queue order. A zero-padded `{seq}`
/// at the start of the pattern is what guarantees it, and it has to be wide enough to leave
/// at least one character for the file itself.
fn validate_sharding(config: &DirSpoolConfig) -> anyhow::Result<()> {
    let Some(sharding) = Sharding::from_config(config) else {
        // `shard_width: 0` with a depth set is a mistake worth naming rather than ignoring.
        if config.shard_depth > 0 {
            return Err(anyhow::anyhow!(
                "dir_spool 'shard_width' must be at least 1 when 'shard_depth' is set"
            ));
        }
        return Ok(());
    };
    let seq_width = leading_seq_width(&config.naming_pattern).ok_or_else(|| {
        anyhow::anyhow!(
            "dir_spool 'naming_pattern' must start with a zero-padded sequence, like \
             '{{seq:09}}', to be sharded; '{}' does not, so its chunks would not all shard \
             to the same depth",
            config.naming_pattern
        )
    })?;
    if seq_width <= sharding.prefix_len() {
        return Err(anyhow::anyhow!(
            "dir_spool 'naming_pattern' pads the sequence to {seq_width} digits, but \
             'shard_depth' {} x 'shard_width' {} takes {} of them and at least one has to be \
             left for the file name. Widen the padding or shard less deeply.",
            sharding.depth,
            sharding.width,
            sharding.prefix_len()
        ));
    }
    Ok(())
}

/// The padded width of a `{seq:0N}` placeholder at the very start of `pattern`, or `None`
/// when the pattern does not start with one.
fn leading_seq_width(pattern: &str) -> Option<usize> {
    leading_seq(pattern).flatten()
}

/// How `pattern` opens: `Some(Some(width))` for a zero-padded `{seq:0N}`, `Some(None)` for a
/// bare `{seq}`, and `None` when it does not start with the sequence at all.
fn leading_seq(pattern: &str) -> Option<Option<usize>> {
    let token = pattern.strip_prefix('{')?;
    let close = token.find('}')?;
    let (name, spec) = match token[..close].split_once(':') {
        Some((name, spec)) => (name, Some(spec)),
        None => (&token[..close], None),
    };
    if name != "seq" {
        return None;
    }
    let Some(spec) = spec else {
        return Some(None);
    };
    let width: usize = spec
        .trim_end_matches('d')
        .trim_start_matches('0')
        .parse()
        .ok()?;
    Some((width > 0).then_some(width))
}

/// Strips `.<suffix>` from `name`, returning the chunk's base name.
fn chunk_base<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    name.strip_suffix(suffix)
        .and_then(|stem| stem.strip_suffix('.'))
}

/// Creates `path`'s directory and returns it, so both sides can be pointed at a spool that
/// does not exist yet without ordering the two processes.
async fn ensure_directory(path: &str) -> anyhow::Result<PathBuf> {
    let dir = PathBuf::from(path);
    fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("Failed to create dir_spool directory: {path}"))?;
    Ok(dir)
}

/// Writes `body` to `path`, fsyncing it — unless `fsync` is off — so the bytes survive a
/// crash that follows the rename. When `atomic`, the write lands on a `.tmp` sibling that is
/// renamed into place only once complete, so a reader listing the directory never observes a
/// partial chunk.
async fn write_chunk_file(
    path: &Path,
    body: &[u8],
    atomic: bool,
    fsync: SpoolFsync,
) -> anyhow::Result<()> {
    let target = if atomic {
        let mut staging = path.as_os_str().to_os_string();
        staging.push(STAGING_SUFFIX);
        PathBuf::from(staging)
    } else {
        path.to_path_buf()
    };
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&target)
        .await
        .with_context(|| format!("Failed to open dir_spool chunk {}", target.display()))?;
    file.write_all(body)
        .await
        .with_context(|| format!("Failed to write dir_spool chunk {}", target.display()))?;
    if matches!(fsync, SpoolFsync::Chunk) {
        file.sync_all()
            .await
            .with_context(|| format!("Failed to sync dir_spool chunk {}", target.display()))?;
    }
    drop(file);
    if atomic {
        fs::rename(&target, path)
            .await
            .with_context(|| format!("Failed to finalize dir_spool chunk {}", path.display()))?;
    }
    Ok(())
}

/// Whether `error` is the missing shard directory a concurrent prune leaves behind.
fn shard_dir_vanished(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::NotFound)
}

/// fsyncs the directory so a rename is durable. Best effort: Windows cannot open a
/// directory handle this way, and a lost rename only costs a re-delivery, never data.
async fn sync_directory(dir: &Path) {
    if let Ok(handle) = File::open(dir).await {
        let _ = handle.sync_all().await;
    }
}

/// [`sync_directory`] for the publish side, where a lost rename is a lost message: a failed
/// sync is an error. A directory the consumer already pruned has nothing left to lose.
#[cfg(unix)]
async fn sync_directory_strict(dir: &Path) -> std::io::Result<()> {
    match File::open(dir).await {
        Ok(handle) => handle.sync_all().await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
async fn sync_directory_strict(dir: &Path) -> std::io::Result<()> {
    sync_directory(dir).await;
    Ok(())
}

// --- Locks ---

/// Which end of the spool a lock belongs to.
///
/// The two ends never conflict with each other — a producer and a consumer sharing a
/// directory is what the endpoint is *for* — so each gets its own file and only collides
/// with another instance in the same role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpoolRole {
    Producer,
    Consumer,
}

impl SpoolRole {
    const fn label(self) -> &'static str {
        match self {
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }

    /// The configured name of this role's lock file. Every instance sharing the directory
    /// has to agree on it, which is why it is configuration and not a constant.
    fn lock_file(self, config: &DirSpoolConfig) -> &str {
        match self {
            Self::Producer => &config.producer_file,
            Self::Consumer => &config.consumer_file,
        }
    }
}

/// Everything about a spool's layout that both ends have to agree on, and that neither can
/// work without: the extensions that tell a payload from a sidecar, the control files, and
/// the shard shape.
pub(crate) fn validate_spool_layout(config: &DirSpoolConfig) -> anyhow::Result<()> {
    validate_extensions(config)?;
    validate_control_files(config)?;
    validate_sharding(config)
}

/// Checks that a payload file can be told from a sidecar.
///
/// Both ends need this, not just the writing one: a consumer whose two extensions match
/// would read every sidecar as a payload and deliver the metadata as a message body.
fn validate_extensions(config: &DirSpoolConfig) -> anyhow::Result<()> {
    let payload_suffix = config.payload_suffix();
    if payload_suffix.is_empty() {
        return Err(anyhow::anyhow!(
            "dir_spool 'payload_extension' must not be empty"
        ));
    }
    if config.metadata_suffix() == Some(payload_suffix) {
        return Err(anyhow::anyhow!(
            "dir_spool 'payload_extension' and 'metadata_extension' must differ (both are \
             '{payload_suffix}'), or a sidecar would be read as a payload"
        ));
    }
    Ok(())
}

/// Checks that a sink's `naming_pattern` can carry both the queue's order and its position.
///
/// The front of a chunk name is load-bearing twice over: the listing is ordered by it, and a
/// publisher reopening a spool reads its next sequence number back out of it. A pattern that
/// starts with anything else breaks both, and silently — `{timestamp}_{seq}` resumes from a
/// 13-digit timestamp, and a literal prefix resumes from zero and overwrites the head of the
/// queue — so it is rejected rather than documented.
pub(crate) fn validate_naming_pattern(config: &DirSpoolConfig) -> anyhow::Result<()> {
    if leading_seq(&config.naming_pattern).is_none() {
        return Err(anyhow::anyhow!(
            "dir_spool 'naming_pattern' must start with the sequence, like '{{seq:09}}'; \
             '{}' does not, so lexical order would not be queue order and a publisher \
             reopening the spool would resume from whatever digits happen to come first",
            config.naming_pattern
        ));
    }
    // Digits right after the sequence would be read as part of it when the spool is reopened.
    let after_seq = &config.naming_pattern[config.naming_pattern.find('}').map_or(0, |i| i + 1)..];
    if after_seq.starts_with(|c: char| c.is_ascii_digit() || c == '{') {
        return Err(anyhow::anyhow!(
            "dir_spool 'naming_pattern' needs a separator that is not a digit after the \
             sequence, like '{{seq:09}}-{{timestamp}}'; in '{}' the sequence cannot be told \
             from what follows it",
            config.naming_pattern
        ));
    }
    Ok(())
}

/// The warning a sink's `naming_pattern` deserves but is not refused for.
pub(crate) fn naming_pattern_warning(config: &DirSpoolConfig) -> Option<String> {
    matches!(leading_seq(&config.naming_pattern), Some(None)).then(|| {
        format!(
            "Endpoint 'dir_spool' has an unpadded sequence in 'naming_pattern' ('{}'): chunk \
             10 sorts before chunk 2, so the queue will be delivered out of order. Use a \
             zero-padded width, like '{{seq:09}}'.",
            config.naming_pattern
        )
    })
}

/// The control files a spool holds besides its chunks: the two locks and the completion
/// sentinel.
///
/// Checked together, because they share one directory with each other and with the chunks.
/// A name that ends in the payload or sidecar extension would be handed to a consumer as a
/// message or read as one's metadata; two control files under one name would have each
/// role's lock deleting the other's; and a name with a path separator in it would escape
/// the spool. All three are configuration mistakes that are much cheaper to reject at
/// startup than to debug in a directory listing.
pub(crate) fn validate_control_files(config: &DirSpoolConfig) -> anyhow::Result<()> {
    let named = [
        ("done_file", config.done_file.as_str()),
        ("producer_file", config.producer_file.as_str()),
        ("consumer_file", config.consumer_file.as_str()),
    ];
    for (field, name) in named {
        if name.is_empty() {
            return Err(anyhow::anyhow!(
                "dir_spool '{field}' must not be empty: it names a file in the spool directory"
            ));
        }
        if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            return Err(anyhow::anyhow!(
                "dir_spool '{field}' must name a file in the spool directory, not a path: {name}"
            ));
        }
        let payload_suffix = config.payload_suffix();
        if chunk_base(name, payload_suffix).is_some() {
            return Err(anyhow::anyhow!(
                "dir_spool '{field}' is '{name}', which ends in the payload extension \
                 '.{payload_suffix}' and would be delivered as a message. Give it a name no \
                 chunk can have."
            ));
        }
        if let Some(metadata_suffix) = config.metadata_suffix() {
            if chunk_base(name, metadata_suffix).is_some() {
                return Err(anyhow::anyhow!(
                    "dir_spool '{field}' is '{name}', which ends in the metadata extension \
                     '.{metadata_suffix}' and would be read as a chunk's sidecar. Give it a \
                     name no chunk can have."
                ));
            }
        }
        if name.ends_with(STAGING_SUFFIX) {
            return Err(anyhow::anyhow!(
                "dir_spool '{field}' is '{name}', which ends in '{STAGING_SUFFIX}' and so \
                 looks like a chunk that is still being written"
            ));
        }
        // A shard directory is `shard_width` digits, and one name cannot be both a file and
        // a directory: the sentinel would make the shard uncreatable, mid-production.
        if let Some(sharding) = Sharding::from_config(config) {
            if name.len() == sharding.width && name.chars().all(|c| c.is_ascii_digit()) {
                return Err(anyhow::anyhow!(
                    "dir_spool '{field}' is '{name}', which is exactly the shape of a shard \
                     directory ({} digits) and would collide with one",
                    sharding.width
                ));
            }
        }
    }
    // Case-insensitively, because on Windows and macOS `DONE` and `done` are one file.
    for (index, (field, name)) in named.iter().enumerate() {
        for (other_field, other_name) in named.iter().skip(index + 1) {
            if name.eq_ignore_ascii_case(other_name) {
                return Err(anyhow::anyhow!(
                    "dir_spool '{field}' and '{other_field}' are both '{name}'; the sentinel \
                     and the two locks must be three different files"
                ));
            }
        }
    }
    Ok(())
}

/// A role's claim: an OS file lock on `dir`'s file for that role, held while this lives.
///
/// The OS releases the lock when the process exits, so a crash leaves nothing to break.
/// The file stays in place and holds the holder's pid, which is only used in messages.
#[derive(Debug)]
struct RoleLock(#[allow(dead_code)] std::fs::File);

/// Who holds a role's lock, as far as this process can tell.
#[derive(Debug)]
enum LockHolder {
    /// Nothing holds it: no file, or a file nobody has locked.
    Free,
    /// Held by the process with this id.
    Pid(u32),
    /// Held, but the holder's id could not be read. Reported as held, the cautious
    /// direction: an unreadable lock must not be mistaken for a finished producer.
    Unknown,
}

impl LockHolder {
    fn is_held(&self) -> bool {
        !matches!(self, Self::Free)
    }

    fn describe(&self) -> String {
        match self {
            Self::Free => "nothing".to_string(),
            Self::Pid(pid) => format!("pid {pid}"),
            Self::Unknown => "another process".to_string(),
        }
    }
}

/// Reads who holds `role`'s lock on `dir`, without taking it for longer than the probe.
fn lock_holder(dir: &Path, role: SpoolRole, config: &DirSpoolConfig) -> LockHolder {
    let path = dir.join(role.lock_file(config));
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockHolder::Free,
        Err(error) => {
            warn!(dir = %dir.display(), %error, "dir_spool could not open the {} lock; treating it as held", role.label());
            return LockHolder::Unknown;
        }
    };
    match file.try_lock_shared() {
        Ok(()) => LockHolder::Free,
        // Windows refuses to read a locked range, so the id is not always available.
        Err(std::fs::TryLockError::WouldBlock) => std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .map_or(LockHolder::Unknown, LockHolder::Pid),
        Err(std::fs::TryLockError::Error(error)) => {
            warn!(
                dir = %dir.display(),
                %error,
                "dir_spool could not read the {} lock; treating it as held",
                role.label()
            );
            LockHolder::Unknown
        }
    }
}

/// Warns a non-draining reader that a draining consumer owns the spool.
///
/// Two readers that only read are fine together; a drainer alongside them deletes chunks
/// on ack, so this reader will silently miss whatever the drainer got to first. Not an
/// error — which of the two is the mistake is the operator's call — but never silent.
fn warn_if_drained(dir: &Path, config: &DirSpoolConfig) {
    if matches!(config.claim, crate::models::SpoolClaim::Off) {
        return;
    }
    let holder = lock_holder(dir, SpoolRole::Consumer, config);
    if holder.is_held() {
        warn!(
            dir = %dir.display(),
            holder = %holder.describe(),
            "dir_spool is being drained by another consumer, so this 'drain_on_read: false' reader will miss chunks it deletes"
        );
    }
}

/// Takes `role`'s lock on `dir`, or reports the conflict.
///
/// A live conflict is what `claim` decides about: `Exclusive` turns it into a startup
/// failure, `Warn` into a log line. Returns `None` when no lock is held — `claim: off`, or
/// `Warn` deferring to the live holder. Blocking, but only an open, a non-blocking lock
/// and a small write, once per endpoint.
fn acquire_lock(
    dir: &Path,
    role: SpoolRole,
    config: &DirSpoolConfig,
) -> anyhow::Result<Option<RoleLock>> {
    use crate::models::SpoolClaim;
    use std::io::Write;

    let mode = config.claim;
    if matches!(mode, SpoolClaim::Off) {
        return Ok(None);
    }
    let path = dir.join(role.lock_file(config));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("Unusable dir_spool lock path {}", path.display()))?;
    // A child process being spawned shares the lock until it execs, so a lock just
    // released can look held for a moment. A few short retries ride that out.
    let mut attempt = 0;
    let locked = loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) if attempt < 5 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            other => break other,
        }
    };
    match locked {
        Ok(()) => {
            file.set_len(0)
                .and_then(|()| write!(file, "{}", std::process::id()))
                .with_context(|| format!("Failed to write the dir_spool lock {}", path.display()))?;
            debug!(path = %path.display(), "dir_spool {} lock taken", role.label());
            Ok(Some(RoleLock(file)))
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let holder = lock_holder(dir, role, config).describe();
            if matches!(mode, SpoolClaim::Warn) {
                warn!(
                    dir = %dir.display(),
                    "dir_spool is already held by a {} ({holder}); running anyway because 'claim' is 'warn'",
                    role.label()
                );
                return Ok(None);
            }
            Err(anyhow::anyhow!(
                "dir_spool directory {} is already held by a {} ({holder}). \
                 Two {}s on one spool corrupt it, so this endpoint will not start. \
                 Point them at separate directories, or set 'claim' to 'warn' or 'off' if \
                 the spool really is shared. The lock is an OS file lock on {}, released when \
                 its process exits; on a filesystem shared across hosts it only works where \
                 that filesystem supports file locks.",
                dir.display(),
                role.label(),
                role.label(),
                path.display()
            ))
        }
        Err(std::fs::TryLockError::Error(error)) => Err(anyhow::Error::new(error).context(format!(
            "Failed to take the dir_spool {} lock in {}",
            role.label(),
            dir.display()
        ))),
    }
}

// --- Publisher ---

/// Writes each message to the spool directory as one payload file plus an optional JSON
/// metadata sidecar.
#[derive(Debug)]
pub struct DirSpoolPublisher {
    dir: PathBuf,
    naming_pattern: String,
    sharding: Option<Sharding>,
    payload_suffix: String,
    metadata_suffix: Option<String>,
    atomic: bool,
    fsync: SpoolFsync,
    done_file: String,
    emit_done: crate::models::SpoolDone,
    /// Set for good by a failure that cannot be matched to a later write: a directory sync,
    /// or more unwritten messages than are tracked. Keeps `emit_done: success` quiet.
    write_failed: AtomicBool,
    /// Messages whose chunk write failed and has not succeeded since, by id and payload hash,
    /// so a `retry` that writes one later clears it. Non-empty keeps the sentinel back.
    unwritten: StdMutex<HashMap<(u128, u64), u32>>,
    unwritten_len: AtomicUsize,
    /// Next sequence number. Seeded past the highest number already in the directory so a
    /// restart appends to the queue instead of overwriting its head.
    seq: Arc<AtomicU64>,
    /// The producer lock, held for as long as this publisher lives. Dropped at the defined
    /// moment the route disconnects the publisher rather than whenever the publisher
    /// happens to be freed, so the next producer in a sequence can start immediately.
    /// `None` under `claim: off`, or `claim: warn` over a spool another producer holds.
    lock: StdMutex<Option<RoleLock>>,
}

impl DirSpoolPublisher {
    pub async fn new(config: &DirSpoolConfig) -> anyhow::Result<Self> {
        if config.naming_pattern.contains('/') || config.naming_pattern.contains('\\') {
            return Err(anyhow::anyhow!(
                "dir_spool 'naming_pattern' must name a file, not a path: {}",
                config.naming_pattern
            ));
        }
        validate_spool_layout(config)?;
        validate_naming_pattern(config)?;
        if let Some(warning) = naming_pattern_warning(config) {
            warn!("{warning}");
        }
        let dir = ensure_directory(&config.path).await?;
        let payload_suffix = config.payload_suffix().to_string();
        // Locked before the directory is touched, so a second producer cannot be what
        // clears the sentinel below or reseeds this one's sequence.
        let lock = acquire_lock(&dir, SpoolRole::Producer, config)?;
        clear_done(&dir, &config.done_file).await;
        let next_seq = highest_sequence(&dir, &payload_suffix, Sharding::from_config(config))
            .await?
            .map_or(0, |high| high + 1);
        Ok(Self {
            dir,
            naming_pattern: config.naming_pattern.clone(),
            sharding: Sharding::from_config(config),
            payload_suffix,
            metadata_suffix: config.metadata_suffix().map(str::to_string),
            atomic: config.atomic,
            fsync: config.fsync,
            done_file: config.done_file.clone(),
            emit_done: config.emit_done,
            write_failed: AtomicBool::new(false),
            unwritten: StdMutex::new(HashMap::new()),
            unwritten_len: AtomicUsize::new(0),
            seq: Arc::new(AtomicU64::new(next_seq)),
            lock: StdMutex::new(lock),
        })
    }

    /// Writes one chunk. The sidecar is renamed into place *before* the payload, so a
    /// consumer that keys off the payload file always finds the metadata already there.
    async fn write_chunk(&self, message: &CanonicalMessage) -> anyhow::Result<String> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let name = render_name(&self.naming_pattern, seq, message.message_id);
        let base = match self.sharding {
            Some(sharding) => sharding.path_for(&name),
            None => name,
        };
        let sidecar = match &self.metadata_suffix {
            Some(suffix) => Some((
                suffix.clone(),
                serde_json::to_vec(&SidecarView {
                    message_id: crate::canonical_message::format_message_id(message.message_id),
                    metadata: &message.metadata,
                })
                .context("Failed to encode dir_spool metadata sidecar")?,
            )),
            None => None,
        };
        // Two attempts: the consumer prunes a shard directory as it empties, so one can go
        // away between this producer creating it and writing into it. Retrying re-creates it.
        for attempt in 0..2 {
            self.ensure_shard_dir(&base).await?;
            match self
                .write_chunk_files(&base, sidecar.as_ref(), message)
                .await
            {
                Ok(()) => break,
                Err(error) if attempt == 0 && shard_dir_vanished(&error) => {
                    debug!(chunk = %base, "dir_spool shard directory vanished mid-write; recreating");
                }
                Err(error) => return Err(error),
            }
        }
        trace!(chunk = %base, bytes = message.payload.len(), "dir_spool chunk written");
        Ok(base)
    }

    /// Creates the shard directory `base` lands in, when it is not the spool root itself.
    async fn ensure_shard_dir(&self, base: &str) -> anyhow::Result<()> {
        let Some((shard, _)) = base.rsplit_once('/') else {
            return Ok(());
        };
        let path = self.dir.join(shard);
        fs::create_dir_all(&path)
            .await
            .with_context(|| format!("Failed to create dir_spool shard {}", path.display()))
    }

    /// Writes the sidecar and then the payload. The sidecar is renamed into place *before*
    /// the payload, so a consumer that keys off the payload file always finds the metadata
    /// already there.
    async fn write_chunk_files(
        &self,
        base: &str,
        sidecar: Option<&(String, Vec<u8>)>,
        message: &CanonicalMessage,
    ) -> anyhow::Result<()> {
        if let Some((suffix, body)) = sidecar {
            let path = self.dir.join(format!("{base}.{suffix}"));
            write_chunk_file(&path, body, self.atomic, self.fsync).await?;
        }
        let payload_path = self.dir.join(format!("{base}.{}", self.payload_suffix));
        write_chunk_file(&payload_path, &message.payload, self.atomic, self.fsync).await
    }

    /// Creates the production-completion sentinel. Idempotent: an existing sentinel is
    /// left alone rather than rewritten, so a second producer closing does not disturb it.
    async fn write_done(&self) -> anyhow::Result<()> {
        let path = self.dir.join(&self.done_file);
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await
        {
            Ok(file) => {
                let _ = file.sync_all().await;
                debug!(path = %path.display(), "dir_spool done sentinel written");
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(anyhow::Error::new(error).context(format!(
                "Failed to write dir_spool sentinel {}",
                path.display()
            ))),
        }
    }

    /// Whether the sentinel should go down, given how the route ended.
    ///
    /// `success` is the strict reading of "production finished": the input ran out *and*
    /// everything this producer accepted reached the disk. A shutdown or a failure leaves a
    /// stream that may be missing its tail, and saying otherwise would have a `stop_on_done`
    /// consumer treat a truncated spool as the whole of it.
    fn should_emit_done(&self, outcome: DisconnectOutcome) -> bool {
        use crate::models::SpoolDone;
        match self.emit_done {
            SpoolDone::Never => false,
            SpoolDone::End => true,
            SpoolDone::Success => {
                matches!(outcome, DisconnectOutcome::Completed)
                    && !self.write_failed.load(Ordering::Relaxed)
                    && self.unwritten_len.load(Ordering::Relaxed) == 0
            }
        }
    }

    /// The payload is part of the key so two messages that share an id cannot clear each other.
    fn unwritten_key(message: &CanonicalMessage) -> (u128, u64) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        message.payload.hash(&mut hasher);
        (message.message_id, hasher.finish())
    }

    /// Records a message whose chunk could not be written. Past `MAX_UNWRITTEN_TRACKED`
    /// the producer stops tracking and holds the sentinel back for good.
    fn note_unwritten(&self, message: &CanonicalMessage) {
        let mut unwritten = self.unwritten.lock().unwrap_or_else(|e| e.into_inner());
        let key = Self::unwritten_key(message);
        if !unwritten.contains_key(&key) && unwritten.len() >= MAX_UNWRITTEN_TRACKED {
            if !self.write_failed.swap(true, Ordering::Relaxed) {
                warn!(
                    limit = MAX_UNWRITTEN_TRACKED,
                    "dir_spool has more failed chunk writes than it tracks; `emit_done: success` will not write the sentinel"
                );
            }
            return;
        }
        *unwritten.entry(key).or_insert(0) += 1;
        self.unwritten_len.store(unwritten.len(), Ordering::Relaxed);
    }

    /// Clears one earlier failure of a message that has now been written.
    fn note_written(&self, message: &CanonicalMessage) {
        if self.unwritten_len.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut unwritten = self.unwritten.lock().unwrap_or_else(|e| e.into_inner());
        let key = Self::unwritten_key(message);
        if let Some(count) = unwritten.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                unwritten.remove(&key);
            }
        }
        self.unwritten_len.store(unwritten.len(), Ordering::Relaxed);
    }

    /// Closes this producer: sentinel down if it is owed, then the lock released.
    ///
    /// The sentinel goes first because, while the lock is still held, no other producer can
    /// be in `new` clearing it — which is what keeps a hand-off between two producers from
    /// losing it.
    async fn close_with(&self, outcome: DisconnectOutcome) -> anyhow::Result<()> {
        let wrote_done = if self.should_emit_done(outcome) {
            self.write_done().await
        } else {
            Ok(())
        };
        self.release_lock();
        sync_directory(&self.dir).await;
        wrote_done
    }

    /// Releases the producer lock, freeing the spool for the next producer.
    ///
    /// Idempotent. Dropping the lock releases it; the file stays for the next holder.
    fn release_lock(&self) {
        let released = self.lock.lock().unwrap_or_else(|e| e.into_inner()).take();
        if released.is_some() {
            debug!(dir = %self.dir.display(), "dir_spool producer lock released");
        }
    }
}

/// Removes a completion sentinel left by an earlier run.
///
/// A publisher opening the spool means production is live again, so a stale sentinel has to
/// go: left in place it tells a `stop_on_done` consumer to exit the moment its queue first
/// runs dry, abandoning everything this producer is about to write. Best effort — a
/// sentinel that cannot be deleted is reported, not fatal, since the alternative is
/// refusing to produce at all.
async fn clear_done(dir: &Path, done_file: &str) {
    let path = dir.join(done_file);
    match fs::remove_file(&path).await {
        Ok(()) => debug!(
            path = %path.display(),
            "dir_spool removed a stale done sentinel: production is live again"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            path = %path.display(),
            %error,
            "dir_spool could not remove the stale done sentinel; a stop_on_done consumer may exit early"
        ),
    }
}

/// On-disk shape of the metadata sidecar. Deliberately a superset of nothing else — it is
/// read back by [`read_sidecar`] and is meant to be trivially parseable from Python.
#[derive(serde::Serialize)]
struct SidecarView<'a> {
    message_id: String,
    metadata: &'a Metadata,
}

#[derive(serde::Deserialize)]
struct SidecarOwned {
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    metadata: Metadata,
}

/// How many unwritten messages a producer tracks for `emit_done: success`.
const MAX_UNWRITTEN_TRACKED: usize = 10_000;

#[async_trait]
impl MessagePublisher for DirSpoolPublisher {
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let mut failed = Vec::new();
        // Every directory a rename of this batch landed in, with its parents: deepest first.
        let mut touched = std::collections::BTreeSet::new();
        for message in messages {
            match self.write_chunk(&message).await {
                Ok(base) => {
                    self.note_written(&message);
                    let mut shard = base.as_str();
                    while let Some((parent, _)) = shard.rsplit_once('/') {
                        touched.insert(std::cmp::Reverse(parent.to_string()));
                        shard = parent;
                    }
                }
                Err(error) => {
                    // Remembered even though the batch is reported as partial: until a retry
                    // writes this message, the producer cannot claim production succeeded.
                    self.note_unwritten(&message);
                    failed.push((message, PublisherError::Retryable(error)));
                }
            }
        }
        // One fsync per directory for the whole batch: the per-chunk renames are already
        // ordered, and this decides how much of the tail survives a power loss.
        if matches!(self.fsync, SpoolFsync::Chunk) {
            let shards = touched.iter().map(|shard| self.dir.join(&shard.0));
            for dir in shards.chain(std::iter::once(self.dir.clone())) {
                if let Err(error) = sync_directory_strict(&dir).await {
                    self.write_failed.store(true, Ordering::Relaxed);
                    return Err(PublisherError::Retryable(
                        anyhow::Error::new(error).context(format!(
                            "Failed to sync dir_spool directory {}",
                            dir.display()
                        )),
                    ));
                }
            }
        }
        Ok(SentBatch::from_failures(failed))
    }

    // Closing is this producer's whole statement about production: the sentinel it may owe
    // a `stop_on_done` consumer, and the lock the next producer needs. A close with no
    // outcome in scope reads as `Stopped` — an unexplained close is not evidence that
    // production finished.
    fn on_disconnect_hook(&self) -> Option<BoxFuture<'_, anyhow::Result<()>>> {
        Some(Box::pin(async move {
            let outcome = crate::traits::disconnect_outcome().unwrap_or(DisconnectOutcome::Stopped);
            self.close_with(outcome).await
        }))
    }

    // The spool is a queue, and the sequence number a chunk gets is assigned inside
    // `send_batch`. Above `concurrency: 1` that would be worker-arrival order, so the route
    // sequences the sends and the directory listing stays source order.
    fn requires_ordered_publish(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// --- Consumer ---

/// Reads chunks out of the spool directory in lexical (queue) order.
#[derive(Debug)]
pub struct DirSpoolConsumer {
    dir: PathBuf,
    path: String,
    sharding: Option<Sharding>,
    payload_suffix: String,
    metadata_suffix: Option<String>,
    fsync: SpoolFsync,
    done_file: String,
    drain_on_read: bool,
    stop_on_done: bool,
    poll_interval: Duration,
    source_metadata: bool,
    /// Chunks a listing must skip: those handed out and not yet committed, plus — when
    /// `drain_on_read` is off, so nothing is ever deleted — those already delivered
    /// successfully. Shared with the commit closures, which run on the route's tasks and
    /// are what releases a chunk again after a nack.
    ///
    /// In that second case the set grows with the spool, which is the price of the
    /// contract: a chunk can arrive with a name below one already read, so "delivered at
    /// most once per run" cannot be held as a position, only as names.
    claimed: Arc<StdMutex<HashSet<String>>>,
    /// Chunk names left over from the last directory scan, in queue order. Batches are
    /// served from the front of this and the directory is only walked again once it runs
    /// out, so a deep backlog is not re-listed and re-sorted for every batch.
    ready: VecDeque<String>,
    /// Chunks a nack released, waiting to be folded back into `ready`. Written by the
    /// commit closures, which run on the route's tasks, hence the shared mutex.
    requeued: Arc<StdMutex<Vec<String>>>,
    unsettled: Arc<Unsettled>,
    settle_timeout: Duration,
    /// Failed read attempts per chunk, for the chunks that have any. Emptied as chunks
    /// read, so it only holds what is currently unreadable.
    read_failures: HashMap<String, u32>,
    /// Directory scans performed. Only read by the tests, which assert that draining a
    /// backlog does not scan per batch; a counter bump is cheaper than a test hook.
    scans: u64,
    /// The consumer lock, released when this consumer is dropped. Only a *draining*
    /// consumer takes one — see [`DirSpoolConsumer::new_with_source_metadata`].
    _lock: Option<RoleLock>,
    exit_on_empty: bool,
}

impl DirSpoolConsumer {
    pub async fn new(config: &DirSpoolConfig) -> anyhow::Result<Self> {
        Self::new_with_source_metadata(config, config.source_metadata).await
    }

    /// `source_metadata` is the effective flag: the route turns it on for an idempotent
    /// output even when the input config leaves it unset.
    ///
    /// Only a *draining* consumer claims the directory. `drain_on_read: false` reads
    /// without deleting, so several such readers over one spool each see every chunk once
    /// — a supported fan-out, not a conflict. Such a reader does look for a draining
    /// consumer's claim, because that one deletes chunks out from under it.
    pub async fn new_with_source_metadata(
        config: &DirSpoolConfig,
        source_metadata: bool,
    ) -> anyhow::Result<Self> {
        validate_spool_layout(config)?;
        let dir = ensure_directory(&config.path).await?;
        let payload_suffix = config.payload_suffix().to_string();
        let lock = if config.drain_on_read {
            acquire_lock(&dir, SpoolRole::Consumer, config)?
        } else {
            warn_if_drained(&dir, config);
            None
        };
        Ok(Self {
            dir,
            path: config.path.clone(),
            sharding: Sharding::from_config(config),
            fsync: config.fsync,
            done_file: config.done_file.clone(),
            payload_suffix,
            metadata_suffix: config.metadata_suffix().map(str::to_string),
            drain_on_read: config.drain_on_read,
            stop_on_done: config.stop_on_done,
            poll_interval: Duration::from_millis(config.poll_interval_ms),
            source_metadata,
            claimed: Arc::new(StdMutex::new(HashSet::new())),
            ready: VecDeque::new(),
            requeued: Arc::new(StdMutex::new(Vec::new())),
            unsettled: Arc::default(),
            settle_timeout: SETTLE_TIMEOUT,
            read_failures: HashMap::new(),
            scans: 0,
            _lock: lock,
            exit_on_empty: false,
        })
    }

    /// Up to `limit` base names of finalized chunks not already in flight, in queue order.
    ///
    /// Served from the cached listing, which is refilled by a directory scan only once it
    /// is exhausted. That is what keeps a drain linear in the queue depth: at
    /// `batch_size: 128` a 100k backlog costs two scans, not N scans and N sorts.
    async fn list_ready(&mut self, limit: usize) -> anyhow::Result<Vec<String>> {
        self.absorb_requeued();
        if self.ready.is_empty() {
            self.refill_ready(limit).await?;
        }
        let take = limit.min(self.ready.len());
        Ok(self.ready.drain(..take).collect())
    }

    /// Walks the spool and rebuilds the cached listing.
    ///
    /// Within one directory only the lexically smallest names are kept, in a max-heap that
    /// evicts as it goes, so a directory holding millions of chunks costs one pass and
    /// bounded memory rather than a sort of every name to then discard all but a batch's
    /// worth.
    ///
    /// With sharding on, the shard directories are visited in order and only until the
    /// cache is full: every name under `000/` sorts before every name under `001/`, so the
    /// leading shards are the only ones that have to be read. That is what keeps a refill
    /// cheap on a spool far too large to list — the reason sharding exists.
    async fn refill_ready(&mut self, limit: usize) -> anyhow::Result<()> {
        let capacity = limit.max(READY_CACHE_CAPACITY);
        // Locked per candidate rather than snapshotted: with `drain_on_read` off the set
        // holds every chunk read so far, and copying that per refill would double the
        // reader's peak memory. An uncontended lock is nothing beside the `next_entry`
        // await and the name allocation it already costs per entry.
        let claimed = Arc::clone(&self.claimed);
        let depth = self.sharding.map_or(0, |sharding| sharding.depth);
        let mut collected: Vec<String> = Vec::new();
        // Explicit stack rather than recursion, which an async fn cannot do without boxing.
        // Children are pushed in reverse so the smallest is popped first.
        let mut pending = vec![(self.dir.clone(), String::new(), depth)];
        let mut skipped_dirs = 0usize;
        while let Some((path, prefix, depth_left)) = pending.pop() {
            if collected.len() >= capacity {
                break;
            }
            let (chunks, shards) = self
                .scan_one_directory(&path, &prefix, capacity - collected.len(), &claimed)
                .await?;
            // This level's chunks first, then its subdirectories. A properly sharded spool
            // holds chunks only at the leaves, so the two never interleave in practice.
            collected.extend(chunks);
            if depth_left == 0 {
                skipped_dirs += shards.len();
                continue;
            }
            for shard in shards.into_iter().rev() {
                let child = path.join(&shard);
                let child_prefix = join_base(&prefix, &shard);
                pending.push((child, child_prefix, depth_left - 1));
            }
        }
        // A consumer pointed at a sharded spool without being told the depth would otherwise
        // report an empty queue forever — and under `stop_on_done`, end the stream at once.
        if collected.is_empty() && skipped_dirs > 0 {
            warn!(
                path = %self.path,
                subdirectories = skipped_dirs,
                shard_depth = depth,
                "dir_spool found no chunks but did find subdirectories it is not configured to enter; is 'shard_depth' set to match the producer?"
            );
        }
        self.ready = collected.into();
        Ok(())
    }

    /// Reads one directory, returning its unclaimed chunk paths in queue order (at most
    /// `capacity` of them) and the names of its subdirectories, also in order.
    async fn scan_one_directory(
        &mut self,
        path: &Path,
        prefix: &str,
        capacity: usize,
        claimed: &StdMutex<HashSet<String>>,
    ) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let mut entries = match read_dir_if_present(path, !prefix.is_empty()).await {
            Ok(Some(entries)) => entries,
            // A shard the consumer emptied and pruned, or one a producer has not created
            // yet: not an error, just nothing to read.
            Ok(None) => return Ok((Vec::new(), Vec::new())),
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "Failed to list dir_spool directory: {}",
                    path.display()
                )));
            }
        };
        self.scans += 1;
        let mut smallest: BinaryHeap<String> = BinaryHeap::new();
        let mut shards: Vec<String> = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("Failed to walk dir_spool directory: {}", path.display()))?
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            // `.tmp` files are mid-write, and every other extension (the sidecar, the
            // sentinel, a lock) is not itself a chunk.
            let Some(stem) = chunk_base(&name, &self.payload_suffix) else {
                if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                    shards.push(name);
                }
                continue;
            };
            let base = join_base(prefix, stem);
            // Scoped so no guard is live across the next `next_entry` await, which is what
            // keeps this future `Send`.
            if claimed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&base)
            {
                continue;
            }
            if smallest.len() < capacity {
                smallest.push(base);
            } else if smallest.peek().is_some_and(|worst| &base < worst) {
                smallest.pop();
                smallest.push(base);
            }
        }
        shards.sort_unstable();
        // Lexical order is queue order — that is the contract `naming_pattern` documents.
        Ok((smallest.into_sorted_vec(), shards))
    }

    /// Folds the chunks a nack released back into the cached listing, so a redelivery does
    /// not have to wait for the backlog ahead of it to drain and trigger the next scan.
    fn absorb_requeued(&mut self) {
        let mut returned = {
            let mut requeued = self.requeued.lock().unwrap_or_else(|e| e.into_inner());
            if requeued.is_empty() {
                return;
            }
            std::mem::take(&mut *requeued)
        };
        returned.sort_unstable();
        returned.dedup();
        // Merged, not appended-and-resorted: both sides are already in queue order and the
        // cache can hold tens of thousands of names.
        let cached = std::mem::take(&mut self.ready);
        let mut merged = VecDeque::with_capacity(returned.len() + cached.len());
        let mut returned = returned.into_iter().peekable();
        let mut cached = cached.into_iter().peekable();
        loop {
            let pick = match (returned.peek(), cached.peek()) {
                (Some(left), Some(right)) => Some(left.cmp(right)),
                (Some(_), None) => Some(std::cmp::Ordering::Less),
                (None, Some(_)) => Some(std::cmp::Ordering::Greater),
                (None, None) => break,
            };
            match pick {
                Some(std::cmp::Ordering::Less) => merged.extend(returned.next()),
                Some(std::cmp::Ordering::Greater) => merged.extend(cached.next()),
                // Equal means a nack landed after a refill scan had already picked the
                // chunk up — it was unclaimed by then. Keep one: the cache must never hold
                // a name twice, or the chunk would be delivered twice.
                _ => {
                    merged.extend(cached.next());
                    returned.next();
                }
            }
        }
        self.ready = merged;
    }

    /// Reads one chunk into a message. A missing sidecar is not an error: a payload file
    /// written by a producer that does not emit metadata is still a valid message.
    async fn read_chunk(&self, base: &str) -> anyhow::Result<CanonicalMessage> {
        let payload_path = self.dir.join(format!("{base}.{}", self.payload_suffix));
        let payload = fs::read(&payload_path).await.with_context(|| {
            format!("Failed to read dir_spool chunk {}", payload_path.display())
        })?;
        let sidecar = match &self.metadata_suffix {
            Some(suffix) => self.read_sidecar(base, suffix).await?,
            None => None,
        };
        let (message_id, metadata) = match sidecar {
            Some(SidecarOwned {
                message_id,
                metadata,
            }) => (
                message_id.and_then(|id| {
                    crate::canonical_message::message_id_from_str(&id)
                        .inspect_err(|e| {
                            warn!("dir_spool chunk {base} has an unreadable message_id ({e}); a new id is assigned")
                        })
                        .ok()
                }),
                metadata,
            ),
            None => (None, Metadata::new()),
        };
        let mut message = CanonicalMessage::new(payload, message_id);
        message.metadata = metadata;
        // A sidecar is a file anyone can write; reserved keys come from this consumer only.
        message.strip_source_metadata();
        if self.source_metadata {
            message.set_metadata(SRC_PATH_KEY, &self.path);
            message.set_metadata(SRC_CHUNK_KEY, base);
        }
        Ok(message)
    }

    async fn read_sidecar(&self, base: &str, suffix: &str) -> anyhow::Result<Option<SidecarOwned>> {
        let path = self.dir.join(format!("{base}.{suffix}"));
        match fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("Failed to parse dir_spool sidecar {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(anyhow::Error::new(error).context(format!(
                "Failed to read dir_spool sidecar {}",
                path.display()
            ))),
        }
    }

    /// Reads every chunk in `ready`, returning the messages and the base names they came
    /// from.
    ///
    /// A chunk that vanished between the listing and the read is skipped and the rest of the
    /// batch delivered. That is recovery, not a claim protocol: nothing on disk marks a
    /// chunk as taken, so under `claim: warn`/`off` two draining consumers can both read one
    /// before either deletes it, and both will deliver it. The consumer lock is what keeps
    /// that from happening; this path covers an operator or a foreign tool clearing chunks
    /// out from under a listing.
    ///
    /// A chunk that keeps failing is a different case — a bad permission or a corrupt file
    /// does not heal by being listed again — so after [`MAX_CHUNK_READ_FAILURES`] it is
    /// claimed and left on disk, which takes it out of the listing and lets the queue behind
    /// it drain.
    async fn read_ready(&mut self, ready: Vec<String>) -> (Vec<CanonicalMessage>, Vec<String>) {
        let mut messages = Vec::with_capacity(ready.len());
        let mut delivered = Vec::with_capacity(ready.len());
        for base in ready {
            match self.read_chunk(&base).await {
                Ok(message) => {
                    if !self.read_failures.is_empty() {
                        self.read_failures.remove(&base);
                    }
                    messages.push(message);
                    delivered.push(base);
                }
                Err(error) => self.record_read_failure(base, &error),
            }
        }
        (messages, delivered)
    }

    /// Counts one failed read, setting the chunk aside once it has failed too often.
    fn record_read_failure(&mut self, base: String, error: &anyhow::Error) {
        let failures = self.read_failures.entry(base.clone()).or_insert(0);
        *failures += 1;
        if *failures < MAX_CHUNK_READ_FAILURES {
            warn!(chunk = %base, error = %error, "dir_spool skipping unreadable chunk");
            return;
        }
        self.read_failures.remove(&base);
        warn!(
            chunk = %base,
            error = %error,
            "dir_spool giving up on a chunk that failed to read {MAX_CHUNK_READ_FAILURES} times; it stays on disk and is skipped until this consumer restarts"
        );
        self.claimed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(base);
    }

    /// Whether production has been declared finished. That is the sentinel, not the
    /// producer lock: a spool can be filled by several producers in turn, so a producer
    /// closing says nothing about whether another is coming.
    async fn done_present(&self) -> bool {
        fs::try_exists(self.dir.join(&self.done_file))
            .await
            .unwrap_or(false)
    }

    /// Whether a rescan is worth it before the queue is reported empty: a batch settled
    /// since `settled_before` was sampled, or waits until one does. A nack puts its chunks
    /// back, so the queue is not drained while a delivered batch is open.
    async fn settled_since(&self, settled_before: u64) -> bool {
        loop {
            let changed = self.unsettled.changed.notified();
            if self.unsettled.settled.load(Ordering::SeqCst) != settled_before {
                return true;
            }
            let open = self.unsettled.count.load(Ordering::SeqCst);
            if open == 0 {
                return false;
            }
            if tokio::time::timeout(self.settle_timeout, changed)
                .await
                .is_ok()
            {
                return true;
            }
            warn!(
                path = %self.path,
                open_batches = open,
                "dir_spool is at the end of the queue but delivered chunks are still unsettled; waiting for them"
            );
        }
    }

    /// What to hand back when the directory holds nothing to read.
    ///
    /// `done_before_scan` must be sampled *before* the listing that found nothing: a
    /// sentinel seen afterwards says nothing about the chunks that scan was too early to
    /// see. Only the two together prove the queue is drained.
    async fn idle(&self, done_before_scan: bool) -> Result<ReceivedBatch, ConsumerError> {
        if done_before_scan {
            return Err(ConsumerError::EndOfStream);
        }
        // Under `--drain` an empty batch is the exit signal, so surface it immediately
        // instead of holding the route for a poll interval it will not use.
        if !self.exit_on_empty {
            tokio::time::sleep(self.poll_interval).await;
        }
        Ok(ReceivedBatch::empty())
    }
}

/// Removes a chunk's payload and sidecar, returning whether the payload is gone. Errors are
/// logged, not propagated: the message has already been handled, so failing the commit would
/// redeliver it rather than fix the directory.
async fn remove_chunk(
    dir: &Path,
    base: &str,
    payload_suffix: &str,
    metadata_suffix: Option<&str>,
) -> bool {
    // The payload goes first — the reverse of the write order. It is what a listing keys
    // off, so once it is gone the chunk is out of the queue and a crash before the sidecar
    // delete leaves an inert orphan. The other order would leave a payload whose metadata
    // had already vanished, and a restart would redeliver it stripped.
    if !remove_file(&dir.join(format!("{base}.{payload_suffix}"))).await {
        return false;
    }
    if let Some(suffix) = metadata_suffix {
        remove_file(&dir.join(format!("{base}.{suffix}"))).await;
    }
    prune_shard_dirs(dir, base).await;
    true
}

/// Removes the shard directories `base` lived in, innermost first, for as long as they are
/// empty.
///
/// Silent and best effort: `remove_dir` fails with `ENOTEMPTY` for every shard that still
/// holds chunks, which is the common case and not worth a log line, and a producer that is
/// about to write into the shard we just removed re-creates it. Never touches the spool root
/// itself — that is the operator's directory, not ours.
async fn prune_shard_dirs(dir: &Path, base: &str) {
    let Some((shard, _)) = base.rsplit_once('/') else {
        return;
    };
    let mut levels: Vec<&str> = shard.split('/').collect();
    while !levels.is_empty() {
        let path = dir.join(levels.join("/"));
        if fs::remove_dir(&path).await.is_err() {
            return;
        }
        trace!(path = %path.display(), "dir_spool pruned an empty shard directory");
        levels.pop();
    }
}

/// Opens a directory listing, or `None` when the directory is gone. Windows reports a shard
/// still being removed (delete pending) as access denied, so that is retried until it
/// resolves; access denied that persists is a real error.
async fn read_dir_if_present(path: &Path, is_shard: bool) -> std::io::Result<Option<fs::ReadDir>> {
    const DELETE_PENDING_RETRIES: u32 = 5;
    let mut retries = 0;
    loop {
        match fs::read_dir(path).await {
            Ok(entries) => return Ok(Some(entries)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error)
                if cfg!(windows)
                    && is_shard
                    && error.kind() == std::io::ErrorKind::PermissionDenied
                    && retries < DELETE_PENDING_RETRIES =>
            {
                retries += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Deletes `path`, treating an already-absent file as success. Returns whether it is gone.
async fn remove_file(path: &Path) -> bool {
    match fs::remove_file(path).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            warn!(
                path = %path.display(),
                %error,
                "dir_spool could not delete an acknowledged chunk; it stays in the directory and is delivered again after a restart"
            );
            false
        }
    }
}

#[async_trait]
impl MessageConsumer for DirSpoolConsumer {
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
    }

    // Each chunk is its own file and is deleted independently, so there is no cumulative
    // position that an out-of-order commit could advance past an unacknowledged message.
    fn commit_requires_order(&self) -> bool {
        false
    }

    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        // Two attempts: a cached listing whose chunks have all been deleted under us is
        // stale, so drop it and rescan once rather than reporting an empty queue over a
        // directory that may well have filled up again.
        // Sampled ahead of the listing: a sentinel written between the scan and this
        // check would end the stream over a chunk the scan had not yet seen.
        let done_before_scan = self.stop_on_done && self.done_present().await;
        let mut messages = Vec::new();
        let mut delivered = Vec::new();
        let ends_when_empty = done_before_scan || self.exit_on_empty;
        let mut attempts = 0;
        while attempts < 2 {
            let settled_before = self.unsettled.settled.load(Ordering::SeqCst);
            let ready = self
                .list_ready(max_messages)
                .await
                .map_err(ConsumerError::Connection)?;
            if ready.is_empty() {
                if ends_when_empty && self.settled_since(settled_before).await {
                    continue;
                }
                return self.idle(done_before_scan).await;
            }
            (messages, delivered) = self.read_ready(ready).await;
            if !messages.is_empty() {
                break;
            }
            self.ready.clear();
            attempts += 1;
        }
        if messages.is_empty() {
            // Two listings' worth of chunks that would not read. They are still on disk, so
            // this is not the end of the stream; back off and let the next poll retry.
            if !self.exit_on_empty {
                tokio::time::sleep(self.poll_interval).await;
            }
            return Ok(ReceivedBatch::empty());
        }
        self.claimed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(delivered.iter().cloned());

        let dir = self.dir.clone();
        let payload_suffix = self.payload_suffix.clone();
        let metadata_suffix = self.metadata_suffix.clone();
        let drain_on_read = self.drain_on_read;
        let fsync = self.fsync;
        self.unsettled.count.fetch_add(1, Ordering::SeqCst);
        let guard = SettleGuard {
            pending: delivered.into(),
            claimed: Arc::clone(&self.claimed),
            requeued: Arc::clone(&self.requeued),
            unsettled: Arc::clone(&self.unsettled),
        };
        let commit: crate::traits::BatchCommitFunc = Box::new(move |dispositions| {
            Box::pin(async move {
                let mut guard = guard;
                let mut index = 0;
                // A chunk leaves `pending` only once it is settled, so a cancelled commit
                // lets the guard release the rest for redelivery.
                while let Some(base) = guard.pending.front().cloned() {
                    // A missing disposition means the route acked the whole batch.
                    let acked = !matches!(dispositions.get(index), Some(MessageDisposition::Nack));
                    index += 1;
                    let unclaim = if !acked {
                        // Put it back in the queue: a nack is a request to redeliver, and
                        // the chunk is still on disk to redeliver from. It goes back into
                        // the cached listing too, so the redelivery does not wait for a
                        // whole backlog to drain first.
                        true
                    } else {
                        // Only unclaim once the payload is actually gone. A delete that
                        // failed would otherwise put the chunk back in the listing and
                        // redeliver a message the route has already handled.
                        // With `drain_on_read` off the files stay, so the claim stays too:
                        // it is the only record that this chunk was already read.
                        drain_on_read
                            && remove_chunk(
                                &dir,
                                &base,
                                &payload_suffix,
                                metadata_suffix.as_deref(),
                            )
                            .await
                    };
                    guard.pending.pop_front();
                    if unclaim {
                        guard
                            .claimed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&base);
                    }
                    if !acked {
                        guard
                            .requeued
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(base);
                    }
                }
                if matches!(fsync, SpoolFsync::Chunk) {
                    sync_directory(&dir).await;
                }
                Ok(())
            })
        });

        Ok(ReceivedBatch { messages, commit })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The highest sequence number among the finalized chunks in `dir`, or `None` when it holds
/// no chunk this publisher would have written.
///
/// Walks the shard tree greatest-first and stops at the first level that holds chunks:
/// lexical order is sequence order, so every branch still pending at that point sorts below
/// the one that answered, and there is no reason to read the rest of a spool that may hold
/// millions of files. A shard that turns out to be empty — pruned, or left behind by a
/// producer that failed — is backtracked out of, which is why this is a search and not a
/// single descent.
///
/// Chunks at a level do not end the descent *into that level's own shards*: a spool written
/// flat and later sharded holds both, and `000/000/006` outranks a flat `000000005` that
/// would otherwise mask it and have the next chunk overwrite it.
async fn highest_sequence(
    dir: &Path,
    payload_suffix: &str,
    sharding: Option<Sharding>,
) -> anyhow::Result<Option<u64>> {
    let mut pending = vec![(
        dir.to_path_buf(),
        String::new(),
        sharding.map_or(0, |sharding| sharding.depth),
    )];
    let mut best: Option<u64> = None;
    while let Some((path, prefix, depth_left)) = pending.pop() {
        let mut entries = match read_dir_if_present(&path, !prefix.is_empty()).await {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "Failed to list dir_spool directory: {}",
                    path.display()
                )));
            }
        };
        let mut highest: Option<u64> = None;
        let mut shards: Vec<String> = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = chunk_base(&name, payload_suffix) else {
                if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                    shards.push(name);
                }
                continue;
            };
            if let Some(seq) = leading_sequence(&join_base(&prefix, stem)) {
                highest = Some(highest.map_or(seq, |current: u64| current.max(seq)));
            }
        }
        if let Some(seq) = highest {
            best = Some(best.map_or(seq, |current: u64| current.max(seq)));
            // Answered here, so every branch still queued is a lexically smaller prefix and
            // cannot beat it. Only this directory's own shards can, and they are pushed
            // below.
            pending.clear();
        }
        if depth_left == 0 {
            continue;
        }
        // Smallest pushed first, so the greatest shard is the one popped next.
        shards.sort_unstable();
        for shard in shards {
            let child = path.join(&shard);
            let child_prefix = join_base(&prefix, &shard);
            pending.push((child, child_prefix, depth_left - 1));
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests;
