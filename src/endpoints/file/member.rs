//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The reader of compressed or encrypted files, which cannot seek to a record.

#[cfg(feature = "encryption")]
use crate::models::Compression;
use crate::models::FileFormat;
#[cfg(feature = "encryption")]
use crate::support::crypto::Crypto;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use super::Idle;
#[cfg(feature = "encryption")]
use super::compression_magic_name;
use super::records::{PARTIAL_RECORD_HOLD, ReadErrors, read_record_sync};
use super::tail::Chunk;
use crate::codec::CsvDialect;
use crate::codec::csv::CsvHeader;
use crate::codec::format::{parse_message, strip_leading_bom};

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
#[allow(clippy::too_many_arguments)]
pub(super) fn run_file_member_consume_task_sync<F>(
    path: String,
    msg_tx: async_channel::Sender<Chunk>,
    delimiter: Vec<u8>,
    format: FileFormat,
    csv: CsvDialect,
    ready: Arc<AtomicBool>,
    drain_on_empty: Arc<AtomicBool>,
    decode_error_slot: Arc<StdMutex<Option<String>>>,
    make_reader: F,
) where
    F: Fn(std::fs::File) -> Box<dyn std::io::Read>,
{
    const BATCH_SIZE: usize = 1024;
    // Consecutive decode failures at an unchanged file length before we give up and
    // close the stream (surfacing EndOfStream) rather than retrying forever or
    // silently emitting drain markers for records we can no longer reach.
    const MAX_DECODE_FAILURES: u32 = 5;
    let mut records_emitted: usize = 0;
    let mut last_len: u64 = u64::MAX; // force the first read
    let mut initialized = false;
    let mut idle = Idle::new(std::time::Duration::from_millis(100));
    let mut open_errors = ReadErrors::default();
    let mut buf = Vec::new();
    let mut decode_failures: u32 = 0;
    let mut failure_len: u64 = u64::MAX;
    // Kept across passes: the header is read once, later passes skip past it.
    let mut csv_header = matches!(format, FileFormat::Csv).then(|| CsvHeader::unread(csv.clone()));
    // A final record without its delimiter, and since when the file has not grown past it.
    let mut held_tail: Option<std::time::Instant> = None;

    loop {
        let cur_len = match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            // Deleted: a file that comes back is a new one, read from its start.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => {
                if open_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &decode_error_slot) {
                    continue;
                }
                return;
            }
        };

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
            last_len = u64::MAX;
            decode_failures = 0;
            failure_len = u64::MAX;
            idle.signaled = false;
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
                    let mark_end = || msg_tx.send_blocking(Chunk::default()).is_ok();
                    if !idle.wait(&msg_tx, true, mark_end) {
                        break;
                    }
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
                if open_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &decode_error_slot) {
                    continue;
                }
                return;
            }
        };
        open_errors.reset();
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
            idle.data_flowed();
        }
    }
}

/// Upper bound for one encrypted frame (one sealed batch). A larger length
/// prefix means corruption; refusing it avoids a huge bogus allocation.
#[cfg(feature = "encryption")]
pub(super) const MAX_ENCRYPTED_FRAME_BYTES: u64 = 1 << 30;

/// Decodes a file of `[u64 be length][sealed member]` frames: each frame is
/// decrypted and (if configured) decompressed, and the resulting plaintext is
/// served as one continuous stream. A torn trailing frame surfaces as an
/// `UnexpectedEof` error, which the member consume task treats like a torn
/// compressed member (retried once the writer completes it).
#[cfg(feature = "encryption")]
pub(super) struct EncryptedFramesReader<R: std::io::Read> {
    inner: R,
    crypto: Arc<Crypto>,
    #[cfg_attr(not(feature = "compression"), allow(dead_code))]
    compression: Compression,
    current: std::io::Cursor<Vec<u8>>,
}

#[cfg(feature = "encryption")]
impl<R: std::io::Read> EncryptedFramesReader<R> {
    pub(super) fn new(inner: R, crypto: Arc<Crypto>, compression: Compression) -> Self {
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
