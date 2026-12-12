//! Allocation-free wakers: the `RawWaker` data word encodes (core, task index, generation), and the vtable sends the
//! wake to the [`Runtime`], which finds the executor of that core. Cloning copies the word, dropping does nothing.

use core::{
    marker::PhantomData,
    task::{RawWaker, RawWakerVTable, Waker},
};

/// What an executor needs from its environment to deliver wakes. Implemented by the kernel (per-CPU data through GS,
/// IPIs) and by host tests (thread-locals). Every method may be called from any core, at any time a `Waker` exists
/// (but not from an interrupt handler that interrupted the executor on its own core).
pub trait Runtime: 'static {
    /// The index of the calling core (`< MAX_CORES`).
    fn current_core() -> usize;
    /// Delivers a wake on the calling core: call [`Executor::wake_local`](crate::Executor::wake_local) on this core's
    /// executor (do nothing if it has none). `index` may be [`ROOT_INDEX`].
    fn wake_local(index: usize, generation: u64);
    /// Delivers a wake for core `core`'s executor from another core: call [`Inbox::wake`](crate::Inbox::wake) on that
    /// core's inbox, then ring its doorbell if [`SleepFlag::needs_doorbell`](crate::SleepFlag::needs_doorbell) says so
    /// (do nothing if the core has no executor). `index` may be [`ROOT_INDEX`].
    fn wake_remote(core: usize, index: usize, generation: u64);
}

const CORE_BITS: u32 = 8;
const INDEX_BITS: u32 = 16;
const GENERATION_BITS: u32 = usize::BITS - CORE_BITS - INDEX_BITS;

const _: () = assert!(usize::BITS == 64, "the waker word packs 8 + 16 + 40 bits");

/// Cores a waker can name.
pub const MAX_CORES: usize = 1 << CORE_BITS;
/// The largest task generation a waker can carry. A slot that reaches it is retired instead of reused (at a million
/// reuses of one slot per second, after 12 days).
pub const MAX_GENERATION: u64 = (1 << GENERATION_BITS) - 1;
/// The task index of a `block_on` root future's waker (not a slot;
/// [`Executor::root_waker`](crate::Executor::root_waker)).
pub const ROOT_INDEX: usize = (1 << INDEX_BITS) - 1;

#[inline(always)]
const fn encode(core: usize, index: usize, generation: u64) -> usize {
    core | (index << CORE_BITS) | ((generation as usize) << (CORE_BITS + INDEX_BITS))
}

/// The (core, task index, generation) a waker word names.
#[inline(always)]
pub const fn decode(word: usize) -> (usize, usize, u64) {
    (word & (MAX_CORES - 1), (word >> CORE_BITS) & ((1 << INDEX_BITS) - 1), (word >> (CORE_BITS + INDEX_BITS)) as u64)
}

/// The waker for task `index` (generation `generation`) of core `core`'s executor.
///
/// # Panics
///
/// In debug builds, if a field does not fit its bits (`core < MAX_CORES`, `index <= ROOT_INDEX`,
/// `generation <= MAX_GENERATION`); the executor guarantees that for the wakers it makes.
#[inline]
pub fn waker<R: Runtime>(core: usize, index: usize, generation: u64) -> Waker {
    debug_assert!(core < MAX_CORES && index <= ROOT_INDEX && generation <= MAX_GENERATION);
    let data = core::ptr::without_provenance::<()>(encode(core, index, generation));
    // SAFETY: the vtable's functions uphold the `RawWaker` contract: `clone` returns a waker with the same data and
    // vtable, `wake`/`wake_by_ref` only decode the word and call the `Runtime` (thread-safe by its contract), and
    // `drop` has nothing to release. The data is a plain integer, never dereferenced, so it is valid on every thread.
    unsafe { Waker::new(data, &VTable::<R>::VTABLE) }
}

struct VTable<R>(PhantomData<R>);

impl<R: Runtime> VTable<R> {
    const VTABLE: RawWakerVTable = RawWakerVTable::new(Self::clone, Self::wake, Self::wake, Self::drop);

    fn clone(data: *const ()) -> RawWaker {
        RawWaker::new(data, &Self::VTABLE)
    }

    fn wake(data: *const ()) {
        let (core, index, generation) = decode(data.addr());
        if core == R::current_core() {
            R::wake_local(index, generation);
        } else {
            R::wake_remote(core, index, generation);
        }
    }

    fn drop(_: *const ()) {}
}
