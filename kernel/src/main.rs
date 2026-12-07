#![no_std]
#![no_main]
#![feature(custom_test_frameworks, abi_x86_interrupt)]
#![test_runner(crate::test_runner)]

extern crate alloc;

use bootloader_api::{BootInfo, BootloaderConfig, config::Mapping, entry_point};
use core::panic::PanicInfo;

#[macro_use]
mod drivers;
mod acpi;
mod cpu;
mod memory;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernal_start, config = &BOOTLOADER_CONFIG);
fn kernal_start(boot_info: &'static mut BootInfo) -> ! {
    init(boot_info).unwrap_or_else(|e| panic!("{e}"));
    cpu::halt_loop()
}

fn init(boot_info: &'static mut BootInfo) -> Result<(), &'static str> {
    drivers::serial::init();
    info!("SifrDB Kernel starting...");
    memory::init_mapping(boot_info)?;
    acpi::init(&boot_info)?;
    let mut bfa = memory::boot_frame_allocator::BootFrameAllocator::new(&mut boot_info.memory_regions);
    cpu::init_cpu_map(&mut bfa)?;
    memory::init(bfa)?;
    cpu::per_cpu::per_cpu_init()?;

    Ok(())
}

#[panic_handler]
pub fn panic(info: &PanicInfo) -> ! {
    s_println!("[PANIC] {}", info);
    cpu::halt_loop()
}

pub fn test_runner(tests: &[&dyn Fn()]) {
    for test in tests {
        test();
    }
}
