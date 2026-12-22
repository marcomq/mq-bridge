//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Claims of queue rows that don't outlive a cancelled read.
//!
//! A database queue locks rows for a lease while it reads them. A read dropped in between,
//! as on every stop of a route, would leave them locked until the lease ends. Here the
//! claim then goes on in the background and gives its rows back.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::traits::BoxFuture;

/// How long a stop waits for a cancelled claim, in case the database doesn't answer.
const RELEASE_WAIT: Duration = Duration::from_secs(5);

/// The claims of one consumer.
#[derive(Default)]
pub(crate) struct Claims {
    /// The cancelled claim that is giving its rows back.
    releasing: Mutex<Option<JoinHandle<()>>>,
}

impl Claims {
    /// Runs `claim`. If the caller is dropped meanwhile, `release` gets its result instead.
    pub(crate) async fn run<T, R>(&mut self, claim: BoxFuture<'static, T>, release: R) -> T
    where
        T: Send + 'static,
        R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
    {
        let releasing = self
            .releasing
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        // Before the rows are free again, the queue would look empty.
        if let Some(task) = releasing {
            let _ = task.await;
            *releasing = None;
        }
        let mut running = Running {
            claim,
            release: Some(release),
            releasing,
        };
        let claimed = (&mut running.claim).await;
        running.release = None;
        claimed
    }

    /// Waits until a cancelled claim has given its rows back. For the disconnect hook.
    pub(crate) async fn settle(&self) {
        let task = self
            .releasing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            if tokio::time::timeout(RELEASE_WAIT, task).await.is_err() {
                tracing::warn!(
                    "A cancelled queue read did not end in time; its messages are read again once their lock expires"
                );
            }
        }
    }
}

/// A claim in progress. Dropped with `release` still set, it was cancelled.
struct Running<'a, T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    claim: BoxFuture<'static, T>,
    release: Option<R>,
    releasing: &'a mut Option<JoinHandle<()>>,
}

impl<T, R> Drop for Running<'_, T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    fn drop(&mut self) {
        let Some(release) = self.release.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if std::thread::panicking() {
            return;
        }
        let claim = std::mem::replace(&mut self.claim, Box::pin(std::future::pending()));
        *self.releasing = Some(runtime.spawn(async move { release(claim.await).await }));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::traits::{MessageConsumer, MessageDisposition};
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Drops a read of a queue with `count` messages at every point it can be dropped at.
    /// After each one, all of them must be readable at once.
    pub(crate) async fn cancel_reads_everywhere(consumer: &mut dyn MessageConsumer, count: usize) {
        for polls in 1.. {
            let mut read = consumer.receive_batch(10);
            let mut finished = None;
            for _ in 0..polls {
                finished = (&mut read).now_or_never();
                if finished.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_micros(50)).await;
            }
            drop(read);
            let done = finished.is_some();
            let batch = match finished {
                Some(batch) => batch.unwrap(),
                None => {
                    consumer.on_disconnect_hook().unwrap().await.unwrap();
                    consumer.receive_batch(10).await.unwrap()
                }
            };
            assert_eq!(
                batch.messages.len(),
                count,
                "read dropped after {polls} polls"
            );
            let nacks = vec![MessageDisposition::Nack; count];
            (batch.commit)(nacks).await.unwrap();
            if done {
                break;
            }
        }
    }

    /// A claim that takes a while, and a release that counts what it gave back.
    async fn read(claims: &mut Claims, released: &Arc<AtomicU32>) -> u32 {
        let released = Arc::clone(released);
        let claim = Box::pin(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            3
        });
        claims
            .run(claim, move |rows| {
                Box::pin(async move {
                    released.fetch_add(rows, Ordering::SeqCst);
                })
            })
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_cancelled_claim_is_released() {
        let released = Arc::new(AtomicU32::new(0));
        let mut claims = Claims::default();
        assert_eq!(read(&mut claims, &released).await, 3);
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 0);

        assert!(read(&mut claims, &released).now_or_never().is_none());
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_read_waits_for_the_release() {
        let released = Arc::new(AtomicU32::new(0));
        let mut claims = Claims::default();
        // The second read is dropped while it still waits for the first one's release.
        for _ in 0..2 {
            assert!(read(&mut claims, &released).now_or_never().is_none());
        }
        assert_eq!(read(&mut claims, &released).await, 3);
        assert_eq!(released.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_claim_that_never_ends_does_not_block_the_stop() {
        let mut claims = Claims::default();
        let stuck = claims.run(Box::pin(std::future::pending::<()>()), |()| {
            Box::pin(async {})
        });
        assert!(stuck.now_or_never().is_none());
        claims.settle().await;
    }
}
