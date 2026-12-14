use core::slice;

use buddy_slab_allocator::eii::{slab_pool_impl, virt_to_phys_impl};
use buddy_slab_allocator::{GlobalAllocator, PerCpuSlab, SlabPoolTrait, SlabTrait};
use spin::Once;
use x86_64::VirtAddr;
use x86_64::structures::paging::{PageSize, Size4KiB};

use crate::memory::frame_allocator::get_frame_allocator;
use crate::{
    acpi::get_cpu_count,
    cpu::get_cpu_id,
    memory::{boot_frame_allocator::BootFrameAllocator, mapping::phys_to_virt_mut},
};

const PAGE_SIZE: usize = Size4KiB::SIZE as usize;
const HEAP_ORDER: usize = 14; // 2^14 × 4 KiB = 64 MiB
const HEAP_SIZE: usize = (1 << HEAP_ORDER) * PAGE_SIZE;

// The heap's locks (`buddy` and each `PerCpuSlab`) are `ax_kspin::SpinRaw`, which is a real lock only with
// `ax-kspin`'s `smp` feature (the kernel's `Cargo.toml` enables it): without it the lock's `AtomicBool` is compiled
// out. Fails the build if that happens. (`ax-kspin`'s `lockdep` feature also adds state to the lock, so with `lockdep`
// on this check alone would not catch a missing `smp`; keep `lockdep` off or check the feature another way.) The
// `ax-kspin` version in `Cargo.toml` must stay the one `buddy-slab-allocator` requires, or the feature lands on a
// second copy of the crate and this checks the wrong one.
const _: () = assert!(
    size_of::<ax_kspin::SpinRaw<()>>() >= size_of::<core::sync::atomic::AtomicBool>(),
    "ax-kspin without `smp`: the heap is not SMP-safe"
);

#[global_allocator]
static ALLOCATOR: KernelAllocator = KernelAllocator(GlobalAllocator::new());

/// The kernel's global allocator: `buddy-slab-allocator`'s, plus (lib unit-test builds only) a per-core count of
/// allocations, so tests can prove a code path allocates nothing ([`allocations`]). Every other build forwards
/// directly.
struct KernelAllocator(GlobalAllocator<PAGE_SIZE>);

// SAFETY: every method forwards to `GlobalAllocator`'s `GlobalAlloc` implementation (named explicitly: it also has
// inherent methods of the same names), with the same arguments; the test-only counter has no effect on the memory
// handed out.
unsafe impl core::alloc::GlobalAlloc for KernelAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        #[cfg(test)]
        count_allocation();
        // SAFETY: forwarded from the caller.
        track(unsafe { core::alloc::GlobalAlloc::alloc(&self.0, layout) }, layout.size(), 0)
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: core::alloc::Layout) -> *mut u8 {
        #[cfg(test)]
        count_allocation();
        // SAFETY: forwarded from the caller.
        track(unsafe { core::alloc::GlobalAlloc::alloc_zeroed(&self.0, layout) }, layout.size(), 0)
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        track(ptr, 0, layout.size());
        // SAFETY: forwarded from the caller.
        unsafe { core::alloc::GlobalAlloc::dealloc(&self.0, ptr, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: core::alloc::Layout, new_size: usize) -> *mut u8 {
        #[cfg(test)]
        count_allocation();
        // SAFETY: forwarded from the caller.
        track(unsafe { core::alloc::GlobalAlloc::realloc(&self.0, ptr, layout, new_size) }, new_size, layout.size())
    }
}

/// Allocations (`alloc`, `alloc_zeroed`, `realloc`) per core, one 128-byte block each (lib unit-test builds).
#[cfg(test)]
static ALLOCATIONS: [PaddedCounter; crate::cpu::smp::call::MAX_CPUS] =
    [const { PaddedCounter(core::sync::atomic::AtomicU64::new(0)) }; crate::cpu::smp::call::MAX_CPUS];

#[cfg(test)]
#[repr(align(128))]
struct PaddedCounter(core::sync::atomic::AtomicU64);

#[cfg(test)]
#[inline]
fn count_allocation() {
    // The heap already needs GS (its per-CPU slab is picked by `get_cpu_id`), so this works wherever allocation does.
    if let Some(counter) = ALLOCATIONS.get(get_cpu_id()) {
        // Only this core writes its counter: a plain load and store, no locked instruction.
        counter
            .0
            .store(counter.0.load(core::sync::atomic::Ordering::Relaxed) + 1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Returns `p`; lib unit-test builds also count `added` bytes in and `freed` out on this core if `p` is not null
/// ([`live_bytes`]).
#[inline(always)]
fn track(p: *mut u8, added: usize, freed: usize) -> *mut u8 {
    #[cfg(test)]
    count_live(!p.is_null(), added, freed);
    #[cfg(not(test))]
    let _ = (added, freed);
    p
}

/// Heap bytes requested minus bytes freed, per core (lib unit-test builds; wrapping: only differences mean anything).
#[cfg(test)]
static LIVE_BYTES: [PaddedCounter; crate::cpu::smp::call::MAX_CPUS] =
    [const { PaddedCounter(core::sync::atomic::AtomicU64::new(0)) }; crate::cpu::smp::call::MAX_CPUS];

/// Counts `added` bytes in and `freed` bytes out on this core, if `ok` (the allocation succeeded).
#[cfg(test)]
#[inline]
fn count_live(ok: bool, added: usize, freed: usize) {
    // Only this core writes its counter: a plain load and store.
    if let (true, Some(counter)) = (ok, LIVE_BYTES.get(get_cpu_id())) {
        let v = counter.0.load(core::sync::atomic::Ordering::Relaxed);
        let v = v.wrapping_add(added as u64).wrapping_sub(freed as u64);
        counter.0.store(v, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Heap bytes core `cpu` allocated minus those it freed, as a wrapping counter (lib unit-test builds): a test compares
/// two readings to prove a window on a core frees what it allocates (e.g. values given back by their loans).
#[cfg(test)]
pub fn live_bytes(cpu: usize) -> u64 {
    LIVE_BYTES.get(cpu).map_or(0, |c| c.0.load(core::sync::atomic::Ordering::Relaxed))
}

/// Heap allocations made on core `cpu` so far (lib unit-test builds): a test reads it before and after a window to
/// prove the window allocates nothing. Exact for the core it runs on; for another core, a snapshot.
#[cfg(test)]
pub fn allocations(cpu: usize) -> u64 {
    ALLOCATIONS.get(cpu).map_or(0, |c| c.0.load(core::sync::atomic::Ordering::Relaxed))
}

/// One slab per CPU, indexed by the core index from the CPU map (0 = BSP).
struct SlabPool {
    slabs: &'static [PerCpuSlab<PAGE_SIZE>],
}

impl SlabPoolTrait for SlabPool {
    fn current_slab(&self) -> &dyn SlabTrait {
        &self.slabs[get_cpu_id()]
    }

    fn owner_slab(&self, cpu_idx: usize) -> &dyn SlabTrait {
        &self.slabs[cpu_idx]
    }
}

static SLAB_POOL: Once<SlabPool> = Once::new();

// Platform hooks the allocator calls back into.
#[virt_to_phys_impl]
fn virt_to_phys(vaddr: usize) -> usize {
    crate::memory::mapping::virt_to_phys(VirtAddr::new(vaddr as u64)).as_u64() as usize
}

#[slab_pool_impl]
fn slab_pool() -> &'static dyn SlabPoolTrait {
    SLAB_POOL.get().expect("Slab pool not initialized")
}

pub fn init_slap_bool(bfa: &mut BootFrameAllocator) -> Result<(), &'static str> {
    let cpu_count = get_cpu_count()?;
    let slabs = bfa.alloc_slice::<PerCpuSlab<PAGE_SIZE>>(cpu_count).ok_or("Failed to allocate slab pool")?;

    for (i, slab) in slabs.iter_mut().enumerate() {
        slab.write(PerCpuSlab::new(i as u16));
    }

    // SAFETY: every element was initialized by the loop above.
    SLAB_POOL.call_once(|| SlabPool { slabs: unsafe { slabs.assume_init_mut() } });
    Ok(())
}

/// Start of the heap's physical range (`HEAP_SIZE` bytes; tests check other allocations stay out of it).
#[cfg(test)]
static HEAP_PHYS: Once<u64> = Once::new();

/// The heap's physical byte range `[start, end)`.
#[cfg(test)]
pub fn phys_range() -> (u64, u64) {
    let start = *HEAP_PHYS.get().expect("heap not initialized");
    (start, start + HEAP_SIZE as u64)
}

pub fn init() -> Result<(), &'static str> {
    let heap_phys = get_frame_allocator().allocate_order(HEAP_ORDER).ok_or("Failed to allocate heap memory")?;
    #[cfg(test)]
    HEAP_PHYS.call_once(|| heap_phys.as_u64());

    // SAFETY: the range was removed from a Usable region, so the heap owns it exclusively and forever,
    // and it is mapped through the physical-memory offset mapping.
    let heap = unsafe { slice::from_raw_parts_mut(phys_to_virt_mut::<u8>(heap_phys), HEAP_SIZE) };
    // SAFETY: `heap` is writable and stays valid for the kernel's lifetime (it's never returned to any allocator).
    unsafe { ALLOCATOR.0.init(heap) }.map_err(|_| "Failed to initialize heap allocator")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec::Vec};

    use super::PAGE_SIZE;
    use crate::{
        cpu::{cpu_count, get_cpu_id, smp::barrier::SpinBarrier, smp::call::run_on_all},
        time::Duration,
    };

    #[test_case]
    fn box_holds_its_value() {
        let a = Box::new(41u64);
        let b = Box::new(1u64);
        assert_ne!(&*a as *const u64, &*b as *const u64);
        assert_eq!(*a + *b, 42);
    }

    #[test_case]
    fn vec_grows_past_several_pages() {
        // 8 pages of u64s, pushed one by one so the buffer is reallocated several times.
        let n = 8 * PAGE_SIZE / size_of::<u64>();
        let mut v = Vec::new();
        let mut moves = 0;
        let mut buffer = v.as_ptr();
        for i in 0..n as u64 {
            v.push(i);
            if v.as_ptr() != buffer {
                moves += 1;
                buffer = v.as_ptr();
            }
        }
        assert_eq!(v.len(), n);
        // The first push allocates; any further move is a reallocation that had to copy the elements.
        assert!(moves > 1, "the buffer was never reallocated");
        assert!(v.iter().enumerate().all(|(i, &x)| x == i as u64), "elements were lost while growing");
    }

    #[test_case]
    fn many_small_allocations_are_freed_and_reused() {
        const N: usize = 2048;
        let mut previous: Vec<usize> = Vec::with_capacity(N);
        for round in 0..3u64 {
            let boxes: Vec<Box<u64>> = (0..N as u64).map(|i| Box::new(i ^ round)).collect();
            // Every allocation is distinct and still holds its own value.
            assert!(boxes.iter().enumerate().all(|(i, b)| **b == i as u64 ^ round));
            let mut addrs: Vec<usize> = boxes.iter().map(|b| &**b as *const u64 as usize).collect();
            addrs.sort_unstable();
            addrs.dedup();
            assert_eq!(addrs.len(), N, "two live boxes share an address");
            // The previous round's boxes were freed, so the allocator hands (some of) their memory out again.
            if round > 0 {
                assert!(addrs.iter().any(|a| previous.binary_search(a).is_ok()), "freed memory was never reused");
            }
            previous.clear();
            previous.extend_from_slice(&addrs);
            // `boxes` and `addrs` are freed here.
        }
    }

    #[test_case]
    fn large_allocation_of_one_mib() {
        const SIZE: usize = 1 << 20;
        let mut v = alloc::vec![0u8; SIZE];
        for (i, b) in v.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert!(v.iter().enumerate().all(|(i, &b)| b == i as u8));
        // Freed and allocated again.
        drop(v);
        let v = alloc::vec![0xA5u8; SIZE];
        assert!(v.iter().all(|&b| b == 0xA5));
    }

    /// All cores allocate at once; every allocation must be private to its core.
    static ROUND_BARRIER: SpinBarrier = SpinBarrier::new();

    /// One core's part: rounds of mixed-size allocations (slab classes and, above 2 KiB, the shared buddy allocator,
    /// including a burst of 8 KiB buffers) filled with a per-core pattern. A barrier before each allocation phase makes
    /// the cores hit the allocator at the same moment; a barrier after it has every core hold its memory while it is
    /// checked: memory handed to two cores at once would carry the other core's pattern (or corrupt the allocator).
    /// Returns 1 (participation).
    fn churn_heap(_: usize) -> u64 {
        const ROUNDS: u64 = 4;
        const BOXES: usize = 256;
        const VEC_SIZES: [usize; 8] = [1, 24, 100, 700, 2048, 3000, 9000, 70_000];
        const BURST: usize = 128;
        const BURST_SIZE: usize = 8 * 1024;
        let cores = cpu_count();
        let cpu = get_cpu_id() as u64;
        let timeout = Duration::from_secs(4);
        for round in 0..ROUNDS {
            let tag = (cpu << 56) | (round << 48);
            let byte = |i: usize| (cpu as u8) ^ (round as u8) ^ (i as u8).wrapping_mul(31);
            assert!(ROUND_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
            let burst: Vec<Vec<u8>> = (0..BURST).map(|i| alloc::vec![byte(i); BURST_SIZE]).collect();
            let boxes: Vec<Box<[u64; 3]>> = (0..BOXES as u64).map(|i| Box::new([tag | i, !(tag | i), i])).collect();
            let vecs: Vec<Vec<u8>> = VEC_SIZES.iter().enumerate().map(|(i, &len)| alloc::vec![byte(i); len]).collect();
            assert!(ROUND_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
            for (i, b) in boxes.iter().enumerate() {
                let i = i as u64;
                assert_eq!(**b, [tag | i, !(tag | i), i], "CPU {cpu}: box {i} of round {round} was overwritten");
            }
            for (i, v) in vecs.iter().chain(&burst).enumerate() {
                let i = if i < VEC_SIZES.len() { i } else { i - VEC_SIZES.len() };
                assert!(v.iter().all(|&b| b == byte(i)), "CPU {cpu}: buffer {i} of round {round} was overwritten");
            }
            // Freed here, while other cores may already wait for the next round.
        }
        1
    }

    #[test_case]
    fn heap_works_concurrently_on_every_core() {
        let mut cores = 0;
        run_on_all(churn_heap, 0, |_, took_part| cores += took_part).expect("run_on_all failed");
        assert!(cores >= 2, "only {cores} core(s) took part");
        assert_eq!(cores as usize, cpu_count());
    }
}
