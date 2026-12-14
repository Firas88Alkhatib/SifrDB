use bootloader_api::BootInfo;

use crate::memory::boot_frame_allocator::BootFrameAllocator;
pub mod boot_frame_allocator;
pub mod dma;
pub mod frame_allocator;
mod heap_allocator;
#[cfg(test)]
pub(crate) use heap_allocator::allocations as heap_allocations;
#[cfg(test)]
pub(crate) use heap_allocator::live_bytes as heap_live_bytes;
#[cfg(test)]
pub(crate) use heap_allocator::phys_range as heap_phys_range;
pub mod mapping;
pub mod vmm;

pub fn init_mapping(boot_info: &BootInfo) -> Result<(), &'static str> {
    mapping::init(boot_info)
}

pub fn init(mut bfa: BootFrameAllocator) -> Result<(), &'static str> {
    heap_allocator::init_slap_bool(&mut bfa)?;
    frame_allocator::init(bfa)?;
    heap_allocator::init()?;
    // Before `per_cpu_init` (IST stacks) and the AP trampoline's page-table copy.
    vmm::init()?;
    Ok(())
}
