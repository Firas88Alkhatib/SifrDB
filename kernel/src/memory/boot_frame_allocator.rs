use core::{mem::MaybeUninit, slice};

use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use x86_64::{PhysAddr, align_down};

use crate::memory::mapping::phys_to_virt_mut;

pub struct BootFrameAllocator<'a> {
    regions: &'a mut MemoryRegions,
}

impl<'a> BootFrameAllocator<'a> {
    pub fn new(regions: &'a mut MemoryRegions) -> Self {
        Self { regions }
    }

    /// The memory regions, with everything allocated so far already carved out.
    pub fn regions(&self) -> &MemoryRegions {
        self.regions
    }

    pub fn alloc(&mut self, size: u64, align: u64) -> Option<PhysAddr> {
        // Highest usable region that still fits the aligned block.
        let region = self
            .regions
            .iter_mut()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .filter(|r| r.end.checked_sub(size).map(|s| align_down(s, align) >= r.start).unwrap_or(false))
            .max_by_key(|r| r.end)?;

        let start = align_down(region.end - size, align);
        region.end = start; // the alignment tail [start+size, old_end) is wasted; fine at boot
        Some(PhysAddr::new(start))
    }
    pub fn alloc_slice<T>(&mut self, count: usize) -> Option<&'static mut [MaybeUninit<T>]> {
        let size = (count * size_of::<T>()) as u64;
        let phys = self.alloc(size, align_of::<T>() as u64)?;
        // SAFETY: the range was removed from a Usable region, so nobody else owns it,
        // and it's mapped through the physical-memory offset mapping.
        Some(unsafe { slice::from_raw_parts_mut(phys_to_virt_mut(phys), count) })
    }
}
