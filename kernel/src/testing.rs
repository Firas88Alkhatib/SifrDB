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

/// fw_cfg file holding the shard of a split lib run: `<i>/<n>` (`cargo xtask qemu-test --shards <n>`, and `ci`'s
/// unfiltered lib runs). Without it, every test is in this run.
pub const TEST_SHARD_FILE: &str = "opt/sifrdb/test-shard";

/// Most shards a lib run can be split into (xtask's `qemu_test::MAX_SHARDS`).
pub const MAX_SHARDS: u32 = 16;

/// The test filter from fw_cfg (`TEST_FILTER_FILE`), or `None` if xtask passed none.
fn test_filter(buf: &mut [u8; MAX_FILTER_LEN]) -> Option<&str> {
    fw_cfg::read_string(TEST_FILTER_FILE, buf)
}

/// One shard of a split run: test `k` of the list (registration order, the same in every run of one executable) is in
/// it if `k % count == index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shard {
    index: u32,
    count: u32,
}

impl Shard {
    /// Parses `<i>/<n>` (decimal digits only, `0 <= i < n <= MAX_SHARDS`).
    fn parse(text: &str) -> Option<Shard> {
        let number = |s: &str| {
            if s.is_empty() || s.len() > 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u32>().ok()
        };
        let (index, count) = text.split_once('/')?;
        let (index, count) = (number(index)?, number(count)?);
        (index < count && count <= MAX_SHARDS).then_some(Shard { index, count })
    }

    fn contains(self, k: usize) -> bool {
        k % self.count as usize == self.index as usize
    }
}

/// The shard from fw_cfg (`TEST_SHARD_FILE`), or `None` if xtask passed none. Panics (failing the run) on anything but
/// a valid `<i>/<n>`.
fn test_shard() -> Option<Shard> {
    let mut buf = [0; 16];
    let text = fw_cfg::read_string(TEST_SHARD_FILE, &mut buf)?;
    let shard = Shard::parse(text);
    Some(shard.unwrap_or_else(|| {
        panic!("fw_cfg {TEST_SHARD_FILE} is `{text}`: expected `<i>/<n>` with 0 <= i < n <= {MAX_SHARDS}")
    }))
}

/// What the runner does with one test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Run,
    /// In this shard, but the filter skips it.
    Filtered,
    /// Left to another shard (the filter is not consulted).
    OtherShard,
}

/// What happens to test `k` (its index in the list), named `name`, under `filter` and `shard`: no shard keeps every
/// test; within the shard, no filter runs everything, otherwise the full name must contain the filter (a plain
/// substring, case-sensitive).
fn selected(k: usize, name: &str, filter: Option<&str>, shard: Option<Shard>) -> Selection {
    if shard.is_some_and(|s| !s.contains(k)) {
        Selection::OtherShard
    } else if filter.is_none_or(|f| name.contains(f)) {
        Selection::Run
    } else {
        Selection::Filtered
    }
}

/// Entry of `custom_test_frameworks`: runs every test of its shard (see `test_shard`) selected by the filter (see
/// `test_filter`), prints the result line xtask reads, then exits QEMU with success. The line is `test result: ok.
/// <passed> passed; <filtered> filtered out; <total> total`, and with a shard `test result: ok. <passed> passed;
/// <filtered> filtered out; <other> in other shards; <total> total`. A failing test panics and never gets here. xtask
/// requires the line and the counts to add up to the total, checks a shard's own count, and, without a filter,
/// requires `filtered == 0` and `passed > 0`.
pub fn test_runner(tests: &[&dyn Testable]) {
    let mut buf = [0; MAX_FILTER_LEN];
    let filter = test_filter(&mut buf);
    let shard = test_shard();
    s_print!("running {} tests", tests.len());
    if let Some(Shard { index, count }) = shard {
        s_print!(", shard {index}/{count}");
    }
    match filter {
        Some(f) => s_println!(", filter `{f}`"),
        None => s_println!(),
    }
    // Counted as they run (not precomputed), so the line reports what actually ran.
    let (mut passed, mut filtered, mut other) = (0, 0, 0);
    for (k, test) in tests.iter().enumerate() {
        match selected(k, test.name(), filter, shard) {
            Selection::Run => {
                test.run();
                passed += 1;
            }
            Selection::Filtered => filtered += 1,
            Selection::OtherShard => other += 1,
        }
    }
    let total = tests.len();
    match shard {
        Some(_) => s_println!(
            "test result: ok. {passed} passed; {filtered} filtered out; {other} in other shards; {total} total"
        ),
        None => s_println!("test result: ok. {passed} passed; {filtered} filtered out; {total} total"),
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
    use Selection::{Filtered, Run};
    assert_eq!(selected(0, "sifrdb_kernel::anything", None, None), Run);
    assert_eq!(selected(1, "sifrdb_kernel::time::tests::busy_wait", Some("time::tests"), None), Run);
    let full = "sifrdb_kernel::time::tests::busy_wait";
    assert_eq!(selected(2, full, Some(full), None), Run);
    assert_eq!(selected(3, full, Some("Time"), None), Filtered);
    assert_eq!(selected(4, "sifrdb_kernel::time", Some("sifrdb_kernel::time::tests"), None), Filtered);
}

/// Test `k` is in shard `k % n`, and the filter applies only within the shard: a test of another shard counts as
/// `OtherShard` whether or not the filter matches it.
#[test_case]
fn shard_takes_every_nth_test_and_filters_within_it() {
    use Selection::{Filtered, OtherShard, Run};
    let s = |index, count| Some(Shard { index, count });
    assert_eq!(selected(0, "a::x", None, s(0, 2)), Run);
    assert_eq!(selected(1, "a::x", None, s(0, 2)), OtherShard);
    assert_eq!(selected(1, "a::x", None, s(1, 2)), Run);
    assert_eq!(selected(7, "a::x", None, s(1, 3)), Run);
    assert_eq!(selected(8, "a::x", None, s(1, 3)), OtherShard);
    assert_eq!(selected(2, "a::x", Some("x"), s(0, 2)), Run);
    assert_eq!(selected(2, "a::x", Some("y"), s(0, 2)), Filtered);
    assert_eq!(selected(3, "a::x", Some("x"), s(0, 2)), OtherShard);
    assert_eq!(selected(3, "a::x", Some("y"), s(0, 2)), OtherShard);
    // One shard of one keeps everything; every test is in exactly one shard of n.
    assert!((0..40).all(|k| selected(k, "a", None, s(0, 1)) == Run));
    for n in 1..=MAX_SHARDS {
        for k in 0..40 {
            let runs = (0..n).filter(|&i| selected(k, "a", None, s(i, n)) == Run).count();
            assert_eq!(runs, 1, "test {k} of {n} shards");
        }
    }
}

#[test_case]
fn shard_parses_only_i_slash_n_in_range() {
    assert_eq!(Shard::parse("0/2"), Some(Shard { index: 0, count: 2 }));
    assert_eq!(Shard::parse("1/2"), Some(Shard { index: 1, count: 2 }));
    assert_eq!(Shard::parse("0/1"), Some(Shard { index: 0, count: 1 }));
    assert_eq!(Shard::parse("15/16"), Some(Shard { index: 15, count: 16 }));
    for bad in [
        "", "/", "1", "0/", "/2", "2/2", "3/2", "0/0", "0/17", "16/16", "-1/2", "+0/2", "0/+2", " 0/2", "0/2 ",
        "0/2/3", "a/2", "0x0/2", "000/2", "0/0002",
    ] {
        assert_eq!(Shard::parse(bad), None, "{bad:?}");
    }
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
        let name = "sifrdb_kernel::testing::the_filter_is_present_exactly_when_xtask_passed_one";
        assert_eq!(selected(0, name, Some(f), None), Selection::Run);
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
