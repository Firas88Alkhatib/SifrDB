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

#[global_allocator]
static ALLOCATOR: GlobalAllocator<PAGE_SIZE> = GlobalAllocator::new();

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

pub fn init() -> Result<(), &'static str> {
    let heap_phys = get_frame_allocator().allocate_order(HEAP_ORDER).ok_or("Failed to allocate heap memory")?;

    // SAFETY: the range was removed from a Usable region, so the heap owns it exclusively and forever,
    // and it is mapped through the physical-memory offset mapping.
    let heap = unsafe { slice::from_raw_parts_mut(phys_to_virt_mut::<u8>(heap_phys), HEAP_SIZE) };
    // SAFETY: `heap` is writable and stays valid for the kernel's lifetime (it's never returned to any allocator).
    unsafe { ALLOCATOR.init(heap) }.map_err(|_| "Failed to initialize heap allocator")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec::Vec};

    use super::PAGE_SIZE;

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
}
