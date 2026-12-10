//! Expected-panic test (roadmap 0.3): reading an unmapped address must reach the page-fault handler, which panics.
//!
//! `harness = false`: this binary has its own entry point and panic handler. The panic handler is the pass condition:
//! it exits QEMU with success only if the panic came from the page fault on `UNMAPPED` (CR2 holds that address, and
//! the access had started). Returning from the access, or any other panic, exits with failure.

#![no_std]
#![no_main]

use core::{
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering, compiler_fence},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};
use x86_64::{
    VirtAddr,
    registers::control::{Cr2, Cr3},
    structures::paging::{OffsetPageTable, PageTable, Translate},
};

/// The last 4 KiB page of the lower canonical half. Canonical, so the access raises #PF and not #GP, and not null,
/// so `read_volatile`'s debug null check can't panic first. bootloader 0.11 (no ASLR, which we don't enable) places
/// its dynamic mappings (kernel stack, boot info, physical memory) in the lowest free level-4 entries, so the last
/// lower-half entry stays empty. `main` still checks the page tables before the access, so a mapped address fails the
/// test instead of passing by accident.
const UNMAPPED: u64 = 0x0000_7fff_ffff_f000;

/// Set right before the access, so a panic during `init` can't count as the expected one.
static ACCESS_STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    let phys_offset =
        boot_info.physical_memory_offset.into_option().expect("bootloader gave no physical memory offset");
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));

    s_print!("page_fault::unmapped_read_reaches_handler... ");
    assert!(translate(phys_offset, UNMAPPED).is_none(), "{UNMAPPED:#x} is mapped; pick another address");

    ACCESS_STARTED.store(true, Ordering::SeqCst);
    // Keep the compiler from moving the store after the read: the panic handler must see it.
    compiler_fence(Ordering::SeqCst);
    // SAFETY: `UNMAPPED` is canonical and has no mapping (checked above), so the read faults and the page-fault
    // handler panics; the read never produces a value and nothing is written.
    let value = unsafe { core::ptr::read_volatile(UNMAPPED as *const u64) };

    s_println!("[failed]");
    s_println!("Error: read of unmapped {UNMAPPED:#x} returned {value:#x} instead of faulting");
    exit_qemu(QemuExitCode::Failed)
}

/// Translates `addr` through the active page tables (reached through the physical-memory offset mapping).
fn translate(phys_offset: u64, addr: u64) -> Option<x86_64::PhysAddr> {
    let offset = VirtAddr::new(phys_offset);
    let (l4_frame, _) = Cr3::read();
    let l4_ptr = (offset + l4_frame.start_address().as_u64()).as_mut_ptr::<PageTable>();
    // SAFETY: CR3 holds the physical address of the active level-4 table, and all physical memory is mapped at
    // `offset`, so `l4_ptr` points at a valid table. It is only read here (`translate_addr` doesn't modify it), and
    // nothing else touches the page tables meanwhile (the APs idle in `hlt`; this test sends them no calls).
    let table = unsafe { OffsetPageTable::new(&mut *l4_ptr, offset) };
    table.translate_addr(VirtAddr::new(addr))
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let faulted_on_unmapped = Cr2::read().is_ok_and(|addr| addr.as_u64() == UNMAPPED);
    if ACCESS_STARTED.load(Ordering::SeqCst) && faulted_on_unmapped {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic: {}", info);
    exit_qemu(QemuExitCode::Failed)
}
