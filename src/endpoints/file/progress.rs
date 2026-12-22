//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! How far a route has delivered a file: everything up to one position, and the ranges that
//! other workers delivered behind a batch that failed. Whatever is in doubt is read again.

use crate::traits::MessageDisposition;
use std::collections::BTreeMap;
use std::io::{Seek, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// A position between two records: its byte offset and the index of the record after it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Mark {
    pub(super) byte: u64,
    pub(super) record: u64,
}

/// A part of the file that begins and ends between records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub(super) start: Mark,
    pub(super) end: Mark,
}

/// Where the messages of one batch are in the file.
pub(super) enum Served {
    Read {
        /// Which file it was read from, see [`Tracker::restart`].
        epoch: u64,
        /// The last known end before the batch. It lies further back than the first message
        /// when the messages between have no known end.
        open: Mark,
        first_record: u64,
        /// The byte after each message; 0 where unknown.
        ends: Vec<u64>,
        /// The records in each message; empty when every message is one.
        rows: Vec<u64>,
    },
    /// Nacked messages served again, with their place where it is known.
    Again {
        epoch: u64,
        spans: Vec<Option<Span>>,
    },
}

impl Served {
    pub(super) fn epoch(&self) -> u64 {
        match self {
            Served::Read { epoch, .. } | Served::Again { epoch, .. } => *epoch,
        }
    }

    /// The last known end, which the next batch starts from.
    pub(super) fn last_end(&self) -> Option<Mark> {
        let Served::Read {
            first_record,
            ends,
            rows,
            ..
        } = self
        else {
            return None;
        };
        let last = ends.iter().rposition(|end| *end > 0)?;
        let records = match rows.is_empty() {
            true => last as u64 + 1,
            false => rows[..=last].iter().sum(),
        };
        Some(Mark {
            byte: ends[last],
            record: first_record + records,
        })
    }

    /// The place of each message that is known to fill the range between two ends by itself.
    pub(super) fn spans(&self) -> Vec<Option<Span>> {
        let (mut spans, mut alone) = match self {
            Served::Again { spans, .. } => return spans.clone(),
            Served::Read {
                open,
                first_record,
                ends,
                ..
            } => (Vec::with_capacity(ends.len()), open.record == *first_record),
        };
        self.each_message(|_, start, end| {
            spans.push(end.filter(|_| alone).map(|end| Span { start, end }));
            alone = end.is_some();
        });
        spans
    }

    /// Calls `visit` with each read message's index, the last known end before it and its own.
    fn each_message(&self, mut visit: impl FnMut(usize, Mark, Option<Mark>)) {
        let Served::Read {
            open,
            first_record,
            ends,
            rows,
            ..
        } = self
        else {
            return;
        };
        let (mut start, mut record) = (*open, *first_record);
        for (i, &byte) in ends.iter().enumerate() {
            record += rows.get(i).copied().unwrap_or(1);
            let end = (byte > 0).then_some(Mark { byte, record });
            visit(i, start, end);
            start = end.unwrap_or(start);
        }
    }
}

/// What of the file was delivered. Batches settle in the order they were read.
#[derive(Debug, Default)]
pub(super) struct Progress {
    epoch: u64,
    /// Everything before it was delivered.
    low: Mark,
    /// Delivered behind a gap, by first byte; neighbours are joined.
    ahead: BTreeMap<u64, Span>,
    /// Whether the messages after the last known end were all delivered so far.
    open_acked: bool,
    /// The file these positions are in; `None` while there is none.
    identity: Option<String>,
}

impl Progress {
    pub(super) fn new(low: Mark, ahead: &[Span]) -> Self {
        let ahead = ahead.iter().map(|span| (span.start.byte, *span)).collect();
        Progress {
            epoch: 0,
            low,
            ahead,
            open_acked: true,
            identity: None,
        }
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The file was replaced or truncated: batches read before say nothing about this one.
    fn restart(&mut self, low: Mark, identity: Option<String>) {
        *self = Progress {
            epoch: self.epoch + 1,
            identity,
            ..Progress::new(low, &[])
        };
    }

    /// Takes over what a batch delivered; `false` when that changed nothing.
    pub(super) fn settle(&mut self, served: &Served, dispositions: &[MessageDisposition]) -> bool {
        if served.epoch() != self.epoch {
            return false;
        }
        let acked = |i: usize| {
            (dispositions.get(i)).is_some_and(|d| !matches!(d, MessageDisposition::Nack))
        };
        let before = (self.low, self.ahead.len());
        match served {
            Served::Again { spans, .. } => {
                for (i, span) in spans.iter().enumerate() {
                    if let Some(span) = span.filter(|_| acked(i)) {
                        self.add(span);
                    }
                }
                // Joining two ranges can leave their number unchanged.
                return true;
            }
            Served::Read {
                open,
                first_record,
                ends,
                ..
            } => {
                let carried = open.record != *first_record;
                let mut whole = !carried || self.open_acked;
                if whole && (0..ends.len()).all(acked) {
                    if let Some(end) = served.last_end() {
                        self.add(Span { start: *open, end });
                    }
                } else {
                    served.each_message(|i, start, end| {
                        whole &= acked(i);
                        if let Some(end) = end {
                            if whole {
                                self.add(Span { start, end });
                            }
                            whole = true;
                        }
                    });
                }
                self.open_acked = whole;
            }
        }
        before != (self.low, self.ahead.len()) || !self.ahead.is_empty()
    }

    fn add(&mut self, mut span: Span) {
        if span.end.byte <= span.start.byte {
            return;
        }
        if span.start.byte > self.low.byte {
            let before = self.ahead.range(..=span.start.byte).next_back();
            if let Some((_, before)) = before.filter(|(_, b)| b.end.byte == span.start.byte) {
                span.start = before.start;
            }
            if let Some(after) = self.ahead.remove(&span.end.byte) {
                span.end = after.end;
            }
            self.ahead.insert(span.start.byte, span);
            return;
        }
        if span.end.byte > self.low.byte {
            self.low = span.end;
        }
        while let Some(next) = self.ahead.first_entry() {
            if next.get().start.byte > self.low.byte {
                break;
            }
            let next = next.remove();
            if next.end.byte > self.low.byte {
                self.low = next.end;
            }
        }
    }

    /// `low identity` and, behind a gap, the ranges past it.
    fn encode(&self) -> String {
        let identity = self.identity.as_deref().unwrap_or("-");
        let mut saved = format!("{} {} {identity}", self.low.byte, self.low.record);
        for Span { start, end } in self.ahead.values() {
            let range = (start.byte, start.record, end.byte, end.record);
            saved.push_str(&format!(" {}:{}:{}:{}", range.0, range.1, range.2, range.3));
        }
        saved
    }

    fn decode(saved: &str, identity: &str) -> Option<(Mark, Vec<Span>)> {
        let mut parts = saved.split(' ');
        let byte = parts.next()?.parse().ok()?;
        let record = parts.next()?.parse().ok()?;
        if parts.next()? != identity {
            return None;
        }
        let range = |part: &str| {
            let numbers: Vec<u64> = part.split(':').map_while(|n| n.parse().ok()).collect();
            let [byte, record, end, end_record] = numbers[..] else {
                return None;
            };
            let (start, end) = (
                Mark { byte, record },
                Mark {
                    byte: end,
                    record: end_record,
                },
            );
            Some(Span { start, end })
        };
        Some((Mark { byte, record }, parts.filter_map(range).collect()))
    }
}

/// The file an encoded [`Progress`] is about, if there was one.
fn saved_identity(saved: &str) -> Option<String> {
    let identity = saved.split(' ').nth(2)?;
    (identity != "-").then(|| identity.to_string())
}

/// Where a reconnect in the same route run finds what was delivered.
pub(super) struct RunKey {
    positions: crate::route::RunPositions,
    key: String,
    /// The file at the path, so one replaced under the same path starts over. `None` while
    /// there is no file.
    identity: Option<String>,
}

impl RunKey {
    /// Inside a route run, unless the file's identity can't be read.
    pub(super) fn new(path: &str, group_id: Option<&str>) -> Option<Self> {
        let positions = crate::route::RUN_POSITIONS.try_with(Arc::clone).ok()?;
        let key = match group_id {
            Some(group) => format!("file\n{path}\n{group}"),
            None => format!("file\n{path}"),
        };
        let mut identity = super::records::run_identity(path);
        if identity.is_none() && std::path::Path::new(path).exists() {
            return None;
        }
        if identity.is_none() {
            // No file right now: the reader compares the one that comes with the last one.
            let saved = positions.lock().unwrap_or_else(|e| e.into_inner());
            identity = saved.get(&key).and_then(|saved| saved_identity(saved));
        }
        Some(RunKey {
            positions,
            key,
            identity,
        })
    }

    /// Whether this run last read another file at this path than the one there now.
    pub(super) fn replaced(&self) -> bool {
        let positions = self.positions.lock().unwrap_or_else(|e| e.into_inner());
        let before = positions.get(&self.key).and_then(|s| saved_identity(s));
        before.is_some() && before != self.identity
    }

    pub(super) fn saved(&self) -> Option<(Mark, Vec<Span>)> {
        let positions = self.positions.lock().unwrap_or_else(|e| e.into_inner());
        Progress::decode(positions.get(&self.key)?, self.identity.as_deref()?)
    }

    /// Whether this run read the path before, be it another file then.
    pub(super) fn opened_before(&self) -> bool {
        let positions = self.positions.lock().unwrap_or_else(|e| e.into_inner());
        positions.contains_key(&self.key)
    }

    fn save(&self, progress: &Progress) {
        let mut positions = self.positions.lock().unwrap_or_else(|e| e.into_inner());
        positions.insert(self.key.clone(), progress.encode());
    }
}

/// The progress of one consumer and where it is kept.
pub(super) struct Tracker {
    progress: Mutex<Progress>,
    run: Option<RunKey>,
    offset_file: Option<Arc<OffsetFile>>,
}

impl Tracker {
    /// Saves the start as well: a batch that fails before any commit is read again from there.
    pub(super) fn new(
        mut progress: Progress,
        mut run: Option<RunKey>,
        offset_file: Option<OffsetFile>,
    ) -> Arc<Self> {
        if let Some(run) = &mut run {
            progress.identity = run.identity.take();
            run.save(&progress);
        }
        Arc::new(Tracker {
            progress: Mutex::new(progress),
            run,
            offset_file: offset_file.map(Arc::new),
        })
    }

    pub(super) fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The file the positions are in, as far as known.
    pub(super) fn identity(&self) -> Option<String> {
        self.progress().identity.clone()
    }

    /// The reader opened the file. Counts only if there was none when the consumer was built.
    pub(super) fn opened(&self, identity: Option<String>) {
        let mut progress = self.progress();
        if progress.identity.is_none() {
            progress.identity = identity;
            if let Some(run) = &self.run {
                run.save(&progress);
            }
        }
    }

    /// The file was replaced or truncated: goes on at `low` in the one called `identity`.
    pub(super) fn restart(&self, low: Mark, identity: Option<String>) {
        let mut progress = self.progress();
        progress.restart(low, identity);
        if let Some(run) = &self.run {
            run.save(&progress);
        }
    }

    /// Settles a batch and saves the progress. An offset that could not be written stays due:
    /// the next commit or [`sync`](Self::sync) writes it.
    pub(super) async fn commit(
        &self,
        served: &Served,
        dispositions: &[MessageDisposition],
    ) -> std::io::Result<()> {
        {
            let mut progress = self.progress();
            if progress.settle(served, dispositions)
                && let Some(run) = &self.run
            {
                run.save(&progress);
            }
        }
        self.write_offset().await
    }

    /// Writes the offset unless the offset file holds it already. Reports a failed background
    /// sync in either case.
    async fn write_offset(&self) -> std::io::Result<()> {
        let Some(file) = &self.offset_file else {
            return Ok(());
        };
        let offset = self.progress().low.byte;
        match file.holds(offset) {
            true => file.take_failure(),
            false => file.write(offset).await,
        }
    }

    /// Writes an offset that is still due and waits until the offset file is on disk.
    pub(super) async fn sync(&self) -> std::io::Result<()> {
        let Some(file) = &self.offset_file else {
            return Ok(());
        };
        self.write_offset().await?;
        file.sync().await
    }

    pub(super) fn has_offset_file(&self) -> bool {
        self.offset_file.is_some()
    }
}

const IDLE: u8 = 0;
const SYNCING: u8 = 1;
const DIRTY: u8 = 2;

/// The offset a consumer group resumes from. Each commit writes it, which survives a killed
/// process; one sync at a time follows in the background and covers the writes before it.
pub(super) struct OffsetFile {
    writer: Mutex<std::fs::File>,
    /// The offset last written in full; `None` when the file needs the next one in any case.
    written: Mutex<Option<u64>>,
    synced: std::fs::File,
    state: AtomicU8,
    /// A failed background sync, reported by the next commit.
    failed: Mutex<Option<std::io::Error>>,
}

impl OffsetFile {
    /// `written` is the offset that needs no write, see [`holds`](Self::holds).
    pub(super) fn open(path: &str, written: Option<u64>) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(OffsetFile {
            synced: file.try_clone()?,
            writer: Mutex::new(file),
            written: Mutex::new(written),
            state: AtomicU8::new(IDLE),
            failed: Mutex::new(None),
        })
    }

    fn holds(&self, offset: u64) -> bool {
        *self.written.lock().unwrap_or_else(|e| e.into_inner()) == Some(offset)
    }

    fn take_failure(&self) -> std::io::Result<()> {
        let failed = self.failed.lock().unwrap_or_else(|e| e.into_inner()).take();
        failed.map_or(Ok(()), Err)
    }

    async fn write(self: &Arc<Self>, offset: u64) -> std::io::Result<()> {
        self.take_failure()?;
        let file = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            // Fixed width, written in place: the file is never empty, which would read as 0.
            let mut writer = file.writer.lock().unwrap_or_else(|e| e.into_inner());
            writer.rewind()?;
            let mut written = file.written.lock().unwrap_or_else(|e| e.into_inner());
            *written = None;
            writer.write_all(format!("{offset:020}").as_bytes())?;
            *written = Some(offset);
            Ok::<_, std::io::Error>(())
        })
        .await??;
        if self.state.swap(DIRTY, Ordering::AcqRel) == IDLE {
            let file = Arc::clone(self);
            tokio::task::spawn_blocking(move || file.sync_until_clean());
        }
        Ok(())
    }

    fn sync_until_clean(&self) {
        loop {
            self.state.store(SYNCING, Ordering::Release);
            if let Err(e) = self.synced.sync_data() {
                *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
            let clean =
                (self.state).compare_exchange(SYNCING, IDLE, Ordering::AcqRel, Ordering::Acquire);
            if clean.is_ok() {
                return;
            }
        }
    }

    async fn sync(self: &Arc<Self>) -> std::io::Result<()> {
        let file = Arc::clone(self);
        tokio::task::spawn_blocking(move || file.synced.sync_data()).await??;
        self.take_failure()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MessageDisposition::{Ack, Nack};

    /// A batch of one-record messages that end at `ends`, read after `open`.
    fn read(open: (u64, u64), first_record: u64, ends: &[u64]) -> Served {
        Served::Read {
            epoch: 0,
            open: Mark {
                byte: open.0,
                record: open.1,
            },
            first_record,
            ends: ends.to_vec(),
            rows: Vec::new(),
        }
    }

    fn ahead(progress: &Progress) -> Vec<(u64, u64)> {
        let spans = progress.ahead.values();
        spans.map(|s| (s.start.byte, s.end.byte)).collect()
    }

    #[test]
    fn a_gap_holds_the_low_mark_until_it_is_filled() {
        let mut progress = Progress::new(Mark::default(), &[]);
        let failed = read((10, 1), 1, &[20, 30]);
        progress.settle(&read((0, 0), 0, &[10]), &[Ack]);
        progress.settle(&failed, &[Ack, Nack]);
        progress.settle(&read((30, 3), 3, &[40]), &[Ack]);
        progress.settle(&read((40, 4), 4, &[50, 60]), &[Nack, Ack]);
        assert_eq!((progress.low.byte, progress.low.record), (20, 2));
        assert_eq!(ahead(&progress), [(30, 40), (50, 60)]);

        progress.identity = Some("1:2".to_string());
        let saved = Progress::decode(&progress.encode(), "1:2").unwrap();
        assert_eq!(saved.0, progress.low);
        assert_eq!(
            saved.1,
            progress.ahead.values().copied().collect::<Vec<_>>()
        );
        assert!(Progress::decode(&progress.encode(), "1:3").is_none());

        let spans = vec![failed.spans()[1]];
        progress.settle(&Served::Again { epoch: 0, spans }, &[Ack]);
        assert_eq!((progress.low.byte, progress.low.record), (40, 4));
        assert_eq!(ahead(&progress), [(50, 60)]);
    }

    /// A dropped record leaves only the last of its chunk with a known end: the messages
    /// before it count as one range, also when they are spread over batches.
    #[test]
    fn messages_without_a_known_end_settle_together() {
        let batches = [read((0, 0), 0, &[0, 0]), read((0, 0), 2, &[0, 50])];
        for (first, low) in [([Ack, Ack], 50), ([Nack, Ack], 0)] {
            let mut progress = Progress::new(Mark::default(), &[]);
            progress.settle(&batches[0], &first);
            progress.settle(&batches[1], &[Ack, Ack]);
            assert_eq!(progress.low.byte, low);
            // The next batch starts at a known end again.
            progress.settle(&read((50, 4), 4, &[60]), &[Ack]);
            assert_eq!(ahead(&progress).len(), usize::from(low == 0));
        }
        assert_eq!(batches[1].spans(), [None, None]);
    }

    #[test]
    fn a_commit_for_the_replaced_file_is_ignored() {
        let mut progress = Progress::new(Mark::default(), &[]);
        progress.restart(Mark::default(), None);
        assert!(!progress.settle(&read((0, 0), 0, &[10]), &[Ack]));
        assert_eq!(progress.low.byte, 0);
    }

    /// The offset file holds the committed offset as soon as the commit returns.
    #[tokio::test]
    async fn the_offset_is_written_before_the_commit_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("offset");
        let file = OffsetFile::open(path.to_str().unwrap(), None).unwrap();
        let tracker = Tracker::new(Progress::new(Mark::default(), &[]), None, Some(file));
        for i in 0..50 {
            let batch = read((i * 10, i), i, &[(i + 1) * 10]);
            tracker.commit(&batch, &[Ack]).await.unwrap();
            let stored = std::fs::read_to_string(&path).unwrap();
            assert_eq!(stored.parse::<u64>().unwrap(), (i + 1) * 10);
        }
        tracker.sync().await.unwrap();
    }

    /// A commit that leaves the offset where it is still reports a failed background sync.
    #[tokio::test]
    async fn a_failed_sync_is_reported_by_a_commit_without_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("offset");
        let file = OffsetFile::open(path.to_str().unwrap(), Some(0)).unwrap();
        *file.failed.lock().unwrap() = Some(std::io::Error::other("sync failed"));
        let tracker = Tracker::new(Progress::new(Mark::default(), &[]), None, Some(file));
        let batch = read((0, 0), 0, &[10]);
        assert!(tracker.commit(&batch, &[Nack]).await.is_err());
        tracker.commit(&batch, &[Nack]).await.unwrap();
    }

    /// A failed write leaves the offset due: a later commit, or the disconnect, writes it.
    #[tokio::test]
    async fn an_offset_that_was_not_written_is_written_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("offset");
        for later_commit in [true, false] {
            let mut file = OffsetFile::open(path.to_str().unwrap(), None).unwrap();
            let writable = std::mem::replace(
                file.writer.get_mut().unwrap(),
                std::fs::File::open(&path).unwrap(),
            );
            let tracker = Tracker::new(Progress::new(Mark::default(), &[]), None, Some(file));
            let first = tracker.commit(&read((0, 0), 0, &[10]), &[Ack]).await;
            assert!(first.is_err(), "the file is read-only");
            let file = tracker.offset_file.as_ref().unwrap();
            *file.writer.lock().unwrap() = writable;

            if later_commit {
                let failed = read((10, 1), 1, &[20]);
                tracker.commit(&failed, &[Nack]).await.unwrap();
            } else {
                tracker.sync().await.unwrap();
            }
            let stored = std::fs::read_to_string(&path).unwrap();
            assert_eq!(stored.parse::<u64>().unwrap(), 10);
            std::fs::write(&path, "").unwrap();
        }
    }
}
