//! A source whose unfinished read is kept for the next call instead of being dropped.

use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::support::stream_batch::NEXT_MESSAGE_WAIT;
use crate::traits::{
    BatchCommitFunc, BoxFuture, ConsumerError, EndpointStatus, MessageConsumer, MessageDisposition,
    ReceivedBatch,
};

type ReadResult = Result<ReceivedBatch, ConsumerError>;

/// How long [`HeldRead::read`] waits for the source.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Wait {
    ForData,
    Briefly,
    /// Takes only what is ready. Only for a source whose reads may be dropped.
    NotAtAll,
}

/// Runs as a task, so a read that goes on between two calls cannot block a commit, for
/// example by keeping the only database connection.
struct Pending {
    requested: usize,
    task: JoinHandle<ReadResult>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) struct HeldRead {
    source: Arc<Mutex<Box<dyn MessageConsumer>>>,
    commit_requires_order: bool,
    cancel_safe: bool,
    /// Like `leftover`, never contended.
    pending: StdMutex<Option<Pending>>,
    /// What a kept read returned beyond the size the next call asked for. The lock is never
    /// contended; it makes the commit function `Sync`.
    leftover: StdMutex<Option<ReceivedBatch>>,
}

impl HeldRead {
    pub(super) fn new(source: Box<dyn MessageConsumer>) -> Self {
        Self {
            commit_requires_order: source.commit_requires_order(),
            cancel_safe: source.receive_is_cancel_safe(),
            source: Arc::new(Mutex::new(source)),
            pending: StdMutex::new(None),
            leftover: StdMutex::new(None),
        }
    }

    pub(super) fn commit_requires_order(&self) -> bool {
        self.commit_requires_order
    }

    fn pending(&mut self) -> &mut Option<Pending> {
        let pending = self.pending.get_mut();
        pending.unwrap_or_else(PoisonError::into_inner)
    }

    /// The wait for more messages while others are already there to hand out.
    pub(super) fn refill_wait(&self) -> Wait {
        if self.cancel_safe {
            Wait::NotAtAll
        } else {
            Wait::Briefly
        }
    }

    /// The source itself while nothing is kept from an earlier read: the usual case, which
    /// then costs no lock and no task.
    #[inline]
    pub(super) fn direct(&mut self) -> Option<&mut dyn MessageConsumer> {
        let leftover = self.leftover.get_mut();
        if leftover.unwrap_or_else(PoisonError::into_inner).is_some() || self.pending().is_some() {
            return None;
        }
        Some(Arc::get_mut(&mut self.source)?.get_mut().as_mut())
    }

    /// Reads up to `max_messages`, and tells whether the source had fewer than it was asked
    /// for. `None` when the wait is over; the read goes on and a later call returns it.
    pub(super) async fn read(
        &mut self,
        max_messages: usize,
        wait: Wait,
    ) -> Option<Result<(ReceivedBatch, bool), ConsumerError>> {
        let leftover = self.leftover.get_mut();
        if let Some(batch) = leftover.unwrap_or_else(PoisonError::into_inner).take() {
            return Some(Ok((self.up_to(batch, max_messages), false)));
        }
        loop {
            let from_earlier = self.pending().is_some();
            let (requested, result) = if from_earlier {
                self.await_pending(wait).await?
            } else {
                (max_messages, self.start(max_messages, wait).await?)
            };
            match result {
                // It was empty before the caller settled what it has got since: ask again.
                Ok(batch) if from_earlier && batch.messages.is_empty() => continue,
                Ok(batch) => {
                    let short = batch.messages.len() < requested;
                    // A source that returns more than it was asked for is passed on as it is.
                    let batch = if requested > max_messages {
                        self.up_to(batch, max_messages)
                    } else {
                        batch
                    };
                    return Some(Ok((batch, short)));
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }

    async fn start(&mut self, max_messages: usize, wait: Wait) -> Option<ReadResult> {
        if wait != Wait::Briefly {
            let mut source = self.source.lock().await;
            let read = source.receive_batch(max_messages);
            return match wait {
                Wait::NotAtAll => read.now_or_never(),
                _ => Some(read.await),
            };
        }
        let source = Arc::clone(&self.source);
        let mut source = match source.try_lock_owned() {
            Ok(source) => source,
            Err(_) => Arc::clone(&self.source).lock_owned().await,
        };
        let mut read: BoxFuture<'static, ReadResult> =
            Box::pin(async move { source.receive_batch(max_messages).await });
        if let Some(result) = (&mut read).now_or_never() {
            return Some(result);
        }
        *self.pending() = Some(Pending {
            requested: max_messages,
            task: tokio::spawn(read),
        });
        self.await_pending(wait).await.map(|(_, result)| result)
    }

    async fn await_pending(&mut self, wait: Wait) -> Option<(usize, ReadResult)> {
        let pending = self.pending().as_mut()?;
        let limit = match wait {
            Wait::ForData => None,
            Wait::Briefly => Some(NEXT_MESSAGE_WAIT),
            Wait::NotAtAll => Some(Duration::ZERO),
        };
        let joined = match limit {
            None => (&mut pending.task).await,
            Some(limit) => tokio::time::timeout(limit, &mut pending.task).await.ok()?,
        };
        let requested = pending.requested;
        *self.pending() = None;
        let result = joined.unwrap_or_else(|error| match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(ConsumerError::Connection(error.into())),
        });
        Some((requested, result))
    }

    /// Keeps what is beyond `max_messages` for the next read.
    fn up_to(&mut self, batch: ReceivedBatch, max_messages: usize) -> ReceivedBatch {
        if batch.messages.len() <= max_messages {
            return batch;
        }
        let (first, rest) = split(batch, max_messages);
        *self
            .leftover
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = Some(rest);
        first
    }

    /// Called before the first read, when the source is free.
    pub(super) fn configure(&mut self, set: impl FnOnce(&mut dyn MessageConsumer)) {
        if let Ok(mut source) = self.source.try_lock() {
            set(source.as_mut());
        }
    }

    /// Locks the source for a hook, which runs between reads: one still waiting is cancelled,
    /// as it would hold the lock until the source has data.
    pub(super) async fn stop_reading(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Box<dyn MessageConsumer>> {
        if let Some(mut pending) = take(&self.pending) {
            pending.task.abort();
            // Drops the batch of one that had already finished.
            let _ = (&mut pending.task).await;
        }
        self.source.lock().await
    }

    /// Nacks what a kept read returned beyond the size asked for. Without it, the messages
    /// handed out from the same batch would stay uncommitted too.
    pub(super) async fn nack_leftover(&self) -> anyhow::Result<()> {
        match take(&self.leftover) {
            Some(batch) => {
                (batch.commit)(vec![MessageDisposition::Nack; batch.messages.len()]).await
            }
            None => Ok(()),
        }
    }

    pub(super) async fn status(&self) -> EndpointStatus {
        match self.source.try_lock() {
            Ok(source) => source.status().await,
            // Waiting for messages.
            Err(_) => EndpointStatus {
                healthy: true,
                ..Default::default()
            },
        }
    }
}

fn take<T>(kept: &StdMutex<Option<T>>) -> Option<T> {
    kept.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Splits a batch in two. Its commit runs once both parts are settled.
fn split(mut batch: ReceivedBatch, at: usize) -> (ReceivedBatch, ReceivedBatch) {
    let rest = batch.messages.split_off(at);
    let shared = Arc::new(StdMutex::new(([None, None], Some(batch.commit))));
    let part = |index: usize| -> BatchCommitFunc {
        let shared = Arc::clone(&shared);
        Box::new(move |dispositions| {
            Box::pin(async move {
                let commit = {
                    let mut shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    let (parts, commit) = &mut *shared;
                    parts[index] = Some(dispositions);
                    match parts {
                        [Some(first), Some(rest)] => {
                            first.append(rest);
                            commit.take().map(|commit| commit(std::mem::take(first)))
                        }
                        _ => None,
                    }
                };
                match commit {
                    Some(commit) => commit.await,
                    None => Ok(()),
                }
            })
        })
    };
    let first = ReceivedBatch {
        messages: batch.messages,
        commit: part(0),
    };
    let rest = ReceivedBatch {
        messages: rest,
        commit: part(1),
    };
    (first, rest)
}
