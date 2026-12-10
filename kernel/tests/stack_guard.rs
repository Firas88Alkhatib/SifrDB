//! Expected-fault test (roadmap 1.2): the page below an IST stack is an unmapped guard page, so writing to it must
//! reach the page-fault handler (which panics) with CR2 = that address, instead of silently corrupting memory.
//!
//! `harness = false`: own entry point and panic handler, like `page_fault.rs`. The panic handler is the pass
//! condition: success only if the access had started and CR2 is the guard address.

#![no_std]
#![no_main]

use core::{
    panic::PanicInfo,
    sync::atomic::{AtomicBool, AtomicU64, Ordering, compiler_fence},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, double_fault_stack_guard, exit_qemu},
};
use x86_64::{
    VirtAddr,
    registers::control::{Cr2, Cr3},
    structures::paging::{OffsetPageTable, PageTable, Translate},
};

/// Set right before the write, so a panic during `init` can't count as the expected one.
static ACCESS_STARTED: AtomicBool = AtomicBool::new(false);
/// The guard page address the write targets (its last 8 bytes, as a stack overflow would hit them first).
static TARGET: AtomicU64 = AtomicU64::new(0);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    let phys_offset =
        boot_info.physical_memory_offset.into_option().expect("bootloader gave no physical memory offset");
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));

    s_print!("stack_guard::write_below_ist_stack_faults... ");
    // SAFETY: `init` ran, and this is the boot CPU.
    let guard = unsafe { double_fault_stack_guard() };
    let target = guard + 4096 - 8;
    assert!(translate(phys_offset, target).is_none(), "the guard page {guard:#x} is mapped");
    // The stack itself (the byte right above the guard) is mapped.
    assert!(translate(phys_offset, guard + 4096).is_some(), "the IST stack above {guard:#x} is not mapped");
    TARGET.store(target, Ordering::SeqCst);

    ACCESS_STARTED.store(true, Ordering::SeqCst);
    compiler_fence(Ordering::SeqCst);
    // SAFETY: `target` is in the unmapped guard page (checked above), so the write faults and the page-fault handler
    // panics; nothing is written.
    unsafe { core::ptr::write_volatile(target as *mut u64, 0xdead_beef) };

    s_println!("[failed]");
    s_println!("Error: write to guard page {target:#x} did not fault");
    exit_qemu(QemuExitCode::Failed)
}

/// Translates `addr` through the active page tables (reached through the physical-memory offset mapping).
fn translate(phys_offset: u64, addr: u64) -> Option<x86_64::PhysAddr> {
    let offset = VirtAddr::new(phys_offset);
    let (l4_frame, _) = Cr3::read();
    let l4_ptr = (offset + l4_frame.start_address().as_u64()).as_mut_ptr::<PageTable>();
    // SAFETY: CR3 holds the physical address of the active level-4 table, and all physical memory is mapped at
    // `offset`, so `l4_ptr` points at a valid table. It is only read here, and the APs idle in `hlt` (no call is
    // sent to them in this test), so nothing modifies the tables meanwhile.
    let table = unsafe { OffsetPageTable::new(&mut *l4_ptr, offset) };
    table.translate_addr(VirtAddr::new(addr))
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let target = TARGET.load(Ordering::SeqCst);
    let faulted_on_guard = Cr2::read().is_ok_and(|addr| addr.as_u64() == target);
    if ACCESS_STARTED.load(Ordering::SeqCst) && faulted_on_guard {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic: {}", info);
    exit_qemu(QemuExitCode::Failed)
}
