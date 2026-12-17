//  mq-bridge
//  © Copyright 2025, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge
use crate::CanonicalMessage;
use crate::canonical_message::tracing_support::LazyMessageIds;
use crate::event_store::{EventStore, EventStoreConsumer, RetentionPolicy};
use crate::models::{Compression, FileConfig, FileConsumerMode, FileFormat, FileFsync, NameBy};
#[cfg(feature = "encryption")]
use crate::support::crypto::Crypto;
use crate::support::local_staging::{LocalStaging, StagedName};
use crate::support::source_ranges::{CoveredRanges, finalized_name};
use crate::traits::{
    ConsumerError, MessageConsumer, MessagePublisher, PublisherError, ReceivedBatch, SentBatch,
};
use anyhow::Context;
use async_trait::async_trait;
use once_cell::sync::Lazy;
use std::any::Any;
use std::collections::HashMap;
use std::io::Seek;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{self, AsyncBufReadExt, BufReader};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;
use tracing::{info, instrument, trace, warn};

pub(crate) use crate::codec::CsvDialect;
use crate::codec::CsvSyntax;
use crate::codec::csv::{CsvHeader, parse_delimiter};
use crate::codec::format::{
    RecordEncoding, RecordSpan, decode_records, encode_records, pack_records, parse_message,
    strip_leading_bom,
};
use crate::codec::framing::{complete_lines, record_quotes};

mod progress;
use progress::{Mark, OffsetFile, Progress, RunKey, Served, Span, Tracker};

/// A sink that writes messages to a file, one per line.
static FILE_LOCKS: Lazy<StdMutex<HashMap<String, Arc<Mutex<()>>>>> =
    Lazy::new(|| StdMutex::new(HashMap::new()));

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

/// Reads one *record*, which for CSV may span several delimiters. Every read loop and
/// every record count goes through this, so a multi-line row stays one record everywhere
/// — including the `lines_in_memory` bookkeeping that consume mode truncates the file by.
async fn read_record<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    let start = buf.len();
    let mut total = read_until_bytes(reader, delimiter, buf).await?;
    let Some(mut quotes) = record_quotes(format, csv, &buf[start..]) else {
        return Ok(total);
    };
    while total > 0 && quotes.in_quotes() {
        let from = buf.len();
        let n = read_until_bytes(reader, delimiter, buf).await?;
        if n == 0 {
            break; // Unterminated quote at EOF: emit what there is rather than hang.
        }
        quotes.feed(&buf[from..]);
        total += n;
    }
    Ok(total)
}

async fn read_until_bytes<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    delimiter: &[u8],
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    if delimiter.len() == 1 {
        return reader.read_until(delimiter[0], buf).await;
    }
    let last_byte = delimiter[delimiter.len() - 1];
    let mut total_read = 0;
    loop {
        let n = reader.read_until(last_byte, buf).await?;
        if n == 0 {
            return Ok(total_read);
        }
        total_read += n;
        if buf.len() >= delimiter.len() && &buf[buf.len() - delimiter.len()..] == delimiter {
            return Ok(total_read);
        }
    }
}

#[derive(Clone)]
pub struct FilePublisher {
    path: String,
    file_lock: Arc<Mutex<()>>,
    delimiter: Vec<u8>,
    format: FileFormat,
    csv: CsvDialect,
    name_by: NameBy,
    part_extension: String,
    covered_ranges: Arc<Mutex<CoveredRanges>>,
    #[cfg(any(feature = "compression", feature = "encryption"))]
    compression: Compression,
    #[cfg(feature = "encryption")]
    crypto: Option<Arc<Crypto>>,
    /// CSV column order, locked in by the first message written. Shared across
    /// clones of this publisher so all writers to the same file agree on it.
    csv_header: Arc<Mutex<Option<Vec<String>>>>,
    /// The append handle between batches; only used under `file_lock`.
    kept_file: Arc<std::sync::Mutex<KeptFile>>,
    fsync: FsyncPolicy,
    /// Part files waiting for a grouped sync; `None` under `fsync: batch`, which syncs each part.
    part_staging: Option<Arc<LocalStaging>>,
}

/// How the appending sink syncs; part files under `source_position` always sync.
#[derive(Clone)]
enum FsyncPolicy {
    Off,
    Batch,
    Periodic(Arc<PeriodicSync>),
}

/// Unsynced-write state shared by a `periodic` sink and its background sync.
struct PeriodicSync {
    /// Set after a write, cleared by the sync that covers it.
    dirty: AtomicBool,
    /// Held across a sync, so `flush` waits for one already running.
    syncing: tokio::sync::Mutex<()>,
    /// The deferred-commit interval; `None` for part files, which sync on their own.
    interval: Option<Duration>,
}

impl PeriodicSync {
    async fn sync(&self, path: &str) -> std::io::Result<()> {
        let _syncing = self.syncing.lock().await;
        if self.dirty.swap(false, Ordering::AcqRel) {
            if let Err(e) = sync_path(path).await {
                self.dirty.store(true, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }
}

async fn sync_path(path: &str) -> std::io::Result<()> {
    let file = OpenOptions::new().append(true).open(path).await?;
    file.sync_data().await
}

/// Syncs `path` every `interval` while it has unsynced writes; ends with the last publisher.
fn spawn_periodic_sync(path: String, interval: Duration, state: Weak<PeriodicSync>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let Some(state) = state.upgrade() else { break };
            if let Err(e) = state.sync(&path).await {
                warn!(path = %path, error = %e, "Periodic fsync of file sink failed");
            }
        }
    });
}

/// Validates the `format`/`compression`/`encryption` settings shared by the file
/// publisher and consumer: both need their Cargo feature enabled.
fn validate_member_settings(config: &FileConfig) -> anyhow::Result<()> {
    if config.format == FileFormat::Parquet {
        return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
            "file 'format: parquet' is not supported (a Parquet file can't be appended to); parquet is only supported by object_store"
        ))
        .into());
    }
    #[cfg(not(feature = "compression"))]
    if config.compression != Compression::None {
        return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
            "file 'compression' requires the `compression` feature"
        ))
        .into());
    }
    #[cfg(not(feature = "encryption"))]
    if config.encryption.is_some() {
        return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
            "file 'encryption' requires the `encryption` feature"
        ))
        .into());
    }
    if config.compression == Compression::None
        && let Some((extension, codec)) = codec_named_by_extension(&config.path)
    {
        warn!(
            path = %config.path,
            "The file name ends in {extension} but `compression` is none, so the data is \
             not compressed. Set `compression: {codec}` to compress it"
        );
    }
    Ok(())
}

/// The extension at the end of `path` that names a codec, and that codec's `compression` value.
fn codec_named_by_extension(path: &str) -> Option<(&'static str, &'static str)> {
    [(".gz", "gzip"), (".zst", "zstd"), (".lz4", "lz4")]
        .into_iter()
        .find(|(extension, _)| path.ends_with(extension))
}

/// Staging files younger than this may belong to a concurrent writer — another worker or an
/// overlapping restart sharing the directory — so only older ones are treated as crash debris.
const STAGING_REAP_AGE: Duration = Duration::from_secs(60);

async fn recover_finalized_file_ranges(
    directory: &Path,
    extension: &str,
) -> anyhow::Result<CoveredRanges> {
    let now = SystemTime::now();
    let mut entries = fs::read_dir(directory).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".stage-") {
            let Ok(metadata) = entry.metadata().await else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age >= STAGING_REAP_AGE {
                match fs::remove_file(entry.path()).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        } else {
            names.push(name);
        }
    }
    Ok(CoveredRanges::from_finalized_names(
        names.iter().map(String::as_str),
        extension,
    ))
}

async fn write_finalized_file(path: &Path, body: &[u8]) -> Result<(), PublisherError> {
    let directory = path
        .parent()
        .ok_or_else(|| PublisherError::NonRetryable(anyhow::anyhow!("missing output directory")))?;
    let staging = directory.join(format!(".stage-{}", fast_uuid_v7::gen_id_str()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&staging)
        .await
        .context("Failed to create idempotent file staging output")?;
    file.write_all(body)
        .await
        .context("Failed to write idempotent file staging output")?;
    file.sync_all()
        .await
        .context("Failed to sync idempotent file staging output")?;
    drop(file);
    fs::rename(&staging, path)
        .await
        .context("Failed to finalize idempotent file output")?;
    Ok(())
}

/// fsyncs `dir` so a new entry in it survives power loss. Windows cannot open a directory
/// handle this way, and some network or FUSE mounts cannot sync one; both are skipped.
async fn sync_directory(dir: &Path) -> std::io::Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let handle = match File::open(dir).await {
        Ok(handle) => handle,
        Err(_) if cfg!(not(unix)) => return Ok(()),
        Err(error) => return Err(error),
    };
    match handle.sync_all().await {
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// `create_dir_all` that also syncs each directory it created into its parent.
async fn create_dir_all_durable(dir: &Path) -> std::io::Result<()> {
    let mut created = Vec::new();
    let mut next = Some(dir);
    while let Some(d) = next.filter(|d| !d.as_os_str().is_empty()) {
        if fs::try_exists(d).await? {
            break;
        }
        created.push(d);
        next = d.parent();
    }
    fs::create_dir_all(dir).await?;
    for d in created {
        if let Some(parent) = d.parent() {
            sync_directory(parent).await?;
        }
    }
    Ok(())
}

impl FilePublisher {
    /// Columns of the header an existing CSV file already has, so appended rows line up
    /// with it. `None` when it has none. A header that cannot be read fails the write:
    /// guessing the columns from the first payload could append rows that do not match it.
    async fn existing_csv_header(&self) -> Result<Option<Vec<String>>, PublisherError> {
        let this = self.clone();
        let read = tokio::task::spawn_blocking(move || this.read_csv_header_sync()).await;
        let error: anyhow::Error = match read {
            Ok(Ok(columns)) => return Ok(columns),
            Ok(Err(e)) => e.into(),
            Err(e) => e.into(),
        };
        Err(PublisherError::Retryable(error.context(format!(
            "Could not read the CSV header of '{}'",
            self.path
        ))))
    }

    fn read_csv_header_sync(&self) -> std::io::Result<Option<Vec<String>>> {
        let file = std::fs::File::open(&self.path)?;
        let mut reader = std::io::BufReader::new(self.decoded_reader(file));
        let mut buf = Vec::new();
        while buf.is_empty() {
            if read_record_sync(
                &mut reader,
                &self.delimiter,
                &FileFormat::Csv,
                &self.csv,
                &mut buf,
            )? == 0
            {
                return Ok(None);
            }
            if buf.ends_with(&self.delimiter) {
                buf.truncate(buf.len() - self.delimiter.len());
            }
            if self.delimiter == b"\n" && buf.ends_with(b"\r") {
                buf.pop();
            }
        }
        let (header, _) = CsvHeader::establish(&self.csv, String::from_utf8_lossy(&buf).as_bytes());
        Ok(Some(header.column_names()))
    }

    /// The file's plaintext, undoing whatever compression/encryption the sink applies.
    fn decoded_reader(&self, file: std::fs::File) -> Box<dyn std::io::Read> {
        #[cfg(feature = "encryption")]
        if let Some(crypto) = &self.crypto {
            return Box::new(EncryptedFramesReader::new(
                std::io::BufReader::new(file),
                crypto.clone(),
                self.compression,
            ));
        }
        #[cfg(feature = "compression")]
        if self.compression != Compression::None {
            return crate::support::compression::decompress_reader(
                self.compression,
                std::io::BufReader::new(file),
            );
        }
        Box::new(file)
    }

    /// Opens the sink with the naming scheme the config alone implies. Without a route there
    /// is no input to resolve `auto` against, so it falls back to `write_time`.
    pub async fn new(config: &FileConfig) -> anyhow::Result<Self> {
        Self::new_with_name_by(config, config.resolved_name_by(false)).await
    }

    pub async fn new_with_name_by(config: &FileConfig, name_by: NameBy) -> anyhow::Result<Self> {
        validate_member_settings(config)?;
        let path_str = &config.path;
        let path = Path::new(path_str);
        let by_source_position = name_by == NameBy::SourcePosition;
        if by_source_position {
            if matches!(config.format, FileFormat::Csv) {
                return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                    "file 'name_by: source_position' does not support CSV (per-part headers are unimplemented)"
                ))
                .into());
            }
            create_dir_all_durable(path).await.with_context(|| {
                format!("Failed to create part-file sink directory: {path_str}")
            })?;
        }
        if let Some(parent) = path.parent() {
            create_dir_all_durable(parent).await.with_context(|| {
                format!("Failed to create parent directory for file: {:?}", parent)
            })?;
        }

        if !by_source_position {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("Failed to open or create file for writing: {path_str}: {e}")
                })?;
        }

        let file_lock = get_file_lock(path_str);
        let delimiter = parse_delimiter(config.delimiter.as_deref())?;
        let csv = CsvDialect::for_format(&config.format, &config.csv, &delimiter)?;
        csv.check_sink()?;
        let format = config.format.clone();
        // Part names must advertise what the bytes actually are: a compressed or sealed part
        // holds one member, so it earns the same suffixes the appending sink's file would.
        let mut part_extension = match format {
            FileFormat::Csv => "csv",
            FileFormat::Raw => "bin",
            FileFormat::Normal | FileFormat::Json | FileFormat::Text => "jsonl",
            FileFormat::Parquet => "parquet",
        }
        .to_string();
        match config.compression {
            Compression::None => {}
            Compression::Gzip => part_extension.push_str(".gz"),
            Compression::Lz4 => part_extension.push_str(".lz4"),
            Compression::Zstd => part_extension.push_str(".zst"),
        }
        if config.encryption.is_some() {
            part_extension.push_str(".enc");
        }
        let covered_ranges = if by_source_position {
            // A local directory scan, unlike the object store's networked LIST.
            recover_finalized_file_ranges(path, &part_extension).await?
        } else {
            CoveredRanges::default()
        };
        if config.fsync == FileFsync::Off && !by_source_position {
            info!(path = %config.path, "File sink does not fsync; an OS crash or power loss can lose acknowledged batches. Set `fsync: periodic` to prevent that");
        }
        let fsync = match config.fsync {
            FileFsync::Off => FsyncPolicy::Off,
            FileFsync::Batch => FsyncPolicy::Batch,
            FileFsync::Periodic => {
                let interval = Duration::from_millis(config.fsync_interval_ms.unwrap_or(1000));
                if interval.is_zero() {
                    return Err(crate::errors::InvalidConfig(anyhow::anyhow!(
                        "file 'fsync_interval_ms' must be greater than 0; use 'fsync: batch' to sync every batch"
                    ))
                    .into());
                }
                let state = Arc::new(PeriodicSync {
                    dirty: AtomicBool::new(false),
                    syncing: tokio::sync::Mutex::new(()),
                    interval: (!by_source_position).then_some(interval),
                });
                if !by_source_position {
                    spawn_periodic_sync(path_str.to_string(), interval, Arc::downgrade(&state));
                }
                FsyncPolicy::Periodic(state)
            }
        };
        let part_staging = (by_source_position && config.fsync != FileFsync::Batch).then(|| {
            let interval = config.fsync_interval_ms.unwrap_or(1000).max(1);
            LocalStaging::new(
                path.to_path_buf(),
                StagedName::Hidden,
                Duration::from_millis(interval),
            )
        });
        info!(path = %path_str, format = ?format, "File sink opened for appending");
        Ok(Self {
            fsync,
            part_staging,
            path: path_str.to_string(),
            file_lock,
            delimiter,
            format,
            name_by,
            part_extension,
            covered_ranges: Arc::new(Mutex::new(covered_ranges)),
            kept_file: Arc::default(),
            #[cfg(any(feature = "compression", feature = "encryption"))]
            compression: config.compression,
            #[cfg(feature = "encryption")]
            crypto: config
                .encryption
                .as_ref()
                .map(Crypto::new_at_rest)
                .transpose()?
                .map(Arc::new),
            csv_header: Arc::new(Mutex::new(None)),
            csv,
        })
    }

    /// The handle kept from the last batch; a failed batch keeps none, so the next one reopens.
    fn take_kept_file(&self) -> KeptFile {
        self.kept_file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    async fn keep_file(&self, file: File, id: Option<(u64, u64)>) {
        if let Some(id) = id {
            let file = file.into_std().await;
            *self.kept_file.lock().unwrap_or_else(|e| e.into_inner()) = Some((file, id));
        }
    }

    /// Applies the `fsync` setting to a batch that was just written and flushed.
    /// `was_empty` also syncs the directory, so a newly created file's entry survives power loss.
    async fn sync_written(&self, file: &File, was_empty: bool) -> std::io::Result<()> {
        match &self.fsync {
            FsyncPolicy::Off => return Ok(()),
            FsyncPolicy::Batch => file.sync_data().await?,
            FsyncPolicy::Periodic(state) => state.dirty.store(true, Ordering::Release),
        }
        if was_empty {
            if let Some(parent) = Path::new(&self.path).parent() {
                sync_directory(parent).await?;
            }
        }
        Ok(())
    }

    /// A batch that fits one write, in a format that doesn't depend on what the file holds:
    /// encoded first, then opened, measured and written in one blocking call (one thread
    /// hand-off instead of one per step). Rollback and sync are as in `send_batch`.
    async fn send_small_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let encoding = RecordEncoding {
            format: self.format.clone(),
            delimiter: self.delimiter.clone(),
            csv: self.csv.clone(),
            columns: None,
        };
        let path = self.path.clone();
        let kept = self.take_kept_file();
        let (file, pre_len, id, written, failed) = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let (encoded, _) = encode_records(encoding, messages, false);
            let (mut file, pre_len, id) = open_append(&path, kept)?;
            let written = (encoded.parts.iter()).try_for_each(|part| file.write_all(part));
            std::io::Result::Ok((file, pre_len, id, written, encoded.failed))
        })
        .await
        .context("Failed to open file for writing batch")?
        .context("Failed to open file for writing batch")?;
        let failed_messages: Vec<_> = (failed.into_iter())
            .map(|(msg, e)| {
                tracing::error!("Failed to serialize message for file sink: {}", e);
                (msg, PublisherError::NonRetryable(anyhow::anyhow!(e)))
            })
            .collect();
        let file = File::from_std(file);
        let written = match written {
            Ok(()) => (self
                .sync_written(&file, pre_len.is_none_or(|len| len == 0))
                .await)
                .context("Failed to sync file"),
            Err(e) => Err(anyhow::Error::from(e).context("Failed to write messages to file")),
        };
        if let Err(e) = written {
            tracing::error!("{e:#}");
            roll_back_partial_batch(&file, pre_len, false, None).await;
            return Err(PublisherError::Retryable(e));
        }
        self.keep_file(file, id).await;
        Ok(SentBatch::from_failures(failed_messages))
    }

    /// Unlike the `object_store` sink, an encode failure here fails the whole batch rather than
    /// splitting the run around the bad record. That is deliberate: `append_record` is fallible in
    /// signature only for the formats this path accepts (`normal`, `json`, `text`, `raw`; CSV is
    /// rejected at open), so the split would be untestable code guarding a case that cannot occur.
    /// If a fallible format ever lands, mirror `ObjectStorePublisher::send_batch_by_source_position`.
    async fn send_batch_by_source_position(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        let _file_guard = self.file_lock.lock().await;
        let mut covered = self.covered_ranges.lock().await;
        let runs = covered
            .uncovered_runs(messages)
            .map_err(PublisherError::NonRetryable)?;

        for run in runs {
            let name = finalized_name(&run.source, run.start, run.end, &self.part_extension)
                .map_err(PublisherError::NonRetryable)?;
            let final_path = Path::new(&self.path).join(&name);
            if !fs::try_exists(&final_path)
                .await
                .context("Failed to check part-file sink output")?
            {
                let encoding = RecordEncoding {
                    format: self.format.clone(),
                    delimiter: self.delimiter.clone(),
                    csv: self.csv.clone(),
                    columns: None,
                };
                let (encoded, _) = encode_records(encoding, run.messages, false);
                if let Some((_, error)) = encoded.failed.into_iter().next() {
                    return Err(PublisherError::NonRetryable(anyhow::anyhow!(error)));
                }
                let body = self.encode_member(encoded.parts.concat())?;
                if let Some(staging) = &self.part_staging {
                    staging.write(final_path, body).await.map_err(|e| {
                        PublisherError::Retryable(
                            anyhow::Error::new(e).context("Failed to stage part-file sink output"),
                        )
                    })?;
                } else {
                    write_finalized_file(&final_path, &body).await?;
                    sync_directory(Path::new(&self.path))
                        .await
                        .context("Failed to sync part-file sink directory")?;
                }
            } else {
                // A retry after a failed directory sync lands here.
                sync_directory(Path::new(&self.path))
                    .await
                    .context("Failed to sync part-file sink directory")?;
            }
            covered
                .insert(run.source, run.start, run.end)
                .map_err(PublisherError::NonRetryable)?;
        }
        Ok(SentBatch::Ack)
    }

    /// Turns a fully built batch body into one self-contained member: compress, then seal into
    /// a `[u64 be length][sealed bytes]` frame. Compressed members self-delimit; a sealed one
    /// does not, hence the frame. Returns the body untouched when neither is configured.
    ///
    /// The appending path concatenates these into one file and the idempotent path writes each
    /// as its own part file, but the encoding is identical either way, so the same reader
    /// handles both and neither adds a format of its own.
    #[allow(unused_mut)]
    fn encode_member(&self, mut body: Vec<u8>) -> Result<Vec<u8>, PublisherError> {
        #[cfg(feature = "compression")]
        if self.compression != Compression::None {
            body = crate::support::compression::compress_member(self.compression, &body)
                .map_err(|e| PublisherError::NonRetryable(anyhow::anyhow!(e)))?;
        }
        #[cfg(feature = "encryption")]
        if let Some(crypto) = &self.crypto {
            let sealed = crypto
                .seal(&body, b"")
                .map_err(PublisherError::NonRetryable)?;
            // The consumer rejects any frame whose length prefix exceeds this cap, so a batch
            // sealing larger than it would be written but never read back. Fail fast and tell
            // the operator to shrink batch_size rather than emit a member that corrupts the
            // stream on read.
            if sealed.len() as u64 > MAX_ENCRYPTED_FRAME_BYTES {
                return Err(PublisherError::NonRetryable(anyhow::anyhow!(
                    "encrypted batch frame is {} bytes, exceeding the {} byte cap the consumer can read; reduce batch_size",
                    sealed.len(),
                    MAX_ENCRYPTED_FRAME_BYTES
                )));
            }
            body = Vec::with_capacity(8 + sealed.len());
            body.extend_from_slice(&(sealed.len() as u64).to_be_bytes());
            body.extend_from_slice(&sealed);
        }
        Ok(body)
    }

    /// True when batches are written as self-contained members (compressed
    /// and/or encrypted) rather than plain appended lines.
    #[cfg(any(feature = "compression", feature = "encryption"))]
    fn is_member_mode(&self) -> bool {
        #[allow(unused_mut)]
        let mut member = self.compression != Compression::None;
        #[cfg(feature = "encryption")]
        {
            member |= self.crypto.is_some();
        }
        member
    }

    /// Writes one batch as a single self-contained member appended to the file.
    /// Compressed members (gzip/lz4) self-delimit, so the file stays a standard
    /// `.gz`/`.lz4` stream. An encrypted (sealed) member does not, so it is
    /// wrapped in a `[u64 be length][sealed bytes]` frame instead.
    #[cfg(any(feature = "compression", feature = "encryption"))]
    async fn send_batch_member(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        // Open up front, before the CPU-bound encode/compress/seal below. Order matters for
        // throughput: this task lands in the producer thread's LIFO slot, so any CPU before its
        // first suspension holds the producer there. `open` always suspends (blocking-pool hop);
        // building the member first cost ~1.9ms/batch of producer stall, ~35% slower compressed
        // writes, and pinned the pipeline to one core regardless of `concurrency`.
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
            .context("Failed to open file for writing batch member")?;
        // Members are concatenated, so the decoded stream is one continuous line
        // stream: the CSV header goes into the first member of a new file only.
        let is_csv = matches!(self.format, FileFormat::Csv);
        // CSV takes the file lock for the whole batch, because its header line has to land
        // in the *first* member of the file: the emptiness check, the header decision and
        // the append must stay atomic. Every other format appends self-contained records in
        // any order, so it leaves this `None` and the CPU-bound encode/compress/seal runs
        // outside the lock — the append below locks only if this is still `None`.
        let mut file_guard = if is_csv {
            Some(self.file_lock.lock().await)
        } else {
            None
        };
        // Only a successful stat reporting zero bytes counts as empty. A failed stat is
        // treated as non-empty (matching the plain path's `pre_len == Some(0)`), so a
        // header can never be inserted into the middle of a file we could not measure.
        // The not-yet-created case is still empty: the append below creates the file.
        let file_is_empty = is_csv
            && match tokio::fs::metadata(&self.path).await {
                Ok(m) => m.len() == 0,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
        let mut csv_header_guard = if is_csv {
            Some(self.csv_header.lock().await)
        } else {
            None
        };
        if let Some(hdr) = csv_header_guard.as_mut() {
            if hdr.is_none() && !file_is_empty && self.csv.reads_header_back() {
                **hdr = self.existing_csv_header().await?;
            }
        }
        let encoding = RecordEncoding {
            format: self.format.clone(),
            delimiter: self.delimiter.clone(),
            csv: self.csv.clone(),
            columns: csv_header_guard.as_ref().and_then(|hdr| (**hdr).clone()),
        };
        let (encoded, columns) = encode_records(encoding, messages, file_is_empty);
        if let Some(hdr) = csv_header_guard.as_mut() {
            **hdr = columns;
        }
        let wrote_csv_header = encoded.wrote_header;
        let raw = encoded.parts.concat();
        let failed_messages: Vec<_> = (encoded.failed.into_iter())
            .map(|(msg, e)| {
                tracing::error!("Failed to serialize message for file sink member: {}", e);
                (msg, PublisherError::NonRetryable(anyhow::anyhow!(e)))
            })
            .collect();

        if !raw.is_empty() {
            // Every failure below leaves the member off disk (unwritten or rolled back), so a
            // CSV header established for this batch is cleared afterwards — otherwise the
            // retry would think the header was already written and emit a headerless file.
            let outcome: Result<(), PublisherError> = async {
                let member = self.encode_member(raw)?;

                // The member is fully built by now, so unless the batch already holds the
                // lock (CSV), it is taken here and covers only the append.
                if file_guard.is_none() {
                    file_guard = Some(self.file_lock.lock().await);
                }
                // Length before the append: a failed write_all can leave a partial
                // member behind, which would corrupt the concatenated stream and get
                // compounded by the Retryable re-append. Truncate back to this
                // known-good member boundary on failure so a retry appends cleanly.
                let pre_len = file
                    .metadata()
                    .await
                    .context("Failed to stat file before member write")?
                    .len();
                // Append the whole member in one write so a concurrent reader never
                // observes a torn member (the consumer also guards against it).
                if let Err(e) = file.write_all(&member).await {
                    if let Err(te) = file.set_len(pre_len).await {
                        tracing::error!(
                            "Failed to truncate file back to {} after member write error: {}",
                            pre_len,
                            te
                        );
                        // Rollback failed, so a partial member is still on disk. A Retryable
                        // re-append would concatenate onto that torn member and corrupt the
                        // whole stream, so fail permanently instead of letting a retry compound it.
                        return Err(PublisherError::NonRetryable(anyhow::Error::new(e).context(
                        "Failed to write member to file and could not truncate the partial write",
                    )));
                    }
                    return Err(PublisherError::Retryable(
                        anyhow::Error::new(e).context("Failed to write member to file"),
                    ));
                }
                // Same rollback as the write above: a failed flush can leave a partial
                // member on disk, which a Retryable re-append would concatenate onto.
                if let Err(e) = file.flush().await {
                    if let Err(te) = file.set_len(pre_len).await {
                        tracing::error!(
                            "Failed to truncate file back to {} after member flush error: {}",
                            pre_len,
                            te
                        );
                        return Err(PublisherError::NonRetryable(anyhow::Error::new(e).context(
                        "Failed to flush member to file and could not truncate the partial write",
                    )));
                    }
                    return Err(PublisherError::Retryable(
                        anyhow::Error::new(e).context("Failed to flush file"),
                    ));
                }
                if let Err(e) = self.sync_written(&file, pre_len == 0).await {
                    if let Err(te) = file.set_len(pre_len).await {
                        tracing::error!(
                            "Failed to truncate file back to {} after member sync error: {}",
                            pre_len,
                            te
                        );
                        return Err(PublisherError::NonRetryable(anyhow::Error::new(e).context(
                        "Failed to sync member to file and could not truncate the partial write",
                    )));
                    }
                    return Err(PublisherError::Retryable(
                        anyhow::Error::new(e).context("Failed to sync file"),
                    ));
                }
                Ok(())
            }
            .await;
            if let Err(e) = outcome {
                if wrote_csv_header {
                    if let Some(hdr) = csv_header_guard.as_mut() {
                        **hdr = None;
                    }
                }
                return Err(e);
            }
        }

        Ok(SentBatch::from_failures(failed_messages))
    }
}

/// An append handle with the identity of the file it was opened on.
type KeptFile = Option<(std::fs::File, (u64, u64))>;
/// A file opened for appending, with its length and identity.
type Opened = (std::fs::File, Option<u64>, Option<(u64, u64)>);

/// Reuses `kept` while `path` still names the file it was opened on, else opens `path` for
/// appending, so a deleted, rotated or replaced file is reopened. Also returns the file's
/// length and identity; without an identity (Windows) the file is opened every batch.
fn open_append(path: &str, kept: KeptFile) -> std::io::Result<Opened> {
    let current = std::fs::metadata(path).ok().and_then(|m| file_identity(&m));
    let file = match kept {
        Some((file, id)) if current == Some(id) => file,
        _ => std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?,
    };
    let meta = file.metadata().ok();
    let len = meta.as_ref().map(|m| m.len());
    let id = meta.as_ref().and_then(file_identity);
    Ok((file, len, id))
}

/// Truncates the append-mode file back to `pre_len` (its length before the batch) so a Retryable
/// re-append starts from a clean record boundary instead of duplicating a partially written prefix.
/// When the file's CSV header was written in this batch it is rolled off with the prefix, so the
/// in-memory "header written" flag is cleared to make the retry rewrite it. `pre_len == None` (the
/// pre-batch stat failed) skips the rollback and preserves the old duplicate-on-retry behaviour.
async fn roll_back_partial_batch(
    file: &File,
    pre_len: Option<u64>,
    wrote_csv_header: bool,
    csv_header: Option<&mut tokio::sync::MutexGuard<'_, Option<Vec<String>>>>,
) {
    let Some(pl) = pre_len else { return };
    // A pipe or terminal (stdout) has nothing to roll back.
    if !matches!(file.metadata().await, Ok(m) if m.is_file()) {
        return;
    }
    if let Err(te) = file.set_len(pl).await {
        tracing::error!(
            "Failed to truncate file back to {} after write error: {}",
            pl,
            te
        );
        return;
    }
    if wrote_csv_header {
        if let Some(hdr) = csv_header {
            **hdr = None;
        }
    }
}

#[async_trait]
impl MessagePublisher for FilePublisher {
    #[instrument(skip_all, fields(batch_size = messages.len()), level = "debug")]
    async fn send_batch(
        &self,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        if messages.is_empty() {
            return Ok(SentBatch::Ack);
        }

        if self.name_by == NameBy::SourcePosition {
            return self.send_batch_by_source_position(messages).await;
        }

        #[cfg(any(feature = "compression", feature = "encryption"))]
        if self.is_member_mode() {
            return self.send_batch_member(messages).await;
        }

        trace!(count = messages.len(), path = %self.path, message_ids = ?LazyMessageIds(&messages), "Writing batch to file");
        let _file_guard = self.file_lock.lock().await;
        // A batch up to 1 MiB is opened, written and closed in one blocking call.
        const WRITE_SIZE: usize = 1 << 20;
        let size: usize = (messages.iter())
            .map(|msg| msg.payload.len() + self.delimiter.len())
            .sum();
        if !matches!(self.format, FileFormat::Csv) && size <= WRITE_SIZE {
            return self.send_small_batch(messages).await;
        }

        // Length before the batch, opened and measured in one blocking call: a failed batch is
        // truncated back to it, so a retry appends cleanly. `None`: stat failed, no rollback.
        let path = self.path.clone();
        let kept = self.take_kept_file();
        let (file, pre_len, id) = tokio::task::spawn_blocking(move || open_append(&path, kept))
            .await
            .context("Failed to open file for writing batch")?
            .context("Failed to open file for writing batch")?;
        let mut file = File::from_std(file);
        let file_is_empty = matches!(self.format, FileFormat::Csv) && pre_len == Some(0);
        let mut csv_header_guard = if matches!(self.format, FileFormat::Csv) {
            Some(self.csv_header.lock().await)
        } else {
            None
        };
        if let Some(hdr) = csv_header_guard.as_mut() {
            if hdr.is_none() && pre_len.is_some_and(|len| len > 0) {
                **hdr = self.existing_csv_header().await?;
            }
        }
        let mut encoding = RecordEncoding {
            format: self.format.clone(),
            delimiter: self.delimiter.clone(),
            csv: self.csv.clone(),
            columns: csv_header_guard.as_ref().and_then(|hdr| (**hdr).clone()),
        };
        // Encoded and written a window at a time, so a large batch is never held encoded whole.
        const WINDOW_BYTES: usize = 8 << 20;
        let mut wrote_csv_header = false;
        let mut failed_messages = Vec::new();
        let mut pending = messages.into_iter().peekable();
        let with_metadata = matches!(
            self.format,
            FileFormat::Normal | FileFormat::Json | FileFormat::Text
        );
        let record_bytes = |msg: &CanonicalMessage| {
            let metadata = if with_metadata {
                msg.metadata.byte_len()
            } else {
                0
            };
            msg.payload.len() + metadata + self.delimiter.len()
        };
        let written: anyhow::Result<()> = async {
            while pending.peek().is_some() {
                let (mut window, mut bytes) = (Vec::new(), 0);
                while let Some(msg) = pending
                    .next_if(|msg| window.is_empty() || bytes + record_bytes(msg) <= WINDOW_BYTES)
                {
                    bytes += record_bytes(&msg);
                    window.push(msg);
                }
                let (encoding_now, header) = (encoding.clone(), file_is_empty && !wrote_csv_header);
                let (encoded, columns) =
                    if window.len() < crate::support::parallel::MIN_PARALLEL_BATCH {
                        encode_records(encoding_now, window, header)
                    } else {
                        let encode = move || encode_records(encoding_now, window, header);
                        match tokio::task::spawn_blocking(encode).await {
                            Ok(encoded) => encoded,
                            Err(error) => std::panic::resume_unwind(error.into_panic()),
                        }
                    };
                // Set before the write: a rollback has to clear the header even when the write fails.
                if let Some(hdr) = csv_header_guard.as_mut() {
                    **hdr = columns.clone();
                }
                encoding.columns = columns;
                wrote_csv_header |= encoded.wrote_header;
                failed_messages.extend(encoded.failed.into_iter().map(|(msg, e)| {
                    tracing::error!("Failed to serialize message for file sink: {}", e);
                    (msg, PublisherError::NonRetryable(anyhow::anyhow!(e)))
                }));
                for part in &encoded.parts {
                    file.write_all(part)
                        .await
                        .context("Failed to write messages to file")?;
                }
            }
            file.flush().await.context("Failed to flush file")?;
            self.sync_written(&file, pre_len.is_none_or(|len| len == 0))
                .await
                .context("Failed to sync file")
        }
        .await;

        // The whole batch is retried, so nothing of it may stay in the file.
        if let Err(e) = written {
            tracing::error!("{e:#}");
            let header = csv_header_guard.as_mut();
            roll_back_partial_batch(&file, pre_len, wrote_csv_header, header).await;
            return Err(PublisherError::Retryable(e));
        }
        self.keep_file(file, id).await;
        Ok(SentBatch::from_failures(failed_messages))
    }

    async fn flush(&self) -> anyhow::Result<()> {
        if let Some(staging) = &self.part_staging {
            return Ok(staging.finalize().await?);
        }
        if let FsyncPolicy::Periodic(state) = &self.fsync {
            state.sync(&self.path).await?;
        }
        Ok(())
    }

    /// `periodic` and staged parts ack before the sync, so the route holds commits until `flush`.
    fn deferred_commit_interval(&self) -> Option<Duration> {
        if let Some(staging) = &self.part_staging {
            return Some(staging.interval());
        }
        match &self.fsync {
            FsyncPolicy::Periodic(state) => state.interval,
            _ => None,
        }
    }

    /// Syncs the last `periodic` window when the route stops; the background task ends unsynced.
    fn on_disconnect_hook(&self) -> Option<crate::traits::BoxFuture<'_, anyhow::Result<()>>> {
        (self.part_staging.is_some() || matches!(self.fsync, FsyncPolicy::Periodic(_)))
            .then(|| self.flush())
    }

    /// A file is an ordered log by construction: appending batches in the order they
    /// were read is the whole point of exporting to JSONL/CSV.
    fn requires_ordered_publish(&self) -> bool {
        true
    }

    /// `raw` writes each payload and the delimiter, so an NDJSON block comes out as its rows
    /// would. Other formats write one record per message.
    fn accepts_packed(&self, format: &str) -> crate::traits::PackSupport {
        use crate::traits::PackSupport::{Accept, Disabled, Unsupported};
        if format != crate::support::pack::NDJSON {
            return Unsupported("the file sink takes NDJSON blocks only".into());
        }
        #[cfg(any(feature = "compression", feature = "encryption"))]
        if self.is_member_mode() {
            return Disabled("the file sink compresses or encrypts each message".into());
        }
        if !matches!(self.format, FileFormat::Raw) || self.delimiter != b"\n" {
            return Disabled("the file sink takes blocks with `format: raw` and `\\n` only".into());
        }
        if self.name_by == NameBy::SourcePosition {
            return Disabled("the file sink names its files by source position".into());
        }
        Accept
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

static FILE_EVENT_STORES: Lazy<Mutex<HashMap<String, Weak<EventStore>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

struct FileFeedState {
    /// For Consume mode: number of lines currently buffered in EventStore.
    lines_in_memory: usize,
}

/// Most lines a subscribe + delete store holds that no subscriber has received yet.
const MAX_UNREAD_LINES: u64 = 10_000;

/// Creates an EventStore backed by a file.
/// The EventStore acts as an in-memory buffer for the file content, allowing unified handling of Consume and Subscribe modes.
async fn create_file_event_store(
    path: &str,
    delimiter: Vec<u8>,
    format: FileFormat,
) -> anyhow::Result<Arc<EventStore>> {
    let path = path.to_string();
    // Shared state to coordinate the reader and the drop (delete) logic.
    let feed_state = Arc::new(Mutex::new(FileFeedState { lines_in_memory: 0 }));

    // Lock to serialize file modification operations
    let file_op_lock = get_file_lock(&path);

    let feed_state_clone = feed_state.clone();
    let path_clone = path.clone();
    let file_op_lock_clone = file_op_lock.clone();
    let delimiter_clone = delimiter.clone();
    let format_gc = format.clone();

    // Never drop unacked lines: the drop callback deletes them from the file. The reader
    // bounds memory instead (`MAX_UNREAD_LINES`).
    let retention = RetentionPolicy {
        gc_interval: std::time::Duration::ZERO,
        max_count: None,
        max_age: None,
        ..Default::default()
    };
    // Use immediate GC for file stores to ensure files are truncated promptly on ack.

    // 1. Create EventStore with on_drop callback
    let store = Arc::new(
        EventStore::new(retention).with_async_drop_callback(move |events| {
            let count = events.len();
            let state = feed_state_clone.clone();
            let path = path_clone.clone();
            let file_op_lock = file_op_lock_clone.clone();
            let delimiter = delimiter_clone.clone();
            let format = format_gc.clone();

            // Awaited by the ack, so acked lines are gone before the commit returns.
            Box::pin(async move {
                if count == 0 {
                    return;
                }
                // Serialize file operations to prevent race conditions between multiple GCs
                let _guard = file_op_lock.lock().await;

                if let Err(e) = remove_lines_from_file(
                    &path,
                    0,
                    count,
                    &delimiter,
                    &format,
                    &CsvDialect::default(),
                )
                .await
                {
                    // The lines stay counted, so this run skips them; a restart reads
                    // them again.
                    tracing::error!("Failed to remove lines from file {}: {}", path, e);
                } else {
                    let mut s = state.lock().await;
                    s.lines_in_memory = s.lines_in_memory.saturating_sub(count);
                    trace!("Removed {} lines from {}", count, path);
                }
            })
        }),
    );

    // 2. Spawn background reader task
    let store_weak = Arc::downgrade(&store);
    let path_clone = path.clone();
    let feed_state_clone = feed_state.clone();
    let file_op_lock_clone = file_op_lock.clone();
    let format_clone = format;

    tokio::spawn(async move {
        let mut current_sleep = std::time::Duration::from_millis(1);
        const MAX_SLEEP: std::time::Duration = std::time::Duration::from_millis(100);
        // CSV is not supported in this backend (Subscribe + delete); see FileConsumer::new.
        let mut csv_header: Option<CsvHeader> = None;
        let mut held_partial = None;

        loop {
            // Check if the store is still alive
            let store_clone = match store_weak.upgrade() {
                Some(s) => s,
                None => break, // Exit if EventStore is dropped
            };

            // Acquire file op lock first to coordinate with GC
            let file_guard = Some(file_op_lock_clone.lock().await);

            let mut state = feed_state_clone.lock().await;

            // Open file
            let file_res = OpenOptions::new().read(true).open(&path_clone).await;
            let file = match file_res {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!("Failed to open file {}: {}", path_clone, e);
                    drop(state);
                    drop(file_guard);
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
            };

            // Position the reader
            // In consume mode, we skip lines that are already buffered in memory
            // because they are still in the file (until dropped).
            let mut reader = BufReader::new(file);
            let mut lines_skipped = 0;
            let mut error = false;
            let lines_to_skip = state.lines_in_memory;
            while lines_skipped < lines_to_skip {
                let mut buf = Vec::new();
                match read_record(
                    &mut reader,
                    &delimiter,
                    &format_clone,
                    &CsvDialect::default(),
                    &mut buf,
                )
                .await
                {
                    Ok(0) => break, // EOF
                    Ok(_) => lines_skipped += 1,
                    Err(e) => {
                        tracing::error!("Error skipping lines in {}: {}", path_clone, e);
                        error = true;
                        break;
                    }
                }
            }
            if error {
                drop(state);
                drop(file_guard);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            // Release file op lock to allow publisher to write while we read
            drop(file_guard);

            // Keep the same reader: its buffer already holds the bytes after the skipped lines.
            let mut lines_read = 0;
            let mut batch = Vec::with_capacity(128);
            let mut pending_partial = false;

            while store_clone.unread() < MAX_UNREAD_LINES {
                let mut buffer = Vec::new();
                match read_record(
                    &mut reader,
                    &delimiter,
                    &format_clone,
                    &CsvDialect::default(),
                    &mut buffer,
                )
                .await
                {
                    Ok(0) => break,
                    Ok(_)
                        if !buffer.ends_with(&delimiter)
                            && !partial_record_settled(&mut held_partial, buffer.len()) =>
                    {
                        pending_partial = true;
                        break;
                    }
                    Ok(_) => {
                        if buffer.ends_with(&delimiter) {
                            buffer.truncate(buffer.len() - delimiter.len());
                        }
                        if delimiter.len() == 1 && delimiter[0] == b'\n' && buffer.ends_with(b"\r")
                        {
                            buffer.pop();
                        }
                        if let Some(msg) = parse_message(&buffer, &format_clone, &mut csv_header) {
                            batch.push(msg);
                        }
                        lines_read += 1;

                        state.lines_in_memory += 1;

                        if batch.len() >= 128 {
                            store_clone.append_batch(std::mem::take(&mut batch)).await;
                            batch.reserve(128);
                        }
                    }
                    Err(e) => {
                        tracing::error!("Error reading from {}: {}", path_clone, e);
                        break;
                    }
                }
            }

            if !batch.is_empty() {
                store_clone.append_batch(batch).await;
            }
            if !pending_partial {
                held_partial = None;
            }

            drop(state); // Release lock before sleeping

            // If we didn't read anything, sleep a bit (polling)
            if lines_read == 0 {
                tokio::time::sleep(current_sleep).await;
                current_sleep = std::cmp::min(current_sleep * 2, MAX_SLEEP);
            } else {
                current_sleep = std::time::Duration::from_millis(1);
            }
        }
    });

    Ok(store)
}

/// How long a final record without its delimiter must stay unchanged before a delete-mode
/// reader takes it for complete rather than for a write in progress.
const PARTIAL_RECORD_HOLD: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether an unterminated final record of `len` bytes has been unchanged long enough.
fn partial_record_settled(held: &mut Option<(usize, std::time::Instant)>, len: usize) -> bool {
    match held {
        Some((seen, since)) if *seen == len => since.elapsed() >= PARTIAL_RECORD_HOLD,
        _ => {
            *held = Some((len, std::time::Instant::now()));
            false
        }
    }
}

/// Drops `count` *records* from `path`, behind the first `keep` (a CSV header). `format`
/// matters: a CSV record can span several delimiters, and consuming the wrong number of
/// them would corrupt the remainder.
async fn remove_lines_from_file(
    path: &str,
    keep: usize,
    count: usize,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
) -> anyhow::Result<()> {
    let unique_id = fast_uuid_v7::gen_id_str();
    let temp_path = format!("{}.{}.tmp", path, unique_id);

    let file = File::open(path).await?;
    let mut reader = BufReader::new(file);
    let temp_file = File::create(&temp_path).await?;
    let mut writer = BufWriter::new(temp_file);

    let mut buf = Vec::new();
    for _ in 0..keep {
        buf.clear();
        if read_record(&mut reader, delimiter, format, csv, &mut buf).await? == 0 {
            break;
        }
        if let Err(e) = writer.write_all(&buf).await {
            let _ = fs::remove_file(&temp_path).await;
            return Err(e.into());
        }
    }
    let mut lines_skipped = 0;
    while lines_skipped < count {
        buf.clear();
        if read_record(&mut reader, delimiter, format, csv, &mut buf).await? == 0 {
            break;
        }
        lines_skipped += 1;
    }

    if let Err(e) = io::copy(&mut reader, &mut writer).await {
        let _ = fs::remove_file(&temp_path).await;
        return Err(e.into());
    }

    writer.flush().await?;
    let temp_file = writer.into_inner();
    temp_file.sync_all().await?;
    drop(temp_file); // Close writer handle
    drop(reader); // Close reader handle

    fs::rename(&temp_path, path).await?;

    // Sync parent directory to ensure rename is durable
    if let Some(parent) = Path::new(path).parent() {
        if let Ok(parent_dir) = File::open(parent).await {
            let _ = parent_dir.sync_all().await;
        }
    }

    Ok(())
}
/// What a reader hands its consumer. Without messages it is the end-of-file marker.
#[derive(Default)]
struct Chunk {
    messages: Vec<CanonicalMessage>,
    /// The file position after each message; 0 where unknown.
    ends: Vec<u64>,
    /// What happened to the position before the first message.
    seam: Option<Seam>,
}

enum Seam {
    /// The file was replaced or truncated and is read from byte 0. Holds its new identity.
    NewFile(Option<String>),
    /// A range this run already delivered was left out; reading goes on here.
    Skipped(Mark),
}

/// A nacked message, the [`Progress::epoch`] it was read in and its place in the file.
type Nacked = (CanonicalMessage, u64, Option<Span>);

/// The consumer's side of a [`Tracker`].
struct Tracking {
    tracker: Arc<Tracker>,
    /// The end of each message in the buffer.
    ends: std::collections::VecDeque<u64>,
    /// The last known end among the messages handed out.
    open: Mark,
}

struct FileTailConsumer {
    msg_rx: async_channel::Receiver<Chunk>,
    buffer: Vec<CanonicalMessage>,
    /// A chunk behind a [`Seam`], which starts a batch of its own.
    after_seam: Option<Chunk>,
    /// `None` for a compressed or encrypted file and a pipe, which can't resume.
    tracking: Option<Tracking>,
    ready: Arc<AtomicBool>,
    /// Set when a greedy fill consumed the watcher's end-of-file marker after
    /// data; the next `receive_batch` surfaces it as an empty batch so a route
    /// with `exit_on_empty` can drain-then-exit.
    pending_eof: bool,
    /// Member (compressed/encrypted) readers publish the reason they gave up
    /// decoding here before closing the channel. When set, a closed channel is a
    /// permanent decode failure (wrong codec/key), reported as
    /// `ConsumerError::Permanent` so the route fails instead of completing cleanly.
    /// `None` for plain readers, whose closed channel is a normal end-of-stream.
    decode_error: Option<Arc<StdMutex<Option<String>>>>,
    /// Set by the route when `exit_on_empty` is active. Tells the reader thread a
    /// final record without a trailing delimiter is a complete record to emit
    /// (the file is done), not a torn mid-write to withhold. Shared with the thread.
    drain_on_empty: Arc<AtomicBool>,
    /// Tells a CSV reader thread, before it reads, how many records to pack per batch and
    /// into which block format (`None` for rows). Sent by the first `receive_batch`, which
    /// knows the batch size. `None` when the source can't pack.
    decide_packing: Option<std::sync::mpsc::SyncSender<Packing>>,
    /// Set by `offer_packed`: the block format the sink takes.
    packs: Option<&'static str>,
    /// Nacked messages, as the commits hand them back.
    requeue: Arc<StdMutex<Vec<Nacked>>>,
    /// Nacked messages to serve before anything new, in batches of their own.
    again: std::collections::VecDeque<Nacked>,
    /// The index of the first record read, past what this run already committed.
    first_record: u64,
    /// Whether the route needs nacked messages back, which takes a copy of each batch.
    redelivery_needed: bool,
    /// The end of the file was reported: once the nacked messages read after it are served,
    /// it is reported again instead of waiting for data.
    eof_reported: bool,
}

/// Puts the nacked messages of a batch back, to be read again in their order.
fn requeue_nacked(
    requeue: &StdMutex<Vec<Nacked>>,
    dispositions: &[crate::traits::MessageDisposition],
    messages: Vec<CanonicalMessage>,
    served: Option<&Served>,
) {
    let nacked = |d: &crate::traits::MessageDisposition| {
        matches!(d, crate::traits::MessageDisposition::Nack)
    };
    if messages.is_empty() || !dispositions.iter().any(nacked) {
        return;
    }
    let spans = served.map(Served::spans).unwrap_or_default();
    let epoch = served.map_or(0, Served::epoch);
    let mut requeue = requeue.lock().unwrap_or_else(|e| e.into_inner());
    let messages = messages.into_iter().zip(dispositions).enumerate();
    requeue.extend(
        messages
            .filter(|(_, (_, d))| nacked(d))
            .map(|(i, (message, _))| (message, epoch, spans.get(i).copied().flatten())),
    );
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

/// Blocking [`read_record`].
fn read_record_sync<R: std::io::BufRead>(
    reader: &mut R,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    read_record_sync_checked(reader, delimiter, format, csv, buf, &mut false)
}

/// [`read_record_sync`]; `open_quote` is set when the input ended inside a quoted field.
fn read_record_sync_checked<R: std::io::BufRead>(
    reader: &mut R,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
    buf: &mut Vec<u8>,
    open_quote: &mut bool,
) -> std::io::Result<usize> {
    *open_quote = false;
    let start = buf.len();
    let mut total = read_until_bytes_sync(reader, delimiter, buf)?;
    let Some(mut quotes) = record_quotes(format, csv, &buf[start..]) else {
        return Ok(total);
    };
    while total > 0 && quotes.in_quotes() {
        let from = buf.len();
        let n = read_until_bytes_sync(reader, delimiter, buf)?;
        if n == 0 {
            *open_quote = true;
            break;
        }
        quotes.feed(&buf[from..]);
        total += n;
    }
    Ok(total)
}

fn read_until_bytes_sync<R: std::io::BufRead>(
    reader: &mut R,
    delimiter: &[u8],
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    if delimiter.len() == 1 {
        return reader.read_until(delimiter[0], buf);
    }
    let last_byte = delimiter[delimiter.len() - 1];
    let mut total_read = 0;
    loop {
        let n = reader.read_until(last_byte, buf)?;
        if n == 0 {
            return Ok(total_read);
        }
        total_read += n;
        // Only what was read here counts: `buf` can hold earlier records.
        if total_read >= delimiter.len() && buf.ends_with(delimiter) {
            return Ok(total_read);
        }
    }
}

/// Which file a path pointed to, so a tail notices a rotated file that's already longer than
/// its position. `None` on Windows, where the file index isn't stable API.
fn file_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Which file a run's saved position belongs to, so a replaced file starts at byte 0. On
/// Windows the volume serial number and file index, which std only offers unstably.
fn run_identity(path: &str) -> Option<String> {
    #[cfg(windows)]
    {
        handle_identity(&std::fs::File::open(path).ok()?)
    }
    // A stat, not an open, which would wait for a writer on a FIFO.
    #[cfg(not(windows))]
    {
        let metadata = std::fs::metadata(path).ok()?;
        file_identity(&metadata).map(|(dev, ino)| format!("{dev}:{ino}"))
    }
}

/// [`run_identity`] of a file already open, so that it names the file being read.
fn handle_identity(file: &std::fs::File) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is `file`'s, open for the whole call, and `info` is a valid,
        // writable `BY_HANDLE_FILE_INFORMATION`, the struct the function fills.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        (ok != 0).then(|| {
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            format!("{}:{index}", info.dwVolumeSerialNumber)
        })
    }
    #[cfg(not(windows))]
    {
        let metadata = file.metadata().ok()?;
        file_identity(&metadata).map(|(dev, ino)| format!("{dev}:{ino}"))
    }
}

/// The quoting to frame records with when whole records may be taken from the read buffer at
/// once: `Some(None)` for a format without quotes, `None` to read one record at a time.
fn fast_framing(
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
    framed: bool,
    position: u64,
) -> Option<Option<CsvSyntax>> {
    if delimiter != b"\n" || !framed || position == 0 {
        return None;
    }
    if !matches!(format, FileFormat::Csv) {
        return Some(None);
    }
    let syntax = csv.syntax();
    let plain = syntax.separator != b'\n' && syntax.quote.is_none_or(|q| q != syntax.separator);
    plain.then_some(Some(syntax))
}

/// Moves the complete records already in `reader`'s buffer to `buf`, at most `max`, with
/// the same spans and positions [`read_record_sync_checked`] gives them. Reads nothing.
fn take_buffered_records(
    reader: &mut std::io::BufReader<std::fs::File>,
    csv: Option<CsvSyntax>,
    max: usize,
    buf: &mut Vec<u8>,
    spans: &mut Vec<RecordSpan>,
    position: &mut u64,
) -> usize {
    let data = reader.buffer();
    let (base, before) = (buf.len(), spans.len());
    let mut start = 0;
    let consumed = complete_lines(data, csv, max, |end| {
        let stop = end - usize::from(end > start && data[end - 1] == b'\r');
        *position += (end + 1 - start) as u64;
        spans.push((base + start, base + stop, *position));
        start = end + 1;
    });
    buf.extend_from_slice(&data[..consumed]);
    std::io::BufRead::consume(reader, consumed);
    spans.len() - before
}

/// What the file reader hands its decode stage, in file order.
/// How many records a CSV reader packs per batch, and the block format; `None` for rows.
type Packing = Option<(usize, &'static str)>;

enum Staged {
    /// Records read in place; `pack` names the block format to pack them in instead of rows.
    Records {
        buf: Vec<u8>,
        spans: Vec<RecordSpan>,
        pack: Option<&'static str>,
    },
    /// The file was replaced or truncated, so its first line is a header again.
    NewFile(Option<String>),
    /// The reader left out a range delivered before and goes on here.
    Skipped(Mark),
    /// The file's first record, read before a reader that resumes past it: the CSV header.
    Header(Vec<u8>),
    /// The empty end-of-file marker.
    Eof,
}

fn new_csv_header(format: &FileFormat, csv: &CsvDialect) -> Option<Arc<CsvHeader>> {
    matches!(format, FileFormat::Csv).then(|| Arc::new(CsvHeader::unread(csv.clone())))
}

/// Decodes and sends what the reader staged, so the reader reads the next batch meanwhile.
/// Emptied buffers go back to the reader through `spare`.
fn run_decode_stage(
    staged: std::sync::mpsc::Receiver<Staged>,
    spare: std::sync::mpsc::Sender<(Vec<u8>, Vec<RecordSpan>)>,
    msg_tx: async_channel::Sender<Chunk>,
    format: FileFormat,
    csv: CsvDialect,
    with_offset: bool,
) {
    let mut csv_header = new_csv_header(&format, &csv);
    // Goes with the next chunk that has messages.
    let mut seam = None;
    for item in staged {
        let chunk = match item {
            Staged::NewFile(identity) => {
                csv_header = new_csv_header(&format, &csv);
                seam = Some(Seam::NewFile(identity));
                continue;
            }
            Staged::Skipped(mark) => {
                seam = Some(Seam::Skipped(mark));
                continue;
            }
            Staged::Header(first) => {
                if let Some(dialect) = crate::codec::csv::pending_csv_dialect(csv_header.as_deref())
                {
                    csv_header = Some(Arc::new(CsvHeader::establish(&dialect, &first).0));
                }
                continue;
            }
            Staged::Eof => Chunk::default(),
            Staged::Records {
                mut buf,
                mut spans,
                pack,
            } => {
                // The header is settled first, so the batch that holds it packs as well.
                let lead = match pack {
                    Some(_) => take_csv_header(&buf, &mut spans, &format, &mut csv_header),
                    None => 0,
                };
                let records = &spans[lead..];
                let packed = pack
                    .and_then(|media| pack_records(&mut buf, records, csv_header.as_ref(), media));
                let (messages, ends) = match packed {
                    Some(blocks) => blocks.into_iter().unzip(),
                    None => {
                        let skipped = header_records(&buf, records, &format, csv_header.as_deref());
                        let batch = decode_records(
                            &mut buf,
                            records,
                            &format,
                            &mut csv_header,
                            with_offset,
                        );
                        let ends = message_ends(&records[skipped..], &batch, with_offset);
                        (batch, ends)
                    }
                };
                let _ = spare.send((buf, spans));
                if messages.is_empty() {
                    continue;
                }
                Chunk {
                    messages,
                    ends,
                    seam: seam.take(),
                }
            }
        };
        if msg_tx.send_blocking(chunk).is_err() {
            return; // Consumer dropped; the reader stops at its next hand-off.
        }
    }
}

/// The records at the start of `spans` that [`decode_records`] reads without making a
/// message: the blank ones before a CSV header, and the header.
fn header_records(
    buf: &[u8],
    spans: &[RecordSpan],
    format: &FileFormat,
    csv_header: Option<&CsvHeader>,
) -> usize {
    let FileFormat::Csv = format else {
        return 0;
    };
    let Some(dialect) = crate::codec::csv::pending_csv_dialect(csv_header) else {
        return 0;
    };
    let blank = spans
        .iter()
        .take_while(|&&(start, end, _)| start == end)
        .count();
    match spans.get(blank) {
        Some(&(start, end, _)) => {
            let first = String::from_utf8_lossy(&buf[start..end]);
            let is_data = CsvHeader::establish(&dialect, first.as_bytes()).1;
            blank + usize::from(!is_data)
        }
        None => blank,
    }
}

/// Settles a pending CSV header from the first records, as [`decode_records`] would, and
/// returns how many it took: the blank ones and the header. The first record of a file
/// without a header stays, past its BOM.
fn take_csv_header(
    buf: &[u8],
    spans: &mut [RecordSpan],
    format: &FileFormat,
    csv_header: &mut Option<Arc<CsvHeader>>,
) -> usize {
    let FileFormat::Csv = format else {
        return 0;
    };
    let Some(dialect) = crate::codec::csv::pending_csv_dialect(csv_header.as_deref()) else {
        return 0;
    };
    let blank = spans
        .iter()
        .take_while(|&&(start, end, _)| start == end)
        .count();
    let Some(first) = spans.get_mut(blank) else {
        return blank;
    };
    let record = &buf[first.0..first.1];
    let (header, is_data) =
        CsvHeader::establish(&dialect, String::from_utf8_lossy(record).as_bytes());
    *csv_header = Some(Arc::new(header));
    if is_data && record.starts_with(crate::codec::csv::UTF8_BOM) {
        first.0 += crate::codec::csv::UTF8_BOM.len();
    }
    blank + usize::from(!is_data)
}

/// The file position after each message, where each record became one. Otherwise only the
/// last message has the end of `spans`, and the others 0: a dropped record shifts them. With
/// `with_offset` they carry it as `file_offset`; without, that key is the content's own.
fn message_ends(
    spans: &[RecordSpan],
    messages: &[CanonicalMessage],
    with_offset: bool,
) -> Vec<u64> {
    if spans.len() == messages.len() {
        return spans.iter().map(|&(_, _, end)| end).collect();
    }
    let offset = |m: &CanonicalMessage| {
        let stamped = m.get_metadata("file_offset").filter(|_| with_offset);
        stamped?.parse().ok()
    };
    let mut ends: Vec<u64> = messages.iter().map(|m| offset(m).unwrap_or(0)).collect();
    if let (Some(last), Some(&(_, _, end))) = (ends.last_mut(), spans.last()) {
        *last = end;
    }
    ends
}

/// The file's first non-blank record without its delimiter, for a reader that resumes past
/// it. Blank records before it are skipped, as [`header_records`] skips them.
fn read_first_record(
    file: &std::fs::File,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
) -> Option<Vec<u8>> {
    let mut reader = std::io::BufReader::new(file);
    let (mut first, mut open_quote) = (Vec::new(), false);
    loop {
        first.clear();
        let read = read_record_sync_checked(
            &mut reader,
            delimiter,
            format,
            csv,
            &mut first,
            &mut open_quote,
        )
        .ok()?;
        if read == 0 {
            return None;
        }
        if first.ends_with(delimiter) {
            first.truncate(first.len() - delimiter.len());
        }
        if delimiter == b"\n" && first.ends_with(b"\r") {
            first.pop();
        }
        if !first.is_empty() {
            return Some(first);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_file_tail_task_sync(
    path: String,
    msg_tx: async_channel::Sender<Chunk>,
    initial_offset: u64,
    mut delivered: std::collections::VecDeque<Span>,
    tracker: Option<Arc<Tracker>>,
    read_header_first: bool,
    group_id: Option<String>,
    delimiter: Vec<u8>,
    format: FileFormat,
    csv: CsvDialect,
    ready: Arc<AtomicBool>,
    drain_on_empty: Arc<AtomicBool>,
    fatal_error_slot: Arc<StdMutex<Option<String>>>,
    packing: std::sync::mpsc::Receiver<Packing>,
) {
    let mut last_position: u64 = initial_offset;
    let mut identity = None;
    // When the path stopped naming the open file: it is read on for ROTATE_WAIT.
    let mut rotated_at: Option<std::time::Instant> = None;
    let mut pack: Packing = None;
    let mut reader: Option<std::io::BufReader<std::fs::File>> = None;
    let mut current_sleep = std::time::Duration::from_millis(1);
    const MAX_SLEEP: std::time::Duration = std::time::Duration::from_millis(50);
    let mut initialized = false;
    // A pipe, FIFO or terminal: read once without seeking, and its end is final.
    let mut stream = false;
    // Tracks whether we've already emitted the empty end-of-file marker for the
    // current drained state, so we signal it once per EOF transition rather than
    // on every idle poll.
    let mut signaled_eof = false;
    const BATCH_SIZE: usize = 1024;
    // One batch is staged while the next is read, so at most three buffers circulate.
    let (stage_tx, staged) = std::sync::mpsc::sync_channel(1);
    let (spare_tx, spare_rx) = std::sync::mpsc::channel();
    let mut buffers = None;
    // Set once a record was read one at a time, which settles an `auto` CSV separator.
    let mut framed = false;
    {
        let (msg_tx, format, csv) = (msg_tx.clone(), format.clone(), csv.clone());
        let with_offset = group_id.is_some();
        std::thread::Builder::new()
            .name("mqb-file-decode".to_string())
            .spawn(move || run_decode_stage(staged, spare_tx, msg_tx, format, csv, with_offset))
            .expect("file decode thread");
    }
    loop {
        if reader.is_none() {
            let mut file = match std::fs::OpenOptions::new().read(true).open(&path) {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!("Failed to open {}: {}", path, e);
                    // The consumer is gone: stop instead of polling for the file forever.
                    if msg_tx.is_closed() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            };

            let metadata = file.metadata().ok();
            stream = metadata.as_ref().is_some_and(|m| !m.file_type().is_file());
            if let Some(metadata) = metadata.filter(|_| !stream) {
                let id = file_identity(&metadata);
                let run_identity = || match id {
                    Some((dev, ino)) => Some(format!("{dev}:{ino}")),
                    None => handle_identity(&file),
                };
                // Where to start was decided before this open, maybe for another file.
                let expected = (tracker.as_ref().filter(|_| !initialized))
                    .and_then(|tracker| tracker.identity());
                let replaced = (identity.is_some() && id != identity)
                    || (expected.is_some()
                        && run_identity().is_some_and(|id| Some(id) != expected));
                if replaced || metadata.len() < last_position {
                    if replaced {
                        warn!(
                            "File {} was replaced. Reading the new one from the start.",
                            path
                        );
                    } else {
                        warn!("File {} was truncated. Resetting position to 0.", path);
                    }
                    last_position = 0;
                    delivered.clear();
                    if stage_tx.send(Staged::NewFile(run_identity())).is_err() {
                        return;
                    }
                } else if let Some(tracker) = tracker.as_ref().filter(|_| !initialized) {
                    tracker.opened(run_identity());
                }
                identity = id;
                if !initialized && read_header_first && last_position > 0 {
                    let first = read_first_record(&file, &delimiter, &format, &csv);
                    if first.is_some_and(|first| stage_tx.send(Staged::Header(first)).is_err()) {
                        return;
                    }
                }
            }

            if stream {
                // Not seekable.
            } else if let Err(e) = file.seek(std::io::SeekFrom::Start(last_position)) {
                tracing::error!("Failed to seek in {}: {}", path, e);
                last_position = 0; // Reset on seek failure
                if let Err(e) = file.seek(std::io::SeekFrom::Start(0)) {
                    tracing::error!("Failed to reset seek to 0 in {}: {}", path, e);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            }

            reader = Some(std::io::BufReader::with_capacity(128 * BATCH_SIZE, file));
            if !initialized {
                ready.store(true, Ordering::SeqCst);
                initialized = true;
                // Answered at once when the source can't pack: the sender is gone.
                pack = packing.recv().unwrap_or(None);
                if let Some((_, media)) = pack {
                    info!(path = %path, media, "CSV source hands its sink blocks instead of rows");
                }
            }
        }

        // Ranges the run delivered before it reconnected. One that does not begin at a record
        // read here is read again rather than trusted.
        while let Some(range) = delivered.front().copied()
            && range.start.byte <= last_position
            && let Some(r) = reader.as_mut()
        {
            if range.start.byte == last_position {
                if let Err(e) = r.seek(std::io::SeekFrom::Start(range.end.byte)) {
                    tracing::error!("Failed to seek in {}: {}", path, e);
                    delivered.clear();
                    r.seek(std::io::SeekFrom::Start(last_position)).ok();
                    break;
                }
                last_position = range.end.byte;
                if stage_tx.send(Staged::Skipped(range.end)).is_err() {
                    return;
                }
            }
            delivered.pop_front();
        }
        let stop_at = delivered.front().map(|range| range.start.byte);

        // Records are buffered whole, then decoded together below so the decode can be
        // spread across cores while this thread stays on the file.
        let (mut records_buf, mut spans) = buffers
            .take()
            .or_else(|| spare_rx.try_recv().ok())
            .unwrap_or_else(|| {
                (
                    Vec::with_capacity(128 * BATCH_SIZE),
                    Vec::with_capacity(BATCH_SIZE),
                )
            });
        records_buf.clear();
        spans.clear();
        let mut lines_read_in_batch = 0;
        // Set when a final record without its delimiter is withheld (live tail). It
        // suppresses the EOF marker below so a route cannot `exit_on_empty` before the
        // record is delivered — closing the race where the reader reaches EOF before
        // the route propagates its drain intent via `set_exit_on_empty`.
        let mut pending_partial = false;
        let mut open_quote = false;
        let mut fatal = None;
        let mut stream_ended = false;
        // The end of a stream is final, as the end of a file is under a drain.
        let complete = stream || drain_on_empty.load(Ordering::SeqCst);

        let limit = pack.map_or(BATCH_SIZE, |(records, _)| records);
        if let Some(r) = reader.as_mut() {
            while lines_read_in_batch < limit {
                if stop_at.is_some_and(|stop| last_position >= stop) {
                    break;
                }
                // Whole records already in the buffer are taken in one go, past the file's
                // first record (BOM, header, separator detection) and only on `\n`. Ahead of a
                // delivered range they are taken one by one, to stop where it begins.
                if stop_at.is_none()
                    && let Some(syntax) =
                        fast_framing(&delimiter, &format, &csv, framed, last_position)
                {
                    lines_read_in_batch += take_buffered_records(
                        r,
                        syntax,
                        limit - lines_read_in_batch,
                        &mut records_buf,
                        &mut spans,
                        &mut last_position,
                    );
                    if lines_read_in_batch == limit {
                        break;
                    }
                }
                // A slow writer must not hold back what has already arrived.
                if stream && lines_read_in_batch > 0 && r.buffer().is_empty() {
                    break;
                }
                // Read in place. Only a record that gets a span is decoded.
                let start = records_buf.len();
                match read_record_sync_checked(
                    r,
                    &delimiter,
                    &format,
                    &csv,
                    &mut records_buf,
                    &mut open_quote,
                ) {
                    Ok(0) => {
                        stream_ended = stream;
                        break; // EOF
                    }
                    Ok(_) if open_quote => {
                        if complete {
                            fatal = Some(format!(
                                "csv: {path} ends inside a quoted field (record at byte {last_position}); the file looks truncated"
                            ));
                        } else {
                            // Live tail: the writer may still close the quote.
                            pending_partial = true;
                            if !reread_rotated(r, rotated_at, last_position) {
                                reader = None;
                            }
                        }
                        break;
                    }
                    Ok(n) => {
                        let delimited = records_buf[start..].ends_with(&delimiter);
                        if !delimited && !complete {
                            // Live tail (or drain intent not yet observed): torn/partial
                            // line, the writer's content reached disk ahead of its trailing
                            // delimiter. Don't advance the position or emit a message; drop
                            // the reader so the next iteration reopens and re-seeks to
                            // last_position, re-reading the line whole once the writer
                            // finishes it (or the drain flag flips and it is emitted above).
                            pending_partial = true;
                            if !reread_rotated(r, rotated_at, last_position) {
                                reader = None;
                            }
                            break;
                        }
                        // At position 0, the record is the only one in the buffer.
                        strip_leading_bom(&mut records_buf, last_position, &format);
                        last_position += n as u64;
                        if delimited {
                            records_buf.truncate(records_buf.len() - delimiter.len());
                        }
                        if delimiter == b"\n" && records_buf[start..].ends_with(b"\r") {
                            records_buf.pop();
                        }
                        spans.push((start, records_buf.len(), last_position));
                        lines_read_in_batch += 1;
                        framed = true;
                        if !delimited {
                            // Drain mode (exit_on_empty): the file is complete, so its last
                            // record is whole even without a delimiter. The next read
                            // returns 0 (EOF) and the empty marker fires normally.
                            break;
                        }
                    }
                    Err(e) if stream => {
                        fatal = Some(format!("Error reading {path}: {e}"));
                        break;
                    }
                    Err(e) => {
                        tracing::error!("Error reading {}: {}", path, e);
                        reader = None; // Force reopen on next loop
                        break;
                    }
                }
            }
        }

        if spans.is_empty() {
            buffers = Some((records_buf, spans));
        } else {
            let staged = Staged::Records {
                buf: records_buf,
                spans,
                pack: pack.map(|(_, media)| media),
            };
            if stage_tx.send(staged).is_err() {
                break; // Consumer dropped, exit thread
            }
            current_sleep = std::time::Duration::from_millis(1);
            signaled_eof = false; // data flowed; re-arm the EOF marker
        }

        if let Some(reason) = fatal {
            tracing::error!("{reason}; closing stream");
            *fatal_error_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
            break;
        }

        if stream_ended {
            break; // Closing the channel ends the route: a stream does not resume.
        }

        if lines_read_in_batch == 0 {
            // EOF reached. Emit an empty batch once so a drained route can pause
            // or, with exit_on_empty, terminate. Re-armed when new data arrives.
            // Suppressed while a partial final record is pending (see pending_partial).
            if !signaled_eof && !pending_partial {
                if stage_tx.send(Staged::Eof).is_err() {
                    break; // Consumer dropped, exit thread
                }
                signaled_eof = true;
            }
            if msg_tx.is_closed() {
                break; // Consumer dropped while the file is idle
            }
            std::thread::sleep(current_sleep);
            current_sleep = std::cmp::min(current_sleep * 2, MAX_SLEEP);
            if !keep_tailing(reader.as_ref(), &path, last_position, &mut rotated_at) {
                reader = None;
            }
        }
    }
}

/// How long a tail reads a rotated file on, for what its writer still appends before it
/// reopens the path.
const ROTATE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether an idle tail goes on with its open file instead of opening the path again. It does
/// while the path names that file, and for [`ROTATE_WAIT`] after the file was renamed or
/// removed. A shorter file, or one whose identity is unknown, is opened again.
fn keep_tailing(
    reader: Option<&std::io::BufReader<std::fs::File>>,
    path: &str,
    position: u64,
    rotated_at: &mut Option<std::time::Instant>,
) -> bool {
    let Some(open) = reader.and_then(|r| r.get_ref().metadata().ok()) else {
        return false;
    };
    let Some(open_id) = file_identity(&open) else {
        return false;
    };
    if path_identity(path) == Some(open_id) {
        *rotated_at = None;
        return open.len() >= position;
    }
    let since = *rotated_at.get_or_insert_with(std::time::Instant::now);
    let keep = since.elapsed() < ROTATE_WAIT;
    if !keep {
        *rotated_at = None;
    }
    keep
}

/// Whether a torn record of a rotated file is read again from the open file, which its path no
/// longer names, by seeking back to `position`.
fn reread_rotated(
    reader: &mut std::io::BufReader<std::fs::File>,
    rotated_at: Option<std::time::Instant>,
    position: u64,
) -> bool {
    rotated_at.is_some() && reader.seek(std::io::SeekFrom::Start(position)).is_ok()
}

/// Blank lines that precede a queued message in the file, by message id; acking the
/// message deletes them too.
type ExtraLines = Arc<StdMutex<HashMap<u128, usize>>>;

/// The [`file_identity`] of the file a queue reads, updated by its own rewrites under the file
/// lock. A different one at the path means the file was replaced.
type QueueFileId = Arc<StdMutex<Option<(u64, u64)>>>;

fn path_identity(path: &str) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().and_then(|m| file_identity(&m))
}

/// The served messages of a queue by their place in the file, so a commit deletes only the
/// acked records at the front: records behind a nacked or unsettled one stay in the file.
#[derive(Default)]
struct Ledger {
    /// The place of the next message served for the first time.
    next: u64,
    /// The place of the first message still in the file.
    head: u64,
    /// The places of the nacked messages at the front of the buffer, in its order: they are
    /// served again with their own place, whatever ids they share. Changed under the buffer's lock.
    requeued: std::collections::VecDeque<u64>,
    /// Acked places past `head`, with the records each takes in the file.
    acked: std::collections::BTreeMap<u64, usize>,
    /// Records whose deletion failed, deleted with the next ones.
    owed: usize,
}

impl Ledger {
    /// The places of the first `count` messages of the buffer, which are being served.
    fn places(&mut self, count: usize) -> Vec<u64> {
        let requeued = count.min(self.requeued.len());
        let mut places: Vec<u64> = self.requeued.drain(..requeued).collect();
        let fresh = (count - requeued) as u64;
        places.extend(self.next..self.next + fresh);
        self.next += fresh;
        places
    }

    /// Records `place` as acked and returns how many records at the front may go now.
    fn ack(&mut self, place: u64, records: usize) -> usize {
        self.acked.insert(place, records);
        let mut front = std::mem::take(&mut self.owed);
        while let Some(entry) = self.acked.first_entry().filter(|e| *e.key() == self.head) {
            front += entry.remove();
            self.head += 1;
        }
        front
    }
}

struct FileQueueConsumer {
    msg_rx: async_channel::Receiver<Vec<CanonicalMessage>>,
    lines_in_memory: Arc<AtomicUsize>,
    extra_lines: ExtraLines,
    ledger: Arc<StdMutex<Ledger>>,
    /// 1 once a CSV header was read: it stays at the front of the file for a restart.
    kept_header: Arc<AtomicUsize>,
    file_id: QueueFileId,
    /// Set by the reader when the path names another file: the consumer must reconnect.
    replaced: Arc<AtomicBool>,
    path: String,
    file_lock: Arc<Mutex<()>>,
    buffer: Arc<Mutex<Vec<CanonicalMessage>>>,
    delimiter: Vec<u8>,
    /// Needed on the commit path too: deleting acked records re-splits the file, and CSV
    /// records do not map one-to-one onto delimiters.
    format: FileFormat,
    csv: CsvDialect,
    ready: Arc<AtomicBool>,
    /// See [`FileTailConsumer::pending_eof`].
    pending_eof: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_file_queue_task(
    path: String,
    msg_tx: async_channel::Sender<Vec<CanonicalMessage>>,
    lines_in_memory: Arc<AtomicUsize>,
    file_lock: Arc<Mutex<()>>,
    runtime_handle: tokio::runtime::Handle,
    delimiter: Vec<u8>,
    format: FileFormat,
    csv: CsvDialect,
    ready: Arc<AtomicBool>,
    extra_lines: ExtraLines,
    kept_header: Arc<AtomicUsize>,
    file_id: QueueFileId,
    replaced: Arc<AtomicBool>,
) {
    let mut opened = false;
    let mut current_sleep = std::time::Duration::from_millis(1);
    const MAX_SLEEP: std::time::Duration = std::time::Duration::from_millis(100);
    let mut initialized = false;
    // Emit the empty end-of-file marker once per drained state; see the tail task.
    let mut signaled_eof = false;
    let mut buf = Vec::new();
    let mut csv_header = matches!(format, FileFormat::Csv).then(|| CsvHeader::unread(csv.clone()));
    let mut held_partial = None;

    loop {
        buf.clear();
        let mut batch = Vec::with_capacity(128);
        let mut lines_read = 0;
        let mut blanks = 0;
        let mut pending_partial = false;

        {
            let _guard = runtime_handle.block_on(file_lock.lock());
            let skip_count = lines_in_memory.load(Ordering::SeqCst);
            let kept = kept_header.load(Ordering::SeqCst);

            let file = match std::fs::OpenOptions::new().read(true).open(&path) {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!("Failed to open {}: {}", path, e);
                    // The consumer is gone: stop instead of polling for the file forever.
                    if msg_tx.is_closed() {
                        return;
                    }
                    drop(_guard);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            };
            // The counts below place records of this file, so another file there must not
            // be read or rewritten by them.
            let id = file.metadata().ok().and_then(|m| file_identity(&m));
            {
                let mut known = file_id.lock().unwrap_or_else(|e| e.into_inner());
                if !std::mem::replace(&mut opened, true) {
                    *known = id;
                } else if *known != id {
                    tracing::error!("{} was replaced; the queue reopens it", path);
                    replaced.store(true, Ordering::SeqCst);
                    return;
                }
            }

            let mut reader = std::io::BufReader::new(file);
            let mut skipped = 0;
            let mut error = false;

            while skipped < kept + skip_count {
                buf.clear();
                match read_record_sync(&mut reader, &delimiter, &format, &csv, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => skipped += 1,
                    Err(e) => {
                        tracing::error!("Error skipping lines in {}: {}", path, e);
                        error = true;
                        break;
                    }
                }
            }

            if !error {
                // Bounded by emitted rows, not records: a run of blank records must not end the
                // read early, or an empty batch would pose as EOF.
                let mut at_start = skipped == 0;
                while batch.len() < 128 {
                    buf.clear();
                    match read_record_sync(&mut reader, &delimiter, &format, &csv, &mut buf) {
                        Ok(0) => break,
                        Ok(_)
                            if !buf.ends_with(&delimiter)
                                && !partial_record_settled(&mut held_partial, buf.len()) =>
                        {
                            pending_partial = true;
                            break;
                        }
                        Ok(_) => {
                            if buf.ends_with(&delimiter) {
                                buf.truncate(buf.len() - delimiter.len());
                            }
                            if delimiter.len() == 1 && delimiter[0] == b'\n' && buf.ends_with(b"\r")
                            {
                                buf.pop();
                            }
                            if std::mem::take(&mut at_start) {
                                strip_leading_bom(&mut buf, 0, &format);
                            }
                            match parse_message(&buf, &format, &mut csv_header) {
                                Some(msg) => {
                                    if blanks > 0 {
                                        extra_lines
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .insert(msg.message_id, blanks);
                                    }
                                    lines_read += 1 + blanks;
                                    blanks = 0;
                                    batch.push(msg);
                                }
                                // The CSV header stays in the file: a restart names the
                                // columns by it.
                                None if !buf.is_empty() => kept_header.store(1, Ordering::SeqCst),
                                // A blank line at the front: nothing unacked precedes it, so
                                // remove it now, outside the line accounting.
                                None if skip_count == 0 && lines_read == 0 && blanks == 0 => {
                                    let keep = kept_header.load(Ordering::SeqCst);
                                    match runtime_handle.block_on(remove_lines_from_file(
                                        &path, keep, 1, &delimiter, &format, &csv,
                                    )) {
                                        Ok(()) => {
                                            *file_id.lock().unwrap_or_else(|e| e.into_inner()) =
                                                path_identity(&path)
                                        }
                                        Err(e) => tracing::error!(
                                            "Failed to remove blank line from {}: {}",
                                            path,
                                            e
                                        ),
                                    }
                                }
                                // A blank line behind unacked rows is deleted with the next row.
                                None => blanks += 1,
                            }
                        }
                        Err(_) => break,
                    }
                }

                if !initialized {
                    ready.store(true, Ordering::SeqCst);
                    initialized = true;
                }
            }
        }
        if !pending_partial {
            held_partial = None;
        }

        if lines_read > 0 {
            lines_in_memory.fetch_add(lines_read, Ordering::SeqCst);
            if msg_tx.send_blocking(batch).is_err() {
                break;
            }
            current_sleep = std::time::Duration::from_millis(1);
            signaled_eof = false; // data flowed; re-arm the EOF marker
        } else if pending_partial {
            // Not the end of the file yet: no EOF marker while a record is held back.
            std::thread::sleep(PARTIAL_RECORD_HOLD / 4);
        } else {
            // EOF: emit an empty batch once so a drained route can pause or,
            // with exit_on_empty, terminate. Re-armed when new data arrives.
            if !signaled_eof {
                if msg_tx.send_blocking(Vec::new()).is_err() {
                    break;
                }
                signaled_eof = true;
            }
            std::thread::sleep(current_sleep);
            current_sleep = std::cmp::min(current_sleep * 2, MAX_SLEEP);
        }
    }
}

/// Reader for member-based files (compressed and/or encrypted). Such a stream
/// can't be seeked to a line boundary, so on each growth of the file it
/// re-decodes from the start and skips the records already emitted. For the
/// common write-once-then-read ETL case the file is decoded exactly once;
/// live-tailing a growing file costs a re-scan per growth (acceptable for v1).
///
/// Operational note: because each growth re-decodes from the start, tailing a
/// member stream that grows unboundedly is O(n²) in total CPU over its lifetime.
/// Size or rotate compressed/encrypted inputs (finite members, then a new file)
/// rather than appending to a single member stream indefinitely.
///
/// `make_reader` builds the decoding [`Read`](std::io::Read) chain
/// (decrypt frames and/or decompress members) over a freshly opened file.
#[cfg(any(feature = "compression", feature = "encryption"))]
#[allow(clippy::too_many_arguments)]
fn run_file_member_consume_task_sync<F>(
    path: String,
    msg_tx: async_channel::Sender<Chunk>,
    delimiter: Vec<u8>,
    format: FileFormat,
    csv: CsvDialect,
    ready: Arc<AtomicBool>,
    decode_error_slot: Arc<StdMutex<Option<String>>>,
    make_reader: F,
) where
    F: Fn(std::fs::File) -> Box<dyn std::io::Read>,
{
    const BATCH_SIZE: usize = 1024;
    const MAX_SLEEP: std::time::Duration = std::time::Duration::from_millis(100);
    // Consecutive decode failures at an unchanged file length before we give up and
    // close the stream (surfacing EndOfStream) rather than retrying forever or
    // silently emitting drain markers for records we can no longer reach.
    const MAX_DECODE_FAILURES: u32 = 5;
    let mut records_emitted: usize = 0;
    let mut last_len: u64 = u64::MAX; // force the first read
    let mut initialized = false;
    let mut signaled_eof = false;
    let mut current_sleep = std::time::Duration::from_millis(1);
    let mut buf = Vec::new();
    let mut decode_failures: u32 = 0;
    let mut failure_len: u64 = u64::MAX;
    // Kept across passes: the header is read once, later passes skip past it.
    let mut csv_header = matches!(format, FileFormat::Csv).then(|| CsvHeader::unread(csv.clone()));
    // A final record without its delimiter, and since when the file has not grown past it.
    let mut held_tail: Option<std::time::Instant> = None;

    loop {
        let cur_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

        // The file shrank (truncated or rotated): records we already emitted no longer
        // exist, so re-read the member stream from the start instead of skipping past
        // live data. Mirrors the tail reader resetting its byte position to 0. Guarded by
        // a real baseline (`last_len` is `u64::MAX` until the first clean pass) so a
        // decode-error pass — which never advances `last_len` — is not seen as a shrink.
        if initialized && last_len != u64::MAX && cur_len < last_len {
            tracing::warn!(
                "File {} was truncated; re-reading member stream from the start.",
                path
            );
            records_emitted = 0;
            decode_failures = 0;
            failure_len = u64::MAX;
            signaled_eof = false;
            csv_header = matches!(format, FileFormat::Csv).then(|| CsvHeader::unread(csv.clone()));
        }

        // No growth since the last full pass: emit the drain marker once, then poll.
        let emit_tail = if initialized && cur_len == last_len {
            match held_tail {
                // The unterminated last record did not grow: it is the last record.
                Some(since) if since.elapsed() >= PARTIAL_RECORD_HOLD => true,
                Some(_) => {
                    std::thread::sleep(PARTIAL_RECORD_HOLD / 4);
                    continue;
                }
                None => {
                    if !signaled_eof {
                        if msg_tx.send_blocking(Chunk::default()).is_err() {
                            break;
                        }
                        signaled_eof = true;
                    }
                    std::thread::sleep(current_sleep);
                    current_sleep = std::cmp::min(current_sleep * 2, MAX_SLEEP);
                    continue;
                }
            }
        } else {
            held_tail = None;
            false
        };

        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("Failed to open {}: {}", path, e);
                // The consumer is gone: stop instead of polling for the file forever.
                if msg_tx.is_closed() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        let mut reader = std::io::BufReader::new(make_reader(file));

        // Skip records emitted on a previous pass (file re-read from the start).
        let mut skipped = 0;
        let mut decode_error = false;
        while skipped < records_emitted {
            buf.clear();
            match read_record_sync(&mut reader, &delimiter, &format, &csv, &mut buf) {
                Ok(0) => break,
                Ok(_) => skipped += 1,
                Err(e) => {
                    tracing::error!("Error decoding {}: {}", path, e);
                    decode_error = true;
                    break;
                }
            }
        }
        if decode_error {
            // Skip failed: do NOT advance records_emitted/last_len. Bound the retries
            // so permanent corruption surfaces instead of spinning forever.
            if cur_len == failure_len {
                decode_failures += 1;
            } else {
                failure_len = cur_len;
                decode_failures = 1;
            }
            if decode_failures >= MAX_DECODE_FAILURES {
                let msg = format!(
                    "Giving up decoding {path} after {decode_failures} failed attempts at {cur_len} bytes; \
                     the file's compression/encryption likely does not match this endpoint's config"
                );
                tracing::error!("{msg}; closing stream");
                *decode_error_slot.lock().unwrap() = Some(msg);
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }

        let mut new_count = 0;
        let mut read_error = false;
        let mut tail_pending = false;
        let mut batch = Vec::with_capacity(256);
        let mut at_start = skipped == 0;
        loop {
            buf.clear();
            match read_record_sync(&mut reader, &delimiter, &format, &csv, &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    if buf.ends_with(&delimiter) {
                        buf.truncate(buf.len() - delimiter.len());
                    } else if !emit_tail {
                        // Maybe a writer mid-append: held back until the file has stopped
                        // growing, then read again and emitted.
                        tail_pending = true;
                        break;
                    }
                    if delimiter.len() == 1 && delimiter[0] == b'\n' && buf.ends_with(b"\r") {
                        buf.pop();
                    }
                    if std::mem::take(&mut at_start) {
                        strip_leading_bom(&mut buf, 0, &format);
                    }
                    if let Some(msg) = parse_message(&buf, &format, &mut csv_header) {
                        batch.push(msg);
                    }
                    new_count += 1;
                    if batch.len() >= BATCH_SIZE {
                        let chunk = Chunk {
                            messages: std::mem::take(&mut batch),
                            ..Chunk::default()
                        };
                        if msg_tx.send_blocking(chunk).is_err() {
                            return;
                        }
                        batch = Vec::with_capacity(256);
                    }
                }
                Err(e) => {
                    // Truncated/torn member: stop; retry once the writer finishes it.
                    tracing::debug!("Partial member decode of {}: {}", path, e);
                    read_error = true;
                    break;
                }
            }
        }
        if !batch.is_empty() {
            let chunk = Chunk {
                messages: batch,
                ..Chunk::default()
            };
            if msg_tx.send_blocking(chunk).is_err() {
                return;
            }
        }

        // Records actually emitted this pass must be skipped next time, even if the
        // pass then hit a decode error on the tail.
        records_emitted += new_count;
        if !initialized {
            ready.store(true, Ordering::SeqCst);
            initialized = true;
        }

        if read_error {
            // The pass ended on a decode error, not a clean EOF. Do NOT advance
            // last_len: a torn member the writer is still completing is retried on the
            // next pass (once the file grows), while permanent corruption at a fixed
            // length is bounded here so it surfaces as EndOfStream instead of silently
            // emitting drain markers for records we can no longer reach.
            if cur_len == failure_len {
                decode_failures += 1;
            } else {
                failure_len = cur_len;
                decode_failures = 1;
            }
            if decode_failures >= MAX_DECODE_FAILURES {
                let msg = format!(
                    "Giving up decoding {path} after {decode_failures} failed attempts at {cur_len} bytes; \
                     the file's compression/encryption likely does not match this endpoint's config"
                );
                tracing::error!("{msg}; closing stream");
                *decode_error_slot.lock().unwrap() = Some(msg);
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }

        // Clean pass: the tail decoded to EOF, so reset the failure tracker and advance.
        decode_failures = 0;
        failure_len = u64::MAX;
        last_len = cur_len;
        held_tail = tail_pending.then(std::time::Instant::now);
        if new_count > 0 {
            signaled_eof = false;
            current_sleep = std::time::Duration::from_millis(1);
        }
    }
}

/// Upper bound for one encrypted frame (one sealed batch). A larger length
/// prefix means corruption; refusing it avoids a huge bogus allocation.
#[cfg(feature = "encryption")]
const MAX_ENCRYPTED_FRAME_BYTES: u64 = 1 << 30;

/// Decodes a file of `[u64 be length][sealed member]` frames: each frame is
/// decrypted and (if configured) decompressed, and the resulting plaintext is
/// served as one continuous stream. A torn trailing frame surfaces as an
/// `UnexpectedEof` error, which the member consume task treats like a torn
/// compressed member (retried once the writer completes it).
#[cfg(feature = "encryption")]
struct EncryptedFramesReader<R: std::io::Read> {
    inner: R,
    crypto: Arc<Crypto>,
    #[cfg_attr(not(feature = "compression"), allow(dead_code))]
    compression: Compression,
    current: std::io::Cursor<Vec<u8>>,
}

#[cfg(feature = "encryption")]
impl<R: std::io::Read> EncryptedFramesReader<R> {
    fn new(inner: R, crypto: Arc<Crypto>, compression: Compression) -> Self {
        Self {
            inner,
            crypto,
            compression,
            current: std::io::Cursor::new(Vec::new()),
        }
    }

    /// Reads and decodes the next frame. `Ok(false)` = clean end of file.
    fn refill(&mut self) -> std::io::Result<bool> {
        // Read the 8-byte length prefix, distinguishing clean EOF (no bytes at
        // all) from a torn prefix (some bytes, then EOF).
        let mut len_buf = [0u8; 8];
        let mut filled = 0;
        while filled < len_buf.len() {
            let n = self.inner.read(&mut len_buf[filled..])?;
            if n == 0 {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "torn encrypted frame length prefix",
                ));
            }
            filled += n;
        }
        let len = u64::from_be_bytes(len_buf);
        if len > MAX_ENCRYPTED_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "encrypted frame length {len} exceeds the {MAX_ENCRYPTED_FRAME_BYTES} byte cap (corrupt file?)"
                ),
            ));
        }
        let mut sealed = vec![0u8; len as usize];
        self.inner.read_exact(&mut sealed)?;
        let member = self
            .crypto
            .open(&sealed, b"")
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        #[cfg(feature = "compression")]
        let member = if self.compression != Compression::None {
            crate::support::compression::decompress_all(self.compression, &member, None)?
        } else {
            member
        };
        // Decryption succeeds regardless of the inner codec, so an unconfigured
        // compression would otherwise be emitted as one binary "message".
        if self.compression == Compression::None {
            if let Some(codec) = compression_magic_name(&member) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "decrypted data begins with a {codec} magic header but no `compression` \
                         is configured; set `compression: {codec}`"
                    ),
                ));
            }
        }
        self.current = std::io::Cursor::new(member);
        Ok(true)
    }
}

#[cfg(feature = "encryption")]
impl<R: std::io::Read> std::io::Read for EncryptedFramesReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            if !self.refill()? {
                return Ok(0);
            }
        }
    }
}

enum ConsumerBackend {
    EventStore(EventStoreConsumer),
    Tail(FileTailConsumer),
    Queue(FileQueueConsumer),
}

/// Probes a file source path. `Err` for a path that can never yield data;
/// `Ok(Some(reason))` for one that is unopenable now but could still appear
/// (missing file, missing parent directory, not yet readable).
fn probe_source_path(path: &str) -> anyhow::Result<Option<String>> {
    // Checked before opening: Windows refuses to open a directory at all, while
    // on Unix the open succeeds and only the read fails, which the reader threads
    // report as an ordinary end-of-file.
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

/// Whether `message` is a block in the negotiated format; any other counts as itself.
fn is_block(message: &CanonicalMessage, packs: Option<&str>) -> bool {
    packs.is_some_and(|media| crate::support::pack::is_block(message, media))
}

impl FileTailConsumer {
    fn has_offset_file(&self) -> bool {
        (self.tracking.as_ref()).is_some_and(|tracking| tracking.tracker.has_offset_file())
    }

    /// Takes a chunk into the buffer, which is empty when the chunk is behind a [`Seam`].
    fn take_chunk(&mut self, mut chunk: Chunk, next_record: &mut u64) {
        if let Some(tracking) = self.tracking.as_mut() {
            match chunk.seam {
                Some(Seam::NewFile(identity)) => {
                    tracking.open = Mark {
                        byte: 0,
                        record: *next_record,
                    };
                    tracking.tracker.restart(tracking.open, identity);
                }
                Some(Seam::Skipped(mark)) => {
                    tracking.open = mark;
                    *next_record = mark.record;
                }
                None => {}
            }
            match tracking.ends.is_empty() {
                true => tracking.ends = chunk.ends.into(),
                false => tracking.ends.extend(chunk.ends),
            }
        }
        match self.buffer.is_empty() {
            true => self.buffer = chunk.messages,
            false => self.buffer.append(&mut chunk.messages),
        }
    }

    /// Where `messages`, just taken from the buffer, are in the file.
    fn served(&mut self, messages: &[CanonicalMessage], first_record: u64) -> Option<Served> {
        let packs = self.packs;
        let tracking = self.tracking.as_mut()?;
        let rows = |m| source_records(m, packs);
        let served = Served::Read {
            epoch: tracking.tracker.progress().epoch(),
            open: tracking.open,
            first_record,
            // A whole chunk is handed on without a copy.
            ends: match tracking.ends.len() == messages.len() {
                true => std::mem::take(&mut tracking.ends).into(),
                false => tracking.ends.drain(..messages.len()).collect(),
            },
            rows: match packs {
                Some(_) => messages.iter().map(rows).collect(),
                None => Vec::new(),
            },
        };
        tracking.open = served.last_end().unwrap_or(tracking.open);
        Some(served)
    }

    /// The next batch of nacked messages.
    fn serve_again(&mut self, max_messages: usize) -> ReceivedBatch {
        let packs = self.packs;
        let blocks = is_block(&self.again[0].0, packs);
        let limit = if blocks { usize::MAX } else { max_messages };
        let count = (self.again.iter().take(limit))
            .take_while(|(m, ..)| is_block(m, packs) == blocks)
            .count();
        let tracker = self.tracking.as_ref().map(|t| &t.tracker);
        let epoch = tracker.map_or(0, |tracker| tracker.progress().epoch());
        let (messages, spans) = (self.again.drain(..count))
            // A place in a file that was replaced since says nothing.
            .map(|(message, read_in, span)| (message, span.filter(|_| read_in == epoch)))
            .unzip();
        let served = tracker.map(|_| Served::Again { epoch, spans });
        self.hand_out(messages, served)
    }

    /// `messages` with the commit that settles them and takes back the nacked ones.
    fn hand_out(&self, messages: Vec<CanonicalMessage>, served: Option<Served>) -> ReceivedBatch {
        let copies = match self.redelivery_needed {
            true => messages.clone(),
            false => Vec::new(),
        };
        let requeue = Arc::clone(&self.requeue);
        let tracker = (self.tracking.as_ref()).map(|tracking| Arc::clone(&tracking.tracker));
        let commit: crate::traits::BatchCommitFunc = Box::new(move |dispositions| {
            Box::pin(async move {
                requeue_nacked(&requeue, &dispositions, copies, served.as_ref());
                if let (Some(tracker), Some(served)) = (tracker, served) {
                    tracker.commit(&served, &dispositions).await?;
                }
                Ok(())
            })
        });
        ReceivedBatch { messages, commit }
    }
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
                    path: config.path.clone(),
                    file_lock,
                    buffer: Arc::new(Mutex::new(Vec::new())),
                    delimiter,
                    format,
                    csv,
                    ready,
                    pending_eof: false,
                })))
            }
            Some(FileConsumerMode::Subscribe { delete: true }) => {
                let key = format!(
                    "{}|subscribe|delete|{:?}|{:?}",
                    config.path, format, delimiter
                );

                let store = if let Some(store) = {
                    let mut stores = FILE_EVENT_STORES.lock().await;
                    stores.retain(|_, v| v.strong_count() > 0);
                    stores.get(&key).and_then(|w| w.upgrade())
                } {
                    store
                } else {
                    let created =
                        create_file_event_store(&config.path, delimiter.clone(), format).await?;
                    let mut stores = FILE_EVENT_STORES.lock().await;
                    stores
                        .get(&key)
                        .and_then(|w| w.upgrade())
                        .unwrap_or_else(|| {
                            stores.insert(key.clone(), Arc::downgrade(&created));
                            created
                        })
                };

                let subscriber_id = format!("file-sub-{}", fast_uuid_v7::gen_id_str());
                info!(path = %config.path, mode = "subscribe (delete)", subscriber_id = %subscriber_id, "File consumer connected");

                Ok(Self::wrap(ConsumerBackend::EventStore(
                    store.consumer(subscriber_id),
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
            // Member (compressed/encrypted) readers decode framed members, not
            // delimiter-split lines, so the trailing-partial-line rule doesn't apply.
            drain_on_empty: Arc::new(AtomicBool::new(false)),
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
            ConsumerBackend::EventStore(_) => true,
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
            ConsumerBackend::EventStore(c) => c.set_exit_on_empty(exit_on_empty),
            ConsumerBackend::Queue(_) => {}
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
            ConsumerBackend::EventStore(c) => c.receive_batch(max_messages).await,
            ConsumerBackend::Tail(c) => {
                // Asked for nothing: keep the negotiation for the first call that asks for rows.
                if max_messages == 0 {
                    return Ok(ReceivedBatch {
                        messages: Vec::new(),
                        commit: Box::new(|_| Box::pin(async { Ok(()) })),
                    });
                }
                if let Some(decide) = c.decide_packing.take() {
                    let _ = decide.send(c.packs.map(|media| (max_messages, media)));
                }
                let packs = c.packs;
                let nacked =
                    std::mem::take(&mut *c.requeue.lock().unwrap_or_else(|e| e.into_inner()));
                c.again.extend(nacked);
                if !c.again.is_empty() {
                    return Ok(c.serve_again(max_messages));
                }
                // A previous greedy fill saw the end-of-file marker trailing the
                // data it returned; surface it as an empty batch once that data is served.
                let eof_again = c.eof_reported
                    && c.drain_on_empty.load(Ordering::Relaxed)
                    && c.buffer.is_empty()
                    && c.after_seam.is_none()
                    && c.msg_rx.is_empty();
                if (c.pending_eof || eof_again) && c.buffer.is_empty() {
                    c.pending_eof = false;
                    c.eof_reported = true;
                    return Ok(ReceivedBatch {
                        messages: Vec::new(),
                        commit: Box::new(|_| Box::pin(async { Ok(()) })),
                    });
                }

                if c.buffer.is_empty() {
                    let chunk = match c.after_seam.take() {
                        Some(chunk) => Ok(chunk),
                        None => c.msg_rx.recv().await,
                    };
                    match chunk {
                        // An empty batch is the watcher's end-of-file marker; fall
                        // through to return it as an empty batch.
                        Ok(chunk) => c.take_chunk(chunk, &mut self.next_record),
                        // Channel closed. For a member reader, a recorded decode
                        // error means the codec/key didn't match — fail the route
                        // rather than masquerade as a clean end-of-stream.
                        Err(_) => {
                            if let Some(reason) = c
                                .decode_error
                                .as_ref()
                                .and_then(|slot| slot.lock().unwrap().take())
                            {
                                return Err(ConsumerError::Permanent(anyhow::anyhow!(reason)));
                            }
                            return Err(ConsumerError::EndOfStream);
                        }
                    }
                }

                // Blocks already hold a whole batch of records.
                let blocks = c.buffer.iter().take_while(|m| is_block(m, packs)).count();
                // Greedily fill buffer from channel if more messages are available
                while blocks == 0
                    && !c.pending_eof
                    && c.after_seam.is_none()
                    && c.buffer.len() < max_messages
                {
                    match c.msg_rx.try_recv() {
                        // Stop at the end-of-file marker; remember it so the next
                        // call surfaces the empty batch after this data is served.
                        Ok(chunk) if chunk.messages.is_empty() => c.pending_eof = true,
                        Ok(chunk) if chunk.seam.is_some() && !c.buffer.is_empty() => {
                            c.after_seam = Some(chunk)
                        }
                        Ok(chunk) => c.take_chunk(chunk, &mut self.next_record),
                        Err(_) => break, // Channel is empty or disconnected
                    }
                }

                // Rows and blocks never share a batch: the route counts a batch's rows by its first.
                let count = if blocks > 0 {
                    blocks
                } else {
                    (c.buffer.iter().take(max_messages))
                        .take_while(|m| !is_block(m, packs))
                        .count()
                };
                let mut messages: Vec<_> = c.buffer.drain(0..count).collect();
                c.eof_reported |= messages.is_empty();
                let served = c.served(&messages, self.next_record);
                // Stamped before the copy kept for a nack, so a redelivery keeps its index.
                if self.source_metadata {
                    let stamp = RecordStamp::new(&self.path, self.run_epoch, packs);
                    stamp.apply(&mut messages, &mut self.next_record);
                } else {
                    self.next_record += match packs {
                        Some(_) => messages.iter().map(|m| source_records(m, packs)).sum(),
                        None => messages.len() as u64,
                    };
                }
                Ok(c.hand_out(messages, served))
            }
            ConsumerBackend::Queue(c) => {
                // A previous greedy fill saw the watcher's end-of-file marker
                // after data; surface it as an empty batch once that data is served.
                if c.pending_eof && c.buffer.lock().await.is_empty() {
                    c.pending_eof = false;
                    return Ok(ReceivedBatch {
                        messages: Vec::new(),
                        commit: Box::new(|_| Box::pin(async { Ok(()) })),
                    });
                }

                {
                    let buffer = c.buffer.lock().await;
                    if buffer.is_empty() {
                        drop(buffer);
                        match c.msg_rx.recv().await {
                            // An empty batch is the watcher's end-of-file marker;
                            // fall through to return it as an empty batch.
                            Ok(b) => c.buffer.lock().await.extend(b),
                            Err(_) if c.replaced.load(Ordering::SeqCst) => {
                                return Err(ConsumerError::Connection(anyhow::anyhow!(
                                    "{} was replaced while it was read",
                                    c.path
                                )));
                            }
                            Err(_) => return Err(ConsumerError::EndOfStream),
                        }
                    }
                }
                let mut buffer = c.buffer.lock().await;

                while !c.pending_eof && buffer.len() < max_messages {
                    match c.msg_rx.try_recv() {
                        // Stop at the end-of-file marker; remember it so the next
                        // call surfaces the empty batch after this data is served.
                        Ok(b) if b.is_empty() => {
                            c.pending_eof = true;
                            break;
                        }
                        Ok(mut b) => buffer.append(&mut b),
                        Err(_) => break,
                    }
                }

                let count = std::cmp::min(buffer.len(), max_messages);
                let batch: Vec<_> = buffer.drain(0..count).collect();
                let ledger = c.ledger.clone();
                let places = ledger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .places(count);
                drop(buffer);

                let path = c.path.clone();
                let lock = c.file_lock.clone();
                let buffer_clone = c.buffer.clone();
                let lines_mem = c.lines_in_memory.clone();
                let extra_lines = c.extra_lines.clone();
                let kept_header = c.kept_header.clone();
                let file_id = c.file_id.clone();
                let batch_for_commit = batch.clone();
                let delimiter = c.delimiter.clone();
                let format = c.format.clone();
                let csv = c.csv.clone();

                let commit = Box::new(
                    move |dispositions: Vec<crate::traits::MessageDisposition>| {
                        Box::pin(async move {
                            let mut leading_acks = 0;
                            let mut nacked_msgs = Vec::new();
                            let mut encountered_nack = false;

                            for (i, d) in dispositions.iter().enumerate() {
                                if encountered_nack {
                                    if let Some(msg) = batch_for_commit.get(i) {
                                        nacked_msgs.push(msg.clone());
                                    }
                                    continue;
                                }
                                match d {
                                    crate::traits::MessageDisposition::Ack
                                    | crate::traits::MessageDisposition::Reply(_) => {
                                        leading_acks += 1;
                                    }
                                    crate::traits::MessageDisposition::Nack => {
                                        encountered_nack = true;
                                        if let Some(msg) = batch_for_commit.get(i) {
                                            nacked_msgs.push(msg.clone());
                                        }
                                    }
                                }
                            }

                            let lines = {
                                let mut ledger = ledger.lock().unwrap_or_else(|e| e.into_inner());
                                let mut extra =
                                    extra_lines.lock().unwrap_or_else(|e| e.into_inner());
                                batch_for_commit[..leading_acks]
                                    .iter()
                                    .zip(&places)
                                    .map(|(m, place)| {
                                        ledger.ack(
                                            *place,
                                            1 + extra.remove(&m.message_id).unwrap_or(0),
                                        )
                                    })
                                    .sum::<usize>()
                            };

                            // Everything from the first nack on is served again, with its place.
                            if !nacked_msgs.is_empty() {
                                let mut buf = buffer_clone.lock().await;
                                let requeued = &places[leading_acks..][..nacked_msgs.len()];
                                let mut ledger = ledger.lock().unwrap_or_else(|e| e.into_inner());
                                for place in requeued.iter().rev() {
                                    ledger.requeued.push_front(*place);
                                }
                                drop(ledger);
                                let old_buf = std::mem::take(&mut *buf);
                                let mut new_buf = nacked_msgs;
                                new_buf.extend(old_buf);
                                *buf = new_buf;
                            }

                            if lines > 0 {
                                let _guard = lock.lock().await;
                                let known = *file_id.lock().unwrap_or_else(|e| e.into_inner());
                                if path_identity(&path) != known {
                                    // Its records are another file's: deleting by count would
                                    // remove some of them.
                                    tracing::warn!(
                                        "{} was replaced; {} acked records are not deleted from it",
                                        path,
                                        lines
                                    );
                                    ledger.lock().unwrap_or_else(|e| e.into_inner()).owed = 0;
                                    return Ok(());
                                }
                                let keep = kept_header.load(Ordering::SeqCst);
                                if let Err(e) = remove_lines_from_file(
                                    &path, keep, lines, &delimiter, &format, &csv,
                                )
                                .await
                                {
                                    // The lines stay counted, so this run skips them.
                                    tracing::error!("Failed to remove lines from {}: {}", path, e);
                                    ledger.lock().unwrap_or_else(|e| e.into_inner()).owed += lines;
                                } else {
                                    *file_id.lock().unwrap_or_else(|e| e.into_inner()) =
                                        path_identity(&path);
                                    lines_mem.fetch_sub(lines, Ordering::SeqCst);
                                }
                            }
                            Ok(())
                        })
                            as crate::traits::BoxFuture<'static, anyhow::Result<()>>
                    },
                );

                Ok(ReceivedBatch {
                    messages: batch,
                    commit,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests;
