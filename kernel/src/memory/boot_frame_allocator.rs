use core::{mem::MaybeUninit, slice};

use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use x86_64::{PhysAddr, align_down, align_up};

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
    /// The lowest `align`-aligned block of `size` bytes that lies entirely below `limit` and never in page 0, carved
    /// from the bottom of a Usable region (`region.start` moves past it; the alignment gap before it is dropped). For
    /// memory that must sit at low physical addresses: the AP trampoline (below 1 MiB) and its page tables (below
    /// 4 GiB). Call before `memory::init`, which hands every remaining usable frame to LLFree.
    pub fn alloc_below(&mut self, limit: u64, size: u64, align: u64) -> Option<PhysAddr> {
        /// Page 0 is never handed out: Rust treats address 0 as null, and the real-mode IVT lives there.
        const MIN_ADDR: u64 = 0x1000;
        let fit = |start: u64, end: u64| {
            let block = align_up(start.max(MIN_ADDR), align);
            let block_end = block.checked_add(size)?;
            (block_end <= end.min(limit)).then_some(block)
        };
        let (region, block) = self
            .regions
            .iter_mut()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .filter_map(|r| fit(r.start, r.end).map(|block| (r, block)))
            .min_by_key(|&(_, block)| block)?;
        region.start = block + size;
        Some(PhysAddr::new(block))
    }

    /// The highest `align`-aligned block of `size` bytes in a Usable region that lies entirely below `limit`, carved
    /// from the region's top (`region.end` moves down; the alignment tail is dropped). Never page 0. For memory that
    /// only needs a 32-bit address (the AP transition page tables), so it doesn't use up the scarce pages below 1 MiB.
    /// Regions that straddle `limit` are skipped (carving below the limit would split them). Call before
    /// `memory::init`.
    pub fn alloc_top_below(&mut self, limit: u64, size: u64, align: u64) -> Option<PhysAddr> {
        const MIN_ADDR: u64 = 0x1000;
        let fit = |start: u64, end: u64| {
            if end > limit {
                return None;
            }
            let block = align_down(end.checked_sub(size)?, align);
            (block >= start.max(MIN_ADDR)).then_some(block)
        };
        let (region, block) = self
            .regions
            .iter_mut()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .filter_map(|r| fit(r.start, r.end).map(|block| (r, block)))
            .max_by_key(|&(_, block)| block)?;
        region.end = block;
        Some(PhysAddr::new(block))
    }

    pub fn alloc_slice<T>(&mut self, count: usize) -> Option<&'static mut [MaybeUninit<T>]> {
        let size = (count * size_of::<T>()) as u64;
        let phys = self.alloc(size, align_of::<T>() as u64)?;
        // SAFETY: the range was removed from a Usable region, so nobody else owns it,
        // and it's mapped through the physical-memory offset mapping.
        Some(unsafe { slice::from_raw_parts_mut(phys_to_virt_mut(phys), count) })
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec::Vec};

    use bootloader_api::info::{MemoryRegion, MemoryRegionKind, MemoryRegions};

    use super::BootFrameAllocator;

    const USABLE: MemoryRegionKind = MemoryRegionKind::Usable;
    const RESERVED: MemoryRegionKind = MemoryRegionKind::UnknownUefi(0);

    /// A leaked region list (`MemoryRegions` wants a `'static` slice); a few bytes per test.
    fn regions(list: &[(u64, u64, MemoryRegionKind)]) -> MemoryRegions {
        let v: Vec<MemoryRegion> = list.iter().map(|&(start, end, kind)| MemoryRegion { start, end, kind }).collect();
        MemoryRegions::from(Box::leak(v.into_boxed_slice()))
    }

    #[test_case]
    fn alloc_below_skips_page_zero_and_carves_from_the_bottom() {
        let mut r = regions(&[(0, 0x9_F000, USABLE), (0x9_F000, 0x10_0000, RESERVED), (0x10_0000, 0x800_0000, USABLE)]);
        let mut bfa = BootFrameAllocator::new(&mut r);
        assert_eq!(bfa.alloc_below(0xA_0000, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x1000));
        assert_eq!(bfa.alloc_below(0xA_0000, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x2000));
        // The carved blocks are gone from the region list, so neither allocator hands them out again.
        assert_eq!(bfa.regions()[0].start, 0x3000);
        assert!(bfa.regions().iter().filter(|r| r.kind == USABLE).all(|r| r.start >= 0x3000));
    }

    #[test_case]
    fn alloc_below_honours_limit_and_alignment() {
        let mut r = regions(&[(0x9_0000, 0x20_0000, USABLE), (0x4000, 0x6000, RESERVED)]);
        let mut bfa = BootFrameAllocator::new(&mut r);
        // Straddles the limit: only the part below it counts.
        assert_eq!(bfa.alloc_below(0xA_0000, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x9_0000));
        // A reserved region is never used, even if it is lower.
        assert_eq!(bfa.alloc_below(0x9_2000, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x9_1000));
        assert_eq!(bfa.alloc_below(0x9_2000, 0x1000, 0x1000), None);
        assert_eq!(
            bfa.alloc_below(0xA_0000, 0x1_0000, 0x1_0000),
            None,
            "a 64 KiB block at 0xA0000 ends past the limit"
        );
        assert_eq!(bfa.alloc_below(0xB_0000, 0x1_0000, 0x1_0000).map(|p| p.as_u64()), Some(0xA_0000));
    }

    #[test_case]
    fn alloc_top_below_takes_the_highest_block_under_the_limit() {
        let mut r = regions(&[
            (0x1000, 0x9_F000, USABLE),
            (0x10_0000, 0x8000_0000, USABLE),
            (0x8000_0000, 0xF000_0000, RESERVED),
            (0xFFFF_F000, 0x1_4000_0000, USABLE),
        ]);
        let mut bfa = BootFrameAllocator::new(&mut r);
        let limit = 1 << 32;
        // The region straddling 4 GiB is skipped; the highest region fully below it is carved from its top.
        assert_eq!(bfa.alloc_top_below(limit, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x7FFF_F000));
        assert_eq!(bfa.alloc_top_below(limit, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x7FFF_E000));
        assert_eq!(bfa.regions()[1].end, 0x7FFF_E000);
        // Low memory is untouched.
        assert_eq!((bfa.regions()[0].start, bfa.regions()[0].end), (0x1000, 0x9_F000));
        // Never page 0, and `None` when nothing fits.
        let mut r = regions(&[(0, 0x1000, USABLE), (0x2000, 0x2800, USABLE)]);
        let mut bfa = BootFrameAllocator::new(&mut r);
        assert_eq!(bfa.alloc_top_below(limit, 0x1000, 0x1000), None);
    }

    #[test_case]
    fn alloc_below_prefers_the_lowest_block_and_alloc_the_highest() {
        let mut r = regions(&[(0x50_0000, 0x60_0000, USABLE), (0x8000, 0x9000, USABLE), (0x1_0000, 0x2_0000, USABLE)]);
        let mut bfa = BootFrameAllocator::new(&mut r);
        assert_eq!(bfa.alloc_below(u64::MAX, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x8000));
        assert_eq!(bfa.alloc_below(u64::MAX, 0x1000, 0x1000).map(|p| p.as_u64()), Some(0x1_0000));
        assert_eq!(bfa.alloc(0x1000, 0x1000).map(|p| p.as_u64()), Some(0x5F_F000));
    }
}
