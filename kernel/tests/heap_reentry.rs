//! Expected-panic test (roadmap 7.1b): an interrupt handler that allocates while its core is inside the heap must
//! panic with the heap's re-entry message instead of corrupting the core's heap, in debug and release builds alike.
//!
//! CPU 1 loads a copy of the kernel's IDT with one more gate (`VECTOR`, whose handler allocates and frees a block) and
//! allocates and frees in a loop; the boot CPU sends it `VECTOR` IPIs meanwhile. A handler that lands between two heap
//! calls allocates normally; one that lands inside a heap call must panic.
//!
//! `harness = false`: own entry point and panic handler, like `ap_panic.rs`. The panic handler is the pass condition:
//! success only if the loop had started, the panic is on CPU 1, inside the handler, and carries the re-entry message.

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::{
    fmt::{self, Write},
    hint::black_box,
    panic::PanicInfo,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id, run_on_all, s_panic_println, s_print, s_println,
    testing::{self, QemuExitCode, exit_qemu},
    time::{self, Duration},
};
use spin::Once;
use x86_64::{
    instructions::{interrupts, tables::sidt},
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame},
};

const MESSAGE: &str = "heap: re-entered on core 1";
/// A vector the kernel's IDT leaves empty outside its own unit-test build.
const VECTOR: u8 = 0x48;
/// How long CPU 1 allocates under IPIs before the test gives up.
const RUN_FOR: Duration = Duration::from_secs(3);

/// Set by CPU 1 once its IDT has `VECTOR` and its allocation loop starts.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Set while the `VECTOR` handler runs (CPU 1 only).
static IN_HANDLER: AtomicBool = AtomicBool::new(false);
/// `VECTOR` handlers that allocated without landing inside a heap call.
static HANDLED: AtomicU64 = AtomicU64::new(0);
static TEST_IDT: Once<InterruptDescriptorTable> = Once::new();

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("heap_reentry::an_allocating_interrupt_handler_panics... ");
    let mut results = [0u64; 2];
    let ran = run_on_all(
        |_| match get_cpu_id() {
            0 => send_ipis(),
            1 => allocate_under_ipis(),
            _ => 0,
        },
        0,
        |cpu, r| {
            if cpu < 2 {
                results[cpu] = r;
            }
        },
    );
    s_println!("[failed]");
    s_println!(
        "Error: no re-entry panic in {RUN_FOR:?} ({ran:?}; {} IPIs sent, CPU 1: {} loop rounds, {} handlers allocated \
         between heap calls)",
        results[0],
        results[1],
        HANDLED.load(Ordering::SeqCst)
    );
    exit_qemu(QemuExitCode::Failed)
}

/// CPU 1: installs the test IDT, then allocates and frees (small and large blocks) until `RUN_FOR` passes. Returns
/// the loop rounds (it only returns if no handler ever landed inside the heap).
fn allocate_under_ipis() -> u64 {
    let idt = TEST_IDT.call_once(|| {
        let live = sidt();
        assert_eq!(usize::from(live.limit) + 1, size_of::<InterruptDescriptorTable>(), "unexpected IDT size");
        // SAFETY: IDTR points at the kernel's live IDT, a `'static` `InterruptDescriptorTable` of that size; this
        // copies it (gates are plain data).
        let mut idt = unsafe { live.base.as_ptr::<InterruptDescriptorTable>().read() };
        idt[VECTOR].set_handler_fn(allocating_handler);
        idt
    });
    idt.load();
    interrupts::enable();
    STARTED.store(true, Ordering::SeqCst);
    let deadline = time::now() + RUN_FOR;
    let mut rounds = 0u64;
    while time::now() < deadline {
        for _ in 0..256 {
            let a = black_box(Box::new([rounds as u8; 48]));
            let v: Vec<u8> = black_box(Vec::with_capacity(3000));
            let big: Vec<u8> = black_box(Vec::with_capacity(200_000));
            drop((a, v, big));
            rounds += 1;
        }
    }
    rounds
}

/// The boot CPU: once CPU 1 runs its loop, sends it `VECTOR` IPIs until `RUN_FOR` passes; returns how many.
fn send_ipis() -> u64 {
    let deadline = time::now() + RUN_FOR + Duration::from_millis(500);
    while !STARTED.load(Ordering::SeqCst) {
        if time::now() > deadline {
            return 0;
        }
        core::hint::spin_loop();
    }
    let mut sent = 0;
    while time::now() < deadline {
        // SAFETY: `init` ran; CPU 1's IDT has `VECTOR` (`STARTED`), whose handler ends with an EOI.
        unsafe { testing::send_ipi(1, VECTOR) }.expect("CPU 1 is in the CPU map");
        sent += 1;
        for _ in 0..200 {
            core::hint::spin_loop();
        }
    }
    sent
}

/// Allocates and frees a block: fine between heap calls, a panic inside one (the heap's re-entry check).
extern "x86-interrupt" fn allocating_handler(_frame: InterruptStackFrame) {
    IN_HANDLER.store(true, Ordering::SeqCst);
    drop(black_box(Box::new([7u8; 100])));
    HANDLED.fetch_add(1, Ordering::Relaxed);
    IN_HANDLER.store(false, Ordering::SeqCst);
    // SAFETY: the end of a LAPIC-delivered interrupt's handler on CPU 1, after `init`.
    unsafe { testing::eoi() };
}

/// Checks whether the formatted panic message contains `MESSAGE`, without allocating.
struct Contains {
    window: [u8; MESSAGE.len()],
    filled: usize,
    found: bool,
}

impl Write for Contains {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &byte in s.as_bytes() {
            if self.filled < self.window.len() {
                self.window[self.filled] = byte;
                self.filled += 1;
            } else {
                self.window.rotate_left(1);
                *self.window.last_mut().expect("MESSAGE is not empty") = byte;
            }
            self.found |= self.filled == self.window.len() && self.window == *MESSAGE.as_bytes();
        }
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut contains = Contains { window: [0; MESSAGE.len()], filled: 0, found: false };
    let _ = write!(contains, "{}", info.message());
    if STARTED.load(Ordering::SeqCst) && get_cpu_id() == 1 && IN_HANDLER.load(Ordering::SeqCst) && contains.found {
        s_panic_println!("[ok] ({} handlers allocated between heap calls first)", HANDLED.load(Ordering::SeqCst));
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
