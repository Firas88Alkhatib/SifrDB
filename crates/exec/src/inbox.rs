//! The remote-wake inbox of one executor: other cores mark tasks woken here, the owner core drains the marks into its
//! ready queue. Lock-free and allocation-free: a two-level bitmap (a summary word, one bit per group of 64 tasks, over
//! 64 group words) plus, per task, the largest generation woken since the last drain.
//!
//! # Memory ordering
//!
//! A waker writes, in order: `generations[i]` (`fetch_max`), the task's bit in its group word (`fetch_or`, Release),
//! the group's bit in `summary` (`fetch_or`, Release). The owner swaps `summary` to 0 (Acquire), then each marked group
//! word (Acquire), then each marked task's generation (Acquire). The Release on `summary` pairs with the owner's
//! Acquire swap of it, so a drain that sees a group bit also sees the task bits and generations written before it (or
//! newer ones). A mark the owner misses because it raced with the swap stays set for the next drain. A generation
//! already taken by an earlier drain reads as 0 and is skipped (the wake was delivered then).
//!
//! `fetch_max` keeps the newest generation when a stale waker (an older task in the same slot) and a current one race:
//! generations of a slot only grow, so the current one wins and the stale one is lost, which is the point.
//!
//! `summary` is the last write of a wake, so it is what the sleep protocol checks ([`Inbox::is_empty`] after
//! [`SleepFlag::announce`](crate::SleepFlag::announce)).

use crate::{
    sync::{AtomicBool, AtomicU64, Ordering},
    waker::ROOT_INDEX,
};

/// Most tasks an executor (and its inbox) can have: one summary word of 64 groups of 64.
pub const MAX_TASKS: usize = 64 * 64;
const GROUPS: usize = MAX_TASKS / 64;

/// The remote-wake inbox of an executor with `TASKS` task slots. `Sync`: any core may call [`wake`](Inbox::wake);
/// only the owner drains it. `summary` (written by every remote waker) starts on its own 128-byte block, away from the
/// owner's data.
#[repr(C, align(128))]
pub struct Inbox<const TASKS: usize> {
    /// Bit `g`: group word `g` may have marks.
    summary: AtomicU64,
    /// A remote wake of the `block_on` root future ([`ROOT_INDEX`]).
    root: AtomicBool,
    /// Bit `i % 64` of word `i / 64`: task `i` was woken from another core.
    groups: Groups,
    /// Per task: the largest generation woken since the last drain, 0 for none (generations start at 1).
    generations: [AtomicU64; TASKS],
}

#[repr(C, align(128))]
struct Groups([AtomicU64; GROUPS]);

impl<const TASKS: usize> Inbox<TASKS> {
    const CHECK: () = assert!(TASKS <= MAX_TASKS, "an inbox holds at most MAX_TASKS tasks");

    /// An empty inbox.
    pub fn new() -> Self {
        let () = Self::CHECK;
        Inbox {
            summary: AtomicU64::new(0),
            root: AtomicBool::new(false),
            groups: Groups(core::array::from_fn(|_| AtomicU64::new(0))),
            generations: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// Initializes an empty inbox in `place` without building it on the stack (a `MAX_TASKS` inbox is 33 KiB; a
    /// debug build, or miri, would copy it several times). Returns it.
    pub fn init_in_place(place: &mut core::mem::MaybeUninit<Self>) -> &mut Self {
        let () = Self::CHECK;
        let p = place.as_mut_ptr();
        // SAFETY: `p` is valid for writes of `Self` (from `place`); every field is written once through a raw pointer
        // to it (the arrays element by element), without references to uninitialized data, so `place` is then fully
        // initialized.
        unsafe {
            core::ptr::addr_of_mut!((*p).summary).write(AtomicU64::new(0));
            core::ptr::addr_of_mut!((*p).root).write(AtomicBool::new(false));
            let groups = core::ptr::addr_of_mut!((*p).groups.0).cast::<AtomicU64>();
            for g in 0..GROUPS {
                groups.add(g).write(AtomicU64::new(0));
            }
            let generations = core::ptr::addr_of_mut!((*p).generations).cast::<AtomicU64>();
            for i in 0..TASKS {
                generations.add(i).write(AtomicU64::new(0));
            }
            place.assume_init_mut()
        }
    }

    /// Marks task `index`, generation `generation`, as woken (any core). `index == ROOT_INDEX` marks the root future.
    /// An index outside the table is ignored. Does not ring a doorbell: the caller then asks the owner's
    /// [`SleepFlag`](crate::SleepFlag).
    #[inline]
    pub fn wake(&self, index: usize, generation: u64) {
        if index == ROOT_INDEX {
            self.root.store(true, Ordering::Release);
            // The owner only looks at `summary`, so set a bit there too (group 0's: a drain then finds the root flag
            // and, if no task of group 0 was woken, an empty group word).
            self.summary.fetch_or(1, Ordering::Release);
            return;
        }
        let Some(slot) = self.generations.get(index) else { return };
        slot.fetch_max(generation, Ordering::Release);
        self.groups.0[index / 64].fetch_or(1 << (index % 64), Ordering::Release);
        self.summary.fetch_or(1 << (index / 64), Ordering::Release);
    }

    /// Whether no remote wake is waiting (one load; the owner's re-check before it sleeps).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.summary.load(Ordering::Relaxed) == 0
    }

    /// Owner only: takes every pending mark and calls `task(index, generation)` for each, in index order, and
    /// `root()` once if the root was woken. Returns how many marks it took (root included). One load when empty.
    #[inline]
    pub fn drain(&self, mut task: impl FnMut(usize, u64), root: impl FnOnce()) -> usize {
        if self.summary.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let mut taken = 0;
        // Acquire: pairs with the Release `fetch_or`s of `summary` (see the module docs).
        let mut summary = self.summary.swap(0, Ordering::Acquire);
        if self.root.load(Ordering::Relaxed) && self.root.swap(false, Ordering::Acquire) {
            root();
            taken += 1;
        }
        while summary != 0 {
            let group = summary.trailing_zeros() as usize;
            summary &= summary - 1;
            let mut word = self.groups.0[group].swap(0, Ordering::Acquire);
            while word != 0 {
                let index = group * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                let Some(slot) = self.generations.get(index) else { continue };
                let generation = slot.swap(0, Ordering::Acquire);
                if generation != 0 {
                    task(index, generation);
                    taken += 1;
                }
            }
        }
        taken
    }
}

impl<const TASKS: usize> Default for Inbox<TASKS> {
    fn default() -> Self {
        Self::new()
    }
}
