//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Reads a file forward without changing it: the reader thread, its decode stage and the
//! consumer that serves what they read.

use crate::CanonicalMessage;
use crate::models::FileFormat;
use crate::traits::{ConsumerError, ReceivedBatch};
use std::io::Seek;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tracing::{info, warn};

use super::Idle;
use super::progress::{Mark, Served, Span, Tracker};
use super::records::{
    ReadErrors, file_identity, handle_identity, path_identity, read_options,
    read_record_sync_checked,
};
use super::{RecordStamp, empty_batch, is_block, source_records};
use crate::codec::CsvDialect;
use crate::codec::CsvSyntax;
use crate::codec::csv::CsvHeader;
use crate::codec::format::{RecordSpan, decode_records, pack_records, strip_leading_bom};
use crate::codec::framing::complete_lines;

/// What a reader hands its consumer. Without messages it is the end-of-file marker.
#[derive(Default)]
pub(super) struct Chunk {
    pub(super) messages: Vec<CanonicalMessage>,
    /// The file position after each message; 0 where unknown.
    pub(super) ends: Vec<u64>,
    /// What happened to the position before the first message.
    pub(super) seam: Option<Seam>,
}

pub(super) enum Seam {
    /// The file was replaced or truncated and is read from byte 0. Holds its new identity.
    NewFile(Option<String>),
    /// A range this run already delivered was left out; reading goes on here.
    Skipped(Mark),
}

/// A nacked message, the [`Progress::epoch`] it was read in and its place in the file.
type Nacked = (CanonicalMessage, u64, Option<Span>);

/// Nacked messages, as the commits hand them back.
#[derive(Default)]
pub(super) struct Requeue {
    messages: StdMutex<Vec<Nacked>>,
    /// Wakes a read that waits for the reader thread.
    added: tokio::sync::Notify,
}

/// The consumer's side of a [`Tracker`].
pub(super) struct Tracking {
    pub(super) tracker: Arc<Tracker>,
    /// The end of each message in the buffer.
    pub(super) ends: std::collections::VecDeque<u64>,
    /// The last known end among the messages handed out.
    pub(super) open: Mark,
}

pub(super) struct FileTailConsumer {
    pub(super) msg_rx: async_channel::Receiver<Chunk>,
    pub(super) buffer: Vec<CanonicalMessage>,
    /// A chunk behind a [`Seam`], which starts a batch of its own.
    pub(super) after_seam: Option<Chunk>,
    /// `None` for a compressed or encrypted file and a pipe, which can't resume.
    pub(super) tracking: Option<Tracking>,
    pub(super) ready: Arc<AtomicBool>,
    /// Set when a greedy fill consumed the watcher's end-of-file marker after
    /// data; the next `receive_batch` surfaces it as an empty batch so a route
    /// with `exit_on_empty` can drain-then-exit.
    pub(super) pending_eof: bool,
    /// Member (compressed/encrypted) readers publish the reason they gave up
    /// decoding here before closing the channel. When set, a closed channel is a
    /// permanent decode failure (wrong codec/key), reported as
    /// `ConsumerError::Permanent` so the route fails instead of completing cleanly.
    /// `None` for plain readers, whose closed channel is a normal end-of-stream.
    pub(super) decode_error: Option<Arc<StdMutex<Option<String>>>>,
    /// Set by the route when `exit_on_empty` is active. Tells the reader thread a
    /// final record without a trailing delimiter is a complete record to emit
    /// (the file is done), not a torn mid-write to withhold. Shared with the thread.
    pub(super) drain_on_empty: Arc<AtomicBool>,
    /// Tells a CSV reader thread, before it reads, how many records to pack per batch and
    /// into which block format (`None` for rows). Sent by the first `receive_batch`, which
    /// knows the batch size. `None` when the source can't pack.
    pub(super) decide_packing: Option<std::sync::mpsc::SyncSender<Packing>>,
    /// Set by `offer_packed`: the block format the sink takes.
    pub(super) packs: Option<&'static str>,
    pub(super) requeue: Arc<Requeue>,
    /// Nacked messages to serve before anything new, in batches of their own.
    pub(super) again: std::collections::VecDeque<Nacked>,
    /// The index of the first record read, past what this run already committed.
    pub(super) first_record: u64,
    /// Whether the route needs nacked messages back, which takes a copy of each batch.
    pub(super) redelivery_needed: bool,
    /// The end of the file was reported: once the nacked messages read after it are served,
    /// it is reported again instead of waiting for data.
    pub(super) eof_reported: bool,
}

/// Puts the nacked messages of a batch back, to be read again in their order.
fn requeue_nacked(
    requeue: &Requeue,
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
    let messages = messages.into_iter().zip(dispositions).enumerate();
    (requeue.messages.lock().unwrap_or_else(|e| e.into_inner())).extend(
        messages
            .filter(|(_, (_, d))| nacked(d))
            .map(|(i, (message, _))| (message, epoch, spans.get(i).copied().flatten())),
    );
    requeue.added.notify_one();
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
pub(super) fn read_first_record(
    file: &std::fs::File,
    delimiter: &[u8],
    format: &FileFormat,
    csv: &CsvDialect,
) -> std::io::Result<Option<Vec<u8>>> {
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
        )?;
        if read == 0 {
            return Ok(None);
        }
        if first.ends_with(delimiter) {
            first.truncate(first.len() - delimiter.len());
        }
        if delimiter == b"\n" && first.ends_with(b"\r") {
            first.pop();
        }
        if !first.is_empty() {
            return Ok(Some(first));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_file_tail_task_sync(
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
    let mut idle = Idle::new(std::time::Duration::from_millis(50));
    let mut read_errors = ReadErrors::default();
    let mut initialized = false;
    // A pipe, FIFO or terminal: read once without seeking, and its end is final.
    let mut stream = false;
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
            let mut file = match read_options(&path).open(&path) {
                Ok(f) => f,
                Err(e) => {
                    if read_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &fatal_error_slot) {
                        continue;
                    }
                    return;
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
                    let first = match read_first_record(&file, &delimiter, &format, &csv) {
                        Ok(first) => first,
                        // Going on without the header would take a record for it.
                        Err(e) => {
                            if read_errors.retry(
                                &path,
                                &e,
                                &msg_tx,
                                &drain_on_empty,
                                &fatal_error_slot,
                            ) {
                                continue;
                            }
                            return;
                        }
                    };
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
        let mut read_error = None;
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
                        read_error = Some(e);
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
            idle.data_flowed();
            read_errors.reset();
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
            // Not the end of the file: no marker either.
            if let Some(e) = read_error {
                if read_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &fatal_error_slot) {
                    continue;
                }
                break;
            }
            read_errors.reset();
            // No marker while a partial final record is pending (see pending_partial).
            if !idle.wait(&msg_tx, !pending_partial, || {
                stage_tx.send(Staged::Eof).is_ok()
            }) {
                break;
            }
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

impl FileTailConsumer {
    pub(super) fn has_offset_file(&self) -> bool {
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

    /// The next batch. `stamp` is the path and the run epoch to number its records with.
    pub(super) async fn receive(
        &mut self,
        max_messages: usize,
        next_record: &mut u64,
        stamp: Option<(&str, Option<u64>)>,
    ) -> Result<ReceivedBatch, ConsumerError> {
        // Asked for nothing: keep the negotiation for the first call that asks for rows.
        if max_messages == 0 {
            return Ok(empty_batch());
        }
        if let Some(decide) = self.decide_packing.take() {
            let _ = decide.send(self.packs.map(|media| (max_messages, media)));
        }
        let packs = self.packs;
        if self.take_nacked() {
            return Ok(self.serve_again(max_messages));
        }
        // A previous greedy fill saw the end-of-file marker trailing the
        // data it returned; surface it as an empty batch once that data is served.
        let eof_again = self.eof_reported
            && self.drain_on_empty.load(Ordering::Relaxed)
            && self.buffer.is_empty()
            && self.after_seam.is_none()
            && self.msg_rx.is_empty();
        if (self.pending_eof || eof_again) && self.buffer.is_empty() {
            self.pending_eof = false;
            self.eof_reported = true;
            return Ok(empty_batch());
        }

        if self.buffer.is_empty() {
            let Some(chunk) = self.next_chunk().await else {
                return Ok(self.serve_again(max_messages));
            };
            match chunk {
                // The end-of-file marker is a batch of its own.
                Ok(chunk) if chunk.messages.is_empty() => {
                    self.eof_reported = true;
                    return Ok(empty_batch());
                }
                Ok(chunk) => self.take_chunk(chunk, next_record),
                // Channel closed. For a member reader, a recorded decode
                // error means the codec/key didn't match — fail the route
                // rather than masquerade as a clean end-of-stream.
                Err(_) => {
                    if let Some(reason) = self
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
        let blocks = self
            .buffer
            .iter()
            .take_while(|m| is_block(m, packs))
            .count();
        // Greedily fill buffer from channel if more messages are available
        while blocks == 0
            && !self.pending_eof
            && self.after_seam.is_none()
            && self.buffer.len() < max_messages
        {
            match self.msg_rx.try_recv() {
                // Stop at the end-of-file marker; remember it so the next
                // call surfaces the empty batch after this data is served.
                Ok(chunk) if chunk.messages.is_empty() => self.pending_eof = true,
                Ok(chunk) if chunk.seam.is_some() && !self.buffer.is_empty() => {
                    self.after_seam = Some(chunk)
                }
                Ok(chunk) => self.take_chunk(chunk, next_record),
                Err(_) => break, // Channel is empty or disconnected
            }
        }

        // Rows and blocks never share a batch: the route counts a batch's rows by its first.
        let count = if blocks > 0 {
            blocks
        } else {
            (self.buffer.iter().take(max_messages))
                .take_while(|m| !is_block(m, packs))
                .count()
        };
        let mut messages: Vec<_> = self.buffer.drain(0..count).collect();
        let served = self.served(&messages, *next_record);
        // Stamped before the copy kept for a nack, so a redelivery keeps its index.
        if let Some((path, run_epoch)) = stamp {
            let stamp = RecordStamp::new(path, run_epoch, packs);
            stamp.apply(&mut messages, next_record);
        } else {
            *next_record += match packs {
                Some(_) => messages.iter().map(|m| source_records(m, packs)).sum(),
                None => messages.len() as u64,
            };
        }
        Ok(self.hand_out(messages, served))
    }

    /// Whether nacked messages are to be served before anything new.
    fn take_nacked(&mut self) -> bool {
        let mut nacked = (self.requeue.messages.lock()).unwrap_or_else(|e| e.into_inner());
        self.again.extend(std::mem::take(&mut *nacked));
        !self.again.is_empty()
    }

    /// The reader's next chunk, or `None` once a message is nacked while waiting for it.
    async fn next_chunk(&mut self) -> Option<Result<Chunk, async_channel::RecvError>> {
        if let Some(chunk) = self.after_seam.take() {
            return Some(Ok(chunk));
        }
        loop {
            if let Ok(chunk) = self.msg_rx.try_recv() {
                return Some(Ok(chunk));
            }
            tokio::select! {
                chunk = self.msg_rx.recv() => return Some(chunk),
                // May be left from messages served since.
                () = self.requeue.added.notified() => {
                    if self.take_nacked() {
                        return None;
                    }
                }
            }
        }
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
