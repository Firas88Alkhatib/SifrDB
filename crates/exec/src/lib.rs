//! The hardware-independent core of SifrDB's per-core reactor (roadmap 2.3, ADR 0005): a minimal async executor that
//! never allocates, plus the pieces a per-core run loop needs around it.
//!
//! - [`Executor<R, TASKS, SLOT>`]: a fixed table of `TASKS` task slots. A spawned future is stored **inline** in a
//!   slot of `SLOT` bytes (spawn fails with [`SpawnError::TooBig`] if it does not fit, [`SpawnError::Full`] if no slot
//!   is free; the future is handed back). Completing a task drops its future and frees its slot; dropping the
//!   executor drops every pending future. The ready queue is an intrusive FIFO list through the slots (no allocation,
//!   no bound beyond `TASKS`); a task woken while it is being polled is queued again once, after the poll returns.
//! - Wakers ([`Runtime`]): a `Waker`'s data is one word encoding (core, task index, generation), so it needs no
//!   allocation or reference count, cloning and dropping it is free, and a waker for a slot that was freed and reused
//!   (a newer generation) does nothing. A wake on the owner core goes straight to its ready queue (no atomics); a wake
//!   from another core goes to the owner's [`Inbox`] (lock-free, a two-level atomic bitmap), which the owner drains.
//! - [`SleepFlag`]: the owner's "about to sleep" flag and the doorbell rule, so a wake is never lost and a running
//!   owner gets no doorbell.
//! - [`TimerHeap<T, N>`]: a fixed-capacity indexed binary min-heap of deadlines (`next_deadline`, expiry in deadline
//!   order, FIFO among equal deadlines, cancellation).
//!
//! # Threading model
//!
//! One executor per core, used only by its core (it is `!Send` and `!Sync`); only its [`Inbox`] is shared. The kernel
//! implements [`Runtime`] (which core runs, where each core's executor and inbox are, how to ring a doorbell); host
//! tests implement it with thread-locals. Executor methods take `self: Pin<&Self>`: the futures live inside it, so
//! it must not move once a task was spawned (the kernel leaks it: `Pin::static_ref`).
//!
//! Not for interrupt handlers: a local wake, spawn or poll from a handler that interrupted the executor on the same
//! core would see its ready queue half updated.

#![cfg_attr(not(test), no_std)]

mod doorbell;
mod executor;
mod inbox;
mod sync;
mod timers;
mod waker;

pub use doorbell::{SleepFlag, publish_fence};
pub use executor::{Executor, MAX_ALIGN, SpawnError, TaskId};
pub use inbox::{Inbox, MAX_TASKS};
pub use timers::{TimerHeap, TimerId};
pub use waker::{MAX_CORES, MAX_GENERATION, ROOT_INDEX, Runtime, decode, waker};

// Compile-time limits, as `compile_fail` doctests (test-only: never compiled into the crate).
#[cfg(doctest)]
mod compile_fail;

// The unit tests use the real atomics; under loom only `tests/loom.rs` runs.
#[cfg(all(test, not(loom)))]
mod tests;
