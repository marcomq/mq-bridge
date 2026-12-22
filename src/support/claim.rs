//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Claims of queue rows that don't outlive a cancelled read or an unused batch.
//!
//! A database queue locks rows for a lease while it reads them. A read dropped in between, or
//! a batch dropped before its commit, as on a stop of a route, would leave them locked until
//! the lease ends. Here they are given back in the background instead.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use crate::traits::BoxFuture;

/// How long a stop waits for rows to be given back, in case the database doesn't answer.
const RELEASE_WAIT: Duration = Duration::from_secs(5);

/// How long after the start of a claim its rows may be given back. Safely below the leases of
/// 60 seconds: after those the rows may belong to another consumer.
const RELEASE_WITHIN: Duration = Duration::from_secs(50);

/// How long after its answer a claim may still lock rows: the lease, and what databases with
/// whole seconds add to it.
const LOCKED_AT_MOST: Duration = Duration::from_secs(62);

/// The claims of one consumer.
#[derive(Default)]
pub(crate) struct Claims {
    /// How many releases are running.
    releasing: Releasing,
    /// When the last claim began, so at the latest when its lease did.
    claimed_at: Option<Instant>,
}

/// Runs `release` while the lease of a claim begun at `since` lasts for certain. False if it
/// was too late for that, so the rows may stay locked until their lease ends.
async fn within_lease(since: Instant, release: impl Future<Output = ()>) -> bool {
    let left = RELEASE_WITHIN.saturating_sub(since.elapsed());
    if left.is_zero() {
        return false;
    }
    let released = tokio::time::timeout(left, release).await.is_ok();
    if !released {
        tracing::warn!(
            "Undelivered queue messages were not unlocked in time; they are read again once their lock expires"
        );
    }
    released
}

#[derive(Default)]
struct Releases {
    running: usize,
    /// When the last rows that were not given back are free for certain.
    locked_until: Option<Instant>,
}

#[derive(Clone, Default)]
struct Releasing(watch::Sender<Releases>);

/// Counts one release until it ended, however it ended.
struct Running(Releasing);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.0.send_modify(|releases| releases.running -= 1);
    }
}

impl Releasing {
    fn spawn(&self, release: impl Future<Output = ()> + Send + 'static) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.0.send_modify(|releases| releases.running += 1);
        let running = Running(self.clone());
        runtime.spawn(async move {
            let _running = running;
            release.await;
        });
    }

    async fn done(&self) {
        if self.0.borrow().running > 0 {
            let mut releases = self.0.subscribe();
            let _ = releases.wait_for(|releases| releases.running == 0).await;
        }
    }

    /// Gives the rows of a claim back, or notes how long they may stay locked.
    async fn give_back(&self, since: Instant, answered: Instant, release: BoxFuture<'static, ()>) {
        if !within_lease(since, release).await {
            let until = Some(answered + LOCKED_AT_MOST);
            self.0
                .send_modify(|releases| releases.locked_until = releases.locked_until.max(until));
        }
    }
}

impl Claims {
    /// Waits for the releases of earlier claims, as [`Claims::run`] does. For a claim whose
    /// lease is computed up front.
    #[cfg_attr(not(feature = "mongodb"), allow(dead_code))]
    pub(crate) async fn released(&self) {
        self.releasing.done().await;
    }

    /// Runs `claim`. If the caller is dropped meanwhile, `release` gets its result instead.
    pub(crate) async fn run<T, R>(&mut self, claim: BoxFuture<'static, T>, release: R) -> T
    where
        T: Send + 'static,
        R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
    {
        // Before the rows are free again, the queue would look empty.
        self.releasing.done().await;
        let since = Instant::now();
        self.claimed_at = Some(since);
        let mut pending = PendingClaim {
            claim,
            since,
            release: Some(release),
            releasing: &self.releasing,
        };
        let claimed = (&mut pending.claim).await;
        pending.release = None;
        claimed
    }

    /// Whether the last claim may have missed rows that were not given back in time. If it found
    /// none, the queue is not known to be empty.
    #[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
    pub(crate) fn may_have_missed_rows(&self) -> bool {
        self.releasing.0.borrow().locked_until > self.claimed_at
    }

    /// Keeps what the commit of a batch needs. Dropped before [`Unused::take`], so with the
    /// batch never committed, `release` gets it and unlocks the rows.
    pub(crate) fn until_used<T, R>(&self, claimed: T, release: R) -> Unused<T, R>
    where
        T: Send + 'static,
        R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
    {
        Unused {
            claimed: Some((claimed, release)),
            since: self.claimed_at.unwrap_or_else(Instant::now),
            answered: Instant::now(),
            releasing: self.releasing.clone(),
        }
    }

    /// Runs `release` in the background. The next claim and the disconnect hook wait for it.
    #[cfg_attr(not(feature = "mongodb"), allow(dead_code))]
    pub(crate) fn release(&self, release: BoxFuture<'static, ()>) {
        self.releasing.spawn(release);
    }

    /// Waits until all rows are given back. For the disconnect hook.
    pub(crate) async fn settle(&self) {
        let done = tokio::time::timeout(RELEASE_WAIT, self.releasing.done()).await;
        if done.is_err() {
            tracing::warn!(
                "Unlocking undelivered queue messages did not end in time; they are read again once their lock expires"
            );
        }
    }
}

/// See [`Claims::until_used`].
pub(crate) struct Unused<T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    claimed: Option<(T, R)>,
    since: Instant,
    answered: Instant,
    releasing: Releasing,
}

impl<T, R> Unused<T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    /// For the commit, which settles the rows itself.
    pub(crate) fn take(mut self) -> T {
        self.claimed.take().expect("only taken here").0
    }
}

impl<T, R> Drop for Unused<T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    fn drop(&mut self) {
        if let Some((claimed, release)) = self.claimed.take() {
            let releasing = self.releasing.clone();
            let (since, answered) = (self.since, self.answered);
            self.releasing.spawn(async move {
                releasing.give_back(since, answered, release(claimed)).await;
            });
        }
    }
}

/// A claim in progress. Dropped with `release` still set, it was cancelled.
struct PendingClaim<'a, T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    claim: BoxFuture<'static, T>,
    since: Instant,
    release: Option<R>,
    releasing: &'a Releasing,
}

impl<T, R> Drop for PendingClaim<'_, T, R>
where
    T: Send + 'static,
    R: FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
{
    fn drop(&mut self) {
        let Some(release) = self.release.take() else {
            return;
        };
        if std::thread::panicking() {
            return;
        }
        let claim = std::mem::replace(&mut self.claim, Box::pin(std::future::pending()));
        let since = self.since;
        let releasing = self.releasing.clone();
        self.releasing.spawn(async move {
            let claimed = claim.await;
            releasing
                .give_back(since, Instant::now(), release(claimed))
                .await;
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::traits::MessageConsumer;
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Drops a read of `max` messages at every point it can be dropped at, and what the next
    /// read returns without a commit. Each time all `count` messages must be readable at once.
    pub(crate) async fn cancel_reads_everywhere(
        consumer: &mut dyn MessageConsumer,
        max: usize,
        count: usize,
    ) {
        for polls in 1.. {
            let mut read = consumer.receive_batch(max);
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
            drop(finished);
            consumer.on_disconnect_hook().unwrap().await.unwrap();
            // A slow source may hand them out in several batches, but none of them empty.
            let mut batches = Vec::new();
            let mut readable = 0;
            while readable < count {
                let batch = consumer.receive_batch(max).await.unwrap();
                if batch.messages.is_empty() {
                    break;
                }
                readable += batch.messages.len();
                batches.push(batch);
            }
            assert_eq!(readable, count, "read dropped after {polls} polls");
            drop(batches);
            if done {
                break;
            }
        }
    }

    /// Stops a `weak_join` of pairs while one of three messages waits for its partner. What the
    /// route has not committed must be readable at once by someone else, and nothing more.
    pub(crate) async fn weak_join_stop_frees_open_members(queue: crate::models::Endpoint) {
        use crate::endpoints::{create_consumer_from_route, create_publisher_from_route};
        use crate::models::{Endpoint, Middleware};
        use crate::{Route, traits::MessageDisposition};

        let config =
            serde_json::json!({"group_by": "none", "expected_count": 2, "timeout_ms": 60_000});
        let join = Middleware::WeakJoin(serde_json::from_value(config).unwrap());
        let joined = queue.clone().add_middleware(join);
        let publisher = create_publisher_from_route("fill", &queue).await.unwrap();
        let fill = || async {
            let messages = ["1", "2", "3"].map(crate::CanonicalMessage::from).into();
            publisher.send_batch(messages).await.unwrap();
        };
        // Takes everything another consumer can read right now.
        let take_free = || async {
            let mut other = create_consumer_from_route("other", &queue).await.unwrap();
            let read = tokio::time::timeout(Duration::from_secs(5), other.receive_batch(10));
            let batch = read.await.expect("every message is still locked").unwrap();
            let count = batch.messages.len();
            let acks = vec![MessageDisposition::Ack; count];
            (batch.commit)(acks).await.unwrap();
            count
        };

        // The pair is handed out, but its commit is lost with the route.
        fill().await;
        let mut consumer = create_consumer_from_route("join", &joined).await.unwrap();
        let batch = consumer.receive_batch(10).await.unwrap();
        assert_eq!(batch.messages.len(), 1);
        drop(batch);
        consumer.on_disconnect_hook().unwrap().await.unwrap();
        assert_eq!(take_free().await, 3, "nothing was committed");
        drop(consumer);

        // A route commits the pair, then stops.
        fill().await;
        let topic = format!("weak_join_out_{}", fast_uuid_v7::gen_id());
        let output = Endpoint::new_memory(&topic, 10);
        let sent = output.channel().unwrap();
        let route = Route::new(joined, output).with_batch_size(10);
        let handle = route.run(&topic).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while sent.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the pair is joined");
        handle.stop().await;
        handle.join().await.unwrap();
        assert_eq!(take_free().await, 1, "only the open message is left");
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

    #[tokio::test]
    async fn only_an_unused_batch_is_released() {
        let released = Arc::new(AtomicU32::new(0));
        let claims = Claims::default();
        let batch = |rows: u32| {
            let released = Arc::clone(&released);
            claims.until_used(rows, move |rows| {
                Box::pin(async move {
                    released.fetch_add(rows, Ordering::SeqCst);
                })
            })
        };
        assert_eq!(batch(3).take(), 3);
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 0);

        drop(batch(3));
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 3);

        let mut late = batch(3);
        late.since -= RELEASE_WITHIN;
        drop(late);
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 3, "may be claimed again");
    }

    #[tokio::test]
    async fn the_lease_counts_from_the_start_of_the_claim() {
        let released = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&released);
        let release = move |rows: u32| -> BoxFuture<'static, ()> {
            let released = Arc::clone(&counter);
            Box::pin(async move {
                released.fetch_add(rows, Ordering::SeqCst);
            })
        };
        let mut claims = Claims::default();
        read(&mut claims, &released).await;
        claims.claimed_at = claims.claimed_at.map(|at| at - RELEASE_WITHIN);
        drop(claims.until_used(3, release.clone()));
        claims.settle().await;
        assert_eq!(released.load(Ordering::SeqCst), 0, "a late answer");

        assert!(!within_lease(Instant::now() - RELEASE_WITHIN, release(3)).await);
        assert_eq!(released.load(Ordering::SeqCst), 0, "a late cleanup");
        assert!(within_lease(Instant::now(), release(3)).await);
        assert_eq!(released.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn rows_not_given_back_count_as_locked_until_their_lease_ends() {
        let released = Arc::new(AtomicU32::new(0));
        let mut claims = Claims::default();
        read(&mut claims, &released).await;
        drop(claims.until_used(3, |_| Box::pin(async {})));
        read(&mut claims, &released).await;
        assert!(!claims.may_have_missed_rows(), "given back in time");

        // An answer after 55 seconds, too late to give the rows back: once for a batch dropped
        // unused, once for a cancelled read.
        let slow = || Box::pin(tokio::time::sleep(Duration::from_secs(55)));
        claims.run(slow(), |()| Box::pin(async {})).await;
        drop(claims.until_used((), |()| Box::pin(async {})));
        read(&mut claims, &released).await;
        assert!(claims.may_have_missed_rows());
        tokio::time::sleep(LOCKED_AT_MOST).await;
        read(&mut claims, &released).await;
        assert!(!claims.may_have_missed_rows());

        let cancelled = claims.run(slow(), |()| Box::pin(async {}));
        assert!(cancelled.now_or_never().is_none());
        read(&mut claims, &released).await;
        assert!(claims.may_have_missed_rows());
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
