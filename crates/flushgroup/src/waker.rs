//! A waker slot one thread registers in and another wakes (the `AtomicWaker` protocol of `futures`): a small state
//! byte serializes the two sides' access to the stored waker, so neither a register nor a wake is ever lost.
//!
//! - `register` takes the slot (`WAITING` to `REGISTERING`), stores the waker, and gives the slot back
//!   (`REGISTERING` to `WAITING`). If a wake arrived meanwhile (the state became `REGISTERING | WAKING`), it takes
//!   the waker back out and wakes it itself. If a wake holds the slot (`WAKING`), it wakes its own waker at once.
//! - `wake` sets `WAKING`; if the slot was `WAITING` it takes the waker, clears `WAKING` and wakes it; otherwise the
//!   registering side sees `WAKING` and wakes.
//!
//! Every state change is a read-modify-write on `state` with acquire and release, so the two sides' operations are
//! totally ordered: whatever a waker publishes before `wake` (the group's result word) is visible to a register that
//! comes after it in that order, and a register that comes before it leaves a waker for it to take.

use core::task::Waker;

use crate::sync::{AtomicU8, Ordering, UnsafeCell};

const WAITING: u8 = 0;
const REGISTERING: u8 = 1;
const WAKING: u8 = 2;

pub(crate) struct WakerSlot {
    state: AtomicU8,
    waker: UnsafeCell<Option<Waker>>,
}

// SAFETY: the waker cell is only touched by the side that holds the slot through `state` (module docs), and `Waker` is
// `Send + Sync`.
unsafe impl Sync for WakerSlot {}

impl WakerSlot {
    #[cfg(not(loom))]
    pub(crate) const fn new() -> WakerSlot {
        WakerSlot { state: AtomicU8::new(WAITING), waker: UnsafeCell::new(None) }
    }

    #[cfg(loom)]
    pub(crate) fn new() -> WakerSlot {
        WakerSlot { state: AtomicU8::new(WAITING), waker: UnsafeCell::new(None) }
    }

    /// Stores `waker` to be woken by the next [`wake`](Self::wake). One registering thread per slot at a time.
    pub(crate) fn register(&self, waker: &Waker) {
        match self.state.compare_exchange(WAITING, REGISTERING, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                // SAFETY: the slot is ours (`REGISTERING`): `wake` takes the waker only from `WAITING`.
                self.waker.with_mut(|p| match unsafe { &mut *p } {
                    Some(old) if old.will_wake(waker) => {}
                    slot => *slot = Some(waker.clone()),
                });
                if self.state.compare_exchange(REGISTERING, WAITING, Ordering::AcqRel, Ordering::Acquire).is_err() {
                    // A wake came in while we held the slot (`REGISTERING | WAKING`): it left the waker to us.
                    // SAFETY: still ours: only this side clears `REGISTERING`.
                    let w = self.waker.with_mut(|p| unsafe { (*p).take() });
                    self.state.swap(WAITING, Ordering::AcqRel);
                    if let Some(w) = w {
                        w.wake();
                    }
                }
            }
            // A wake holds the slot: it may have missed this waker, so poll again.
            Err(WAKING) => waker.wake_by_ref(),
            // Another register at the same time: not allowed (one waiter per slot); nothing to do.
            Err(_) => {}
        }
    }

    /// Wakes the registered waker, if any (taking it out); whether one was woken here.
    pub(crate) fn wake(&self) -> bool {
        if self.state.fetch_or(WAKING, Ordering::AcqRel) != WAITING {
            // A register holds the slot and will see `WAKING`, or another wake runs.
            return false;
        }
        // SAFETY: the slot is ours (`WAITING` to `WAKING`): a register finds `WAKING` and does not touch the cell.
        let w = self.waker.with_mut(|p| unsafe { (*p).take() });
        self.state.fetch_and(!WAKING, Ordering::Release);
        match w {
            Some(w) => {
                w.wake();
                true
            }
            None => false,
        }
    }
}
