#![no_std]
#![no_main]
#![feature(custom_test_frameworks, abi_x86_interrupt)]
#![test_runner(crate::testing::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use bootloader_api::{BootInfo, BootloaderConfig, config::Mapping, entry_point};
use core::panic::PanicInfo;

#[macro_use]
mod drivers;
mod acpi;
mod cpu;
mod memory;
#[cfg(test)]
mod testing;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernal_start, config = &BOOTLOADER_CONFIG);
fn kernal_start(boot_info: &'static mut BootInfo) -> ! {
    init(boot_info).unwrap_or_else(|e| panic!("{e}"));
    run()
}

/// Test build: run every `#[test_case]`, then end the QEMU run.
#[cfg(test)]
fn run() -> ! {
    test_main();
    // `test_runner` already exits; this covers a harness that returns.
    testing::exit_qemu(testing::QemuExitCode::Success)
}

#[cfg(not(test))]
fn run() -> ! {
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

#[cfg(not(test))]
#[panic_handler]
pub fn panic(info: &PanicInfo) -> ! {
    s_println!("[PANIC] {}", info);
    cpu::halt_loop()
}

#[cfg(test)]
#[panic_handler]
pub fn panic(info: &PanicInfo) -> ! {
    testing::test_panic(info)
}
