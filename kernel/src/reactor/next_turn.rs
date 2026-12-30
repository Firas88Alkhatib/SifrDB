//! [`next_turn`]: a task's pause that ends only once the core's loop went round.
//!
//! A task that wakes itself (`wake_by_ref`, then `Pending`) runs again in the same pass, up to `TASK_BUDGET` polls
//! later: the other tasks get turns, the mesh and the devices none. A task that pauses here is queued in [`Paused`]
//! instead, which the next pass ([`Reactor::turn`](super::Reactor)) wakes before it polls the mesh, so between the
//! pause and its end every device was polled once (at the end of the pass the task ran in) and the mesh once (in the
//! next one).
//!
//! **No wakeup is lost.** A waker is queued only by a poll, on this core, and polls never run while the queue is
//! drained; the drain wakes every entry. So whatever is queued when a pass begins is woken in it. A poll before the
//! drain (the task was woken by something else) queues its waker again and stays pending; one that finds the queue full
//! wakes itself and is polled until the next pass, which a full queue is certain to drain.
//!
//! **No sleep with a waiter queued.** The loop sleeps only after a pass that found nothing. A task that paused was
//! polled, which is work, so another pass comes first and drains the queue; `block_on` polls its own future between
//! passes, and a pass follows that too. The sleep's re-check (`has_work`) counts the queue all the same.
//!
//! A pass with nothing queued pays one load (`Paused::len`).

use core::{
    cell::Cell,
    future::Future,
    pin::Pin,
    ptr,
    task::{Context, Poll, Waker},
};

use super::{OwnerCell, local};

/// Pauses queued at once; more wait by waking themselves (module docs). The table readers of a core and a few others.
const PAUSED: usize = 16;

/// The wakers of one core's pauses.
pub(super) struct Paused {
    len: Cell<usize>,
    /// Drains that woke something: a pause ends once this moved.
    drains: Cell<u64>,
    wakers: OwnerCell<[Option<Waker>; PAUSED]>,
}

impl Paused {
    /// # Safety
    ///
    /// `p` is valid for writes of a `Paused`.
    pub(super) unsafe fn init_in_place(p: *mut Paused) {
        // SAFETY: from the caller; each field is written once through a raw pointer to it.
        unsafe {
            ptr::addr_of_mut!((*p).len).write(Cell::new(0));
            ptr::addr_of_mut!((*p).drains).write(Cell::new(0));
            OwnerCell::init_in_place(ptr::addr_of_mut!((*p).wakers)).write([const { None }; PAUSED]);
        }
    }

    #[inline(always)]
    pub(super) fn any(&self) -> bool {
        self.len.get() != 0
    }

    /// Wakes every pause (the start of a pass).
    #[inline(always)]
    pub(super) fn wake_all(&self) {
        if self.any() {
            self.drain();
        }
    }

    #[cold]
    fn drain(&self) {
        self.drains.set(self.drains.get() + 1);
        for i in 0..self.len.replace(0) {
            // The wakers are lent only to take one out: `wake` (which only queues a task here) runs outside.
            if let Some(waker) = self.wakers.with(|w| w[i].take()) {
                waker.wake();
            }
        }
    }

    fn add(&self, waker: &Waker) {
        let n = self.len.get();
        if n == PAUSED {
            waker.wake_by_ref();
            return;
        }
        self.wakers.with(|w| w[n] = Some(waker.clone()));
        self.len.set(n + 1);
    }
}

/// Pauses until this core's next pass, with its devices and its mesh polled in between (module docs). For long work cut
/// into steps: a self-waking yield only shares the pass with other tasks. No allocation.
pub fn next_turn() -> NextTurn {
    NextTurn { since: None }
}

/// See [`next_turn`].
#[must_use = "futures do nothing unless polled"]
pub struct NextTurn {
    /// `Paused::drains` when the pause began.
    since: Option<u64>,
}

impl Future for NextTurn {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(reactor) = local() else { return Poll::Ready(()) };
        let drains = reactor.paused.drains.get();
        if *self.since.get_or_insert(drains) != drains {
            return Poll::Ready(());
        }
        reactor.paused.add(cx.waker());
        Poll::Pending
    }
}
