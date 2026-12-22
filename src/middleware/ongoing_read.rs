//! A read of a source that outlives the call that started it, and what to do with its batch.

use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use futures::FutureExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::route::RUN_POSITIONS;
use crate::traits::{
    BatchCommitFunc, BoxFuture, ConsumerError, MessageConsumer, MessageDisposition, ReceivedBatch,
};

pub(super) type SharedSource = Arc<Mutex<Box<dyn MessageConsumer>>>;
pub(super) type ReadResult = Result<ReceivedBatch, ConsumerError>;

/// A read that goes on between two calls. One that does not end at once runs as a task, so it
/// cannot block a commit, for example by keeping the only database connection.
pub(super) enum OngoingRead {
    /// Not begun, so it holds nothing.
    New(BoxFuture<'static, ReadResult>),
    Task(JoinHandle<ReadResult>),
}

impl OngoingRead {
    pub(super) fn new(source: &SharedSource, max_messages: usize) -> Self {
        let source = Arc::clone(source);
        Self::New(Box::pin(async move {
            source.lock_owned().await.receive_batch(max_messages).await
        }))
    }

    /// Cancel safe; not called again after it returned.
    pub(super) async fn finish(&mut self) -> ReadResult {
        if let Self::New(read) = self {
            if let Some(result) = read.now_or_never() {
                return result;
            }
            let read = std::mem::replace(read, Box::pin(std::future::pending()));
            // A task has no task-locals, and a source reads its position after a reconnect here.
            let read = match RUN_POSITIONS.try_with(Arc::clone) {
                Ok(positions) => RUN_POSITIONS.scope(positions, read).boxed(),
                Err(_) => read,
            };
            *self = Self::Task(tokio::spawn(read.in_current_span()));
        }
        let Self::Task(task) = self else {
            unreachable!("a read that did not end at once is a task")
        };
        task.await
            .unwrap_or_else(|error| match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(error) => Err(ConsumerError::Connection(error.into())),
            })
    }

    /// Cancels the read and returns the batch of one that had already finished.
    pub(super) async fn stop(mut self) -> Option<ReceivedBatch> {
        let Self::Task(task) = &mut self else {
            return None;
        };
        task.abort();
        let batch = task.await.ok()?.ok()?;
        (!batch.messages.is_empty()).then_some(batch)
    }
}

impl Drop for OngoingRead {
    fn drop(&mut self) {
        if let Self::Task(task) = self {
            task.abort();
        }
    }
}

/// Hands back a batch that a stop leaves undelivered. An ordered source gets no nack: it reads
/// again from its last commit anyway, and a middleware below that dropped the first messages of
/// the batch acks those, which would move the source past what is still uncommitted before them.
pub(super) async fn nack_at_stop(
    ordered: bool,
    batch: Option<ReceivedBatch>,
) -> anyhow::Result<()> {
    match batch {
        Some(batch) if !ordered => {
            (batch.commit)(vec![MessageDisposition::Nack; batch.messages.len()]).await
        }
        _ => Ok(()),
    }
}

/// Splits a batch in two. Its commit runs once both parts are settled.
pub(super) fn split(mut batch: ReceivedBatch, at: usize) -> (ReceivedBatch, ReceivedBatch) {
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::CanonicalMessage;
    use async_trait::async_trait;
    use std::time::Duration;

    #[tokio::test]
    async fn a_read_that_became_a_task_still_sees_the_run_positions() {
        struct SeesPositions;

        #[async_trait]
        impl MessageConsumer for SeesPositions {
            async fn receive_batch(&mut self, _max: usize) -> ReadResult {
                tokio::task::yield_now().await;
                match RUN_POSITIONS.try_with(|_| ()) {
                    Ok(()) => Err(ConsumerError::EndOfStream),
                    Err(error) => Err(ConsumerError::Connection(error.into())),
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let source: SharedSource = Arc::new(Mutex::new(Box::new(SeesPositions)));
        let read = async { OngoingRead::new(&source, 1).finish().await };
        let result = RUN_POSITIONS.scope(Default::default(), read).await;
        assert!(matches!(result, Err(ConsumerError::EndOfStream)));
    }

    pub(in crate::middleware) type Commits = Arc<StdMutex<Vec<Vec<MessageDisposition>>>>;

    /// Batches of one message. Every read after the first keeps the only connection for a
    /// while, and a commit needs it too.
    pub(in crate::middleware) struct OneConnection {
        connection: Arc<Mutex<()>>,
        read_takes: Duration,
        first: bool,
        commits: Commits,
    }

    impl OneConnection {
        pub(in crate::middleware) fn new(read_takes: Duration) -> (Self, Commits) {
            let commits = Commits::default();
            let source = Self {
                connection: Arc::default(),
                read_takes,
                first: true,
                commits: commits.clone(),
            };
            (source, commits)
        }
    }

    #[async_trait]
    impl MessageConsumer for OneConnection {
        fn commit_requires_order(&self) -> bool {
            false
        }

        async fn receive_batch(&mut self, _max: usize) -> ReadResult {
            let guard = self.connection.lock().await;
            if !std::mem::take(&mut self.first) {
                tokio::time::sleep(self.read_takes).await;
            }
            drop(guard);
            let (connection, commits) = (self.connection.clone(), self.commits.clone());
            Ok(ReceivedBatch {
                messages: vec![CanonicalMessage::from("{}")],
                commit: Box::new(move |dispositions| {
                    Box::pin(async move {
                        let _connection = connection.lock().await;
                        commits.lock().unwrap().push(dispositions);
                        Ok(())
                    })
                }),
            })
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
}
