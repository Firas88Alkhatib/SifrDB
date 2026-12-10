//! The SifrDB kernel as a library: every module, the boot configuration and `init`. The bootable binary
//! (`src/main.rs`) and the integration tests (`tests/*.rs`) are thin entry points on top of it.
//!
//! Built with `cfg(test)` (the lib's own unit-test binary), this crate is itself bootable: its `entry_point!` runs
//! `init`, then every `#[test_case]` in the modules.

#![no_std]
#![cfg_attr(test, no_main)]
#![feature(custom_test_frameworks, abi_x86_interrupt)]
#![test_runner(crate::testing::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use bootloader_api::{BootInfo, BootloaderConfig, config::Mapping};

#[macro_use]
pub mod drivers;
mod acpi;
mod cpu;
mod memory;
pub mod testing;
pub mod time;

pub use cpu::halt_loop;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

/// Brings up the boot CPU: serial, memory mapping, ACPI, the TSC clock, CPU map, frame allocator, heap and kernel stacks,
/// per-CPU state (GDT/TSS, IDT, LAPIC, GS), the LAPIC timer calibration, then starts every AP (they halt until roadmap
/// 1.3). Interrupts are enabled when it returns.
pub fn init(boot_info: &'static mut BootInfo) -> Result<(), &'static str> {
    drivers::serial::init();
    info!("SifrDB Kernel starting...");
    memory::init_mapping(boot_info)?;
    acpi::init(boot_info)?;
    // Needs ACPI (FADT: PM timer); runs before anything that wants `now()` or `busy_wait`.
    time::init()?;
    let mut bfa = memory::boot_frame_allocator::BootFrameAllocator::new(&mut boot_info.memory_regions);
    cpu::init_cpu_map(&mut bfa)?;
    // Low pages for the AP trampoline, taken before LLFree gets every remaining frame.
    cpu::smp::reserve_low_memory(&mut bfa)?;
    memory::init(bfa)?;
    cpu::per_cpu::per_cpu_init()?;
    // Needs this core's LAPIC (`per_cpu_init`) and the TSC frequency.
    time::init_lapic_timer()?;
    // Needs this core's LAPIC (IPIs), `busy_wait`, and the stack allocator (`memory::init`).
    cpu::smp::start_aps()?;

    Ok(())
}

#[cfg(test)]
bootloader_api::entry_point!(test_kernel_start, config = &BOOTLOADER_CONFIG);

/// Entry of the lib's unit-test binary.
#[cfg(test)]
fn test_kernel_start(boot_info: &'static mut BootInfo) -> ! {
    init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    test_main();
    // `test_runner` already exits; this covers a harness that returns.
    testing::exit_qemu(testing::QemuExitCode::Success)
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    testing::test_panic(info)
}
