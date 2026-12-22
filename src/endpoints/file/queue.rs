//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! `consume` mode: acked records are deleted from the front of the file.

use crate::CanonicalMessage;
use crate::models::FileFormat;
use crate::traits::{ConsumerError, ReceivedBatch};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

use super::Idle;
use super::empty_batch;
use super::records::{
    PARTIAL_RECORD_HOLD, ReadErrors, file_identity, partial_record_settled, path_identity,
    read_options, read_record_sync, remove_lines_from_file,
};
use crate::codec::CsvDialect;
use crate::codec::csv::CsvHeader;
use crate::codec::format::{parse_message, strip_leading_bom};

/// Blank lines that precede a queued message in the file, by message id; acking the
/// message deletes them too.
pub(super) type ExtraLines = Arc<StdMutex<HashMap<u128, usize>>>;

/// The [`file_identity`] of the file a queue reads, updated by its own rewrites under the file
/// lock. A different one at the path means the file was replaced.
pub(super) type QueueFileId = Arc<StdMutex<Option<(u64, u64)>>>;

/// The served messages of a queue by their place in the file, so a commit deletes only the
/// acked records at the front: records behind a nacked or unsettled one stay in the file.
#[derive(Default)]
pub(super) struct Ledger {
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

pub(super) struct FileQueueConsumer {
    pub(super) msg_rx: async_channel::Receiver<Vec<CanonicalMessage>>,
    pub(super) lines_in_memory: Arc<AtomicUsize>,
    pub(super) extra_lines: ExtraLines,
    pub(super) ledger: Arc<StdMutex<Ledger>>,
    /// 1 once a CSV header was read: it stays at the front of the file for a restart.
    pub(super) kept_header: Arc<AtomicUsize>,
    pub(super) file_id: QueueFileId,
    /// Set by the reader when the path names another file: the consumer must reconnect.
    pub(super) replaced: Arc<AtomicBool>,
    /// See [`FileTailConsumer::drain_on_empty`].
    pub(super) drain_on_empty: Arc<AtomicBool>,
    /// Set by the reader when a drain can't read the file, before it closes the channel.
    pub(super) gave_up: Arc<StdMutex<Option<String>>>,
    pub(super) path: String,
    pub(super) file_lock: Arc<Mutex<()>>,
    pub(super) buffer: Arc<Mutex<Vec<CanonicalMessage>>>,
    pub(super) delimiter: Vec<u8>,
    /// Needed on the commit path too: deleting acked records re-splits the file, and CSV
    /// records do not map one-to-one onto delimiters.
    pub(super) format: FileFormat,
    pub(super) csv: CsvDialect,
    pub(super) ready: Arc<AtomicBool>,
    /// See [`FileTailConsumer::pending_eof`].
    pub(super) pending_eof: bool,
    /// Taken from the reader and not yet in `buffer`: a read dropped while it waits for the
    /// buffer's lock leaves them here.
    pub(super) received: Vec<CanonicalMessage>,
    /// Wakes a read that waits for the reader when messages were nacked.
    pub(super) nacked: Arc<tokio::sync::Notify>,
}

impl FileQueueConsumer {
    /// Waits until there is something to serve: messages in `received` or put back into
    /// `buffer` by a nack, or the end-of-file marker.
    async fn fill(&mut self) -> Result<(), ConsumerError> {
        while self.received.is_empty() && self.buffer.lock().await.is_empty() {
            let next = match self.msg_rx.try_recv() {
                Ok(batch) => Ok(batch),
                Err(_) => tokio::select! {
                    next = self.msg_rx.recv() => next,
                    () = self.nacked.notified() => continue,
                },
            };
            match next {
                Ok(batch) if batch.is_empty() => {
                    self.pending_eof = true;
                    break;
                }
                Ok(batch) => self.received = batch,
                Err(_) if self.replaced.load(Ordering::SeqCst) => {
                    return Err(ConsumerError::Connection(anyhow::anyhow!(
                        "{} was replaced while it was read",
                        self.path
                    )));
                }
                Err(_) => {
                    let gave_up = self.gave_up.lock().unwrap_or_else(|e| e.into_inner());
                    return Err(match gave_up.as_deref() {
                        Some(reason) => ConsumerError::Permanent(anyhow::anyhow!("{reason}")),
                        None => ConsumerError::EndOfStream,
                    });
                }
            }
        }
        Ok(())
    }

    /// The next batch.
    pub(super) async fn receive(
        &mut self,
        max_messages: usize,
    ) -> Result<ReceivedBatch, ConsumerError> {
        // A previous greedy fill saw the watcher's end-of-file marker
        // after data; surface it as an empty batch once that data is served.
        if self.pending_eof && self.buffer.lock().await.is_empty() {
            self.pending_eof = false;
            return Ok(empty_batch());
        }

        self.fill().await?;
        let mut buffer = self.buffer.lock().await;
        buffer.append(&mut self.received);
        if buffer.is_empty() {
            // The end-of-file marker is a batch of its own.
            self.pending_eof = false;
            return Ok(empty_batch());
        }

        while !self.pending_eof && buffer.len() < max_messages {
            match self.msg_rx.try_recv() {
                // Stop at the end-of-file marker; remember it so the next
                // call surfaces the empty batch after this data is served.
                Ok(b) if b.is_empty() => {
                    self.pending_eof = true;
                    break;
                }
                Ok(mut b) => buffer.append(&mut b),
                Err(_) => break,
            }
        }

        let count = std::cmp::min(buffer.len(), max_messages);
        let batch: Vec<_> = buffer.drain(0..count).collect();
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let places = ledger.places(count);
        drop(ledger);
        drop(buffer);

        let commit = self.commit(batch.clone(), places);
        Ok(ReceivedBatch {
            messages: batch,
            commit,
        })
    }

    /// The commit that deletes the acked messages of `batch` from the file and puts it back
    /// from the first nacked one on. `places` are theirs in the [`Ledger`].
    fn commit(
        &self,
        batch: Vec<CanonicalMessage>,
        places: Vec<u64>,
    ) -> crate::traits::BatchCommitFunc {
        let ledger = self.ledger.clone();
        let path = self.path.clone();
        let lock = self.file_lock.clone();
        let buffer_clone = self.buffer.clone();
        let nacked = self.nacked.clone();
        let lines_mem = self.lines_in_memory.clone();
        let extra_lines = self.extra_lines.clone();
        let kept_header = self.kept_header.clone();
        let file_id = self.file_id.clone();
        let delimiter = self.delimiter.clone();
        let format = self.format.clone();
        let csv = self.csv.clone();

        Box::new(
            move |dispositions: Vec<crate::traits::MessageDisposition>| {
                Box::pin(async move {
                    let mut leading_acks = 0;
                    let mut nacked_msgs = Vec::new();
                    let mut encountered_nack = false;

                    for (i, d) in dispositions.iter().enumerate() {
                        if encountered_nack {
                            if let Some(msg) = batch.get(i) {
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
                                if let Some(msg) = batch.get(i) {
                                    nacked_msgs.push(msg.clone());
                                }
                            }
                        }
                    }

                    let lines = {
                        let mut ledger = ledger.lock().unwrap_or_else(|e| e.into_inner());
                        let mut extra = extra_lines.lock().unwrap_or_else(|e| e.into_inner());
                        batch[..leading_acks]
                            .iter()
                            .zip(&places)
                            .map(|(m, place)| {
                                ledger.ack(*place, 1 + extra.remove(&m.message_id).unwrap_or(0))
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
                        drop(buf);
                        nacked.notify_one();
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
                        if let Err(e) =
                            remove_lines_from_file(&path, keep, lines, &delimiter, &format, &csv)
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
                }) as crate::traits::BoxFuture<'static, anyhow::Result<()>>
            },
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_file_queue_task(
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
    drain_on_empty: Arc<AtomicBool>,
    gave_up: Arc<StdMutex<Option<String>>>,
) {
    let mut opened = false;
    let mut idle = Idle::new(std::time::Duration::from_millis(100));
    let mut read_errors = ReadErrors::default();
    let mut initialized = false;
    let mut buf = Vec::new();
    let mut csv_header = matches!(format, FileFormat::Csv).then(|| CsvHeader::unread(csv.clone()));
    let mut held_partial = None;

    loop {
        buf.clear();
        let mut batch = Vec::with_capacity(128);
        let mut lines_read = 0;
        let mut blanks = 0;
        let mut pending_partial = false;
        let mut read_error = None;

        {
            let _guard = runtime_handle.block_on(file_lock.lock());
            let skip_count = lines_in_memory.load(Ordering::SeqCst);
            let kept = kept_header.load(Ordering::SeqCst);

            let file = match read_options(&path).open(&path) {
                Ok(f) => f,
                Err(e) => {
                    drop(_guard);
                    if read_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &gave_up) {
                        continue;
                    }
                    return;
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

            while skipped < kept + skip_count {
                buf.clear();
                match read_record_sync(&mut reader, &delimiter, &format, &csv, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => skipped += 1,
                    Err(e) => {
                        read_error = Some(e);
                        break;
                    }
                }
            }

            if read_error.is_none() {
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
                        Err(e) => {
                            read_error = Some(e);
                            break;
                        }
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
            idle.data_flowed();
            read_errors.reset();
        } else if pending_partial {
            // Not the end of the file yet: no EOF marker while a record is held back.
            std::thread::sleep(PARTIAL_RECORD_HOLD / 4);
        } else if let Some(e) = read_error {
            // Not the end of the file either.
            if !read_errors.retry(&path, &e, &msg_tx, &drain_on_empty, &gave_up) {
                break;
            }
        } else {
            read_errors.reset();
            if !idle.wait(&msg_tx, true, || msg_tx.send_blocking(Vec::new()).is_ok()) {
                break;
            }
        }
    }
}
