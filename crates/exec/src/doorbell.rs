//! The sleep/doorbell protocol between an executor's owner core and the cores that wake it.
//!
//! The owner, with nothing to do and before it halts:
//! 1. [`announce`](SleepFlag::announce): sets `sleeping`, then a full fence;
//! 2. re-checks every input (its [`Inbox`](crate::Inbox), its message rings, ...); if any has work, calls
//!    [`awake`](SleepFlag::awake) and runs instead of sleeping;
//! 3. otherwise sleeps until a doorbell (in the kernel: `sti; hlt`, an IPI), then calls [`awake`](SleepFlag::awake).
//!
//! A core that hands it work (a remote wake, a message): publishes the work (any store), then asks
//! [`needs_doorbell`](SleepFlag::needs_doorbell) (a full fence, then one load of `sleeping`), and rings only on
//! `true`.
//!
//! **No lost wakeup.** Both sides store, fence, then load the other side's location (Dekker). The two fences are
//! sequentially consistent, so they are ordered one way or the other: if the waker's fence comes first, the owner's
//! re-check (after its own fence) sees the work; if the owner's comes first, the waker's load sees `sleeping` and it
//! rings. If several wakers see `sleeping`, the first `swap` clears it and only that one rings (one doorbell per
//! sleep); the others' work was published before their fence, so the owner, which re-checks before every sleep, finds
//! it.
//!
//! **Batched.** A waker that hands work to several owners (or the same one several times) may publish all of it,
//! run one [`publish_fence`], then ask each owner's [`needs_doorbell_fenced`](SleepFlag::needs_doorbell_fenced) (one
//! load each, no fence): the single fence orders every publish before every load, which is all the argument needs.
//!
//! **No needless doorbell.** While the owner runs, `sleeping` is false, so a waker pays one fence and one load of a
//! line that stays shared in its cache (the owner writes it only around a sleep), and rings nothing.

use crate::sync::{AtomicBool, Ordering, full_fence};

/// One core's "about to sleep" flag, alone on a 128-byte block (x86's adjacent-line prefetcher pairs lines), so the
/// loads of every waking core never share a line with data that changes while the owner runs.
#[repr(C, align(128))]
pub struct SleepFlag {
    sleeping: AtomicBool,
}

impl SleepFlag {
    /// A flag for a running owner.
    #[cfg(not(loom))]
    pub const fn new() -> SleepFlag {
        SleepFlag { sleeping: AtomicBool::new(false) }
    }

    /// A flag for a running owner.
    #[cfg(loom)]
    pub fn new() -> SleepFlag {
        SleepFlag { sleeping: AtomicBool::new(false) }
    }

    /// Owner: announces that it is about to sleep. Re-check every input after this and before sleeping.
    #[inline]
    pub fn announce(&self) {
        // A swap, not a store (also in `awake`): every write of `sleeping` is then an RMW, so their modification order
        // is total in loom's model too (loom may leave a plain store unordered with another thread's RMW that read an
        // older value, which reports a lost wakeup that the C++ model rules out). Only runs around a sleep.
        self.sleeping.swap(true, Ordering::Relaxed);
        // The owner's half of the Dekker pair (module docs): the re-check's loads come after this store.
        full_fence();
    }

    /// Owner: running again (the re-check found work, or the sleep ended).
    #[inline]
    pub fn awake(&self) {
        self.sleeping.swap(false, Ordering::Relaxed);
    }

    /// Waker, after publishing work for the owner: whether to ring the owner's doorbell. `true` at most once per
    /// [`announce`](SleepFlag::announce), and only if the owner announced a sleep that has not ended.
    #[inline]
    pub fn needs_doorbell(&self) -> bool {
        // The waker's half of the Dekker pair: the work published before this is visible to the owner's re-check, or
        // this load sees `sleeping`.
        full_fence();
        // Load first, so the common case (owner running) never writes the line.
        self.needs_doorbell_fenced()
    }

    /// Waker, after publishing work for the owner and then running [`publish_fence`] (once for any number of
    /// owners): whether to ring this owner's doorbell. Same answer as [`needs_doorbell`](SleepFlag::needs_doorbell),
    /// without its fence.
    #[inline]
    pub fn needs_doorbell_fenced(&self) -> bool {
        self.sleeping.load(Ordering::Relaxed) && self.sleeping.swap(false, Ordering::Relaxed)
    }

    /// Whether the owner announced a sleep that has not ended (a snapshot, for diagnostics and tests).
    #[inline]
    pub fn is_sleeping(&self) -> bool {
        self.sleeping.load(Ordering::Relaxed)
    }
}

impl Default for SleepFlag {
    fn default() -> Self {
        Self::new()
    }
}

/// The waker's fence of the protocol (module docs), for a batch: after publishing work for any number of owners and
/// before asking each [`SleepFlag::needs_doorbell_fenced`]. A full (sequentially consistent) fence.
#[inline(always)]
pub fn publish_fence() {
    full_fence();
}
