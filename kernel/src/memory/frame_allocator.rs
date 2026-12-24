use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use core::slice::from_raw_parts_mut;
use llfree::{Alloc, Class, Classing, FrameId, HUGE_ORDER, Init, LLFree, MetaData, MetaSize, Request};
use spin::Once;
use x86_64::{
    PhysAddr, align_down, align_up,
    structures::paging::{FrameAllocator, FrameDeallocator, PageSize, PhysFrame, Size2MiB, Size4KiB},
};

use crate::{
    acpi::get_cpu_count,
    cpu::get_cpu_id,
    memory::{boot_frame_allocator::BootFrameAllocator, mapping::phys_to_virt_mut},
};

static FRAME_ALLOC: Once<LLFreeFrameAllocator> = Once::new();

/// Hands all remaining usable memory to LLFree.
///
/// Takes the boot allocator by value: after this, LLFree owns every usable frame, so any later
/// boot allocation would hand out frames LLFree also owns.
pub fn init(mut bfa: BootFrameAllocator) -> Result<(), &'static str> {
    let num_cpus = get_cpu_count()?;
    let allocator = LLFreeFrameAllocator::new(&mut bfa, num_cpus)?;
    FRAME_ALLOC.call_once(|| allocator);
    Ok(())
}

pub fn get_frame_allocator() -> &'static LLFreeFrameAllocator {
    FRAME_ALLOC.get().expect("Frame allocator not initialized")
}

pub struct LLFreeFrameAllocator {
    inner: LLFree<'static>,
    /// Physical address of frame 0. 2 MiB-aligned, so that LLFree's huge frames are physically aligned too.
    base_addr: u64,
    num_cpus: usize,
}

impl LLFreeFrameAllocator {
    fn new(bfa: &mut BootFrameAllocator, num_cpus: usize) -> Result<Self, &'static str> {
        let (base_addr, end_addr) = usable_bounds(bfa.regions()).ok_or("No usable memory")?;
        let total_frames = frame_index(end_addr, base_addr);

        let (classing, _) = Classing::simple(num_cpus);
        let meta = alloc_meta_data(bfa, LLFree::metadata_size(&classing, total_frames))?;
        let inner = LLFree::new(total_frames, Init::AllocAll, &classing, meta).map_err(|_| "Failed to init LLFree")?;

        // Every frame starts allocated; free the ones that are still usable. The boot allocator has already
        // carved its allocations (including LLFree's metadata) out of these regions, so those stay allocated.
        for region in bfa.regions().iter().filter(|r| r.kind == MemoryRegionKind::Usable) {
            let start = frame_index(align_up(region.start, Size4KiB::SIZE), base_addr);
            let end = frame_index(align_down(region.end, Size4KiB::SIZE), base_addr);
            for frame in start..end {
                // `local: None` frees to the global state, without touching any per-core reservation.
                inner.put(FrameId(frame), Request::new(0, Class(0), None)).map_err(|_| "Failed to free frame")?;
            }
        }

        Ok(Self { inner, base_addr, num_cpus })
    }

    /// Same request as the closure returned by `Classing::simple`: class 1 for huge frames, class 0 for
    /// small ones, and one local reservation slot per core.
    fn request(&self, order: usize) -> Request {
        Request::new(order, Class((order >= HUGE_ORDER) as u8), Some(get_cpu_id() % self.num_cpus))
    }

    /// A `PS`-sized frame, aligned to `PS`.
    ///
    /// LLFree aligns an order-n frame index to 2^n and `base_addr` is 2 MiB-aligned, so the address is always aligned.
    /// If that invariant ever breaks, the frame goes back to LLFree and the call returns `None` (debug builds assert):
    /// rounding the address would hand out memory this frame doesn't own, and a panic on a runtime path would take the
    /// whole kernel down for what the caller can handle as an allocation failure.
    pub fn allocate<PS: PageSize>(&self) -> Option<PhysFrame<PS>> {
        let request = self.request(order_of::<PS>());
        let (frame, _) = self.inner.get(None, request).ok()?;
        let phys = PhysAddr::new(self.base_addr + frame.0 as u64 * Size4KiB::SIZE);
        match PhysFrame::from_start_address(phys) {
            Ok(frame) => Some(frame),
            Err(_) => {
                debug_assert!(false, "LLFree returned a misaligned frame at {phys:?}");
                self.inner.put(frame, request).expect("LLFree rejected a frame it just handed out");
                None
            }
        }
    }

    pub fn allocate_order(&self, order: usize) -> Option<PhysAddr> {
        let (frame, _) = self.inner.get(None, self.request(order)).ok()?;
        Some(PhysAddr::new(self.base_addr + frame.0 as u64 * Size4KiB::SIZE))
    }

    /// Frees an order-`order` block from `allocate_order`.
    ///
    /// # Safety
    /// `phys` must have been returned by `allocate_order(order)` and must no longer be in use (by the CPU or a device).
    pub unsafe fn deallocate_order(&self, phys: PhysAddr, order: usize) {
        let index = frame_index(phys.as_u64(), self.base_addr);
        self.inner.put(FrameId(index), self.request(order)).expect("LLFree rejected a frame free");
    }

    /// Test helper: whether LLFree could hand out the 4 KiB frame at `phys` right now (it owns it and it is free).
    /// Frames outside LLFree's range or never handed to it (boot allocations) report `false`.
    ///
    /// Test-only because it is not side-effect free: allocating and freeing through the global trees can steal or
    /// demote another core's tree reservation, and a free frame held in a core's reservation may report `false`.
    #[cfg(test)]
    pub fn is_free(&self, phys: PhysAddr) -> bool {
        let Some(offset) = phys.as_u64().checked_sub(self.base_addr) else { return false };
        let id = FrameId((offset / Size4KiB::SIZE) as usize);
        // `local: None` asks the global trees: a request for a specific frame through a core's reservation underflows
        // inside LLFree (`get_local`: `(1 << order) - free`) when the frame is in another tree.
        let request = Request::new(0, Class(0), None);
        match self.inner.get(Some(id), request) {
            Ok((frame, _)) => {
                self.inner.put(frame, request).expect("LLFree rejected a frame it just handed out");
                true
            }
            Err(_) => false,
        }
    }

    /// Test helper: frames LLFree holds free right now (a snapshot; it walks the whole bitmap).
    #[cfg(test)]
    pub fn free_frames(&self) -> usize {
        self.inner.stats().free_frames
    }

    /// # Safety
    /// `frame` must have been returned by `allocate::<PS>` and must no longer be in use.
    pub unsafe fn deallocate<PS: PageSize>(&self, frame: PhysFrame<PS>) {
        let index = frame_index(frame.start_address().as_u64(), self.base_addr);
        self.inner.put(FrameId(index), self.request(order_of::<PS>())).expect("LLFree rejected a frame free");
    }
}

// SAFETY: every frame comes from LLFree, which hands each frame out once until it is freed again.
unsafe impl FrameAllocator<Size4KiB> for &LLFreeFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        self.allocate()
    }
}

impl FrameDeallocator<Size4KiB> for &LLFreeFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame<Size4KiB>) {
        // SAFETY: the caller guarantees `frame` came from this allocator and is unused.
        unsafe { self.deallocate(frame) }
    }
}

/// LLFree order of a page size: 4 KiB → 0, 2 MiB → 9.
fn order_of<PS: PageSize>() -> usize {
    (PS::SIZE / Size4KiB::SIZE).trailing_zeros() as usize
}

fn frame_index(addr: u64, base_addr: u64) -> usize {
    ((addr - base_addr) / Size4KiB::SIZE) as usize
}

/// Lowest usable start (rounded down to 2 MiB) and highest usable end (rounded down to 4 KiB).
fn usable_bounds(regions: &MemoryRegions) -> Option<(u64, u64)> {
    let usable = || regions.iter().filter(|r| r.kind == MemoryRegionKind::Usable);
    let start = usable().map(|r| r.start).min()?;
    let end = usable().map(|r| r.end).max()?;
    Some((align_down(start, Size2MiB::SIZE), align_down(end, Size4KiB::SIZE)))
}

/// Allocates LLFree's three metadata buffers as one block from the boot allocator.
fn alloc_meta_data(bfa: &mut BootFrameAllocator, sizes: MetaSize) -> Result<MetaData<'static>, &'static str> {
    // LLFree requires every buffer to be 64-byte aligned.
    const ALIGN: usize = 64;

    let trees_offset = llfree::util::align_up(sizes.local, ALIGN);
    let lower_offset = llfree::util::align_up(trees_offset + sizes.trees, ALIGN);
    let total = lower_offset + sizes.lower;

    let phys = bfa.alloc(total as u64, ALIGN as u64).ok_or("Failed to allocate LLFree metadata")?;
    let base = phys_to_virt_mut::<u8>(phys);

    // SAFETY: [base, base + total) was carved out of a Usable region, so LLFree owns it exclusively and forever,
    // and it's mapped through the physical-memory offset mapping. The three slices don't overlap: each one ends
    // at or before the next one's offset.
    unsafe {
        Ok(MetaData {
            local: from_raw_parts_mut(base, sizes.local),
            trees: from_raw_parts_mut(base.add(trees_offset), sizes.trees),
            lower: from_raw_parts_mut(base.add(lower_offset), sizes.lower),
        })
    }
}

#[cfg(test)]
mod tests {
    use core::{
        ptr::{read_volatile, write_volatile},
        sync::atomic::{AtomicU64, Ordering},
    };

    use llfree::{Alloc, FrameId};
    use x86_64::structures::paging::{PageSize, PhysFrame, Size2MiB, Size4KiB};

    use super::{frame_index, get_frame_allocator, order_of};
    use crate::{
        cpu::{cpu_count, get_cpu_id, smp::barrier::SpinBarrier, smp::call::run_on_all},
        memory::mapping::phys_to_virt_mut,
        time::Duration,
    };

    /// Physical byte range `[start, end)` of a frame.
    fn range<PS: PageSize>(frame: PhysFrame<PS>) -> (u64, u64) {
        let start = frame.start_address().as_u64();
        (start, start + PS::SIZE)
    }

    fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
        a.0 < b.1 && b.0 < a.1
    }

    /// Allocates raw order-`PS` blocks with `allocate_order` (no `PhysFrame` rounding or checks in between), so a
    /// misaligned address from LLFree fails here.
    fn check_raw_alignment<PS: PageSize>(count: usize) {
        let alloc = get_frame_allocator();
        let order = order_of::<PS>();
        for _ in 0..count {
            let phys = alloc.allocate_order(order).expect("out of frames");
            let aligned = phys.is_aligned(PS::SIZE);
            // Freed before asserting, so a failure doesn't leak; frees by index, which needs no alignment.
            let id = FrameId(frame_index(phys.as_u64(), alloc.base_addr));
            alloc.inner.put(id, alloc.request(order)).expect("LLFree rejected a frame free");
            assert!(aligned, "order-{order} frame at {phys:?} is not {:#x}-aligned", PS::SIZE);
        }
    }

    #[test_case]
    fn small_frames_are_4k_aligned() {
        check_raw_alignment::<Size4KiB>(8);
    }

    #[test_case]
    fn huge_frames_are_2m_aligned() {
        check_raw_alignment::<Size2MiB>(4);
    }

    #[test_case]
    fn live_allocations_never_overlap() {
        let alloc = get_frame_allocator();
        let small: [PhysFrame<Size4KiB>; 16] = core::array::from_fn(|_| alloc.allocate().expect("out of 4 KiB frames"));
        let huge: [PhysFrame<Size2MiB>; 4] = core::array::from_fn(|_| alloc.allocate().expect("out of 2 MiB frames"));

        let ranges = small.iter().map(|&f| range(f)).chain(huge.iter().map(|&f| range(f)));
        for (i, a) in ranges.clone().enumerate() {
            for b in ranges.clone().skip(i + 1) {
                assert!(!overlaps(a, b), "frames {a:x?} and {b:x?} overlap");
            }
        }

        for frame in small {
            // SAFETY: allocated above and never used.
            unsafe { alloc.deallocate(frame) };
        }
        for frame in huge {
            // SAFETY: allocated above and never used.
            unsafe { alloc.deallocate(frame) };
        }
    }

    /// LLFree's `get(Some(frame), ..)` asks for one specific frame: it must fail while the frame is live and succeed
    /// once it was freed.
    fn check_freed_frame_is_allocatable_again<PS: PageSize>() {
        let alloc = get_frame_allocator();
        let frame: PhysFrame<PS> = alloc.allocate().expect("out of frames");
        let id = FrameId(frame_index(frame.start_address().as_u64(), alloc.base_addr));
        let request = alloc.request(order_of::<PS>());

        assert!(
            matches!(alloc.inner.get(Some(id), request), Err(llfree::Error::Memory)),
            "a live frame was handed out twice"
        );
        // SAFETY: allocated above and never used.
        unsafe { alloc.deallocate(frame) };
        let (again, _) = alloc.inner.get(Some(id), request).expect("a freed frame could not be allocated again");
        assert_eq!(again.0, id.0);
        // SAFETY: `again` is `frame`, allocated again just above and never used.
        unsafe { alloc.deallocate(frame) };
    }

    #[test_case]
    fn freed_small_frame_can_be_allocated_again() {
        check_freed_frame_is_allocatable_again::<Size4KiB>();
    }

    #[test_case]
    fn freed_huge_frame_can_be_allocated_again() {
        check_freed_frame_is_allocatable_again::<Size2MiB>();
    }

    /// `is_free` (used to prove boot allocations never reach LLFree) must see a frame's state, or such checks would pass
    /// vacuously.
    #[test_case]
    fn is_free_tracks_allocation() {
        let alloc = get_frame_allocator();
        let frame: PhysFrame<Size4KiB> = alloc.allocate().expect("out of 4 KiB frames");
        assert!(!alloc.is_free(frame.start_address()), "a live frame reports free");
        // SAFETY: allocated above and never used.
        unsafe { alloc.deallocate(frame) };
        assert!(alloc.is_free(frame.start_address()), "a freed frame reports not free");
    }

    #[test_case]
    fn frame_memory_reads_back_through_phys_to_virt() {
        let alloc = get_frame_allocator();
        let frame: PhysFrame<Size4KiB> = alloc.allocate().expect("out of 4 KiB frames");
        let words = (Size4KiB::SIZE / 8) as usize;
        let base = phys_to_virt_mut::<u64>(frame.start_address());
        // SAFETY: the frame is ours until it is freed below, it is mapped at `base` through the physical-memory offset
        // mapping, and `words` u64s fill exactly one 4 KiB frame.
        unsafe {
            for i in 0..words {
                write_volatile(base.add(i), 0x5eed_0000_0000_0000 | i as u64);
            }
            for i in 0..words {
                assert_eq!(read_volatile(base.add(i)), 0x5eed_0000_0000_0000 | i as u64);
            }
        }
        // SAFETY: allocated above; no references into it remain.
        unsafe { alloc.deallocate(frame) };
    }

    const SMALL_PER_CORE: usize = 64;
    const HUGE_PER_CORE: usize = 2;
    const FRAMES_PER_CORE: usize = SMALL_PER_CORE + HUGE_PER_CORE;
    const MAX_TEST_CORES: usize = 64;
    /// Every core's live frames (start addresses; 4 KiB first, then 2 MiB), published while all of them are held.
    static LIVE: [[AtomicU64; FRAMES_PER_CORE]; MAX_TEST_CORES] =
        [const { [const { AtomicU64::new(0) }; FRAMES_PER_CORE] }; MAX_TEST_CORES];
    static FRAME_BARRIER: SpinBarrier = SpinBarrier::new();

    fn frame_size(slot: usize) -> u64 {
        if slot < SMALL_PER_CORE { Size4KiB::SIZE } else { Size2MiB::SIZE }
    }

    /// Fills (or, with `check`, verifies) the frame at `start` with a pattern of `tag`.
    fn pattern(start: u64, size: u64, tag: u64, check: bool) {
        let base = phys_to_virt_mut::<u64>(x86_64::PhysAddr::new(start));
        // One word per 64-byte line keeps the 2 MiB frames cheap and still covers every page.
        for i in (0..(size / 8) as usize).step_by(8) {
            let value = tag ^ i as u64;
            // SAFETY: the frame is this core's until it is freed below, and mapped through the physical-memory window.
            unsafe {
                if check {
                    assert_eq!(read_volatile(base.add(i)), value, "frame {start:#x} was written by another core");
                } else {
                    write_volatile(base.add(i), value);
                }
            }
        }
    }

    /// One core's part: allocates 4 KiB and 2 MiB frames, fills them with its pattern and publishes them; after a
    /// barrier (every core holds its frames) checks its patterns and that no live frame of any core overlaps one of
    /// its own; after a second barrier frees them. Returns 1 (participation).
    fn churn_frames(_: usize) -> u64 {
        let cores = cpu_count();
        let cpu = get_cpu_id();
        let alloc = get_frame_allocator();
        let tag = 0xF4A3_0000_0000_0000 | ((cpu as u64) << 40);
        let timeout = Duration::from_secs(4);
        // Everyone allocates at the same moment.
        assert!(FRAME_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
        for (slot, live) in LIVE[cpu].iter().enumerate() {
            let start = if slot < SMALL_PER_CORE {
                alloc.allocate::<Size4KiB>().expect("out of 4 KiB frames").start_address().as_u64()
            } else {
                alloc.allocate::<Size2MiB>().expect("out of 2 MiB frames").start_address().as_u64()
            };
            pattern(start, frame_size(slot), tag, false);
            live.store(start, Ordering::Release);
        }
        assert!(FRAME_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
        for (slot, mine) in LIVE[cpu].iter().enumerate() {
            let (start, size) = (mine.load(Ordering::Relaxed), frame_size(slot));
            pattern(start, size, tag, true);
            for (other_cpu, other) in LIVE.iter().enumerate().take(cores) {
                for (other_slot, theirs) in other.iter().enumerate() {
                    if (other_cpu, other_slot) == (cpu, slot) {
                        continue;
                    }
                    let theirs = theirs.load(Ordering::Acquire);
                    let overlap = start < theirs + frame_size(other_slot) && theirs < start + size;
                    assert!(!overlap, "CPU {cpu} frame {start:#x} overlaps CPU {other_cpu}'s frame {theirs:#x}");
                }
            }
        }
        assert!(FRAME_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
        for (slot, mine) in LIVE[cpu].iter().enumerate() {
            let start = x86_64::PhysAddr::new(mine.load(Ordering::Relaxed));
            // SAFETY: allocated above by this core with the size `frame_size(slot)` says; no longer used.
            unsafe {
                if slot < SMALL_PER_CORE {
                    alloc.deallocate(PhysFrame::<Size4KiB>::containing_address(start));
                } else {
                    alloc.deallocate(PhysFrame::<Size2MiB>::containing_address(start));
                }
            }
        }
        1
    }

    #[test_case]
    fn frames_are_allocated_concurrently_on_every_core_without_sharing() {
        let cores = cpu_count();
        assert!(cores <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
        let mut took_part = 0;
        run_on_all(churn_frames, 0, |_, one| took_part += one).expect("run_on_all failed");
        assert!(took_part >= 2, "only {took_part} core(s) took part");
        assert_eq!(took_part as usize, cores);
    }
}
