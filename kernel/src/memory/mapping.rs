use bootloader_api::BootInfo;
use spin::Once;
use x86_64::{PhysAddr, VirtAddr};

static PHYSICAL_MEMORY_OFFSET: Once<PhysAddr> = Once::new();

pub fn init(boot_info: &BootInfo) -> Result<(), &'static str> {
    let phys_offset = boot_info.physical_memory_offset.into_option().ok_or("Failed to get physical memory offset")?;
    PHYSICAL_MEMORY_OFFSET.call_once(|| PhysAddr::new(phys_offset));
    Ok(())
}

pub fn get_phys_offset() -> PhysAddr {
    *PHYSICAL_MEMORY_OFFSET.get().expect("Physical memory offset not initialized")
}

pub fn virt_to_phys(vaddr: VirtAddr) -> PhysAddr {
    let phys =
        vaddr.as_u64().checked_sub(get_phys_offset().as_u64()).expect("virt_to_phys: address below physical offset");
    PhysAddr::new(phys)
}

pub fn phys_to_virt(phys: PhysAddr) -> VirtAddr {
    VirtAddr::new(get_phys_offset().as_u64() + phys.as_u64())
}

// pub fn phys_to_virt_ptr<T>(phys: PhysAddr) -> *const T {
//     phys_to_virt(phys).as_ptr()
// }

pub fn phys_to_virt_mut<T>(phys: PhysAddr) -> *mut T {
    phys_to_virt(phys).as_mut_ptr()
}
