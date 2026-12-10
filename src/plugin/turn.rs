//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! A batch's publish turn across the ABI (1.6). The side that sends lends its turn with
//! [`Lending`]; the side that receives the send waits on it through [`Borrowed`], so a
//! `parallel` marker on either side waits where it sits, as it does in one process.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::route::{LentTurn, TURN, Turn};
use crate::support::plugin_abi::{
    MQB_ERR_RETRYABLE, MQB_OK, MQB_PENDING, MqbCompletion, MqbPublishTurn, MqbStatus,
};

/// The turn this side lends for one send. Shared with the waits it starts, which may
/// outlive a send the other side abandoned.
pub(super) struct Lending {
    turn: Mutex<Option<Turn>>,
    /// The wait under way, which holds the turn until it ends.
    waiting: Mutex<Option<JoinHandle<()>>>,
    /// Set once a wait ended without the turn, which went with it.
    lost: AtomicBool,
    /// `true` once the wait under way ended, with the turn back or `lost`.
    ended: watch::Sender<bool>,
    runtime: tokio::runtime::Handle,
}

impl Lending {
    /// Takes the turn the current send carries, if it has one.
    pub(super) fn take() -> Option<Arc<Self>> {
        let turn = TURN.try_with(Cell::take).ok().flatten()?;
        Some(Arc::new(Self {
            turn: Mutex::new(Some(turn)),
            waiting: Mutex::new(None),
            lost: AtomicBool::new(false),
            ended: watch::Sender::new(false),
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    /// The view handed to the other side. `self` must stay alive until the send completes.
    pub(super) fn abi(self: &Arc<Self>) -> MqbPublishTurn {
        MqbPublishTurn {
            ctx: Arc::as_ptr(self).cast_mut().cast(),
            wait: lent_wait,
            failed: lent_failed,
        }
    }

    /// Gives the turn back to the current send once the other side is done with it. A wait
    /// the other side abandoned still holds the turn, so it ends first.
    ///
    /// Locks `waiting` before `turn`, as [`lent_wait`] does, so a wait it starts is never missed.
    pub(super) async fn give_back(&self) {
        let waiting = {
            let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
            match waiting.take() {
                Some(handle) => handle,
                None => return self.restore(),
            }
        };
        let _ = waiting.await;
        self.restore();
    }

    fn restore(&self) {
        let turn = self.turn.lock().unwrap_or_else(|e| e.into_inner()).take();
        if turn.is_some() {
            let _ = TURN.try_with(|cell| cell.set(turn));
        }
    }
}

/// Waits here for the turn the current send carries, for a send the other side can't wait
/// in. `false` once an earlier batch stopped the route.
pub(super) async fn wait_here() -> bool {
    let Some(mut turn) = TURN.try_with(Cell::take).ok().flatten() else {
        return true;
    };
    turn.wait().await;
    let failed = turn.failed();
    let _ = TURN.try_with(|cell| cell.set(Some(turn)));
    !failed
}

/// Starts the wait on the lending side's runtime and completes when the turn is here.
unsafe extern "C" fn lent_wait(ctx: *mut c_void, completion: MqbCompletion) -> MqbStatus {
    let ctx = ctx.cast::<Lending>().cast_const();
    // SAFETY: `ctx` is the `Arc<Lending>` from `Lending::abi`, alive until the send completes,
    // and the other side only calls this before that. The spawned wait keeps its own count.
    let lending = unsafe {
        Arc::increment_strong_count(ctx);
        Arc::from_raw(ctx)
    };
    // Held until the turn is back or the handle stored, so `give_back` cannot miss either.
    let mut waiting = lending.waiting.lock().unwrap_or_else(|e| e.into_inner());
    let mut slot = lending.turn.lock().unwrap_or_else(|e| e.into_inner());
    // A turn given back finds no turn here: the caller has it, unless a wait ended without
    // it. A wait under way still holds it, so a repeated wait completes when that one ends.
    let Some(mut turn) = slot.take() else {
        if lending.lost.load(Ordering::Acquire) {
            return MQB_ERR_RETRYABLE;
        }
        if waiting.is_none() {
            return MQB_OK;
        }
        let mut ended = lending.ended.subscribe();
        let completion = SendCompletion {
            completion: Some(completion),
            lending: Arc::clone(&lending),
        };
        lending.runtime.spawn(async move {
            let _ = ended.wait_for(|ended| *ended).await;
            let status = match completion.lending.lost.load(Ordering::Acquire) {
                true => MQB_ERR_RETRYABLE,
                false => MQB_OK,
            };
            completion.complete(status);
        });
        return MQB_PENDING;
    };
    if turn.ready() {
        *slot = Some(turn);
        return MQB_OK;
    }
    // The wait locks `turn` when it ends.
    drop(slot);
    let completion = SendCompletion {
        completion: Some(completion),
        lending: Arc::clone(&lending),
    };
    lending.ended.send_replace(false);
    let runtime = lending.runtime.clone();
    *waiting = Some(runtime.spawn(async move {
        turn.wait().await;
        *completion
            .lending
            .turn
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(turn);
        completion.lending.ended.send_replace(true);
        completion.complete(MQB_OK);
    }));
    MQB_PENDING
}

unsafe extern "C" fn lent_failed(ctx: *mut c_void) -> u8 {
    // SAFETY: as in `lent_wait`; a shared borrow for the length of the call.
    let lending = unsafe { &*ctx.cast::<Lending>().cast_const() };
    let turn = lending.turn.lock().unwrap_or_else(|e| e.into_inner());
    u8::from(turn.as_ref().is_some_and(Turn::failed))
}

/// An [`MqbCompletion`] moved to the task that calls it. A task dropped before it ends, as
/// on runtime shutdown, still completes, with [`MQB_ERR_RETRYABLE`]: the turn won't come.
struct SendCompletion {
    completion: Option<MqbCompletion>,
    lending: Arc<Lending>,
}

// SAFETY: the ABI lets a completion be called from any thread.
unsafe impl Send for SendCompletion {}

impl SendCompletion {
    fn complete(mut self, status: MqbStatus) {
        if let Some(completion) = self.completion.take() {
            // SAFETY: the other side's completion, called exactly once: `take` empties it.
            unsafe { (completion.callback)(completion.ctx, status) };
        }
    }
}

impl Drop for SendCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            self.lending.lost.store(true, Ordering::Release);
            self.lending.ended.send_replace(true);
            // SAFETY: as in `complete`.
            unsafe { (completion.callback)(completion.ctx, MQB_ERR_RETRYABLE) };
        }
    }
}

/// Ends the use of a borrowed turn when its send completes. A send that timed out keeps
/// running, but the other side's turn is gone once the completion was called.
#[derive(Clone, Default)]
pub(super) struct TurnExpiry(Arc<ExpiryState>);

#[derive(Default)]
struct ExpiryState {
    expired: RwLock<bool>,
    waits: Mutex<Waits>,
}

/// Time the send spent queued for its turn, which the call timeout leaves out.
#[derive(Default)]
struct Waits {
    since: Option<Instant>,
    total: Duration,
}

impl TurnExpiry {
    /// Waits for a call into the other side's turn under way, then refuses any later one.
    pub(super) fn expire(&self) {
        *self.0.expired.write().unwrap_or_else(|e| e.into_inner()) = true;
    }

    /// Runs `call` unless the turn expired; it stays valid until `call` returns.
    fn call<T>(&self, call: impl FnOnce() -> T) -> Option<T> {
        let expired = self.0.expired.read().unwrap_or_else(|e| e.into_inner());
        (!*expired).then(call)
    }

    /// How long the send waited for its turn so far, a wait under way included.
    pub(super) fn waited(&self) -> Duration {
        let waits = self.0.waits.lock().unwrap_or_else(|e| e.into_inner());
        waits.total + waits.since.map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Counts the time until the guard drops as waiting for the turn.
    pub(super) fn waiting(&self) -> impl Drop + '_ {
        self.0.waits.lock().unwrap_or_else(|e| e.into_inner()).since = Some(Instant::now());
        WaitGuard(self)
    }
}

struct WaitGuard<'a>(&'a TurnExpiry);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        let mut waits = (self.0).0.waits.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(since) = waits.since.take() {
            waits.total += since.elapsed();
        }
    }
}

/// A turn the other side lent with this send; `lost` once the other side said it won't come.
pub(super) struct Borrowed {
    turn: MqbPublishTurn,
    lost: bool,
    expiry: TurnExpiry,
}

// SAFETY: the ABI lets both functions be called from any thread until the send completes,
// and a `Borrowed` lives inside that send.
unsafe impl Send for Borrowed {}

impl Borrowed {
    /// The turn behind `turn`, or none for a null pointer. `expiry` must be expired
    /// before the send's completion is called.
    ///
    /// # Safety
    /// A non-null `turn` must point to a valid [`MqbPublishTurn`] for this call.
    pub(super) unsafe fn from_abi(turn: *const MqbPublishTurn, expiry: TurnExpiry) -> Option<Turn> {
        // SAFETY: checked for null; valid for this call, and copied out of it.
        let turn = unsafe { turn.as_ref() }?;
        Some(Turn::Lent(Box::new(Self {
            turn: *turn,
            lost: false,
            expiry,
        })))
    }
}

impl LentTurn for Borrowed {
    fn wait(&mut self) -> crate::traits::BoxFuture<'_, ()> {
        Box::pin(async move {
            let _waiting = self.expiry.waiting();
            let (done, reached) = oneshot::channel::<MqbStatus>();
            // The raw parts stay in this block, so the future remains `Send`.
            let started = {
                let ctx = Box::into_raw(Box::new(done));
                let completion = MqbCompletion {
                    callback: reached_turn,
                    ctx: ctx.cast(),
                };
                // SAFETY: the lending side's entry; the expiry keeps it to while the send is
                // under way.
                let status =
                    (self.expiry).call(|| unsafe { (self.turn.wait)(self.turn.ctx, completion) });
                if status != Some(MQB_PENDING) {
                    // SAFETY: any status but MQB_PENDING means the completion is never called.
                    drop(unsafe { Box::from_raw(ctx) });
                }
                status
            };
            let status = match started {
                Some(MQB_PENDING) => reached.await.unwrap_or(MQB_ERR_RETRYABLE),
                status => status.unwrap_or(MQB_ERR_RETRYABLE),
            };
            self.lost |= status != MQB_OK;
        })
    }

    fn failed(&self) -> bool {
        // SAFETY: as in `wait`.
        self.lost
            || (self.expiry)
                .call(|| unsafe { (self.turn.failed)(self.turn.ctx) != 0 })
                .unwrap_or(true)
    }
}

unsafe extern "C" fn reached_turn(ctx: *mut c_void, status: MqbStatus) {
    // SAFETY: `ctx` is the sender boxed in `Borrowed::wait`, and the completion runs once.
    let done = unsafe { Box::from_raw(ctx.cast::<oneshot::Sender<MqbStatus>>()) };
    let _ = done.send(status);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{OrderTicket, PublishTurn};

    unsafe extern "C" fn record(ctx: *mut c_void, status: MqbStatus) {
        // SAFETY: `ctx` is the sender boxed in `completion`, and each completion runs once.
        let done = unsafe { Box::from_raw(ctx.cast::<std::sync::mpsc::Sender<MqbStatus>>()) };
        let _ = done.send(status);
    }

    fn completion(done: &std::sync::mpsc::Sender<MqbStatus>) -> MqbCompletion {
        MqbCompletion {
            callback: record,
            ctx: Box::into_raw(Box::new(done.clone())).cast(),
        }
    }

    /// A turn of its own behind `prev`, and what resolves once it is released or dropped.
    fn own_turn(
        prev: Option<oneshot::Receiver<()>>,
        failed: bool,
    ) -> (Turn, oneshot::Receiver<()>) {
        let (release, next) = oneshot::channel();
        let turn = Turn::Own(PublishTurn {
            ticket: OrderTicket {
                prev,
                _release: release,
                failed: Arc::new(AtomicBool::new(failed)),
                sending: false,
            },
            waiting: None,
            reached: None,
        });
        (turn, next)
    }

    /// Calls the lent turn's `wait`, freeing the completion when it won't be called.
    fn wait(abi: &MqbPublishTurn, done: &std::sync::mpsc::Sender<MqbStatus>) -> MqbStatus {
        let completion = completion(done);
        let ctx = completion.ctx;
        // SAFETY: the lending side outlives the call in every test.
        let status = unsafe { (abi.wait)(abi.ctx, completion) };
        if status != MQB_PENDING {
            // SAFETY: any status but MQB_PENDING means the completion is never called.
            drop(unsafe { Box::from_raw(ctx.cast::<std::sync::mpsc::Sender<MqbStatus>>()) });
        }
        status
    }

    #[tokio::test]
    async fn a_ready_turn_is_lent_at_once_and_comes_back() {
        let (turn, mut next) = own_turn(None, false);
        TURN.scope(Cell::new(Some(turn)), async {
            let lending = Lending::take().unwrap();
            let (done, _statuses) = std::sync::mpsc::channel();
            assert_eq!(wait(&lending.abi(), &done), MQB_OK);
            lending.give_back().await;
            let back = TURN.with(Cell::take);
            assert!(back.is_some(), "the turn did not come back");
            assert!(next.try_recv().is_err(), "lending let the next batch in");
        })
        .await;
    }

    #[tokio::test]
    async fn giving_back_a_turn_waits_for_the_wait_that_holds_it() {
        let (release, prev) = oneshot::channel();
        let (turn, mut next) = own_turn(Some(prev), false);
        TURN.scope(Cell::new(Some(turn)), async {
            let lending = Lending::take().unwrap();
            let (done, statuses) = std::sync::mpsc::channel();
            assert_eq!(wait(&lending.abi(), &done), MQB_PENDING);
            {
                let mut give_back = std::pin::pin!(lending.give_back());
                let early = tokio::time::timeout(Duration::from_millis(20), &mut give_back).await;
                assert!(early.is_err(), "gave back a turn a wait still holds");
                release.send(()).unwrap();
                give_back.await;
            }
            assert_eq!(statuses.try_recv(), Ok(MQB_OK));
            let back = TURN.with(Cell::take);
            assert!(back.is_some(), "the turn did not come back");
            assert!(next.try_recv().is_err(), "lending let the next batch in");
        })
        .await;
    }

    #[test]
    fn a_wait_its_runtime_dropped_completes_as_lost_and_stays_lost() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_release, prev) = oneshot::channel();
        let (turn, _next) = own_turn(Some(prev), false);
        let lending = runtime
            .block_on(TURN.scope(Cell::new(Some(turn)), async { Lending::take() }))
            .unwrap();
        let abi = lending.abi();
        let (done, statuses) = std::sync::mpsc::channel();
        assert_eq!(wait(&abi, &done), MQB_PENDING);
        drop(runtime);
        assert_eq!(statuses.try_recv(), Ok(MQB_ERR_RETRYABLE));
        assert_eq!(
            wait(&abi, &done),
            MQB_ERR_RETRYABLE,
            "a later wait read the lost turn as given back"
        );
    }

    #[tokio::test]
    async fn the_lent_turn_reports_an_earlier_failure() {
        for failed in [false, true] {
            let (turn, _next) = own_turn(None, failed);
            let lending = TURN
                .scope(Cell::new(Some(turn)), async { Lending::take() })
                .await
                .unwrap();
            let abi = lending.abi();
            // SAFETY: `lending` outlives the call.
            assert_eq!(unsafe { (abi.failed)(abi.ctx) }, u8::from(failed));
        }
    }

    #[tokio::test]
    async fn a_borrowed_turn_waits_for_the_lent_one_and_expires_with_the_send() {
        let (release, prev) = oneshot::channel();
        let (turn, _next) = own_turn(Some(prev), false);
        let lending = TURN
            .scope(Cell::new(Some(turn)), async { Lending::take() })
            .await
            .unwrap();
        let abi = lending.abi();
        let expiry = TurnExpiry::default();
        // SAFETY: `abi` is valid for the call, and `lending` outlives the borrowed turn.
        let mut borrowed = unsafe { Borrowed::from_abi(&abi, expiry.clone()) }.unwrap();
        {
            let mut waiting = std::pin::pin!(borrowed.wait());
            let early = tokio::time::timeout(Duration::from_millis(20), &mut waiting).await;
            assert!(early.is_err(), "the borrowed turn came before the lent one");
            release.send(()).unwrap();
            waiting.await;
        }
        assert!(!borrowed.failed());
        assert!(expiry.waited() >= Duration::from_millis(20));
        expiry.expire();
        assert!(
            borrowed.failed(),
            "an expired turn must read as failed instead of calling into a finished send"
        );
        lending.give_back().await;
    }

    /// A wait repeated while the first still holds the turn completes only when the turn is here.
    #[tokio::test]
    async fn a_repeated_wait_completes_once_the_turn_comes() {
        let (release, prev) = oneshot::channel();
        let (_release_next, _) = oneshot::channel();
        let turn = Turn::Own(PublishTurn {
            ticket: OrderTicket {
                prev: Some(prev),
                _release: _release_next,
                failed: Arc::default(),
                sending: false,
            },
            waiting: None,
            reached: None,
        });
        let lending = TURN
            .scope(Cell::new(Some(turn)), async { Lending::take() })
            .await
            .unwrap();
        let abi = lending.abi();
        let (done, statuses) = std::sync::mpsc::channel();
        // SAFETY: `lending` outlives both calls and their completions.
        let first = unsafe { (abi.wait)(abi.ctx, completion(&done)) };
        let repeated = unsafe { (abi.wait)(abi.ctx, completion(&done)) };
        assert_eq!((first, repeated), (MQB_PENDING, MQB_PENDING));
        tokio::task::yield_now().await;
        assert!(
            statuses.try_recv().is_err(),
            "completed before the turn came"
        );

        release.send(()).unwrap();
        let reached = tokio::task::spawn_blocking(move || {
            let timeout = Duration::from_secs(5);
            [
                statuses.recv_timeout(timeout),
                statuses.recv_timeout(timeout),
            ]
        })
        .await
        .unwrap();
        assert_eq!(reached, [Ok(MQB_OK), Ok(MQB_OK)]);
        lending.give_back().await;
    }
}
