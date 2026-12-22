//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge
use crate::CanonicalMessage;
use crate::event_store::EventStoreConsumer;
use crate::models::{Compression, FileConfig, FileConsumerMode, FileFormat};
#[cfg(feature = "encryption")]
use crate::support::crypto::Crypto;
use crate::traits::{ConsumerError, MessageConsumer, ReceivedBatch};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use std::any::Any;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
use tracing::info;

pub(crate) use crate::codec::CsvDialect;
use crate::codec::csv::parse_delimiter;

mod events;
#[cfg(any(feature = "compression", feature = "encryption"))]
mod member;
mod progress;
mod publisher;
mod queue;
mod records;
mod tail;
use events::{FILE_EVENT_STORES, FeedErrors, create_file_event_store};
#[cfg(feature = "encryption")]
use member::EncryptedFramesReader;
#[cfg(any(feature = "compression", feature = "encryption"))]
use member::run_file_member_consume_task_sync;
use progress::{Mark, OffsetFile, Progress, RunKey, Tracker};
pub use publisher::FilePublisher;
use publisher::validate_member_settings;
use queue::{ExtraLines, FileQueueConsumer, QueueFileId, run_file_queue_task};
use tail::{FileTailConsumer, Tracking, run_file_tail_task_sync};

static FILE_LOCKS: Lazy<StdMutex<HashMap<String, Arc<Mutex<()>>>>> =
    Lazy::new(|| StdMutex::new(HashMap::new()));

/// How a reader thread waits at the end of its file.
struct Idle {
    /// The end-of-file marker was sent and no data came since.
    signaled: bool,
    sleep: Duration,
    max: Duration,
}

impl Idle {
    const FIRST_SLEEP: Duration = Duration::from_millis(1);

    fn new(max: Duration) -> Self {
        Self {
            signaled: false,
            sleep: Self::FIRST_SLEEP,
            max,
        }
    }

    fn data_flowed(&mut self) {
        self.signaled = false;
        self.sleep = Self::FIRST_SLEEP;
    }

    /// Sends the empty end-of-file marker once per drained state, so a route can pause or,
    /// with `exit_on_empty`, end. Then sleeps, longer each time. `false`: the consumer is gone.
    fn wait<T>(
        &mut self,
        consumer: &async_channel::Sender<T>,
        at_eof: bool,
        mark_end: impl FnOnce() -> bool,
    ) -> bool {
        if at_eof && !self.signaled {
            if !mark_end() {
                return false;
            }
            self.signaled = true;
        }
        if consumer.is_closed() {
            return false;
        }
        std::thread::sleep(self.sleep);
        self.sleep = (self.sleep * 2).min(self.max);
        true
    }
}

/// One key per file however the path is spelled; the file itself may not exist yet.
fn file_lock_key(path: &str) -> String {
    let p = Path::new(path);
    let resolved = std::fs::canonicalize(p).ok().or_else(|| {
        let parent = p.parent().filter(|d| !d.as_os_str().is_empty());
        let parent = std::fs::canonicalize(parent.unwrap_or(Path::new("."))).ok()?;
        Some(parent.join(p.file_name()?))
    });
    match resolved {
        Some(resolved) => resolved.to_string_lossy().into_owned(),
        None => path.to_string(),
    }
}

fn get_file_lock(path: &str) -> Arc<Mutex<()>> {
    let mut locks = FILE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, v| Arc::strong_count(v) > 1);
    locks
        .entry(file_lock_key(path))
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Returns the `compression` codec name if the file at `path` begins with that
/// compressor's magic bytes. Used to reject reading a compressed file with no
/// `compression` configured (which would emit undecoded garbage). Names match the
/// `Compression` config spelling. `None` if the file is absent, empty, too short,
/// or has no recognized magic.
fn sniff_compression_magic(path: &str) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 4];
    // A pipe cannot be read twice: sniffing would swallow its first bytes.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let n = f.read(&mut head).ok()?;
    compression_magic_name(&head[..n])
}

/// The `compression` codec name whose magic bytes `head` begins with, if any.
fn compression_magic_name(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x1f, 0x8b]) {
        Some("gzip")
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Some("zstd")
    } else if head.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
        Some("lz4")
    } else {
        None
    }
}

/// Whether the file at `path` looks like an at-rest encrypted file: an 8-byte
/// big-endian frame length that fits the file, followed by a well-formed crypto
/// envelope header (`[version=1][cipher 0|1][key_id_len>=1]`). Used to reject
/// reading one with no `encryption` configured, which would otherwise emit
/// ciphertext as messages under a clean success.
fn looks_encrypted_at_rest(path: &str) -> bool {
    use crate::support::crypto_envelope::{
        CIPHER_AES_GCM, CIPHER_XCHACHA, ENVELOPE_VERSION, MIN_ENVELOPE_LEN,
    };
    use std::io::Read;
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut head = [0u8; 11];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    let frame_len = u64::from_be_bytes(head[..8].try_into().expect("8 bytes"));
    frame_len >= MIN_ENVELOPE_LEN as u64
        && frame_len.saturating_add(8) <= file_len
        && head[8] == ENVELOPE_VERSION
        && (head[9] == CIPHER_XCHACHA || head[9] == CIPHER_AES_GCM)
        && head[10] >= 1
}

enum ConsumerBackend {
    EventStore(EventStoreConsumer, Arc<FeedErrors>),
    Tail(FileTailConsumer),
    Queue(FileQueueConsumer),
}

/// Probes a file source path. `Err` for a path that can never yield data;
/// `Ok(Some(reason))` for one that is unopenable now but could still appear
/// (missing file, missing parent directory, not yet readable).
fn probe_source_path(path: &str) -> anyhow::Result<Option<String>> {
    // Checked before opening: Windows refuses to open a directory at all, while
    // on Unix the open succeeds and only the read fails.
    if std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
            "file source '{path}' is a directory, not a file"
        ))
        .into());
    }
    match std::fs::File::open(path) {
        Ok(_) => Ok(None),
        Err(e) => Ok(Some(format!("cannot open file source '{path}': {e}"))),
    }
}

/// A consumer that reads messages from a file and removes them upon commit.
pub struct FileConsumer {
    backend: ConsumerBackend,
    path: String,
    /// Why the source path could not be opened at construction, if it could not.
    /// A live tail keeps waiting for the file to appear; a drain (`exit_on_empty`)
    /// cannot, so it fails with this instead of blocking forever.
    startup_open_error: Option<String>,
    /// Stamp `mqb.src.file_*` so an idempotent sink can name records in source order.
    source_metadata: bool,
    /// Index of the next record in this file.
    next_record: u64,
    /// Set only for the modes that do not start at byte 0, so their record indexes cannot
    /// collide with a previous run's. `None` for `consume`, whose names must repeat.
    run_epoch: Option<u64>,
    exit_on_empty: bool,
}

/// Hands out a strictly increasing run epoch. Seeded from wall-clock millis so epochs still
/// sort across process restarts, but never repeats or goes backwards within one process —
/// consumers built in the same millisecond, or across a clock step back, stay distinct.
fn next_run_epoch() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let epoch = now.max(last + 1);
        match LAST.compare_exchange_weak(last, epoch, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return epoch,
            Err(observed) => last = observed,
        }
    }
}

/// The end-of-file marker as a route sees it.
fn empty_batch() -> ReceivedBatch {
    ReceivedBatch {
        messages: Vec::new(),
        commit: Box::new(|_| Box::pin(async { Ok(()) })),
    }
}

/// Whether `message` is a block in the negotiated format; any other counts as itself.
fn is_block(message: &CanonicalMessage, packs: Option<&str>) -> bool {
    packs.is_some_and(|media| crate::support::pack::is_block(message, media))
}

/// The `mqb.src.file_*` keys a record is named by.
struct RecordStamp<'a> {
    path: &'a str,
    epoch: Option<String>,
    /// The block format the reader negotiated with its sink; only such a block holds rows.
    packs: Option<&'static str>,
}

/// How many source records `message` stands for: the rows of a block in the negotiated
/// format, else one, whatever `mqb.pack.count` an ordinary envelope carries.
fn source_records(message: &CanonicalMessage, packs: Option<&str>) -> u64 {
    match packs {
        Some(media) if crate::support::pack::is_block(message, media) => {
            crate::support::pack::rows(std::slice::from_ref(message)) as u64
        }
        _ => 1,
    }
}

impl<'a> RecordStamp<'a> {
    fn new(path: &'a str, epoch: Option<u64>, packs: Option<&'static str>) -> Self {
        let epoch = epoch.map(|epoch| epoch.to_string());
        Self { path, epoch, packs }
    }

    /// Numbers `messages` on from `next_record`. A block is numbered by its first record and
    /// notes its last.
    fn apply(&self, messages: &mut [CanonicalMessage], next_record: &mut u64) {
        for message in messages {
            message.set_metadata("mqb.src.file_path", self.path);
            message.set_metadata("mqb.src.file_record", next_record.to_string());
            if let Some(epoch) = &self.epoch {
                message.set_metadata("mqb.src.file_epoch", epoch);
            }
            let rows = source_records(message, self.packs);
            if is_block(message, self.packs) {
                let end = *next_record + rows - 1;
                message.set_metadata(
                    crate::support::source_ranges::BLOCK_END_KEY,
                    end.to_string(),
                );
            }
            *next_record += rows;
        }
    }
}

impl FileConsumer {
    fn wrap(backend: ConsumerBackend) -> Self {
        Self {
            backend,
            path: String::new(),
            startup_open_error: None,
            source_metadata: false,
            next_record: 0,
            run_epoch: None,
            exit_on_empty: false,
        }
    }

    pub async fn new(config: &FileConfig) -> anyhow::Result<Self> {
        Self::new_with_source_metadata(config, config.source_metadata).await
    }

    /// `source_metadata` is the effective flag: the route enables it for an idempotent
    /// output even when the input config leaves it unset.
    pub async fn new_with_source_metadata(
        config: &FileConfig,
        source_metadata: bool,
    ) -> anyhow::Result<Self> {
        let startup_open_error = probe_source_path(&config.path)?;
        let mut consumer = Self::new_backend(config).await?;
        consumer.path = config.path.clone();
        consumer.startup_open_error = startup_open_error;
        consumer.source_metadata = source_metadata;
        if let ConsumerBackend::Tail(tail) = &consumer.backend {
            consumer.next_record = tail.first_record;
        }
        // `consume` always reads from byte 0, so its record index is reproducible and two
        // runs deliberately produce the same names — that is what makes the sink idempotent.
        // `subscribe` starts at the current end and `group_subscribe` resumes at a stored
        // byte offset, so their index restarts at 0 over records a previous run already
        // numbered. Without an epoch those names would collide and the sink would discard
        // the new records as already-covered; with one they stay distinct and ordered, at
        // the cost of cross-restart deduplication.
        consumer.run_epoch = (source_metadata
            && !matches!(&config.mode, None | Some(FileConsumerMode::Consume { .. })))
        .then(next_run_epoch);
        Ok(consumer)
    }

    async fn new_backend(config: &FileConfig) -> anyhow::Result<Self> {
        let delimiter = parse_delimiter(config.delimiter.as_deref())?;
        let csv = CsvDialect::for_format(&config.format, &config.csv, &delimiter)?;
        csv.check_source()?;
        let format = config.format.clone();
        if matches!(format, FileFormat::Csv)
            && matches!(
                &config.mode,
                Some(FileConsumerMode::Subscribe { delete: true })
            )
        {
            return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                "FileFormat::Csv is not supported with Subscribe {{ delete: true }} mode"
            ))
            .into());
        }
        validate_member_settings(config)?;
        if config.compression != Compression::None || config.encryption.is_some() {
            if !matches!(
                &config.mode,
                None | Some(FileConsumerMode::Consume { delete: false })
            ) {
                return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                    "file 'compression'/'encryption' is only supported with the default `consume` mode (no delete, no group_id)"
                ))
                .into());
            }
            // Member-based files (compressed and/or encrypted) have no seekable
            // line offsets, so they use a dedicated reader that decodes from the
            // start of the file.
            #[cfg(any(feature = "compression", feature = "encryption"))]
            return Self::new_member_consumer(config, delimiter, format, csv).await;
        }
        // No codec configured: guard against reading a compressed file as plaintext,
        // which would otherwise split the raw bytes on newlines and emit binary garbage
        // as "messages" under a clean success. A known compressor magic at offset 0 is
        // unambiguous here (a JSON/text member never starts with these bytes).
        if let Some(codec) = sniff_compression_magic(&config.path) {
            return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                "file '{}' begins with a {codec} magic header but no `compression` is configured; \
                 set `compression: {codec}` (and any `encryption`) to match how it was written",
                config.path
            ))
            .into());
        }
        // Same guard for encryption: the envelope is behind an 8-byte frame prefix,
        // so a compressor magic never shows up at offset 0 for an encrypted file.
        if looks_encrypted_at_rest(&config.path) {
            return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                "file '{}' looks encrypted but no `encryption` is configured; \
                 set `encryption` (and any `compression`) to match how it was written",
                config.path
            ))
            .into());
        }
        match &config.mode {
            None | Some(FileConsumerMode::Consume { delete: false }) => {
                Self::new_tail(&config.path, false, None, delimiter.clone(), format, csv).await
            }
            Some(FileConsumerMode::Subscribe { delete: false }) => {
                Self::new_tail(&config.path, true, None, delimiter.clone(), format, csv).await
            }
            Some(FileConsumerMode::GroupSubscribe {
                group_id,
                read_from_tail,
            }) => {
                let start_at_end = *read_from_tail;
                Self::new_tail(
                    &config.path,
                    start_at_end,
                    Some(group_id.clone()),
                    delimiter.clone(),
                    format,
                    csv,
                )
                .await
            }
            Some(FileConsumerMode::Consume { delete: true }) => {
                let (msg_tx, msg_rx) = async_channel::bounded(100);
                let file_lock = get_file_lock(&config.path);
                let lines_in_memory = Arc::new(AtomicUsize::new(0));
                let extra_lines = ExtraLines::default();
                let extra_lines_clone = extra_lines.clone();
                let kept_header = Arc::new(AtomicUsize::new(0));
                let kept_header_clone = kept_header.clone();
                let file_id = QueueFileId::default();
                let file_id_clone = file_id.clone();
                let replaced = Arc::new(AtomicBool::new(false));
                let replaced_clone = replaced.clone();
                let drain_on_empty = Arc::new(AtomicBool::new(false));
                let drain_on_empty_clone = drain_on_empty.clone();
                let gave_up = Arc::new(StdMutex::new(None));
                let gave_up_clone = gave_up.clone();
                let ready = Arc::new(AtomicBool::new(false));
                let ready_clone = ready.clone();
                let lines_clone = lines_in_memory.clone();
                let lock_clone = file_lock.clone();
                let runtime = tokio::runtime::Handle::current();
                let path_clone = config.path.clone();

                let delimiter_clone = delimiter.clone();
                let format_clone = format.clone();
                let csv_clone = csv.clone();
                std::thread::spawn(move || {
                    run_file_queue_task(
                        path_clone,
                        msg_tx,
                        lines_clone,
                        lock_clone,
                        runtime,
                        delimiter_clone,
                        format_clone,
                        csv_clone,
                        ready_clone,
                        extra_lines_clone,
                        kept_header_clone,
                        file_id_clone,
                        replaced_clone,
                        drain_on_empty_clone,
                        gave_up_clone,
                    );
                });

                info!(path = %config.path, mode = "queue (delete, optimized)", "File consumer connected");
                Ok(Self::wrap(ConsumerBackend::Queue(FileQueueConsumer {
                    msg_rx,
                    lines_in_memory,
                    extra_lines,
                    ledger: Default::default(),
                    kept_header,
                    file_id,
                    replaced,
                    drain_on_empty,
                    gave_up,
                    path: config.path.clone(),
                    file_lock,
                    buffer: Arc::new(Mutex::new(Vec::new())),
                    delimiter,
                    format,
                    csv,
                    ready,
                    pending_eof: false,
                    received: Vec::new(),
                    nacked: Default::default(),
                })))
            }
            Some(FileConsumerMode::Subscribe { delete: true }) => {
                let key = format!(
                    "{}|subscribe|delete|{:?}|{:?}",
                    config.path, format, delimiter
                );

                let (store, errors) = if let Some(store) = {
                    let mut stores = FILE_EVENT_STORES.lock().await;
                    stores.retain(|_, (store, _)| store.strong_count() > 0);
                    (stores.get(&key)).and_then(|(w, errors)| Some((w.upgrade()?, errors.clone())))
                } {
                    store
                } else {
                    let created =
                        create_file_event_store(&config.path, delimiter.clone(), format).await?;
                    let mut stores = FILE_EVENT_STORES.lock().await;
                    stores
                        .get(&key)
                        .and_then(|(w, errors)| Some((w.upgrade()?, errors.clone())))
                        .unwrap_or_else(|| {
                            let weak = Arc::downgrade(&created.0);
                            stores.insert(key.clone(), (weak, created.1.clone()));
                            created
                        })
                };

                let subscriber_id = format!("file-sub-{}", fast_uuid_v7::gen_id_str());
                info!(path = %config.path, mode = "subscribe (delete)", subscriber_id = %subscriber_id, "File consumer connected");

                Ok(Self::wrap(ConsumerBackend::EventStore(
                    store.consumer(subscriber_id),
                    errors,
                )))
            }
        }
    }

    /// Consumer for member-based files (compressed and/or encrypted): a
    /// dedicated reader thread decodes the whole stream from the start.
    /// Restricted to the plain consume mode by the validation in `new`.
    #[cfg(any(feature = "compression", feature = "encryption"))]
    async fn new_member_consumer(
        config: &FileConfig,
        delimiter: Vec<u8>,
        format: FileFormat,
        csv: CsvDialect,
    ) -> anyhow::Result<Self> {
        let (msg_tx, msg_rx) = async_channel::bounded(100);
        let ready = Arc::new(AtomicBool::new(false));
        let ready_clone = ready.clone();
        let decode_error: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
        let decode_error_clone = decode_error.clone();
        let drain_on_empty = Arc::new(AtomicBool::new(false));
        let drain_clone = drain_on_empty.clone();

        let compression = config.compression;
        #[cfg(feature = "encryption")]
        let crypto = config
            .encryption
            .as_ref()
            .map(Crypto::new_at_rest)
            .transpose()?
            .map(Arc::new);
        let make_reader = move |file: std::fs::File| -> Box<dyn std::io::Read> {
            #[cfg(feature = "encryption")]
            if let Some(crypto) = &crypto {
                return Box::new(EncryptedFramesReader::new(
                    std::io::BufReader::new(file),
                    crypto.clone(),
                    compression,
                ));
            }
            #[cfg(feature = "compression")]
            return crate::support::compression::decompress_reader(
                compression,
                std::io::BufReader::new(file),
            );
            #[cfg(not(feature = "compression"))]
            unreachable!("member consumer without compression or encryption")
        };

        let path_clone = config.path.clone();
        let format_clone = format;
        let csv_clone = csv;
        std::thread::spawn(move || {
            run_file_member_consume_task_sync(
                path_clone,
                msg_tx,
                delimiter,
                format_clone,
                csv_clone,
                ready_clone,
                drain_clone,
                decode_error_clone,
                make_reader,
            );
        });
        info!(path = %config.path, mode = "member consume (compressed/encrypted)", "File consumer connected");
        Ok(Self::wrap(ConsumerBackend::Tail(FileTailConsumer {
            msg_rx,
            buffer: Vec::new(),
            after_seam: None,
            tracking: None,
            ready,
            pending_eof: false,
            decode_error: Some(decode_error),
            drain_on_empty,
            decide_packing: None,
            packs: None,
            requeue: Default::default(),
            again: Default::default(),
            first_record: 0,
            eof_reported: false,
            redelivery_needed: true,
        })))
    }

    async fn new_tail(
        path: &str,
        start_at_end: bool,
        group_id: Option<String>,
        delimiter: Vec<u8>,
        format: FileFormat,
        csv: CsvDialect,
    ) -> anyhow::Result<Self> {
        let (msg_tx, msg_rx) = async_channel::bounded(100);
        let mut stored_offset = None;
        let ready = Arc::new(AtomicBool::new(false));
        let ready_clone = ready.clone();
        let drain_on_empty = Arc::new(AtomicBool::new(false));
        let drain_on_empty_clone = drain_on_empty.clone();
        let mut offset_path = None;

        if let Some(gid) = &group_id {
            let offset_path = offset_path.insert(format!("{}.{}.offset", path, gid));
            if let Ok(content) = tokio::fs::read_to_string(&offset_path).await {
                if let Ok(pos) = content.trim().parse::<u64>() {
                    stored_offset = Some(pos);
                    info!(
                        "Restored offset {} for group {} from {}",
                        pos, gid, offset_path
                    );
                }
            }
        }
        // A pipe or stdin can't be read again: it goes on where it is, without a position.
        let seekable = tokio::fs::metadata(path)
            .await
            .map_or(true, |metadata| metadata.is_file());
        // A reconnect in this run goes on after what was committed. What is saved here is at
        // least as new as an offset file, and adds the ranges delivered past the offset.
        let run_key = seekable
            .then(|| RunKey::new(path, group_id.as_deref()))
            .flatten();
        let saved = run_key.as_ref().and_then(RunKey::saved);
        // What came after the first start belongs to this run, also in a file replaced since.
        let start_at_end = start_at_end
            && stored_offset.is_none()
            && !run_key.as_ref().is_some_and(RunKey::opened_before);
        // The stored offset is one in the file that was there before.
        let replaced = run_key.as_ref().is_some_and(RunKey::replaced);
        let resumed = saved.is_some();
        let (mut low, delivered) = match saved {
            Some((low, ranges)) => {
                info!(
                    path = %path,
                    position = low.byte,
                    delivered_ranges = ranges.len(),
                    "Resuming the file where this run's commits ended"
                );
                (low, ranges)
            }
            None => {
                let byte = stored_offset.filter(|_| !replaced).unwrap_or(0);
                (Mark { byte, record: 0 }, Vec::new())
            }
        };
        let mut initial_offset = low.byte;

        if initial_offset == 0 && start_at_end {
            if let Ok(metadata) = tokio::fs::metadata(path).await {
                initial_offset = metadata.len();
                low.byte = initial_offset;
            }
        }
        // The place a first start chose needs no write until something is committed.
        let written = stored_offset.or((!resumed).then_some(low.byte));
        let offset_file = offset_path
            .map(|offset_path| OffsetFile::open(&offset_path, written))
            .transpose()?;
        let tracking = (seekable || offset_file.is_some()).then(|| Tracking {
            tracker: Tracker::new(Progress::new(low, &delivered), run_key, offset_file),
            ends: Default::default(),
            open: low,
        });
        let tracker = tracking.as_ref().map(|t| Arc::clone(&t.tracker));
        // Past the first record, a CSV reader still needs the file's header.
        let read_header_first = seekable && initial_offset > 0 && matches!(format, FileFormat::Csv);

        let path_clone = path.to_string();
        // A block splits on `\n`, so another delimiter could cut a record holding one.
        let packable =
            matches!(format, FileFormat::Csv) && group_id.is_none() && delimiter == b"\n";
        let format_clone = format;
        let csv_clone = csv;
        let fatal_error: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
        let fatal_error_clone = fatal_error.clone();
        let (decide_packing, packing) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            run_file_tail_task_sync(
                path_clone,
                msg_tx,
                initial_offset,
                delivered.into(),
                tracker,
                read_header_first,
                group_id,
                delimiter,
                format_clone,
                csv_clone,
                ready_clone,
                drain_on_empty_clone,
                fatal_error_clone,
                packing,
            );
        });

        info!(path = %path, mode = "tail (no-delete, optimized)", "File consumer connected");

        Ok(Self::wrap(ConsumerBackend::Tail(FileTailConsumer {
            msg_rx,
            buffer: Vec::new(),
            after_seam: None,
            tracking,
            ready,
            pending_eof: false,
            decode_error: Some(fatal_error),
            drain_on_empty,
            decide_packing: packable.then_some(decide_packing),
            packs: None,
            requeue: Default::default(),
            again: Default::default(),
            first_record: low.record,
            eof_reported: false,
            redelivery_needed: true,
        })))
    }

    /// Returns true if the consumer is ready to receive messages.
    pub fn is_ready(&self) -> bool {
        match &self.backend {
            ConsumerBackend::EventStore(..) => true,
            ConsumerBackend::Tail(c) => c.ready.load(Ordering::SeqCst),
            ConsumerBackend::Queue(c) => c.ready.load(Ordering::SeqCst),
        }
    }
}

#[async_trait]
impl MessageConsumer for FileConsumer {
    fn set_exit_on_empty(&mut self, exit_on_empty: bool) {
        self.exit_on_empty = exit_on_empty;
        match &mut self.backend {
            // Only the delimiter-splitting tail reader distinguishes a complete final
            // record from a torn mid-write; propagate the drain intent to its thread.
            ConsumerBackend::Tail(c) => c.drain_on_empty.store(exit_on_empty, Ordering::SeqCst),
            // The event-store backend blocks for new events; forward so it can drain too.
            ConsumerBackend::EventStore(c, _) => c.set_exit_on_empty(exit_on_empty),
            ConsumerBackend::Queue(c) => c.drain_on_empty.store(exit_on_empty, Ordering::SeqCst),
        }
    }

    // Keeps the ordered default of `commit_requires_order`: the queue backend deletes lines
    // from the front, and `Progress` joins records without a known end across batches.
    async fn receive_batch(&mut self, max_messages: usize) -> Result<ReceivedBatch, ConsumerError> {
        let mut batch = self.receive_batch_inner(max_messages).await?;
        // The tail reader stamps its own, before it keeps a copy for redelivery.
        if self.source_metadata && !matches!(self.backend, ConsumerBackend::Tail(_)) {
            let stamp = RecordStamp::new(&self.path, self.run_epoch, None);
            stamp.apply(&mut batch.messages, &mut self.next_record);
        }
        Ok(batch)
    }

    fn set_redelivery_needed(&mut self, needed: bool) {
        if let ConsumerBackend::Tail(c) = &mut self.backend {
            c.redelivery_needed = needed;
        }
    }

    /// Syncs the offset file of a consumer group, which commits leave to the background.
    fn on_disconnect_hook(&self) -> Option<crate::traits::BoxFuture<'_, anyhow::Result<()>>> {
        let ConsumerBackend::Tail(c) = &self.backend else {
            return None;
        };
        let tracker = &c.tracking.as_ref().filter(|_| c.has_offset_file())?.tracker;
        Some(Box::pin(async move {
            tracker.sync().await.map_err(|e| {
                let reason = anyhow::Error::new(e).context("the group's offset was not saved");
                ConsumerError::Permanent(reason).into()
            })
        }))
    }

    /// Packs CSV records into blocks when the sink takes them and no offset is committed per
    /// row: `text/csv` as read, else an Arrow stream of text columns. With source metadata
    /// only Arrow, the block format that carries positions (its first record and its last):
    /// what turns `text/csv` into other blocks drops them.
    fn offer_packed(&mut self, accepts: &dyn Fn(&str) -> crate::traits::PackSupport) {
        use crate::support::pack::{ARROW_STREAM, CSV};
        if let ConsumerBackend::Tail(c) = &mut self.backend {
            let formats: &[&'static str] = match (cfg!(feature = "arrow"), self.source_metadata) {
                (true, false) => &[CSV, ARROW_STREAM],
                (true, true) => &[ARROW_STREAM],
                (false, false) => &[CSV],
                (false, true) => &[],
            };
            c.packs = (c.decide_packing.is_some() && !c.has_offset_file())
                .then(|| formats.iter().copied().find(|f| accepts(f).is_accept()))
                .flatten();
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl FileConsumer {
    async fn receive_batch_inner(
        &mut self,
        max_messages: usize,
    ) -> Result<ReceivedBatch, ConsumerError> {
        // The path was unopenable at startup. A live tail waits for it (rotation,
        // a writer that hasn't created it yet), but a drain has nothing to wait
        // for, so re-probe and fail rather than block forever on a typo'd path.
        if self.exit_on_empty && self.startup_open_error.is_some() {
            match probe_source_path(&self.path) {
                Ok(None) => self.startup_open_error = None,
                Ok(Some(reason)) => return Err(ConsumerError::Permanent(anyhow::anyhow!(reason))),
                Err(e) => return Err(ConsumerError::Permanent(e)),
            }
        }

        match &mut self.backend {
            ConsumerBackend::EventStore(c, errors) => loop {
                let batch = c.receive_batch(max_messages).await?;
                if !batch.messages.is_empty() || max_messages == 0 || errors.at_eof()? {
                    return Ok(batch);
                }
            },
            ConsumerBackend::Tail(c) => {
                let stamp = (self.source_metadata).then_some((self.path.as_str(), self.run_epoch));
                c.receive(max_messages, &mut self.next_record, stamp).await
            }
            ConsumerBackend::Queue(c) => c.receive(max_messages).await,
        }
    }
}

#[cfg(test)]
mod tests;
