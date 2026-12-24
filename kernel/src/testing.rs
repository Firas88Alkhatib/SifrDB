//! In-QEMU test harness (ADR 0006, roadmap 0.2): runs `#[test_case]` functions, reports over serial, and ends the run
//! through QEMU's `isa-debug-exit` device.
//!
//! Always compiled (not only under `cfg(test)`): integration tests in `kernel/tests/` link against the normal library
//! build, and need `exit_qemu` and `QemuExitCode` from it. It is a few small functions; the `#[test_case]` items below
//! only exist in test builds.

use core::any::type_name;

use x86_64::instructions::port::Port;

use crate::drivers::fw_cfg;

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

/// A test the runner can execute: prints its name, runs, prints `[ok]` and its wall time. A failure panics, and the panic handler
/// prints `[failed]` and exits with `QemuExitCode::Failed`.
pub trait Testable {
    /// The full path of the test function (e.g. `sifrdb_kernel::time::tests::busy_wait_10ms_matches_the_pm_timer`),
    /// which `--filter` matches against.
    fn name(&self) -> &'static str;
    fn run(&self);
}

impl<T: Fn()> Testable for T {
    fn name(&self) -> &'static str {
        type_name::<T>()
    }

    fn run(&self) {
        s_print!("{}... ", self.name());
        let start = crate::time::now();
        self();
        // Each test's wall time, to find the slow ones (`time::now` is up: the runner starts after `init`).
        let micros = (crate::time::now() - start).as_micros();
        s_println!("[ok] ({}.{} ms)", micros / 1000, micros % 1000 / 100);
    }
}

/// fw_cfg file holding the test filter: `cargo xtask qemu-test --filter <s>` passes
/// `-fw_cfg name=opt/sifrdb/test-filter,string=<s>`, so a filtered run needs no rebuild.
pub const TEST_FILTER_FILE: &str = "opt/sifrdb/test-filter";

/// Longest filter accepted, in bytes (xtask refuses longer ones; an xtask unit test checks it matches
/// `qemu_test::MAX_FILTER_LEN`).
pub const MAX_FILTER_LEN: usize = 128;

/// fw_cfg file xtask passes to every test run: `sifrdb,probe;filter=1` if it also passed a filter, else
/// `sifrdb,probe;filter=0`. Lets a test check the fw_cfg read end to end (lookup, bytes, the `,,` escaping) and that
/// an unfiltered run really sees no filter.
pub const TEST_PROBE_FILE: &str = "opt/sifrdb/test-probe";

/// The test filter from fw_cfg (`TEST_FILTER_FILE`), or `None` if xtask passed none.
fn test_filter(buf: &mut [u8; MAX_FILTER_LEN]) -> Option<&str> {
    fw_cfg::read_string(TEST_FILTER_FILE, buf)
}

/// Whether the test named `name` runs under `filter`: no filter runs everything; otherwise the full name must contain
/// the filter (a plain substring, case-sensitive).
fn selected(name: &str, filter: Option<&str>) -> bool {
    filter.is_none_or(|f| name.contains(f))
}

/// Entry of `custom_test_frameworks`: runs every test selected by the filter (see `test_filter`), prints the result line
/// xtask reads (`test result: ok. <passed> passed; <filtered> filtered out; <total> total`), then exits QEMU with
/// success. A failing test panics and never gets here. xtask requires the line, `passed + filtered == total`, and,
/// without a filter, `filtered == 0` and `passed > 0`.
pub fn test_runner(tests: &[&dyn Testable]) {
    let mut buf = [0; MAX_FILTER_LEN];
    let filter = test_filter(&mut buf);
    let mut filtered = 0;
    match filter {
        Some(f) => s_println!("running {} tests, filter `{f}`", tests.len()),
        None => s_println!("running {} tests", tests.len()),
    }
    // Counted as they run (not precomputed), so the line reports what actually ran.
    let mut passed = 0;
    for test in tests {
        if selected(test.name(), filter) {
            test.run();
            passed += 1;
        } else {
            filtered += 1;
        }
    }
    s_println!("test result: ok. {passed} passed; {filtered} filtered out; {} total", tests.len());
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

/// Sends a fixed IPI with `vector` to core `cpu`, for integration tests that install their own handler on it
/// (`tests/heap_reentry.rs`). Err if `cpu` is not in the CPU map.
///
/// # Safety
///
/// `init` has run (the calling core's `PerCPU` and LAPIC exist), and core `cpu`'s IDT has a handler for `vector` that
/// ends with [`eoi`].
pub unsafe fn send_ipi(cpu: usize, vector: u8) -> Result<(), &'static str> {
    let apic_id = crate::cpu::apic_id_of(cpu).ok_or("send_ipi: no such CPU")?;
    // SAFETY: `init` ran `per_cpu_init` on this core (caller); `send_ipi` does not call `with_local_apic` again.
    unsafe { crate::cpu::per_cpu::with_local_apic(|lapic| lapic.send_ipi(apic_id, vector)) };
    Ok(())
}

/// Signals end-of-interrupt to this core's LAPIC, at the end of a test's own interrupt handler ([`send_ipi`]).
///
/// # Safety
///
/// Called once, at the end of a handler of a LAPIC-delivered interrupt on a core that ran `per_cpu_init`.
pub unsafe fn eoi() {
    // SAFETY: forwarded from the caller.
    unsafe { crate::cpu::idt::eoi() }
}

#[test_case]
fn filter_selects_by_substring_of_the_full_name() {
    assert!(selected("sifrdb_kernel::anything", None));
    assert!(selected("sifrdb_kernel::time::tests::busy_wait", Some("time::tests")));
    assert!(selected("sifrdb_kernel::time::tests::busy_wait", Some("sifrdb_kernel::time::tests::busy_wait")));
    assert!(!selected("sifrdb_kernel::time::tests::busy_wait", Some("Time")));
    assert!(!selected("sifrdb_kernel::time", Some("sifrdb_kernel::time::tests")));
}

/// Stands in for a test function: `Testable::name` is its full path, which is what the filter sees (and what the
/// runner prints).
#[cfg(test)]
fn name_probe() {}

#[test_case]
fn test_names_are_full_paths() {
    let probe: &dyn Testable = &name_probe;
    assert_eq!(probe.name(), "sifrdb_kernel::testing::name_probe");
}

/// The fw_cfg read, end to end, against what xtask passed: the probe file (`TEST_PROBE_FILE`) reads back exactly
/// (including the comma QEMU needed escaped), and the runner's filter is present exactly when the probe says xtask
/// passed one. So an unfiltered run must see `None`, and a filtered one (`ci` runs `testing::` filtered) `Some`.
#[test_case]
fn the_filter_is_present_exactly_when_xtask_passed_one() {
    let mut probe_buf = [0; 32];
    let probe = fw_cfg::read_string(TEST_PROBE_FILE, &mut probe_buf).expect("xtask passes the probe fw_cfg file");
    let filtered = match probe {
        "sifrdb,probe;filter=0" => false,
        "sifrdb,probe;filter=1" => true,
        other => panic!("probe file reads {other:?}"),
    };
    let mut buf = [0; MAX_FILTER_LEN];
    let filter = test_filter(&mut buf);
    assert_eq!(filter.is_some(), filtered, "filter {filter:?}, probe {probe:?}");
    if let Some(f) = filter {
        assert!(selected("sifrdb_kernel::testing::the_filter_is_present_exactly_when_xtask_passed_one", Some(f)));
    }
    assert_eq!(fw_cfg::read_string("opt/sifrdb/no-such-file", &mut buf), None);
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
