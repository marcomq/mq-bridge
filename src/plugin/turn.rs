//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! A batch's publish turn across the ABI (1.6). The side that sends lends its turn with
//! [`Lending`]; the side that receives the send waits on it through [`Borrowed`], so a
//! `parallel` marker on either side waits where it sits, as it does in one process.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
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
    runtime: tokio::runtime::Handle,
}

impl Lending {
    /// Takes the turn the current send carries, if it has one.
    pub(super) fn take() -> Option<Arc<Self>> {
        let turn = TURN.try_with(Cell::take).ok().flatten()?;
        Some(Arc::new(Self {
            turn: Mutex::new(Some(turn)),
            waiting: Mutex::new(None),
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
    pub(super) async fn give_back(&self) {
        let waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(waiting) = waiting {
            let _ = waiting.await;
        }
        let turn = self.turn.lock().unwrap_or_else(|e| e.into_inner()).take();
        if turn.is_some() {
            let _ = TURN.try_with(|cell| cell.set(turn));
        }
    }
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
    // A wait that is done, or a turn given back, finds no turn here: the caller has it.
    let Some(mut turn) = lending
        .turn
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    else {
        return MQB_OK;
    };
    if turn.ready() {
        *lending.turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(turn);
        return MQB_OK;
    }
    let completion = SendCompletion(Some(completion));
    let runtime = lending.runtime.clone();
    let wait_lending = Arc::clone(&lending);
    let wait = runtime.spawn(async move {
        turn.wait().await;
        *wait_lending.turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(turn);
        completion.complete(MQB_OK);
    });
    *lending.waiting.lock().unwrap_or_else(|e| e.into_inner()) = Some(wait);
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
struct SendCompletion(Option<MqbCompletion>);

// SAFETY: the ABI lets a completion be called from any thread.
unsafe impl Send for SendCompletion {}

impl SendCompletion {
    fn complete(mut self, status: MqbStatus) {
        if let Some(completion) = self.0.take() {
            // SAFETY: the other side's completion, called exactly once: `take` empties it.
            unsafe { (completion.callback)(completion.ctx, status) };
        }
    }
}

impl Drop for SendCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.0.take() {
            // SAFETY: as in `complete`.
            unsafe { (completion.callback)(completion.ctx, MQB_ERR_RETRYABLE) };
        }
    }
}

/// A turn the other side lent with this send; `lost` once the other side said it won't come.
pub(super) struct Borrowed {
    turn: MqbPublishTurn,
    lost: bool,
}

// SAFETY: the ABI lets both functions be called from any thread until the send completes,
// and a `Borrowed` lives inside that send.
unsafe impl Send for Borrowed {}

impl Borrowed {
    /// The turn behind `turn`, or none for a null pointer.
    ///
    /// # Safety
    /// A non-null `turn` must point to a valid [`MqbPublishTurn`] for this call.
    pub(super) unsafe fn from_abi(turn: *const MqbPublishTurn) -> Option<Turn> {
        // SAFETY: checked for null; valid for this call, and copied out of it.
        let turn = unsafe { turn.as_ref() }?;
        Some(Turn::Lent(Box::new(Self {
            turn: *turn,
            lost: false,
        })))
    }
}

impl LentTurn for Borrowed {
    fn wait(&mut self) -> crate::traits::BoxFuture<'_, ()> {
        Box::pin(async move {
            let (done, reached) = oneshot::channel::<MqbStatus>();
            let ctx = Box::into_raw(Box::new(done));
            let completion = MqbCompletion {
                callback: reached_turn,
                ctx: ctx.cast(),
            };
            // SAFETY: the lending side's entry, called while its send is under way.
            let status = unsafe { (self.turn.wait)(self.turn.ctx, completion) };
            let status = if status == MQB_PENDING {
                reached.await.unwrap_or(MQB_ERR_RETRYABLE)
            } else {
                // SAFETY: any status but MQB_PENDING means the completion is never called.
                drop(unsafe { Box::from_raw(ctx) });
                status
            };
            self.lost |= status != MQB_OK;
        })
    }

    fn failed(&self) -> bool {
        // SAFETY: as in `wait`.
        self.lost || unsafe { (self.turn.failed)(self.turn.ctx) != 0 }
    }
}

unsafe extern "C" fn reached_turn(ctx: *mut c_void, status: MqbStatus) {
    // SAFETY: `ctx` is the sender boxed in `Borrowed::wait`, and the completion runs once.
    let done = unsafe { Box::from_raw(ctx.cast::<oneshot::Sender<MqbStatus>>()) };
    let _ = done.send(status);
}
