//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Reading and removing single records, and telling which file a path names.

use crate::models::FileFormat;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::fs::{self, File};
use tokio::io::{self, AsyncBufReadExt, BufReader};
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::codec::CsvDialect;
use crate::codec::framing::record_quotes;

/// Reads one *record*, which for CSV may span several delimiters. Every read loop and
/// every record count goes through this, so a multi-line row stays one record everywhere
/// — including the `lines_in_memory` bookkeeping that consume mode truncates the file by.
pub(super) async fn read_record<R: AsyncBufReadExt + Unpin>(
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

/// How long a final record without its delimiter must stay unchanged before a delete-mode
/// reader takes it for complete rather than for a write in progress.
pub(super) const PARTIAL_RECORD_HOLD: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether an unterminated final record of `len` bytes has been unchanged long enough.
pub(super) fn partial_record_settled(
    held: &mut Option<(usize, std::time::Instant)>,
    len: usize,
) -> bool {
    match held {
        Some((seen, since)) if *seen == len => since.elapsed() >= PARTIAL_RECORD_HOLD,
        _ => {
            *held = Some((len, std::time::Instant::now()));
            false
        }
    }
}

/// How often in a row a read may fail before a drain fails. A live source tries again forever.
pub(super) const MAX_READ_ERRORS: u32 = 5;
pub(super) const READ_RETRY: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 20 } else { 1000 });

/// Why a drain ends with an error instead of as if the file had been read to its end.
pub(super) fn read_gave_up(path: &str, error: &std::io::Error) -> String {
    format!("Error reading {path}, {MAX_READ_ERRORS} times in a row: {error}")
}

/// The failed reads in a row of a reader thread.
#[derive(Default)]
pub(super) struct ReadErrors(u32);

impl ReadErrors {
    pub(super) fn reset(&mut self) {
        self.0 = 0;
    }

    /// Waits before the next try. `false`: the consumer is gone, or a drain gives up and finds
    /// the reason in `gave_up`.
    pub(super) fn retry<T>(
        &mut self,
        path: &str,
        error: &std::io::Error,
        consumer: &async_channel::Sender<T>,
        draining: &AtomicBool,
        gave_up: &StdMutex<Option<String>>,
    ) -> bool {
        tracing::error!("Error reading {path}: {error}");
        if consumer.is_closed() {
            return false;
        }
        self.0 = self.0.saturating_add(1);
        if self.0 >= MAX_READ_ERRORS && draining.load(Ordering::SeqCst) {
            *gave_up.lock().unwrap_or_else(|e| e.into_inner()) = Some(read_gave_up(path, error));
            return false;
        }
        std::thread::sleep(READ_RETRY);
        true
    }
}

/// How the readers open `path`.
pub(super) fn read_options(_path: &str) -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Opened for writing only, a file fails every read.
    #[cfg(test)]
    if super::tests::is_unreadable(_path) {
        options.read(false).write(true);
    }
    options
}

/// Drops `count` *records* from `path`, behind the first `keep` (a CSV header). `format`
/// matters: a CSV record can span several delimiters, and consuming the wrong number of
/// them would corrupt the remainder.
pub(super) async fn remove_lines_from_file(
    path: &str,
    keep: usize,
    count: usize,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
) -> anyhow::Result<()> {
    // A link stays a link: the file it names is replaced.
    let target = fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| PathBuf::from(path));
    let mut temp_path = target.clone().into_os_string();
    temp_path.push(format!(".{}.tmp", fast_uuid_v7::gen_id_str()));

    let file = File::open(path).await?;
    let rewritten = async {
        copy_without_lines(file, &temp_path, keep, count, delimiter, format, csv).await?;
        fs::rename(&temp_path, &target).await
    };
    if let Err(e) = rewritten.await {
        let _ = fs::remove_file(&temp_path).await;
        return Err(e.into());
    }

    // Sync parent directory to ensure rename is durable
    if let Some(parent) = target.parent() {
        if let Ok(parent_dir) = File::open(parent).await {
            let _ = parent_dir.sync_all().await;
        }
    }

    Ok(())
}

/// Writes `file` without the `count` records behind the first `keep` to `temp_path`, synced and
/// with the permissions of `file`.
async fn copy_without_lines(
    file: File,
    temp_path: &OsStr,
    keep: usize,
    count: usize,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
) -> std::io::Result<()> {
    let temp_file = File::create(temp_path).await?;
    let permissions = file.metadata().await?.permissions();
    temp_file.set_permissions(permissions).await?;
    let mut reader = BufReader::new(file);
    let mut writer = BufWriter::new(temp_file);

    let mut buf = Vec::new();
    for _ in 0..keep {
        buf.clear();
        if read_record(&mut reader, delimiter, format, csv, &mut buf).await? == 0 {
            break;
        }
        writer.write_all(&buf).await?;
    }
    for _ in 0..count {
        buf.clear();
        if read_record(&mut reader, delimiter, format, csv, &mut buf).await? == 0 {
            break;
        }
    }

    io::copy(&mut reader, &mut writer).await?;
    writer.flush().await?;
    writer.into_inner().sync_all().await
}

/// Blocking [`read_record`].
pub(super) fn read_record_sync<R: std::io::BufRead>(
    reader: &mut R,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    read_record_sync_checked(reader, delimiter, format, csv, buf, &mut false)
}

/// [`read_record_sync`]; `open_quote` is set when the input ended inside a quoted field.
pub(super) fn read_record_sync_checked<R: std::io::BufRead>(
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
pub(super) fn file_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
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
pub(super) fn run_identity(path: &str) -> Option<String> {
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
pub(super) fn handle_identity(file: &std::fs::File) -> Option<String> {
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

pub(super) fn path_identity(path: &str) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().and_then(|m| file_identity(&m))
}
