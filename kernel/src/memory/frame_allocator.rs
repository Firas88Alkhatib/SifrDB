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

    pub fn allocate<PS: PageSize>(&self) -> Option<PhysFrame<PS>> {
        let (frame, _) = self.inner.get(None, self.request(order_of::<PS>())).ok()?;
        let phys = self.base_addr + frame.0 as u64 * Size4KiB::SIZE;
        // LLFree aligns an order-n frame index to 2^n, and `base_addr` is 2 MiB-aligned.
        debug_assert!(phys.is_multiple_of(PS::SIZE), "LLFree returned a misaligned frame");
        Some(PhysFrame::containing_address(PhysAddr::new(phys)))
    }

    pub fn allocate_order(&self, order: usize) -> Option<PhysAddr> {
        let (frame, _) = self.inner.get(None, self.request(order)).ok()?;
        Some(PhysAddr::new(self.base_addr + frame.0 as u64 * Size4KiB::SIZE))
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
