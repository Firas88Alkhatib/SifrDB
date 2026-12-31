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
pub mod kv;
mod memory;
pub mod mesh;
pub mod net;
pub mod pci;
pub mod reactor;
pub mod testing;
pub mod time;

pub use cpu::{
    get_cpu_id, halt_loop,
    smp::call::{CallError, run_on, run_on_all},
};
/// DMA memory (roadmap 3.2): contiguous regions and per-core buffer pools.
pub use memory::dma;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    // The boot CPU's stack: as large as every AP's (`AP_STACK_SIZE`), so all cores have the same budget for the same
    // code (the bootloader's default is 80 KiB). `cargo xtask` keeps single frames far below it
    // (`xtask/src/frames.rs`).
    config.kernel_stack_size = cpu::smp::AP_STACK_SIZE;
    config
};

/// Brings up the boot CPU: serial, memory mapping, ACPI, the TSC clock, CPU map, frame allocator, heap and kernel
/// stacks, the wall clock (`time::wall`: KVM's, else the CMOS RTC), per-CPU state (GDT/TSS, IDT, LAPIC, GS), the
/// LAPIC timer calibration, PCIe enumeration (`pci`), then
/// brings up every AP (the same per-core init, a "core ready" barrier and a TSC warp check), builds every core's DMA
/// buffer pools (`dma`), the ring mesh (`mesh`), every core's reactor (`reactor`), and brings up the NVMe controller
/// with an I/O queue pair per core (`drivers::nvme`, `storage::start`: logged; a missing or failing controller is
/// only logged; at most `BOOT_PROBE_BUDGET` plus a teardown grace, and the cross-core calls' timeouts). When it
/// returns, every AP runs its reactor loop (sleeping in `hlt` when idle; it serves cross-core calls, `run_on`, mesh
/// messages and its tasks, and polls its NVMe queue), every core can `mesh::send`, `dma::alloc` and use its
/// `nvme::io::disk`, and interrupts are enabled on the boot CPU, which runs its own executor only inside
/// `reactor::block_on`.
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
    // Needs the clock (`time::init`) and the page tables (`memory::init`: the physical address of the buffer KVM
    // writes its clock into). Before any AP starts and before any reactor exists: every core's cached time starts
    // from it. Fails the boot without a wall clock (key expiry must not run on a made-up time).
    time::wall::init()?;
    cpu::per_cpu::per_cpu_init()?;
    // Needs this core's LAPIC (`per_cpu_init`) and the TSC frequency.
    time::init_lapic_timer()?;
    // Needs `vmm` (uncached ECAM and BAR mappings), ACPI (MCFG) and the clock (it logs its cost). Before the APs
    // start: nothing else may touch configuration space while BARs are sized.
    pci::init()?;
    // Needs this core's LAPIC (IPIs), `busy_wait`, the stack allocator (`memory::init`) and the LAPIC timer frequency
    // (the APs use it and never recalibrate).
    cpu::smp::init()?;
    // Needs every AP online (`run_on_all`): each core builds its own DMA buffer pools from LLFree.
    memory::dma::init()?;
    // Needs every AP online (`run_on_all`): each core allocates its own inbound rings and handle set.
    mesh::init()?;
    // Needs the mesh (its run loop polls it) and every AP serving calls: each core builds its own reactor, then the
    // APs enter its run loop.
    reactor::init()?;
    // Needs the DMA pools and every core's reactor (the queues are its device polls). Brings the NVMe controller up,
    // logs its identity and gives every core an I/O queue pair; a missing or failing controller is only logged (the
    // network server does not need it).
    drivers::nvme::probe_at_boot();

    Ok(())
}

#[cfg(test)]
bootloader_api::entry_point!(test_kernel_start, config = &BOOTLOADER_CONFIG);

/// Entry of the lib's unit-test binary.
#[cfg(test)]
fn test_kernel_start(boot_info: &'static mut BootInfo) -> ! {
    init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    // Before any test touches a device: what `init` left in configuration space.
    pci::tests::snapshot_after_init();
    drivers::nvme::snapshot_after_boot();
    // The stores with the WAL off: the snapshot above stopped storage, and the NVMe tests start, stop and write it.
    // The WAL tests (`kv::tests::wal`) start storage and every core's log for their own session.
    kv::init_for_tests().unwrap_or_else(|e| panic!("kv::init failed: {e}"));
    test_main();
    // `test_runner` already exits; this covers a harness that returns.
    testing::exit_qemu(testing::QemuExitCode::Success)
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    testing::test_panic(info)
}
