//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! The read position of a cursor-column source and the batches handed out from it.

use crate::traits::MessageDisposition;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// How two cursor values compare, where the source can tell: `None` for text, whose order is
/// the database's collation. Without an order, settled batches are only matched exactly.
pub(crate) trait CursorOrder {
    fn before(&self, other: &Self) -> Option<bool>;
}

/// At most this many settled batches are kept ahead. One past the limit is forgotten: the
/// checkpoint then stops in front of it until a reconnect reads it again.
const AHEAD_LIMIT: usize = 1024;

/// Where the next page starts. A nack rewinds `last` and starts a new `epoch`; the batches
/// handed out after the nacked one are read again, so their own nacks rewind nothing.
pub(crate) struct CursorPosition<C> {
    pub last: Option<C>,
    pub epoch: u64,
    /// Everything up to here is settled: what a checkpoint may save.
    pub committed: Option<C>,
    /// Settled batches behind an unsettled one, as (cursor before, last cursor). A reader that
    /// gets back into one skips the rest of it instead of delivering it twice.
    pub ahead: Vec<(C, C)>,
    /// Batches handed out and not settled, by [`CursorPosition::hand_out`] number.
    open: BTreeSet<u64>,
    /// Open batches handed out after one that rewound: they lie past `last`.
    stale: BTreeSet<u64>,
    handed_out: u64,
}

/// Whether `x` is the start of the settled batch `(from, to]` or inside it.
fn within<C: PartialEq + CursorOrder>(from: &C, to: &C, x: &C) -> bool {
    x == from || (from.before(x) == Some(true) && x.before(to) == Some(true))
}

impl<C> CursorPosition<C> {
    /// Takes the batch out of the open ones; whether it was read before every rewind since.
    fn close(&mut self, batch: u64) -> bool {
        self.open.remove(&batch);
        !self.stale.remove(&batch)
    }

    fn rewind(&mut self, batch: u64, to: Option<C>) {
        self.last = to;
        self.epoch += 1;
        let later: Vec<u64> = self.open.range(batch + 1..).copied().collect();
        self.stale.extend(later);
    }
}

impl<C: Clone + PartialEq + CursorOrder> CursorPosition<C> {
    pub fn new(last: Option<C>, ahead: Vec<(C, C)>) -> Self {
        Self {
            committed: last.clone(),
            last,
            epoch: 0,
            ahead,
            open: BTreeSet::new(),
            stale: BTreeSet::new(),
            handed_out: 0,
        }
    }

    /// Numbers a batch handed out from `last`; call it under the lock that moves `last` on.
    pub fn hand_out(&mut self) -> u64 {
        self.handed_out += 1;
        self.open.insert(self.handed_out);
        self.handed_out
    }

    /// How many of `rows`, read from `last` on, a page hands out: it ends in front of a batch
    /// settled behind an open one, which the next poll skips. Never inside a run of equal values.
    pub fn rows_before_settled<T>(&self, rows: &[T], cursor: impl Fn(&T) -> &C) -> Option<usize> {
        if self.ahead.is_empty() {
            return None;
        }
        let settled_next = |row: &C| self.ahead.iter().any(|(from, to)| within(from, to, row));
        (1..rows.len()).find(|&i| {
            let (row, prev) = (cursor(&rows[i]), cursor(&rows[i - 1]));
            row != prev && settled_next(prev)
        })
    }

    /// Records the rows after `from` up to `to` as settled; whether `committed` moved.
    fn settled(&mut self, from: Option<C>, to: C) -> bool {
        let mut moved = false;
        match from {
            None if self.committed.is_none() => {
                self.committed = Some(to);
                moved = true;
            }
            None => {}
            // The newest is dropped, unless it is the one the mark takes next: the oldest are
            // the next ones after it.
            Some(from)
                if self.ahead.len() >= AHEAD_LIMIT
                    && !(self.committed.as_ref()).is_some_and(|c| within(&from, &to, c)) => {}
            Some(from) => self.ahead.push((from, to)),
        }
        let Some(mut committed) = self.committed.take() else {
            return moved;
        };
        while let Some(i) = (self.ahead.iter()).position(|(from, to)| within(from, to, &committed))
        {
            committed = self.ahead.swap_remove(i).1;
            moved = true;
        }
        // Batches the mark has passed are of no use any more.
        self.ahead
            .retain(|(_, to)| to != &committed && to.before(&committed) != Some(true));
        self.committed = Some(committed);
        moved
    }

    /// Moves `last` past the settled batch it is in, or up to `committed`; whether it moved.
    pub fn skip_settled(&mut self) -> bool {
        let mut moved = false;
        if let (Some(last), Some(committed)) = (&self.last, &self.committed) {
            if last.before(committed) == Some(true) {
                self.last = Some(committed.clone());
                moved = true;
            }
        }
        while let Some(last) = &self.last {
            let Some((_, to)) = (self.ahead.iter()).find(|(from, to)| within(from, to, last))
            else {
                break;
            };
            self.last = Some(to.clone());
            moved = true;
        }
        moved
    }
}

/// A batch handed out and not settled yet. Dropped without a commit, its rows are read again.
pub(crate) struct Unsettled<C> {
    pub position: Arc<Mutex<CursorPosition<C>>>,
    /// The cursor before this batch.
    pub resume_from: Option<C>,
    /// Its [`CursorPosition::hand_out`] number.
    pub batch: u64,
    pub settled: bool,
}

impl<C: Clone + PartialEq + CursorOrder> Unsettled<C> {
    /// Settles the batch whose rows end at `cursors` and returns the cursor up to which every
    /// batch is settled, also when commits come out of order. Rows after the leading acked ones
    /// are read again on the next poll. `None` when nothing is settled, or when the batch was
    /// read before an earlier nack and moved nothing: its acked rows still count as settled,
    /// only nothing rewinds.
    pub fn settle(&mut self, cursors: &[C], dispositions: &[MessageDisposition]) -> Option<C> {
        self.settled = true;
        let acked = dispositions
            .iter()
            .take(cursors.len())
            .take_while(|d| matches!(d, MessageDisposition::Ack | MessageDisposition::Reply(_)))
            .count();
        let mut position = self.position.lock().unwrap();
        let current = position.close(self.batch);
        if current && acked < cursors.len() {
            let to = match acked {
                0 => self.resume_from.clone(),
                n => Some(cursors[n - 1].clone()),
            };
            position.rewind(self.batch, to);
        }
        let moved =
            acked > 0 && position.settled(self.resume_from.take(), cursors[acked - 1].clone());
        if !moved {
            crate::traits::commit_moved_nothing();
        }
        position.committed.clone().filter(|_| current || moved)
    }
}

impl<C> Drop for Unsettled<C> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut position = self.position.lock().unwrap();
        if position.close(self.batch) {
            position.rewind(self.batch, self.resume_from.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MessageDisposition::{Ack, Nack};

    impl CursorOrder for u32 {
        fn before(&self, other: &Self) -> Option<bool> {
            Some(self < other)
        }
    }

    fn batch(position: &Arc<Mutex<CursorPosition<u32>>>, from: Option<u32>) -> Unsettled<u32> {
        let batch = position.lock().unwrap().hand_out();
        Unsettled {
            position: Arc::clone(position),
            resume_from: from,
            batch,
            settled: false,
        }
    }

    #[test]
    fn an_earlier_batch_nacked_after_a_later_one_is_read_again() {
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let (mut first, mut second) = (batch(&position, None), batch(&position, Some(2)));
        let mut third = batch(&position, Some(4));
        second.settle(&[3, 4], &[Nack, Nack]);
        assert_eq!(position.lock().unwrap().last, Some(2));
        first.settle(&[1, 2], &[Ack, Nack]);
        assert_eq!(position.lock().unwrap().last, Some(1));
        // Read past the first rewind: its nack must not move `last` forward again.
        third.settle(&[5, 6], &[Nack, Nack]);
        assert_eq!(position.lock().unwrap().last, Some(1));
        drop(batch(&position, Some(1)));
        assert_eq!(position.lock().unwrap().last, Some(1));
    }

    #[test]
    fn a_page_ends_in_front_of_a_settled_batch() {
        let mut position = CursorPosition::new(Some(2), vec![(4, 6)]);
        assert_eq!(
            position.rows_before_settled(&[3, 4, 5, 6, 7], |c| c),
            Some(2)
        );
        assert_eq!(position.rows_before_settled(&[3, 4, 4, 5], |c| c), Some(3));
        assert_eq!(position.rows_before_settled(&[7, 8], |c| c), None);
        position.ahead.clear();
        assert_eq!(position.rows_before_settled(&[3, 4, 5], |c| c), None);
    }

    #[test]
    fn commits_out_of_order_settle_up_to_the_first_open_batch() {
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let (mut first, mut second, mut third) = (
            batch(&position, None),
            batch(&position, Some(2)),
            batch(&position, Some(4)),
        );
        assert_eq!(third.settle(&[5, 6], &[Ack, Ack]), None);
        assert_eq!(first.settle(&[1, 2], &[Ack, Ack]), Some(2));
        assert_eq!(second.settle(&[3, 4], &[Ack, Ack]), Some(6));
        assert!(position.lock().unwrap().ahead.is_empty());
    }

    #[test]
    fn a_reader_back_at_a_settled_batch_skips_it() {
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let (mut first, mut second) = (batch(&position, None), batch(&position, Some(2)));
        assert_eq!(second.settle(&[3, 4], &[Ack, Ack]), None);
        assert_eq!(first.settle(&[1, 2], &[Ack, Nack]), Some(1));
        let mut position = position.lock().unwrap();
        assert_eq!(position.last, Some(1));
        assert!(!position.skip_settled());
        position.last = Some(2);
        assert!(position.skip_settled());
        assert_eq!(position.last, Some(4));
    }

    #[test]
    fn a_batch_read_before_a_nack_still_moves_the_mark_it_closes() {
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let (mut first, mut second) = (batch(&position, None), batch(&position, Some(2)));
        let mut third = batch(&position, Some(4));
        assert_eq!(first.settle(&[1, 2], &[Ack, Ack]), Some(2));
        assert_eq!(third.settle(&[5, 6], &[Nack, Nack]), Some(2));
        assert_eq!(second.settle(&[3, 4], &[Ack, Ack]), Some(4));
    }

    #[test]
    fn a_reader_behind_the_mark_moves_up_to_it() {
        let mut position = CursorPosition::new(Some(8), Vec::new());
        position.last = Some(3);
        assert!(position.skip_settled());
        assert_eq!(position.last, Some(8));
        assert!(!position.skip_settled());
    }

    #[test]
    fn a_full_ahead_list_keeps_the_oldest_batches() {
        let mut position = CursorPosition::new(Some(0), Vec::new());
        let limit = AHEAD_LIMIT as u32;
        for i in 1..=limit + 1 {
            assert!(!position.settled(Some(i), i + 1));
        }
        assert_eq!(position.ahead.len(), AHEAD_LIMIT);
        assert_eq!(position.ahead[0], (1, 2));
        // The batch that closes the gap still gets in; the newest was forgotten.
        assert!(position.settled(Some(0), 1));
        assert_eq!(position.committed, Some(limit + 1));
        assert!(position.ahead.is_empty());
    }

    /// Text: compared only for equality, as the database's collation decides the order.
    #[derive(Clone, Debug, PartialEq)]
    struct Text(&'static str);

    impl CursorOrder for Text {
        fn before(&self, _: &Self) -> Option<bool> {
            None
        }
    }

    #[test]
    fn a_nacked_text_batch_between_settled_ones_is_read_again_and_the_rest_skipped() {
        let (a, b, c, d, e, f) = (
            Text("a"),
            Text("b"),
            Text("c"),
            Text("d"),
            Text("e"),
            Text("f"),
        );
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let unsettled = |from: Option<Text>| Unsettled {
            position: Arc::clone(&position),
            resume_from: from,
            batch: position.lock().unwrap().hand_out(),
            settled: false,
        };
        let (mut first, mut second, mut third) = (
            unsettled(None),
            unsettled(Some(b.clone())),
            unsettled(Some(d.clone())),
        );
        assert_eq!(third.settle(&[e.clone(), f.clone()], &[Ack, Ack]), None);
        assert_eq!(first.settle(&[a, b.clone()], &[Ack, Ack]), Some(b.clone()));
        assert_eq!(
            second.settle(&[c, d.clone()], &[Nack, Nack]),
            Some(b.clone())
        );
        let mut position = position.lock().unwrap();
        assert_eq!(position.committed, Some(b.clone()));
        assert_eq!(position.last, Some(b));
        assert!(!position.skip_settled());
        position.last = Some(d);
        assert!(position.skip_settled());
        assert_eq!(position.last, Some(f));
    }

    #[tokio::test]
    async fn a_commit_that_moves_nothing_is_no_progress() {
        use crate::traits::{BatchCommitFunc, commit_and_see_progress};
        let position = Arc::new(Mutex::new(CursorPosition::new(None, Vec::new())));
        let commit = |mut batch: Unsettled<u32>, cursors: Vec<u32>| -> BatchCommitFunc {
            Box::new(move |dispositions| {
                Box::pin(async move {
                    batch.settle(&cursors, &dispositions);
                    Ok(())
                })
            })
        };
        let (first, second) = (batch(&position, None), batch(&position, Some(2)));
        let behind_a_gap = commit(second, vec![3, 4]);
        let (result, moved) = commit_and_see_progress(behind_a_gap, vec![Ack, Ack]).await;
        assert!(result.is_ok() && !moved);
        let closing = commit(first, vec![1, 2]);
        let (result, moved) = commit_and_see_progress(closing, vec![Ack, Ack]).await;
        assert!(result.is_ok() && moved);
        assert_eq!(position.lock().unwrap().committed, Some(4));
    }

    #[test]
    fn a_reconnect_with_other_batch_edges_still_skips_and_settles_what_was_delivered() {
        let delivered = vec![(10, 20)];
        let position = Arc::new(Mutex::new(CursorPosition::new(Some(5), delivered)));
        let mut again = batch(&position, Some(5));
        assert_eq!(again.settle(&[8, 12], &[Ack, Ack]), Some(20));
        assert!(position.lock().unwrap().ahead.is_empty());

        let mut position = CursorPosition::new(Some(5), vec![(10, 20)]);
        position.last = Some(12);
        assert!(position.skip_settled());
        assert_eq!(position.last, Some(20));
    }
}
