//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The file sink: appends records or members, or writes one named file per batch.

use crate::CanonicalMessage;
use crate::canonical_message::tracing_support::LazyMessageIds;
use crate::models::{Compression, FileConfig, FileFormat, FileFsync, NameBy};
#[cfg(feature = "encryption")]
use crate::support::crypto::Crypto;
use crate::support::local_staging::{LocalStaging, StagedName};
use crate::support::source_ranges::{CoveredRanges, finalized_name};
use crate::traits::{MessagePublisher, PublisherError, SentBatch};
use anyhow::Context;
use async_trait::async_trait;
use std::any::Any;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tracing::{info, instrument, trace, warn};

use super::get_file_lock;
#[cfg(feature = "encryption")]
use super::member::{EncryptedFramesReader, MAX_ENCRYPTED_FRAME_BYTES};
use super::records::{file_identity, read_record_sync};
use crate::codec::CsvDialect;
use crate::codec::csv::{CsvHeader, parse_delimiter};
use crate::codec::format::{RecordEncoding, encode_records};

/// A sink that writes messages to a file, one per line.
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
    pub(super) fsync: FsyncPolicy,
    /// Part files waiting for a grouped sync; `None` under `fsync: batch`, which syncs each part.
    part_staging: Option<Arc<LocalStaging>>,
}

/// How the appending sink syncs; part files under `source_position` always sync.
#[derive(Clone)]
pub(super) enum FsyncPolicy {
    Off,
    Batch,
    Periodic(Arc<PeriodicSync>),
}

/// Unsynced-write state shared by a `periodic` sink and its background sync.
pub(super) struct PeriodicSync {
    /// Set after a write, cleared by the sync that covers it.
    pub(super) dirty: AtomicBool,
    /// The files written since the last sync. Synced by handle, so a file that log rotation
    /// moved away is still covered.
    pub(super) written: std::sync::Mutex<Vec<WrittenFile>>,
    /// Held across a sync, so `flush` waits for one already running.
    syncing: tokio::sync::Mutex<()>,
    /// The deferred-commit interval; `None` for part files, which sync on their own.
    interval: Option<Duration>,
}

type WrittenFile = (std::fs::File, (u64, u64));

impl PeriodicSync {
    async fn sync(&self, path: &str) -> std::io::Result<()> {
        let _syncing = self.syncing.lock().await;
        // Taken whole: a write during the sync notes its file again.
        let files = {
            let mut written = self.written();
            if !self.dirty.swap(false, Ordering::AcqRel) {
                return Ok(());
            }
            std::mem::take(&mut *written)
        };
        // Files without an identity (Windows) are not noted.
        let (files, synced) = if files.is_empty() {
            (files, sync_path(path).await)
        } else {
            tokio::task::spawn_blocking(move || {
                let synced = files.iter().try_for_each(|(file, _)| file.sync_data());
                (files, synced)
            })
            .await
            .map_err(std::io::Error::other)?
        };
        if synced.is_err() {
            let mut written = self.written();
            written.extend(files);
            self.dirty.store(true, Ordering::Release);
        }
        synced
    }

    /// Notes a write to `file`; only the first one after a sync duplicates its handle.
    async fn wrote(&self, file: &File, id: Option<(u64, u64)>) -> std::io::Result<()> {
        let noted = |written: &[WrittenFile]| id.is_none_or(|id| written.iter().any(|w| w.1 == id));
        {
            let written = self.written();
            if noted(&written) {
                self.dirty.store(true, Ordering::Release);
                return Ok(());
            }
        }
        let handle = file.try_clone().await?.into_std().await;
        let mut written = self.written();
        written.extend(id.map(|id| (handle, id)));
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn written(&self) -> std::sync::MutexGuard<'_, Vec<WrittenFile>> {
        self.written.lock().unwrap_or_else(|e| e.into_inner())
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
pub(super) fn validate_member_settings(config: &FileConfig) -> anyhow::Result<()> {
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

pub(super) async fn write_finalized_file(path: &Path, body: &[u8]) -> Result<(), PublisherError> {
    let directory = path
        .parent()
        .ok_or_else(|| PublisherError::NonRetryable(anyhow::anyhow!("missing output directory")))?;
    let staging = directory.join(format!(".stage-{}", fast_uuid_v7::gen_id_str()));
    let written: anyhow::Result<()> = async {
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
            .context("Failed to finalize idempotent file output")
    }
    .await;
    if written.is_err() {
        let _ = fs::remove_file(&staging).await;
    }
    Ok(written?)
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
                    written: Default::default(),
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
    async fn sync_written(
        &self,
        file: &File,
        id: Option<(u64, u64)>,
        was_empty: bool,
    ) -> std::io::Result<()> {
        match &self.fsync {
            FsyncPolicy::Off => return Ok(()),
            FsyncPolicy::Batch => file.sync_data().await?,
            FsyncPolicy::Periodic(state) => state.wrote(file, id).await?,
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
                .sync_written(&file, id, pre_len.is_none_or(|len| len == 0))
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
                let before = file
                    .metadata()
                    .await
                    .context("Failed to stat file before member write")?;
                let (pre_len, id) = (before.len(), file_identity(&before));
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
                if let Err(e) = self.sync_written(&file, id, pre_len == 0).await {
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
            self.sync_written(&file, id, pre_len.is_none_or(|len| len == 0))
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
