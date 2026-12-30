//! The kernel heap (roadmap 7.1b): `crates/heap`'s per-core heap as the global allocator, with LLFree as its page
//! source. Small blocks (up to 64 KiB) come from this core's own chunks without a lock or an atomic read-modify-write;
//! a block freed on another core goes back through its owner's lock-free remote-free stack; larger blocks are page runs
//! of LLFree (up to its largest order, 64 MiB). Runs of 64 KiB to 1 MiB (large values, request buffers) go to the
//! freeing core's run cache (up to 2 MiB per core) and are handed out again from there; other runs are taken and given
//! back per allocation. There is no fixed heap: memory is taken from LLFree on demand and given back when chunks empty
//! (crate docs: one spare chunk per core).
//!
//! # Remote frees wait for their owner
//!
//! Blocks freed on another core wait on the owner's remote stacks until the owner allocates that class again or calls
//! [`collect`]; the reactor collects before a core sleeps. A core without a reactor (an AP in the `call::serve` idle
//! loop, e.g. while the KV service is not started) never collects: what other cores free to it stays there (counted
//! as used by its spans) until it allocates that class again.
//!
//! # Which core
//!
//! Every call reads the core's index from `gs:[0]` (one instruction, [`crate::cpu::current_cpu_index`]): GS points at
//! this core's `CpuEntry` from `init_cpu_map` on the boot CPU and from the start of `ap_init` on an AP, and at its
//! `PerCPU` after `per_cpu_init`; both start with the index. No bootstrap heap is needed: the boot CPU's GS is set
//! before `memory::init`, and an AP allocates nothing before `set_cpu_id`. Before [`init`] (no LLFree yet) every
//! allocation fails (null, so the alloc error handler panics); after it, all cores use their own heaps.
//!
//! # Interrupt handlers
//!
//! A core's heap state is owner-only and not re-entrant, so **interrupt handlers must not allocate or free** (one that
//! interrupted the heap on the same core would corrupt it; every heap call checks a per-core flag and panics on the
//! re-entry instead, `kernel/tests/heap_reentry.rs`). Today's
//! handlers (`cpu/idt.rs`) only count, EOI and wake; the fatal ones panic, and the panic path formats into the serial
//! port without allocating.

use core::{
    alloc::{GlobalAlloc, Layout},
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};

use heap::{CHUNK_SIZE, Heap, Source};
use x86_64::VirtAddr;

use crate::{
    cpu::{current_cpu_index, smp::call::MAX_CPUS},
    memory::{
        frame_allocator::get_frame_allocator,
        mapping::{get_phys_offset, phys_to_virt_mut, virt_to_phys},
    },
};

/// The heap's page source: LLFree, reached through the physical-memory window.
struct Frames;

// SAFETY: LLFree hands out each order-`n` block once until it is freed, its frame index aligned to `2^n` over a 2 MiB
// aligned base (physical alignment `min(size, 2 MiB)`, `frame_allocator`), and `init` checks the window offset is 2 MiB
// aligned, so the virtual address has the alignment `Source` asks for. Its frames are mapped read-write through the
// window, and LLFree is safe to call from every core at once.
unsafe impl Source for Frames {
    const MAX_ORDER: u32 = llfree::TREE_ORDER as u32;

    #[inline]
    fn alloc_pages(&self, order: u32) -> *mut u8 {
        #[cfg(test)]
        if live::recording() && live::refused() {
            return null_mut();
        }
        match get_frame_allocator().allocate_order(order as usize) {
            Some(phys) => {
                #[cfg(test)]
                if live::recording() {
                    live::insert(phys.as_u64(), order);
                }
                phys_to_virt_mut(phys)
            }
            None => null_mut(),
        }
    }

    #[inline]
    unsafe fn free_pages(&self, ptr: *mut u8, order: u32) {
        let phys = virt_to_phys(VirtAddr::from_ptr(ptr));
        #[cfg(test)]
        if live::recording() {
            live::remove(phys.as_u64(), order);
        }
        // SAFETY: `ptr` came from `alloc_pages(order)`, i.e. `allocate_order(order)` at `phys`, and is unused (caller).
        unsafe { get_frame_allocator().deallocate_order(phys, order as usize) }
    }
}

static HEAP: Heap<Frames, MAX_CPUS> = Heap::new(Frames);

/// Set by [`init`] once LLFree is up; until then every allocation fails.
static READY: AtomicBool = AtomicBool::new(false);

#[global_allocator]
static ALLOCATOR: KernelAllocator = KernelAllocator;

/// The kernel's global allocator: [`HEAP`] on the calling core, plus (lib unit-test builds only) a per-core count of
/// allocations and live bytes, so tests can prove a code path allocates nothing ([`allocations`], [`live_bytes`]).
struct KernelAllocator;

// SAFETY: every call passes the calling core's index (module docs: GS points at this core's `CpuEntry` or `PerCPU`
// whenever the heap is ready), each core runs one thread of control, and nothing re-enters the heap on a core
// (interrupt handlers do not allocate, module docs), which is `Heap`'s contract; `Heap` returns blocks that fit the
// layout or null.
unsafe impl GlobalAlloc for KernelAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !READY.load(Ordering::Relaxed) {
            return null_mut();
        }
        let core = current_cpu_index();
        #[cfg(test)]
        {
            count_allocation(core);
            if live::size_refused(core, layout.size()) {
                return null_mut();
            }
        }
        // SAFETY: module docs (the impl's comment).
        track(unsafe { HEAP.alloc(core, layout) }, layout.size(), 0, core)
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !READY.load(Ordering::Relaxed) {
            return null_mut();
        }
        let core = current_cpu_index();
        #[cfg(test)]
        count_allocation(core);
        // SAFETY: as above.
        track(unsafe { HEAP.alloc_zeroed(core, layout) }, layout.size(), 0, core)
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let core = current_cpu_index();
        track(ptr, 0, layout.size(), core);
        // SAFETY: as above; `ptr` came from this allocator with `layout` (caller).
        unsafe { HEAP.dealloc(core, ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let core = current_cpu_index();
        #[cfg(test)]
        count_allocation(core);
        // SAFETY: as above.
        track(unsafe { HEAP.realloc(core, ptr, layout, new_size) }, new_size, layout.size(), core)
    }
}

/// Makes the heap usable on every core. After LLFree (`frame_allocator::init`); the boot CPU's GS already points at
/// its `CpuEntry` (`init_cpu_map`).
pub fn init() -> Result<(), &'static str> {
    // A chunk's header is found by rounding a block's virtual address down to 2 MiB.
    if !get_phys_offset().as_u64().is_multiple_of(CHUNK_SIZE as u64) {
        return Err("heap: the physical-memory window is not 2 MiB aligned");
    }
    READY.store(true, Ordering::Release);
    Ok(())
}

/// Takes back the blocks other cores freed to this core (every class): what they empty goes back to LLFree. Cheap when
/// none are waiting (one load per class); the reactor calls it before a core sleeps, so memory freed remotely is not
/// stuck on a core that stopped allocating those sizes.
pub fn collect() {
    if READY.load(Ordering::Relaxed) {
        // SAFETY: module docs (the `GlobalAlloc` impl's comment): we are this core, not inside the heap.
        unsafe { HEAP.collect(current_cpu_index()) }
    }
}

/// Lib unit-test builds: [`collect`], then gives back this core's empty spans and chunks (the spare too).
#[cfg(test)]
pub fn trim() {
    // SAFETY: as in `collect`.
    unsafe { HEAP.trim(current_cpu_index()) }
}

/// Lib unit-test builds: what this core's heap holds.
#[cfg(test)]
pub fn stats() -> heap::CoreStats {
    // SAFETY: as in `collect`.
    unsafe { HEAP.stats(current_cpu_index()) }
}

/// Allocations (`alloc`, `alloc_zeroed`, `realloc`) per core, one 128-byte block each (lib unit-test builds).
#[cfg(test)]
static ALLOCATIONS: [PaddedCounter; MAX_CPUS] =
    [const { PaddedCounter(core::sync::atomic::AtomicU64::new(0)) }; MAX_CPUS];

#[cfg(test)]
#[repr(align(128))]
struct PaddedCounter(core::sync::atomic::AtomicU64);

#[cfg(test)]
#[inline]
fn count_allocation(core: usize) {
    if !live::recording() {
        return;
    }
    if let Some(counter) = ALLOCATIONS.get(core) {
        // Only this core writes its counter: a plain load and store, no locked instruction.
        counter.0.store(counter.0.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }
}

/// Returns `p`; lib unit-test builds also count `added` bytes in and `freed` out on `core` if `p` is not null
/// ([`live_bytes`]).
#[inline(always)]
fn track(p: *mut u8, added: usize, freed: usize, core: usize) -> *mut u8 {
    #[cfg(test)]
    count_live(!p.is_null(), added, freed, core);
    #[cfg(not(test))]
    let _ = (added, freed, core);
    p
}

/// Heap bytes requested minus bytes freed, per core (lib unit-test builds; wrapping: only differences mean anything).
#[cfg(test)]
static LIVE_BYTES: [PaddedCounter; MAX_CPUS] =
    [const { PaddedCounter(core::sync::atomic::AtomicU64::new(0)) }; MAX_CPUS];

/// Counts `added` bytes in and `freed` bytes out on `core`, if `ok` (the allocation succeeded).
#[cfg(test)]
#[inline]
fn count_live(ok: bool, added: usize, freed: usize, core: usize) {
    if !live::recording() {
        return;
    }
    // Only this core writes its counter: a plain load and store.
    if let (true, Some(counter)) = (ok, LIVE_BYTES.get(core)) {
        let v = counter.0.load(Ordering::Relaxed);
        let v = v.wrapping_add(added as u64).wrapping_sub(freed as u64);
        counter.0.store(v, Ordering::Relaxed);
    }
}

/// Heap bytes core `cpu` allocated minus those it freed, as a wrapping counter (lib unit-test builds): a test compares
/// two readings to prove a window on a core frees what it allocates (e.g. values given back by their loans).
#[cfg(test)]
pub fn live_bytes(cpu: usize) -> u64 {
    LIVE_BYTES.get(cpu).map_or(0, |c| c.0.load(Ordering::Relaxed))
}

/// Heap allocations made on core `cpu` so far (lib unit-test builds): a test reads it before and after a window to
/// prove the window allocates nothing. Exact for the core it runs on; for another core, a snapshot.
#[cfg(test)]
pub fn allocations(cpu: usize) -> u64 {
    ALLOCATIONS.get(cpu).map_or(0, |c| c.0.load(Ordering::Relaxed))
}

/// Lib unit-test builds: the page runs the heap holds from LLFree (chunks and large blocks), so tests can tell heap
/// memory from other LLFree memory, and a switch that makes this core's heap refuse new page runs (out-of-memory
/// tests). All of it, and the allocation counters, can be switched off ([`live::Unrecorded`]) so the measurements
/// time the production path.
#[cfg(test)]
pub mod live {
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use crate::cpu::{current_cpu_index, smp::call::MAX_CPUS};

    /// Open-addressing table of live runs: `phys | order` (phys is page aligned, so the order fits the low bits);
    /// 0 empty, `TOMBSTONE` removed.
    const SLOTS: usize = 1 << 14;
    const TOMBSTONE: u64 = u64::MAX;
    static RUNS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    /// Set if a run could not be recorded (the table was full): answers are then unreliable.
    static OVERFLOW: AtomicBool = AtomicBool::new(false);
    static REFUSE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
    /// The test bookkeeping runs (on unless an [`Unrecorded`] is alive).
    static RECORDING: AtomicBool = AtomicBool::new(true);

    /// Whether the test bookkeeping (this table, the refusal switch, the allocation counters) runs.
    #[inline(always)]
    pub(super) fn recording() -> bool {
        RECORDING.load(Ordering::Relaxed)
    }

    /// While alive, the heap runs without test bookkeeping: no table updates, no refusal, no allocation counts (the
    /// measurements). Made and dropped on one core with every other core idle; the caller trims every core it used
    /// before both (runs the table recorded and freed while it is off would stay in the table, runs taken while it
    /// is off and still held are missing from it).
    pub struct Unrecorded(());

    impl Unrecorded {
        #[allow(clippy::new_without_default)] // A guard: made on purpose, not by default.
        pub fn new() -> Unrecorded {
            RECORDING.store(false, Ordering::SeqCst);
            Unrecorded(())
        }
    }

    impl Drop for Unrecorded {
        fn drop(&mut self) {
            RECORDING.store(true, Ordering::SeqCst);
        }
    }

    fn slot_of(phys: u64) -> usize {
        ((phys >> 12).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - SLOTS.trailing_zeros())) as usize
    }

    pub(super) fn insert(phys: u64, order: u32) {
        let v = phys | u64::from(order);
        let start = slot_of(phys);
        for i in 0..SLOTS {
            let slot = &RUNS[(start + i) % SLOTS];
            let cur = slot.load(Ordering::Relaxed);
            if (cur == 0 || cur == TOMBSTONE)
                && slot.compare_exchange(cur, v, Ordering::AcqRel, Ordering::Relaxed).is_ok()
            {
                return;
            }
        }
        OVERFLOW.store(true, Ordering::Relaxed);
    }

    pub(super) fn remove(phys: u64, order: u32) {
        let v = phys | u64::from(order);
        let start = slot_of(phys);
        for i in 0..SLOTS {
            let slot = &RUNS[(start + i) % SLOTS];
            match slot.load(Ordering::Relaxed) {
                0 => break,
                cur if cur == v && slot.compare_exchange(v, TOMBSTONE, Ordering::AcqRel, Ordering::Relaxed).is_ok() => {
                    return;
                }
                _ => {}
            }
        }
        // Not found: a run taken while the bookkeeping was off ([`Unrecorded`]).
    }

    /// Whether this core's heap refuses new page runs.
    #[inline]
    pub(super) fn refused() -> bool {
        REFUSE.get(current_cpu_index()).is_some_and(|r| r.load(Ordering::Relaxed))
    }

    /// Makes this core's heap refuse new page runs (chunks and large blocks) until the guard drops: blocks of its
    /// existing spans are still handed out, nothing larger than 64 KiB is (the core's run cache is emptied first, so
    /// it serves none either).
    pub fn refuse_pages() -> RefuseGuard {
        super::trim();
        let core = current_cpu_index();
        set_refused(core, true);
        RefuseGuard(core)
    }

    /// Makes core `cpu`'s heap refuse new page runs (`on`) or serve them again; seen by `cpu`'s next allocation that
    /// needs one (callers order it with a `run_on` to `cpu` or another synchronizing step). `cpu`'s run cache still
    /// serves runs of 64 KiB to 1 MiB (trim `cpu` first if that matters).
    pub fn set_refused(cpu: usize, on: bool) {
        REFUSE[cpu].store(on, Ordering::Release);
    }

    /// Per core: the size (`Layout::size`) whose `alloc`s fail (0: none), and how many failed.
    static REFUSE_SIZE: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
    static SIZES_REFUSED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

    /// Test hook: every `alloc` of exactly `size` bytes on core `cpu` fails until this is called with 0, so a test can
    /// fail one chosen allocation of a path. `size` must be one that only fallible allocations ask for.
    pub fn refuse_size(cpu: usize, size: usize) {
        REFUSE_SIZE[cpu].store(size, Ordering::SeqCst);
    }

    /// How many allocations [`refuse_size`] failed on core `cpu` so far.
    pub fn sizes_refused(cpu: usize) -> u64 {
        SIZES_REFUSED[cpu].load(Ordering::SeqCst)
    }

    #[inline]
    pub(super) fn size_refused(core: usize, size: usize) -> bool {
        let no = REFUSE_SIZE.get(core).is_some_and(|r| r.load(Ordering::Relaxed) == size && size != 0);
        if no {
            SIZES_REFUSED[core].fetch_add(1, Ordering::Relaxed);
        }
        no
    }

    pub struct RefuseGuard(usize);

    impl Drop for RefuseGuard {
        fn drop(&mut self) {
            REFUSE[self.0].store(false, Ordering::Relaxed);
        }
    }

    /// Every live run `(phys start, bytes)` the table holds (a snapshot); panics if the table overflowed.
    fn runs() -> impl Iterator<Item = (u64, u64)> {
        assert!(!OVERFLOW.load(Ordering::Relaxed), "the heap's test table of live runs overflowed");
        RUNS.iter().filter_map(|s| match s.load(Ordering::Acquire) {
            0 | TOMBSTONE => None,
            v => Some((v & !0xFFF, 4096u64 << (v & 0xFFF))),
        })
    }

    /// Whether physical `[start, start + len)` overlaps a page run the heap holds.
    pub fn overlaps(start: u64, len: u64) -> bool {
        runs().any(|(s, n)| start < s + n && s < start + len)
    }

    /// Whether physical `[start, start + len)` lies inside one page run the heap holds.
    pub fn contains(start: u64, len: u64) -> bool {
        runs().any(|(s, n)| s <= start && start + len <= s + n)
    }
}

#[cfg(test)]
mod tests;
