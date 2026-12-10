//! In-QEMU test harness (ADR 0006, roadmap 0.2): runs `#[test_case]` functions, reports over serial, and ends the run
//! through QEMU's `isa-debug-exit` device.
//!
//! Always compiled (not only under `cfg(test)`): integration tests in `kernel/tests/` link against the normal library
//! build, and need `exit_qemu` and `QemuExitCode` from it. It is a few small functions; the `#[test_case]` items below
//! only exist in test builds.

use core::any::type_name;

use x86_64::instructions::port::Port;

/// I/O port of the `isa-debug-exit` device (`-device isa-debug-exit,iobase=0xf4,iosize=0x04`, set by xtask).
const ISA_DEBUG_EXIT_PORT: u16 = 0xf4;

/// Value written to `isa-debug-exit`. QEMU then exits with status `(value << 1) | 1`: 33 for success, 35 for failure.
/// Both are distinct from 0 (normal QEMU exit) and 1 (QEMU error). xtask decodes them in `qemu::Outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum QemuExitCode {
    Success = 0x10,
    Failed = 0x11,
}

/// Ends the QEMU run with `code`. Halts forever if the device is missing (e.g. not running under xtask).
pub fn exit_qemu(code: QemuExitCode) -> ! {
    let mut port = Port::<u32>::new(ISA_DEBUG_EXIT_PORT);
    // SAFETY: port 0xf4 is the isa-debug-exit device with a 4-byte I/O size; writing to it only makes QEMU exit and
    // touches no memory. Without the device, the write is ignored by the platform.
    unsafe { port.write(code as u32) };
    crate::cpu::halt_loop()
}

/// A test the runner can execute: prints its name, runs, prints `[ok]`. A failure panics, and the panic handler
/// prints `[failed]` and exits with `QemuExitCode::Failed`.
pub trait Testable {
    fn run(&self);
}

impl<T: Fn()> Testable for T {
    fn run(&self) {
        s_print!("{}... ", type_name::<T>());
        self();
        s_println!("[ok]");
    }
}

/// Entry of `custom_test_frameworks`: runs every test, then exits QEMU with success.
pub fn test_runner(tests: &[&dyn Testable]) {
    s_println!("running {} tests", tests.len());
    for test in tests {
        test.run();
    }
    exit_qemu(QemuExitCode::Success);
}

/// Panic path while testing: report the failure and exit with `QemuExitCode::Failed`. Prints through the panic-safe
/// path, so a panic while the serial lock is held still reports.
pub fn test_panic(info: &core::panic::PanicInfo) -> ! {
    s_panic_println!("[failed]");
    s_panic_println!("Error: {}", info);
    exit_qemu(QemuExitCode::Failed)
}

/// Start of the unmapped guard page below this core's double-fault IST stack, for `tests/stack_guard.rs`.
///
/// # Safety
///
/// `init` has run and the caller is on the boot CPU (its `PerCPU` exists).
pub unsafe fn double_fault_stack_guard() -> u64 {
    // SAFETY: the caller guarantees `per_cpu_init` ran on this core.
    let gdt = unsafe { crate::cpu::per_cpu::get_cpu_info() }.gdt;
    gdt.ist_stack(crate::cpu::gdt::ist::DOUBLE_FAULT).guard().as_u64()
}

#[test_case]
fn harness_runs_a_passing_test() {
    // `black_box` keeps the check at run time (and keeps clippy's `eq_op` quiet).
    assert_eq!(core::hint::black_box(1u32) + 1, 2);
}

/// Exists only to prove the harness reports a failure: `cargo xtask qemu-test --features harness-selftest-fail`
/// must exit non-zero.
#[cfg(feature = "harness-selftest-fail")]
#[test_case]
fn harness_selftest_fail() {
    assert_eq!(core::hint::black_box(1u32) + 1, 3, "deliberate failure (feature `harness-selftest-fail`)");
}
