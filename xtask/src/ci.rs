//! `ci` (the local gate, ADR 0008) and `check` (the fast inner-loop gate). Both run every stage, even after a failure,
//! then print a summary table in a fixed stage order.
//!
//! `ci` schedule:
//! - From the start, in the background: `loom` (own target directory), `miri` (its three runs at once, each with its
//!   own target directory) and `fuzz` (`cargo xtask fuzz` for `fuzz::CI_TIME` seconds per target, `fuzz::CI_WORKERS`
//!   at once, in `target/fuzz/`; skipped when cargo-fuzz is missing). They never wait for the main target directory's
//!   lock.
//! - In the foreground, in order, output straight to the terminal: fmt, clippy, host-tests, no-std-build. They share the
//!   main target directory (Cargo would serialize them on its lock anyway).
//! - Then `kernel-builds` builds the three kernel test variants one after another (debug, release, debug with
//!   `harness-selftest-fail`; xAPIC reuses the debug images) and the release kernel image for `e2e`, and every QEMU run
//!   of the four QEMU stages boots in one pool, `sched::vm_slots` VMs at a time (each VM gets `-smp 4` worth of host
//!   CPUs), lib unit tests first. `e2e` (the echo server tested from the host, `cargo xtask e2e`) runs next to that
//!   pool in its own VM (one busy vCPU: it is not counted against the pool's slots).
//!
//! The background and kernel stages write to `target/xtask-logs/<stage>.log` (kept after the run, replaced by the next
//! one) and are printed as one block each when they end (loom and miri not before the terminal stages are done): a
//! line for a passing stage (plus the per-executable summary for QEMU stages), the log's tail for a failing one, so
//! concurrent output never interleaves. One progress line is printed per QEMU run as it ends.
//!
//! `check` runs fmt, clippy, host-tests and the debug QEMU tests (in parallel VMs), all to the terminal.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::{
    BuildOptions, Profile, Result, changes, e2e, image,
    output::{self, Log},
    qemu::QemuOptions,
    qemu_test::{self, Job},
    sched, target_dir,
    workspace::{self, Members, cargo, run_status},
};

/// Kernel feature that adds a deliberately failing in-QEMU test (see `kernel/Cargo.toml`).
const HARNESS_SELFTEST_FEATURE: &str = "harness-selftest-fail";

/// Host crates with lock-free code: model-checked with loom (they support `cfg(loom)`) and run under miri. Each has a
/// `tests/stress.rs`, which miri also runs with several scheduler seeds.
const CONCURRENT_CRATES: &[&str] = &["spsc-ring", "exec", "dma-pool", "heap", "flushgroup"];

/// Host crates run under miri (`miri_runs`): the loom crates, plus `virtio-core`, whose split queue shares raw memory
/// with a device (simulated by a second thread in its `tests/stress.rs`; no loom model), and `kv`, whose values are
/// raw reference-counted allocations lent across cores, and `memtable`, whose skiplist lives in a raw-pointer arena.
/// Each has a `tests/stress.rs`.
const MIRI_CRATES: &[&str] = &["spsc-ring", "exec", "dma-pool", "virtio-core", "kv", "memtable", "heap", "flushgroup"];

/// `no_std` crates the kernel uses (or will): built for the kernel's target, so a `std` use fails CI before the kernel
/// depends on them.
const NO_STD_CRATES: &[&str] = &[
    "spsc-ring",
    "timeconv",
    "exec",
    "pci",
    "dma-pool",
    "virtio-core",
    "resp",
    "shard",
    "kv",
    "netcfg",
    "steer",
    "nvme-core",
    "wal",
    "memtable",
    "heap",
    "crc32c",
    "sstable",
    "lsm",
    "flushgroup",
];

/// The kernel's target triple.
const KERNEL_TARGET: &str = "x86_64-unknown-none";

/// Lines of a failing concurrent stage's log printed (the whole log stays in `target/xtask-logs/`).
const FAILED_LOG_TAIL: usize = 200;

/// libtest threads for the loom models (`RUST_TEST_THREADS`). The run is dominated by one long model, so 4 threads
/// take about as long as 24 (measured: 10.5 s vs 10.2 s alone), and leave the CPUs to the test VMs.
const LOOM_TEST_THREADS: usize = 4;

/// Number of `miri_runs`.
const MIRI_RUNS: usize = 3;

/// The filter of `qemu-tests-filter`: selects the harness's own tests (`sifrdb_kernel::testing::...`), including the
/// one that checks the filter arrived through fw_cfg.
const CI_FILTER: &str = "testing::";

/// Shards of the lib's unit-test executable in the unfiltered QEMU stages (`Stage::shards`).
const LIB_SHARDS: u32 = 2;

/// A stage of `ci` or `check`. The order of `CI_STAGES` / `CHECK_STAGES` is the summary's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Fmt,
    Clippy,
    HostTests,
    NoStdBuild,
    Loom,
    Miri,
    Fuzz,
    KernelBuilds,
    QemuTests,
    QemuTestsFilter,
    QemuTestsRelease,
    QemuTestsXapic,
    HarnessSelftest,
    E2e,
    E2eTap,
}

const CI_STAGES: [Stage; 15] = [
    Stage::Fmt,
    Stage::Clippy,
    Stage::HostTests,
    Stage::NoStdBuild,
    Stage::Loom,
    Stage::Miri,
    Stage::Fuzz,
    Stage::KernelBuilds,
    Stage::QemuTests,
    Stage::QemuTestsFilter,
    Stage::QemuTestsRelease,
    Stage::QemuTestsXapic,
    Stage::HarnessSelftest,
    Stage::E2e,
    Stage::E2eTap,
];

const CHECK_STAGES: [Stage; 4] = [Stage::Fmt, Stage::Clippy, Stage::HostTests, Stage::QemuTests];

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Fmt => "fmt",
            Stage::Clippy => "clippy",
            Stage::HostTests => "host-tests",
            Stage::NoStdBuild => "no-std-build",
            Stage::Loom => "loom",
            Stage::Miri => "miri",
            Stage::Fuzz => "fuzz",
            Stage::KernelBuilds => "kernel-builds",
            Stage::QemuTests => "qemu-tests",
            Stage::QemuTestsFilter => "qemu-tests-filter",
            Stage::QemuTestsRelease => "qemu-tests-release",
            Stage::QemuTestsXapic => "qemu-tests-xapic",
            Stage::HarnessSelftest => "harness-selftest",
            Stage::E2e => "e2e",
            Stage::E2eTap => "e2e-tap",
        }
    }

    /// For a QEMU stage: which kernel build it boots, with which VM options.
    fn qemu(self) -> Option<(Build, QemuOptions)> {
        let x2apic = QemuOptions::default();
        match self {
            Stage::QemuTests => Some((Build::Debug, x2apic)),
            // The debug lib tests again, filtered: `--filter` end to end (fw_cfg, the runner's counts).
            Stage::QemuTestsFilter => Some((Build::Debug, x2apic)),
            Stage::QemuTestsRelease => Some((Build::Release, x2apic)),
            // The same debug tests with x2APIC hidden, so the xAPIC (MMIO) LAPIC and IPI paths run too.
            Stage::QemuTestsXapic => Some((Build::Debug, QemuOptions { no_x2apic: true, ..QemuOptions::default() })),
            Stage::HarnessSelftest => Some((Build::Selftest, x2apic)),
            _ => None,
        }
    }

    /// How many VMs a QEMU stage splits the lib's unit-test executable into (the debug run alone takes the whole
    /// 120 s timeout: 119 s on a quiet machine at roadmap 8.2b-i, when the self-test, then still whole, timed out
    /// under `ci`'s load). The self-test's deliberate failure is in one shard, the other must pass
    /// (`Report::only_lib_unit_tests_failed`). The filtered run stays whole.
    fn shards(self) -> u32 {
        match self {
            Stage::QemuTests | Stage::QemuTestsRelease | Stage::QemuTestsXapic | Stage::HarnessSelftest => LIB_SHARDS,
            _ => 1,
        }
    }

    /// The filter a QEMU stage boots its executables with.
    fn filter(self) -> Option<&'static str> {
        (self == Stage::QemuTestsFilter).then_some(CI_FILTER)
    }
}

/// A kernel test build `ci` needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Build {
    Debug,
    Release,
    Selftest,
}

/// Built in this order (each QEMU stage needs exactly one).
const BUILDS: [Build; 3] = [Build::Debug, Build::Release, Build::Selftest];

impl Build {
    fn options(self) -> BuildOptions {
        match self {
            Build::Debug => BuildOptions { profile: Profile::Debug, features: None },
            Build::Release => BuildOptions { profile: Profile::Release, features: None },
            Build::Selftest => {
                BuildOptions { profile: Profile::Debug, features: Some(HARNESS_SELFTEST_FEATURE.to_owned()) }
            }
        }
    }

    fn name(self) -> &'static str {
        match self {
            Build::Debug => "debug",
            Build::Release => "release",
            Build::Selftest => HARNESS_SELFTEST_FEATURE,
        }
    }
}

/// A cargo command: its arguments and the environment variables it sets.
#[derive(Debug, PartialEq, Eq)]
struct CargoRun {
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

impl CargoRun {
    fn run(&self, log: &Log) -> Result<bool> {
        let env: String = self.env.iter().map(|(k, v)| format!("{k}={v:?} ")).collect();
        log.line(&format!("xtask: {env}cargo {}", self.args.join(" ")));
        let mut cmd = cargo();
        cmd.args(&self.args).envs(self.env.iter().map(|(k, v)| (k, v)));
        run_status(&mut cmd, log)
    }
}

/// `-p <crate>` for each crate.
fn package_args(crates: &[&str]) -> impl Iterator<Item = String> {
    crates.iter().flat_map(|c| ["-p".to_owned(), (*c).to_owned()])
}

/// `added` appended to the flags already in `existing` (e.g. the user's `RUSTFLAGS`), so they are not lost.
fn append_flags(existing: Option<&str>, added: &str) -> String {
    match existing.map(str::trim) {
        Some(flags) if !flags.is_empty() => format!("{flags} {added}"),
        _ => added.to_owned(),
    }
}

/// An environment variable as a `String`, or `None` if unset or not UTF-8.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// `Err` carries a short reason shown under the summary table.
type StageResult = std::result::Result<(), String>;

#[derive(Debug)]
struct StageReport {
    name: &'static str,
    result: StageResult,
    elapsed: Duration,
    /// Set when the stage did not run because nothing it checks changed (`changes::Scope`): the reason.
    skipped: Option<String>,
}

/// Collects stage results from any thread, and hands them back in the declared stage order.
struct Board {
    stages: &'static [Stage],
    reports: Mutex<Vec<Option<StageReport>>>,
}

impl Board {
    fn new(stages: &'static [Stage]) -> Board {
        Board { stages, reports: Mutex::new(stages.iter().map(|_| None).collect()) }
    }

    fn record(&self, stage: Stage, result: StageResult, elapsed: Duration) {
        let i = self.stages.iter().position(|&s| s == stage).expect("recorded a stage that is not on the board");
        let mut reports = self.reports.lock().unwrap_or_else(|p| p.into_inner());
        assert!(reports[i].is_none(), "stage {} recorded twice", stage.name());
        reports[i] = Some(StageReport { name: stage.name(), result, elapsed, skipped: None });
    }

    /// Records `stage` as skipped (passed without running) with the reason, which the summary prints.
    fn skip(&self, stage: Stage, reason: String) {
        let i = self.stages.iter().position(|&s| s == stage).expect("skipped a stage that is not on the board");
        let mut reports = self.reports.lock().unwrap_or_else(|p| p.into_inner());
        assert!(reports[i].is_none(), "stage {} recorded twice", stage.name());
        reports[i] =
            Some(StageReport { name: stage.name(), result: Ok(()), elapsed: Duration::ZERO, skipped: Some(reason) });
    }

    /// Every stage's report in declared order; a stage that never recorded (a bug, or a panicked thread) fails.
    fn into_reports(self) -> Vec<StageReport> {
        let reports = self.reports.into_inner().unwrap_or_else(|p| p.into_inner());
        reports
            .into_iter()
            .zip(self.stages)
            .map(|(report, stage)| {
                report.unwrap_or_else(|| StageReport {
                    name: stage.name(),
                    result: Err("did not run".to_owned()),
                    elapsed: Duration::ZERO,
                    skipped: None,
                })
            })
            .collect()
    }
}

/// Runs a stage, its output going into the stage's log file (`log_path`), then printed on the terminal in one piece,
/// and records it; a failure names the log, so a flaky failure can still be read after the terminal output is gone.
/// Without a log file (it cannot be created), the output goes straight to the terminal.
fn sequential(gate: &str, board: &Board, stage: Stage, f: impl FnOnce(&Log) -> StageResult) {
    println!("\n==> {gate}: {}", stage.name());
    let start = Instant::now();
    let log = Log::file(&log_path(stage)).unwrap_or(Log::Terminal);
    let result = guarded(|| f(&log));
    let result = match log.contents() {
        Some((path, text)) => {
            Log::Terminal.block(&text);
            result.map_err(|e| format!("{e} (log: {})", path.display()))
        }
        None => result,
    };
    board.record(stage, result, start.elapsed());
}

/// This run's log directory, `target/xtask-logs/<pid>/`: per process, so concurrent `ci` runs don't overwrite each
/// other's logs.
fn logs_dir() -> PathBuf {
    target_dir().join("xtask-logs").join(std::process::id().to_string())
}

/// Where a concurrent stage's log goes: `<logs_dir>/<stage>.log`.
fn log_path(stage: Stage) -> PathBuf {
    logs_dir().join(format!("{}.log", stage.name()))
}

/// Deletes the log directories of `ci` runs whose process is gone (so the last run's logs stay until the next run).
fn remove_stale_logs() {
    let Ok(entries) = std::fs::read_dir(target_dir().join("xtask-logs")) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let stale = match name.to_str().and_then(|n| n.parse::<u32>().ok()) {
            Some(pid) => !Path::new(&format!("/proc/{pid}")).exists(),
            // Logs from before per-run directories (`<stage>.log` directly in xtask-logs/).
            None => name.to_str().is_some_and(|n| n.ends_with(".log")),
        };
        if stale {
            let path = entry.path();
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
}

/// Runs `f`, turning a panic into a stage failure, so one broken stage can't stop the summary from printing.
fn guarded(f: impl FnOnce() -> StageResult) -> StageResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".to_owned());
        Err(format!("xtask panicked: {message}"))
    })
}

/// The log file of a concurrent stage, or (if it cannot be created) the reason, recorded as the stage's failure.
fn stage_log(board: &Board, stage: Stage) -> Option<Log> {
    match Log::file(&log_path(stage)) {
        Ok(log) => Some(log),
        Err(e) => {
            board.record(stage, Err(e.to_string()), Duration::ZERO);
            None
        }
    }
}

/// Prints a finished concurrent stage as one block and records it. `brief` is shown for a passing stage.
fn finish_captured(board: &Board, stage: Stage, log: &Log, result: StageResult, elapsed: Duration, brief: &str) {
    print!("{}", captured_block(stage.name(), &result, elapsed, log, brief));
    board.record(stage, result, elapsed);
}

/// A concurrent stage's block: a header line; for a passing stage, `brief`; for a failing one, the reason and the
/// log's last `FAILED_LOG_TAIL` lines.
fn captured_block(name: &str, result: &StageResult, elapsed: Duration, log: &Log, brief: &str) -> String {
    let secs = elapsed.as_secs_f64();
    let mut out = String::new();
    match result {
        Ok(()) => {
            let _ = writeln!(out, "\n==> ci: {name}: ok ({secs:.1} s)");
            out.push_str(brief.trim_start_matches('\n'));
        }
        Err(reason) => {
            let _ = writeln!(out, "\n==> ci: {name}: FAILED ({secs:.1} s): {reason}");
            if let Some((path, contents)) = log.contents() {
                let text = String::from_utf8_lossy(&contents);
                let (tail, cut) = output::tail(&text, FAILED_LOG_TAIL);
                if cut > 0 {
                    let _ = writeln!(out, "... ({cut} earlier lines in {})", path.display());
                }
                out.push_str(tail);
                if !tail.ends_with('\n') {
                    out.push('\n');
                }
                let _ = writeln!(out, "==> ci: {name}: end of log {}", path.display());
            }
        }
    }
    out
}

/// Runs a concurrent stage into its log file, then (once `print_after` is open) prints and records it.
fn captured(board: &Board, stage: Stage, f: impl FnOnce(&Log) -> StageResult, print_after: &Latch) {
    let Some(log) = stage_log(board, stage) else { return };
    let start = Instant::now();
    let result = guarded(|| f(&log));
    let elapsed = start.elapsed();
    print_after.wait();
    finish_captured(board, stage, &log, result, elapsed, "");
}

/// `cargo xtask ci`: every stage (see the module docs), then the summary. Returns whether all stages passed. `jobs` is
/// the CPU budget (`sched::jobs`).
pub fn run(timeout: Duration, full: bool, jobs: usize) -> bool {
    let start = Instant::now();
    let board = Board::new(&CI_STAGES);
    // Looked up once; if it fails, the stages that need it fail with the reason.
    let members = workspace::members().map_err(|e| e.to_string());
    remove_stale_logs();
    let root = crate::workspace_root();
    let scope = changes::scope(&root, full);
    let (loom_crates, miri_crates) = match &members {
        Ok(m) => {
            (scope.select(&crate_dirs(CONCURRENT_CRATES, m, &root)), scope.select(&crate_dirs(MIRI_CRATES, m, &root)))
        }
        // Unknown members: run everything, so nothing is skipped by mistake.
        Err(_) => (CONCURRENT_CRATES.to_vec(), MIRI_CRATES.to_vec()),
    };
    println!(
        "xtask: loom and miri: {}; loom: {}, miri: {} (logs in {})",
        scope.describe(),
        list_or_none(&loom_crates),
        list_or_none(&miri_crates),
        logs_dir().display()
    );

    // loom and miri have their own target directories, so they don't wait for the main one's lock; they print once
    // the terminal stages are done.
    // The fuzz stage's workers keep their CPUs from the VMs too (when cargo-fuzz is there to run it).
    let fuzz_ready = crate::fuzz::available();
    let slots = vm_slots(jobs, !loom_crates.is_empty(), !miri_crates.is_empty(), fuzz_ready.is_ok());
    let terminal_done = Latch::default();
    thread::scope(|s| {
        let (scope, loom_crates, miri_crates) = (&scope, &loom_crates, &miri_crates);
        let (shared, terminal) = (&board, &terminal_done);
        s.spawn(move || match loom_crates.is_empty() {
            true => shared.skip(Stage::Loom, format!("no loom crate changed ({})", scope.describe())),
            false => captured(shared, Stage::Loom, |log| loom_stage(log, loom_crates), terminal),
        });
        s.spawn(move || match miri_crates.is_empty() {
            true => shared.skip(Stage::Miri, format!("no miri crate changed ({})", scope.describe())),
            false => captured(shared, Stage::Miri, |log| miri_stage(log, miri_crates), terminal),
        });
        let fuzz_ready = &fuzz_ready;
        s.spawn(move || match fuzz_ready {
            Err(reason) => shared.skip(Stage::Fuzz, reason.clone()),
            Ok(()) => fuzz_stage(shared, terminal),
        });
        {
            // Opens the latch even if a stage panics, so the background threads can't wait forever.
            let _open = terminal_done.opener();
            sequential("ci", &board, Stage::Fmt, fmt_check);
            sequential("ci", &board, Stage::Clippy, |log| clippy(members.as_ref()?, log));
            sequential("ci", &board, Stage::HostTests, |log| {
                check(host_tests(members.as_ref()?, log), "a host test failed")
            });
            sequential("ci", &board, Stage::NoStdBuild, |log| {
                check(no_std_build(NO_STD_CRATES).run(log), "a no_std crate failed to build")
            });
            println!("\n==> ci: kernel-builds, then the QEMU stages ({slots} VMs at once)");
        }
        // A panic here leaves the remaining kernel stages unrecorded: the board reports them as failed.
        if let Err(e) = guarded(|| {
            kernel_stages(&board, timeout, slots);
            Ok(())
        }) {
            eprintln!("xtask: the kernel stages stopped: {e}");
        }
    });

    let reports = board.into_reports();
    print!("\n{}", format_summary("ci", &reports, start.elapsed()));
    reports.iter().all(|r| r.result.is_ok())
}

/// `names` with their workspace-relative directories (`crates/ring` for `spsc-ring`); a name that is not a member keeps
/// an empty directory, which no change selects (`changes::Scope::Full` still selects it).
fn crate_dirs<'a>(names: &[&'a str], members: &Members, root: &Path) -> Vec<(&'a str, String)> {
    names
        .iter()
        .map(|&name| {
            let dir = members
                .host
                .iter()
                .find(|p| p.name == name)
                .and_then(|p| {
                    p.manifest_path.parent()?.strip_prefix(root).ok().map(|d| d.to_string_lossy().replace('\\', "/"))
                })
                .unwrap_or_default();
            (name, dir)
        })
        .collect()
}

fn list_or_none(crates: &[&str]) -> String {
    if crates.is_empty() { "none".to_owned() } else { crates.join(", ") }
}

/// Test VMs at once. Host CPUs are left to loom and miri while `ci` boots test VMs next to them, only when they run:
/// loom's test threads, one per concurrent miri run (miri interprets on one thread), and one for xtask and Cargo. The
/// VMs' timing tests (TSC/PM-timer/LAPIC calibrations, the TSC warp check) then never compete with loom or miri.
fn vm_slots(jobs: usize, loom: bool, miri: bool, fuzz: bool) -> usize {
    sched::vm_slots(jobs, reserved_cpus(loom, miri) + if fuzz { crate::fuzz::CI_WORKERS } else { 0 })
}

/// Host CPUs loom and miri (when they run) and xtask with Cargo keep (`vm_slots`); `fuzz` adds its workers.
fn reserved_cpus(loom: bool, miri: bool) -> usize {
    (if loom { LOOM_TEST_THREADS } else { 0 }) + if miri { MIRI_RUNS } else { 0 } + 1
}

/// The `fuzz` stage (`fuzz::ci_stage`) into its log; its per-target logs go next to it, in `fuzz/`.
fn fuzz_stage(board: &Board, print_after: &Latch) {
    let Some(log) = stage_log(board, Stage::Fuzz) else { return };
    let start = Instant::now();
    let mut brief = String::new();
    let result = guarded(|| crate::fuzz::ci_stage(&log, &logs_dir().join("fuzz"), &mut brief));
    let elapsed = start.elapsed();
    print_after.wait();
    finish_captured(board, Stage::Fuzz, &log, result, elapsed, &brief);
}

/// A one-way gate: `wait` blocks until it is opened.
#[derive(Default)]
struct Latch {
    open: Mutex<bool>,
    opened: Condvar,
}

impl Latch {
    fn wait(&self) {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        while !*open {
            open = self.opened.wait(open).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Opens the latch when dropped.
    fn opener(&self) -> impl Drop + '_ {
        struct Opener<'a>(&'a Latch);
        impl Drop for Opener<'_> {
            fn drop(&mut self) {
                *self.0.open.lock().unwrap_or_else(|p| p.into_inner()) = true;
                self.0.opened.notify_all();
            }
        }
        Opener(self)
    }
}

/// `cargo xtask check`: fmt, clippy, host tests and the debug QEMU tests (`filter` applies to those), then the summary.
pub fn check_gate(filter: Option<&str>, timeout: Duration, jobs: usize) -> bool {
    let start = Instant::now();
    let board = Board::new(&CHECK_STAGES);
    let members = workspace::members().map_err(|e| e.to_string());

    sequential("check", &board, Stage::Fmt, fmt_check);
    sequential("check", &board, Stage::Clippy, |log| clippy(members.as_ref()?, log));
    sequential("check", &board, Stage::HostTests, |log| {
        check(host_tests(members.as_ref()?, log), "a host test failed")
    });
    sequential("check", &board, Stage::QemuTests, |_| {
        let (build, qemu_opts) = Stage::QemuTests.qemu().expect("qemu-tests is a QEMU stage");
        let shards = Stage::QemuTests.shards();
        let report = qemu_test::run(&build.options(), qemu_opts, filter, shards, timeout, sched::vm_slots(jobs, 0))
            .map_err(|e| e.to_string())?;
        qemu_verdict(&report)
    });

    let reports = board.into_reports();
    print!("\n{}", format_summary("check", &reports, start.elapsed()));
    reports.iter().all(|r| r.result.is_ok())
}

/// `kernel-builds` (the three builds, in order), then the four QEMU stages' runs, `vm_slots` VMs at once.
fn kernel_stages(board: &Board, timeout: Duration, vm_slots: usize) {
    let builds_start = Instant::now();
    let Some(log) = stage_log(board, Stage::KernelBuilds) else {
        for stage in CI_STAGES.iter().filter(|s| s.qemu().is_some() || matches!(s, Stage::E2e | Stage::E2eTap)) {
            board.record(*stage, Err("no kernel-builds log".to_owned()), Duration::ZERO);
        }
        return;
    };
    let built: Vec<(Build, std::result::Result<Vec<image::TestExecutable>, String>)> = BUILDS
        .iter()
        .map(|&build| {
            log.line(&format!("xtask: building the kernel tests ({})", build.name()));
            (build, image::build_tests(&build.options(), &log).map_err(|e| e.to_string()))
        })
        .collect();
    log.line("xtask: building the kernel images for e2e (debug and release; stack frame budget checked)");
    let e2e_images: std::result::Result<Vec<(Profile, PathBuf)>, String> = e2e::PROFILES
        .iter()
        .map(|&p| image::build_logged(&e2e::build_options(p), &log).map(|i| (p, i)).map_err(|e| e.to_string()))
        .collect();
    let mut failed: Vec<&str> = built.iter().filter(|(_, r)| r.is_err()).map(|(b, _)| b.name()).collect();
    if e2e_images.is_err() {
        failed.push("e2e images");
    }
    let result = if failed.is_empty() { Ok(()) } else { Err(format!("failed: {}", failed.join(", "))) };
    finish_captured(board, Stage::KernelBuilds, &log, result, builds_start.elapsed(), "");

    let tests_of = |build: Build| built.iter().find(|(b, _)| *b == build).map(|(_, r)| r);
    let qemu_stages: Vec<(Stage, QemuOptions, &[image::TestExecutable])> = CI_STAGES
        .iter()
        .filter_map(|&stage| {
            let (build, qemu) = stage.qemu()?;
            match tests_of(build) {
                Some(Ok(tests)) => Some((stage, qemu, tests.as_slice())),
                _ => {
                    board.record(stage, Err(format!("the {} kernel build failed", build.name())), Duration::ZERO);
                    None
                }
            }
        })
        .collect();

    // Every run of every stage in one pool; the lib unit-test runs (the longest) first.
    let mut jobs: Vec<(usize, Job)> = Vec::new();
    for (i, (stage, qemu, tests)) in qemu_stages.iter().enumerate() {
        let (boot, _) = qemu_test::select(tests, stage.filter());
        jobs.extend(qemu_test::jobs(&boot, *qemu, stage.filter(), stage.shards()).into_iter().map(|job| (i, job)));
    }
    jobs.sort_by_key(|(_, job)| !job.test.lib_unit_tests);
    let (owners, jobs): (Vec<usize>, Vec<Job>) = jobs.into_iter().unzip();
    // `e2e` and `e2e-tap` next to the pool; their blocks are printed when they end.
    let tap_image = e2e_images.as_ref().ok().and_then(|images| images.iter().find(|(p, _)| *p == Profile::Release));
    let tap_image = tap_image.map(|(_, image)| image.clone()).ok_or_else(|| "no release image".to_owned());
    let e2e = thread::scope(|s| {
        let e2e = s.spawn(|| e2e_stage(board, e2e_images, timeout));
        let tap = s.spawn(|| e2e_tap_stage(board, tap_image, timeout));
        let finished = run_pool(&jobs, &owners, &qemu_stages, timeout, vm_slots);
        (finished, e2e.join(), tap.join())
    });
    let (finished, e2e, tap) = e2e;
    if e2e.is_err() {
        board.record(Stage::E2e, Err("the e2e thread panicked".to_owned()), Duration::ZERO);
    }
    if tap.is_err() {
        board.record(Stage::E2eTap, Err("the e2e-tap thread panicked".to_owned()), Duration::ZERO);
    }

    let mut per_stage: Vec<Vec<qemu_test::Finished>> = qemu_stages.iter().map(|_| Vec::new()).collect();
    for (owner, f) in owners.into_iter().zip(finished) {
        per_stage[owner].push(f);
    }
    // Judged in order, so `qemu-tests` (before `qemu-tests-filter` in `CI_STAGES`) gives the unfiltered debug lib
    // total (its shards' sum) that the filtered run's counts must add up to.
    let mut unfiltered_total = None;
    for ((stage, ..), finished) in qemu_stages.iter().zip(per_stage) {
        let lib_total = qemu_stage_report(board, *stage, finished, timeout, unfiltered_total);
        if *stage == Stage::QemuTests {
            unfiltered_total = lib_total;
        }
    }
}

/// The `e2e` stage on the images `kernel-builds` made (debug and release, booted at once): runs the host checks
/// against each, into its own log.
fn e2e_stage(board: &Board, images: std::result::Result<Vec<(Profile, PathBuf)>, String>, timeout: Duration) {
    let Some(log) = stage_log(board, Stage::E2e) else { return };
    let start = Instant::now();
    let mut brief = String::new();
    let result = guarded(|| {
        let images = images.map_err(|e| format!("no images: {e}"))?;
        let runs = e2e::run_images(&images, timeout, crate::e2e_crash::CrashOptions::default(), &log)
            .map_err(|e| e.to_string())?;
        // Confirms the checks ran on every image, not only that nothing failed.
        if runs.len() != e2e::PROFILES.len() || runs.iter().any(|(_, n)| n.connections == 0) {
            return Err("an image served no connection".to_owned());
        }
        if runs.iter().any(|(_, n)| n.redis.checks == 0) {
            return Err("an image ran no Redis check".to_owned());
        }
        brief = e2e_brief(&runs);
        Ok(())
    });
    finish_captured(board, Stage::E2e, &log, result, start.elapsed(), &brief);
}

/// The `e2e-tap` stage (`cargo xtask e2e --net tap`) on the release image: skipped, with the reason, when the host tap
/// is missing or held by another VM (one VM at a time on it; `e2e_tap::claim`). A skip shows in the summary.
fn e2e_tap_stage(board: &Board, image: std::result::Result<PathBuf, String>, timeout: Duration) {
    // Claimed once and held through the boot (and its retries): no other run can take the tap in between.
    let lease = match crate::e2e_tap::claim() {
        Ok(lease) => lease,
        Err(reason) => {
            board.skip(Stage::E2eTap, format!("tap unavailable: {reason}"));
            return;
        }
    };
    let Some(log) = stage_log(board, Stage::E2eTap) else { return };
    let start = Instant::now();
    let mut brief = String::new();
    let result = guarded(|| {
        let image = image.map_err(|e| format!("no image: {e}"))?;
        let tagged = e2e::Tagged::new(&log, "tap, release");
        let n = crate::e2e_tap::run_image(&image, timeout, &tagged, Some(lease)).map_err(|e| e.to_string())?;
        // Confirms the checks ran, not only that nothing failed.
        if n.connections == 0 || n.serving_cores < 2 {
            return Err(format!("the checks did not run as expected: {n:?}"));
        }
        brief = format!("  {}\n", crate::e2e_tap::summary(&n));
        Ok(())
    });
    finish_captured(board, Stage::E2eTap, &log, result, start.elapsed(), &brief);
}

/// One line per image for a passing `e2e` stage.
fn e2e_brief(runs: &[(Profile, e2e::Numbers)]) -> String {
    runs.iter().map(|(profile, n)| format!("  {}: {}\n", e2e::profile_name(*profile), e2e::summary(n))).collect()
}

/// The QEMU stages' runs in one pool, with one progress line per run.
fn run_pool(
    jobs: &[Job],
    owners: &[usize],
    qemu_stages: &[(Stage, QemuOptions, &[image::TestExecutable])],
    timeout: Duration,
    vm_slots: usize,
) -> Vec<qemu_test::Finished> {
    qemu_test::run_jobs(jobs, timeout, vm_slots, |i, f| {
        // One line per run as it ends: progress without interleaving (the output goes to the stage's log later).
        let stage = qemu_stages[owners[i]].0;
        let verdict = match (f.run.succeeded(), stage == Stage::HarnessSelftest && f.run.lib_unit_tests) {
            (true, _) => "ok",
            // The judgement (did it fail the right way?) is the stage's; this is only progress.
            (false, true) => "failed (the self-test expects a failure here)",
            (false, false) => "FAILED",
        };
        println!("xtask: [{}] {}: {verdict} ({:.1} s)", stage.name(), f.run.name(), f.run.elapsed.as_secs_f64());
    })
}

/// Writes a QEMU stage's runs and summary to its log, judges it, then prints and records it. Returns the lib
/// executable's total from a passing report (`Report::lib_total`).
fn qemu_stage_report(
    board: &Board,
    stage: Stage,
    finished: Vec<qemu_test::Finished>,
    timeout: Duration,
    unfiltered_total: Option<u32>,
) -> Option<u32> {
    let log = stage_log(board, stage);
    let elapsed = match (finished.iter().map(|f| f.start).min(), finished.iter().map(|f| f.end).max()) {
        (Some(first), Some(last)) => last - first,
        _ => Duration::ZERO,
    };
    if let Some(log) = &log {
        for f in &finished {
            log.block(&f.block());
        }
    }
    let report = qemu_test::Report {
        runs: finished.into_iter().map(|f| f.run).collect(),
        skipped: Vec::new(),
        filter: stage.filter().map(str::to_owned),
        timeout,
    };
    let lib_total = report.lib_total();
    let Some(log) = log else { return lib_total };
    let summary = report.summary();
    log.block(summary.as_bytes());
    let result = match stage {
        Stage::HarnessSelftest => selftest_verdict(Ok(report)),
        Stage::QemuTestsFilter => qemu_verdict(&report).and_then(|()| filter_verdict(&report, unfiltered_total)),
        _ => qemu_verdict(&report),
    };
    finish_captured(board, stage, &log, result, elapsed, &summary);
    lib_total
}

/// Host unit tests: `cargo test` for every workspace member except the kernel, in one Cargo command. The kernel is
/// never included: it only builds for bare metal, and a mixed command would unify its features with host crates'.
pub fn host_tests(members: &Members, log: &Log) -> Result<bool> {
    if members.host.is_empty() {
        return Err("the workspace has no host crates to test".into());
    }
    let mut cmd = cargo();
    cmd.arg("test");
    for package in &members.host {
        cmd.args(["-p", &package.name]);
    }
    run_status(&mut cmd, log)
}

/// `cargo build --target x86_64-unknown-none -p <crate>...`: the crates build without `std`. Only `no_std` crates
/// without dependencies are listed, so building them in one command unifies no features with the host's.
fn no_std_build(crates: &[&str]) -> CargoRun {
    let mut args: Vec<String> = ["build", "--target", KERNEL_TARGET].map(str::to_owned).to_vec();
    args.extend(package_args(crates));
    CargoRun { args, env: Vec::new() }
}

fn loom_stage(log: &Log, crates: &[&str]) -> StageResult {
    let run = loom_run(crates, &target_dir().join("loom"), env_var("RUSTFLAGS").as_deref());
    check(run.run(log), "a loom test failed")
}

/// The miri runs, concurrently, each into its own log (`miri-<n>.log`); then their logs go into the stage's log, in run
/// order.
fn miri_stage(log: &Log, crates: &[&str]) -> StageResult {
    // Builds miri's sysroot (`~/.cache/miri`) once, before the concurrent runs, so a cold cache is never built by three
    // processes at once.
    let setup = CargoRun { args: vec!["miri".to_owned(), "setup".to_owned()], env: Vec::new() };
    check(setup.run(log), "`cargo miri setup` failed")?;
    let runs = miri_runs(crates, env_var("MIRIFLAGS").as_deref(), &target_dir());
    debug_assert_eq!(runs.len(), MIRI_RUNS);
    let results = sched::parallel_map(&runs, runs.len(), |i, run| {
        let sub =
            Log::file(&log_path(Stage::Miri).with_file_name(format!("miri-{i}.log"))).map_err(|e| e.to_string())?;
        let ok = run.run(&sub).map_err(|e| e.to_string());
        Ok::<_, String>((ok, sub.contents().map(|(_, c)| c).unwrap_or_default()))
    });
    let mut failed = 0;
    for result in results {
        let (ok, contents): (std::result::Result<bool, String>, Vec<u8>) = result?;
        log.block(&contents);
        if !ok? {
            failed += 1;
        }
    }
    if failed == 0 { Ok(()) } else { Err(format!("{failed} of {} miri runs failed", runs.len())) }
}

/// The loom model checks: `RUSTFLAGS="<existing> --cfg loom" cargo test --release --tests -p <crate>...`. `--tests`
/// skips the doctests, which are not loom models. The changed `RUSTFLAGS` would make Cargo rebuild everything, so the
/// run gets its own target directory and leaves the normal builds' artifacts alone.
fn loom_run(crates: &[&str], target_dir: &Path, rustflags: Option<&str>) -> CargoRun {
    let mut args: Vec<String> = ["test", "--release", "--tests"].map(str::to_owned).to_vec();
    args.extend(package_args(crates));
    let env = vec![
        ("RUSTFLAGS", append_flags(rustflags, "--cfg loom")),
        ("CARGO_TARGET_DIR", target_dir.display().to_string()),
        ("RUST_TEST_THREADS", LOOM_TEST_THREADS.to_string()),
    ];
    CargoRun { args, env }
}

/// The crates' tests under miri (undefined behaviour, data races, leaks), three times: all tests with the default
/// Stacked Borrows model, all tests again with Tree Borrows, and the two-thread stress tests with 4 scheduler seeds
/// (`-Zmiri-many-seeds=0..4`, different interleavings). Flags are appended to the user's `MIRIFLAGS`. The three run
/// concurrently (miri interprets on one thread), so each gets its own target directory `<target>/miri-<label>` (Cargo
/// holds a target directory's lock while the tests run); miri adds its own `miri/` below it.
fn miri_runs(crates: &[&str], miriflags: Option<&str>, target_dir: &Path) -> Vec<CargoRun> {
    let run = |label: &str, extra_args: &[&str], flags: Option<&str>| {
        let mut args: Vec<String> = ["miri", "test"].map(str::to_owned).to_vec();
        args.extend(package_args(crates));
        args.extend(extra_args.iter().map(|a| (*a).to_owned()));
        let flags = match flags {
            Some(added) => Some(append_flags(miriflags, added)),
            None => miriflags.map(str::to_owned),
        };
        let mut env: Vec<_> = flags.map(|f| ("MIRIFLAGS", f)).into_iter().collect();
        env.push(("CARGO_TARGET_DIR", target_dir.join(format!("miri-{label}")).display().to_string()));
        CargoRun { args, env }
    };
    vec![
        run("stacked", &[], None),
        run("tree", &[], Some("-Zmiri-tree-borrows")),
        run("seeds", &["--test", "stress"], Some("-Zmiri-many-seeds=0..4")),
    ]
}

fn fmt_check(log: &Log) -> StageResult {
    check(run_status(cargo().args(["fmt", "--all", "--", "--check"]), log), "files need formatting (run `cargo fmt`)")
}

/// One `cargo clippy` per member (never `--workspace`, see ADR 0008), plus the kernel again with the self-test feature
/// so that code is linted too. Continues past failures.
fn clippy(members: &Members, log: &Log) -> StageResult {
    let mut failed = Vec::new();
    for (label, args) in clippy_invocations(members) {
        log.line(&format!("xtask: cargo {}", args.join(" ")));
        if !run_status(cargo().args(&args), log).map_err(|e| e.to_string())? {
            failed.push(label);
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(format!("warnings or errors in: {}", failed.join(", "))) }
}

/// The clippy stage's runs as `(label, cargo args)`; each is `clippy -p <package> --all-targets [...] -- -D warnings`.
fn clippy_invocations(members: &Members) -> Vec<(String, Vec<String>)> {
    let args = |package: &str, extra: &[&str]| {
        let mut args: Vec<String> = ["clippy", "-p", package, "--all-targets"].map(str::to_owned).to_vec();
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args.extend(["--", "-D", "warnings"].map(str::to_owned));
        args
    };
    let mut all: Vec<_> = members.all().map(|p| (p.name.clone(), args(&p.name, &[]))).collect();
    let kernel = &members.kernel.name;
    all.push((
        format!("{kernel} ({HARNESS_SELFTEST_FEATURE})"),
        args(kernel, &["--features", HARNESS_SELFTEST_FEATURE]),
    ));
    all
}

/// The filtered run proves `--filter` works: its lib run ran some tests and filtered some out, and the two add up to the
/// unfiltered run's total for the same executable.
fn filter_verdict(report: &qemu_test::Report, unfiltered_total: Option<u32>) -> StageResult {
    let Some(counts) = report.runs.iter().find(|r| r.lib_unit_tests).and_then(|r| r.counts) else {
        return Err("the filtered lib run printed no counts".to_owned());
    };
    let Some(total) = unfiltered_total else {
        return Err("no unfiltered total to compare with (qemu-tests' lib run failed)".to_owned());
    };
    let qemu_test::Counts { passed, filtered, .. } = counts;
    if passed == 0 || filtered == 0 || passed + filtered != total {
        return Err(format!(
            "filter `{CI_FILTER}`: {passed} passed + {filtered} filtered out; expected both > 0 and a sum of {total}"
        ));
    }
    Ok(())
}

fn qemu_verdict(report: &qemu_test::Report) -> StageResult {
    if report.passed() {
        Ok(())
    } else if let Some(problem) = report.shard_problem() {
        Err(format!("the lib shards do not add up: {problem}"))
    } else if report.runs.iter().all(qemu_test::Run::succeeded) {
        Err("the filter matched no test".to_owned())
    } else {
        Err("a kernel test executable did not report success".to_owned())
    }
}

/// The harness self-test passes only if the lib's unit-test executable (which holds the deliberately failing test)
/// reported failure through isa-debug-exit and every other executable passed. A build error, a timeout, a silent exit,
/// or a failure in another executable proves nothing about the harness.
fn selftest_verdict(result: Result<qemu_test::Report>) -> StageResult {
    match result {
        Err(e) => Err(format!("could not run the self-test: {e}")),
        Ok(report) if report.only_lib_unit_tests_failed() => Ok(()),
        Ok(report) if report.passed() => Err("every test passed: the deliberate failure was not reported".to_owned()),
        Ok(_) => Err(
            "expected only the lib unit tests to report failure (see the qemu-test summary above for what happened)"
                .to_owned(),
        ),
    }
}

/// `Ok(true)` → ok, `Ok(false)` → `failure`, `Err` → its message.
fn check(result: Result<bool>, failure: &str) -> StageResult {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(failure.to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

fn format_summary(gate: &str, reports: &[StageReport], total: Duration) -> String {
    let width = reports.iter().map(|r| r.name.len()).max().unwrap_or(0).max("stage".len());
    let mut out = format!("{gate} summary:\n");
    // `write!` to a `String` cannot fail.
    let _ = writeln!(out, "  {:<width$}  {:<6}  {:>7}", "stage", "result", "seconds");
    for r in reports {
        let result = match (&r.result, &r.skipped) {
            (Err(_), _) => "FAILED",
            (Ok(()), Some(_)) => "skip",
            (Ok(()), None) => "ok",
        };
        let _ = writeln!(out, "  {:<width$}  {result:<6}  {:>7.1}", r.name, r.elapsed.as_secs_f64());
    }
    for r in reports {
        if let Err(reason) = &r.result {
            let _ = writeln!(out, "  {}: {reason}", r.name);
        } else if let Some(reason) = &r.skipped {
            let _ = writeln!(out, "  {}: skipped: {reason} (`cargo xtask ci --full` runs it)", r.name);
        }
    }
    let failed = reports.iter().filter(|r| r.result.is_err()).count();
    let _ = writeln!(
        out,
        "{} of {} stages passed in {:.1} s wall time",
        reports.len() - failed,
        reports.len(),
        total.as_secs_f64()
    );
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        qemu::{Outcome, TestRun},
        qemu_test::tests::{FAILED, OK, counts, report},
        workspace::Package,
    };

    #[test]
    fn selftest_passes_only_when_just_the_lib_unit_tests_fail() {
        assert_eq!(selftest_verdict(Ok(report(FAILED, &[OK]))), Ok(()));
        assert!(selftest_verdict(Ok(report(OK, &[OK]))).unwrap_err().contains("every test passed"));
        // A failing page_fault-style binary must not satisfy it.
        assert!(selftest_verdict(Ok(report(OK, &[FAILED]))).unwrap_err().contains("only the lib unit tests"));
        assert!(selftest_verdict(Ok(report(TestRun::TimedOut, &[OK]))).is_err());
        assert!(selftest_verdict(Ok(report(TestRun::Finished(Outcome::NoReport(Some(0))), &[OK]))).is_err());
        let build_error = selftest_verdict(Err("kernel build failed (exit status: 101)".into())).unwrap_err();
        assert!(build_error.contains("could not run") && build_error.contains("kernel build failed"));
        // In shards: the shard with the deliberate failure fails, the other lib shard must pass like every other
        // executable.
        let sharded = |failing: TestRun, other: TestRun| {
            let mut r = report(failing, &[OK]);
            r.runs.extend(report(other, &[]).runs);
            selftest_verdict(Ok(r))
        };
        assert_eq!(sharded(FAILED, OK), Ok(()));
        assert_eq!(sharded(OK, FAILED), Ok(()));
        assert!(sharded(OK, OK).unwrap_err().contains("every test passed"));
        assert!(sharded(FAILED, TestRun::TimedOut).unwrap_err().contains("only the lib unit tests"));
        assert!(sharded(TestRun::TimedOut, OK).is_err());
    }

    #[test]
    fn clippy_lints_every_member_alone_and_the_kernel_with_the_selftest_feature() {
        let package = |name: &str| Package { name: name.to_owned(), manifest_path: PathBuf::from("/w/Cargo.toml") };
        let members = Members { kernel: package("kernel"), host: vec![package("xtask"), package("resp")] };
        let invocations = clippy_invocations(&members);
        let labels: Vec<&str> = invocations.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["kernel", "xtask", "resp", "kernel (harness-selftest-fail)"]);
        let lines: Vec<String> = invocations.iter().map(|(_, args)| args.join(" ")).collect();
        assert_eq!(
            lines,
            [
                "clippy -p kernel --all-targets -- -D warnings",
                "clippy -p xtask --all-targets -- -D warnings",
                "clippy -p resp --all-targets -- -D warnings",
                "clippy -p kernel --all-targets --features harness-selftest-fail -- -D warnings",
            ]
        );
        assert!(lines.iter().all(|l| !l.contains("--workspace")));
    }

    #[test]
    fn loom_runs_release_tests_with_the_cfg_in_its_own_target_dir() {
        let run = loom_run(&["spsc-ring", "shard"], Path::new("/w/target/loom"), None);
        assert_eq!(run.args.join(" "), "test --release --tests -p spsc-ring -p shard");
        assert_eq!(
            run.env,
            [
                ("RUSTFLAGS", "--cfg loom".to_owned()),
                ("CARGO_TARGET_DIR", "/w/target/loom".to_owned()),
                ("RUST_TEST_THREADS", "4".to_owned())
            ]
        );
        assert!(!run.args.iter().any(|a| a == "--workspace"));
    }

    #[test]
    fn loom_keeps_existing_rustflags() {
        let run = loom_run(&["spsc-ring"], Path::new("/t"), Some("-C target-cpu=native "));
        assert_eq!(run.env[0], ("RUSTFLAGS", "-C target-cpu=native --cfg loom".to_owned()));
        assert_eq!(loom_run(&["spsc-ring"], Path::new("/t"), Some("  ")).env[0].1, "--cfg loom");
    }

    #[test]
    fn append_flags_handles_unset_empty_and_set() {
        assert_eq!(append_flags(None, "--x"), "--x");
        assert_eq!(append_flags(Some(""), "--x"), "--x");
        assert_eq!(append_flags(Some("-a -b"), "--x"), "-a -b --x");
    }

    #[test]
    fn miri_runs_stacked_then_tree_borrows_then_seeded_stress() {
        let runs = miri_runs(&["spsc-ring", "shard"], None, Path::new("/t"));
        let lines: Vec<String> = runs.iter().map(|r| r.args.join(" ")).collect();
        assert_eq!(
            lines,
            [
                "miri test -p spsc-ring -p shard",
                "miri test -p spsc-ring -p shard",
                "miri test -p spsc-ring -p shard --test stress",
            ]
        );
        // Each run has its own target directory, so the three can run at once.
        let dir = |label: &str| ("CARGO_TARGET_DIR", format!("/t/miri-{label}"));
        assert_eq!(runs[0].env, [dir("stacked")]);
        assert_eq!(runs[1].env, [("MIRIFLAGS", "-Zmiri-tree-borrows".to_owned()), dir("tree")]);
        assert_eq!(runs[2].env, [("MIRIFLAGS", "-Zmiri-many-seeds=0..4".to_owned()), dir("seeds")]);
    }

    #[test]
    fn miri_keeps_existing_miriflags() {
        let runs = miri_runs(&["spsc-ring"], Some("-Zmiri-strict-provenance"), Path::new("/t"));
        assert_eq!(runs[0].env[0], ("MIRIFLAGS", "-Zmiri-strict-provenance".to_owned()));
        assert_eq!(runs[1].env[0], ("MIRIFLAGS", "-Zmiri-strict-provenance -Zmiri-tree-borrows".to_owned()));
        assert_eq!(runs[2].env[0], ("MIRIFLAGS", "-Zmiri-strict-provenance -Zmiri-many-seeds=0..4".to_owned()));
    }

    #[test]
    fn no_std_crates_build_for_the_kernel_target() {
        let run = no_std_build(&["spsc-ring", "timeconv"]);
        assert_eq!(run.args.join(" "), "build --target x86_64-unknown-none -p spsc-ring -p timeconv");
        assert!(run.env.is_empty());
        assert!(NO_STD_CRATES.contains(&"spsc-ring"));
    }

    #[test]
    fn every_loom_crate_also_runs_under_miri() {
        assert!(CONCURRENT_CRATES.iter().all(|c| MIRI_CRATES.contains(c)));
        assert!(MIRI_CRATES.contains(&"virtio-core") && NO_STD_CRATES.contains(&"virtio-core"));
        // `resp` has no `unsafe` and no shared memory: built for the kernel target, not run under miri.
        assert!(NO_STD_CRATES.contains(&"resp") && !MIRI_CRATES.contains(&"resp"));
        // `shard` has no `unsafe`; `kv`'s values are raw allocations lent across cores (roadmap 4.5).
        assert!(NO_STD_CRATES.contains(&"shard") && !MIRI_CRATES.contains(&"shard"));
        assert!(NO_STD_CRATES.contains(&"kv") && MIRI_CRATES.contains(&"kv"));
        // `nvme-core` has no `unsafe` and touches no memory (the kernel does the DMA accesses).
        assert!(NO_STD_CRATES.contains(&"nvme-core") && !MIRI_CRATES.contains(&"nvme-core"));
        // `netcfg` (roadmap 4.3a) is a pure parser without `unsafe`.
        assert!(NO_STD_CRATES.contains(&"netcfg") && !MIRI_CRATES.contains(&"netcfg"));
        // `wal`'s only `unsafe` is the SSE4.2 CRC call (no memory, no sharing): not in the miri stage.
        assert!(NO_STD_CRATES.contains(&"wal") && !MIRI_CRATES.contains(&"wal"));
        // `crc32c` (moved out of `wal` in roadmap 7.2): its only `unsafe` is the SSE4.2 instruction, as before.
        assert!(NO_STD_CRATES.contains(&"crc32c") && !MIRI_CRATES.contains(&"crc32c"));
        // `sstable` (roadmap 7.2) is `forbid(unsafe_code)`: pure decoders, no shared memory.
        assert!(NO_STD_CRATES.contains(&"sstable") && !MIRI_CRATES.contains(&"sstable"));
        // `lsm` (roadmap 7.3a) is `forbid(unsafe_code)`: step machines over owned data, no shared memory.
        assert!(NO_STD_CRATES.contains(&"lsm") && !MIRI_CRATES.contains(&"lsm"));
        // `memtable` (roadmap 7.1): skiplist nodes and values in an arena reached through raw pointers.
        assert!(NO_STD_CRATES.contains(&"memtable") && MIRI_CRATES.contains(&"memtable"));
        // `heap` (roadmap 7.1b): the kernel heap, lock-free remote frees (loom) over raw chunk memory (miri).
        assert!(
            NO_STD_CRATES.contains(&"heap") && CONCURRENT_CRATES.contains(&"heap") && MIRI_CRATES.contains(&"heap")
        );
        // `flushgroup` (roadmap 7.5b): the shared flush's lock-free state and waker slots (loom, miri).
        let fg = "flushgroup";
        assert!(NO_STD_CRATES.contains(&fg) && CONCURRENT_CRATES.contains(&fg) && MIRI_CRATES.contains(&fg));
    }

    #[test]
    fn check_maps_status_and_errors() {
        assert_eq!(check(Ok(true), "bad"), Ok(()));
        assert_eq!(check(Ok(false), "bad"), Err("bad".to_owned()));
        assert_eq!(check(Err("no cargo".into()), "bad"), Err("no cargo".to_owned()));
    }

    #[test]
    fn summary_lists_every_stage_and_the_failure_reasons() {
        let reports = [
            StageReport { name: "fmt", result: Ok(()), elapsed: Duration::from_millis(300), skipped: None },
            StageReport {
                name: "qemu-tests-release",
                result: Err("a kernel test executable did not report success".to_owned()),
                elapsed: Duration::from_secs(12),
                skipped: None,
            },
        ];
        assert_eq!(
            format_summary("ci", &reports, Duration::from_millis(31_250)),
            "ci summary:\n\
             \x20 stage               result  seconds\n\
             \x20 fmt                 ok          0.3\n\
             \x20 qemu-tests-release  FAILED     12.0\n\
             \x20 qemu-tests-release: a kernel test executable did not report success\n\
             1 of 2 stages passed in 31.2 s wall time\n"
        );
        assert!(format_summary("check", &reports[..1], Duration::ZERO).starts_with("check summary:\n"));
    }

    #[test]
    fn ci_runs_the_quick_shared_target_stages_first_then_the_concurrent_ones() {
        let names: Vec<&str> = CI_STAGES.iter().map(|s| s.name()).collect();
        assert_eq!(
            names,
            [
                "fmt",
                "clippy",
                "host-tests",
                "no-std-build",
                "loom",
                "miri",
                "fuzz",
                "kernel-builds",
                "qemu-tests",
                "qemu-tests-filter",
                "qemu-tests-release",
                "qemu-tests-xapic",
                "harness-selftest",
                "e2e",
                "e2e-tap",
            ]
        );
        let check: Vec<&str> = CHECK_STAGES.iter().map(|s| s.name()).collect();
        assert_eq!(check, ["fmt", "clippy", "host-tests", "qemu-tests"]);
    }

    #[test]
    fn fuzz_runs_in_the_background_and_keeps_its_cpus_from_the_vms() {
        let i = |s: Stage| CI_STAGES.iter().position(|&x| x == s).unwrap();
        // With loom and miri, before the kernel builds; never in `check`.
        assert!(i(Stage::Miri) < i(Stage::Fuzz) && i(Stage::Fuzz) < i(Stage::KernelBuilds));
        assert!(!CHECK_STAGES.contains(&Stage::Fuzz));
        assert!(Stage::Fuzz.qemu().is_none() && Stage::Fuzz.filter().is_none());
        assert_eq!(reserved_cpus(true, true), LOOM_TEST_THREADS + MIRI_RUNS + 1);
        assert_eq!(reserved_cpus(false, false), 1);
        assert_eq!(vm_slots(24, false, false, true), sched::vm_slots(24, 1 + crate::fuzz::CI_WORKERS));
        assert_eq!(crate::fuzz::CI_TIME, 10);
        assert!(crate::fuzz::INSTALL_HINT.contains("cargo install cargo-fuzz"));
    }

    #[test]
    fn qemu_stages_boot_the_right_build_with_the_right_vm() {
        let x2apic = QemuOptions::default();
        let xapic = QemuOptions { no_x2apic: true, ..QemuOptions::default() };
        let qemu: Vec<_> = CI_STAGES.iter().filter_map(|s| Some((s.name(), s.qemu()?))).collect();
        assert_eq!(
            qemu,
            [
                ("qemu-tests", (Build::Debug, x2apic)),
                ("qemu-tests-filter", (Build::Debug, x2apic)),
                ("qemu-tests-release", (Build::Release, x2apic)),
                // xAPIC reuses the debug images: no build of its own.
                ("qemu-tests-xapic", (Build::Debug, xapic)),
                ("harness-selftest", (Build::Selftest, x2apic)),
            ]
        );
        // Every build is needed by some stage, and built once.
        for build in BUILDS {
            assert!(CI_STAGES.iter().any(|s| s.qemu().is_some_and(|(b, _)| b == build)), "{build:?} unused");
        }
        assert_eq!(Build::Release.options(), BuildOptions { profile: Profile::Release, features: None });
        assert_eq!(Build::Selftest.options().features.as_deref(), Some(HARNESS_SELFTEST_FEATURE));
        assert_eq!(Build::Debug.options(), BuildOptions { profile: Profile::Debug, features: None });
    }

    #[test]
    fn e2e_boots_the_normal_debug_and_release_kernels_and_reports_their_numbers() {
        assert_eq!(e2e::PROFILES, [Profile::Debug, Profile::Release], "the debug image is what `xtask run` boots");
        for p in e2e::PROFILES {
            assert_eq!(e2e::build_options(p), BuildOptions { profile: p, features: None });
        }
        assert!(Stage::E2e.qemu().is_none(), "e2e is not a QEMU test stage (no test executables)");
        assert!(Stage::E2eTap.qemu().is_none(), "e2e-tap is not a QEMU test stage (no test executables)");
        let n = e2e::Numbers {
            rtt_median: Duration::from_micros(95),
            rtt_p99: Duration::from_micros(240),
            bulk_elapsed: Duration::from_micros(7_250),
            connections: 32,
            guest: e2e::GuestReport { pass_mean: Duration::from_nanos(4_250), ..e2e::GuestReport::default() },
            redis: crate::redis::RedisNumbers {
                checks: 72,
                get_median: Duration::from_micros(120),
                get_p99: Duration::from_micros(300),
                pipelined_per_sec: 450_000.0,
                connect_retries: 0,
            },
            seed: 1,
        };
        let m = e2e::Numbers { connections: 30, ..n };
        assert_eq!(
            e2e_brief(&[(Profile::Debug, m), (Profile::Release, n)]),
            "  debug: 30 connections echoed; RTT median 95 us, p99 240 us; 1 MiB in 7.2 ms; guest pass mean 4.2 us; \
             redis: 72 checks, GET median 120 us, p99 300 us, pipelined 450 k/s\n  release: 32 connections echoed; RTT \
             median 95 us, p99 240 us; 1 MiB in 7.2 ms; guest pass mean 4.2 us; redis: 72 checks, GET median 120 us, \
             p99 300 us, pipelined 450 k/s\n"
        );
    }

    #[test]
    fn the_board_reports_in_declared_order_whatever_order_stages_finish_in() {
        let board = Board::new(&CI_STAGES);
        thread::scope(|s| {
            // Record from several threads, in reverse order.
            for (i, stage) in CI_STAGES.iter().enumerate().rev().filter(|(_, s)| **s != Stage::Miri) {
                let board = &board;
                s.spawn(move || {
                    thread::sleep(Duration::from_millis(2 * (CI_STAGES.len() - i) as u64));
                    board.record(*stage, Ok(()), Duration::from_secs(i as u64));
                });
            }
        });
        let reports = board.into_reports();
        let names: Vec<&str> = reports.iter().map(|r| r.name).collect();
        assert_eq!(names, CI_STAGES.map(Stage::name));
        for (i, r) in reports.iter().enumerate() {
            if r.name == "miri" {
                // Never recorded: fails instead of vanishing from the table.
                assert_eq!(r.result, Err("did not run".to_owned()));
            } else {
                assert_eq!((&r.result, r.elapsed), (&Ok(()), Duration::from_secs(i as u64)));
            }
        }
    }

    #[test]
    fn the_latch_holds_waiters_until_the_opener_drops() {
        let latch = Latch::default();
        let passed = std::sync::atomic::AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                latch.wait();
                passed.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let opener = latch.opener();
            thread::sleep(Duration::from_millis(30));
            assert!(!passed.load(std::sync::atomic::Ordering::SeqCst), "passed a closed latch");
            drop(opener);
        });
        assert!(passed.into_inner());
        // Once open, it stays open.
        latch.wait();
    }

    #[test]
    #[should_panic(expected = "recorded twice")]
    fn a_stage_cannot_be_recorded_twice() {
        let board = Board::new(&CHECK_STAGES);
        board.record(Stage::Fmt, Ok(()), Duration::ZERO);
        board.record(Stage::Fmt, Err("again".to_owned()), Duration::ZERO);
    }

    #[test]
    fn a_passing_captured_stage_is_brief_and_a_failing_one_shows_its_log_tail() {
        let path = std::env::temp_dir().join(format!("xtask-ci-block-{}.log", std::process::id()));
        let log = Log::file(&path).unwrap();
        for i in 0..FAILED_LOG_TAIL + 5 {
            log.line(&format!("line {i}"));
        }
        let ok = captured_block("loom", &Ok(()), Duration::from_millis(1500), &log, "\nsummary\n");
        assert_eq!(ok, "\n==> ci: loom: ok (1.5 s)\nsummary\n");

        let failed = captured_block("miri", &Err("a test failed".to_owned()), Duration::from_secs(2), &log, "x");
        assert!(failed.starts_with("\n==> ci: miri: FAILED (2.0 s): a test failed\n... (5 earlier lines in "));
        assert!(!failed.contains("line 4\n") && failed.contains("\nline 5\n"));
        assert!(failed.contains(&format!("line {}\n==> ci: miri: end of log", FAILED_LOG_TAIL + 4)));
        assert!(!failed.contains("\nx"), "a failing stage shows its log, not the brief");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn qemu_verdict_names_a_filter_that_matched_nothing() {
        let mut unmatched = report(OK, &[OK]);
        assert_eq!(qemu_verdict(&unmatched), Ok(()));
        unmatched.filter = Some("nothing".to_owned());
        unmatched.runs.truncate(1);
        unmatched.runs[0].counts = counts(0, 9);
        unmatched.runs[0].filtered = true;
        assert_eq!(qemu_verdict(&unmatched), Err("the filter matched no test".to_owned()));
        assert!(qemu_verdict(&report(FAILED, &[])).unwrap_err().contains("did not report"));
    }

    #[test]
    fn the_filtered_run_must_split_the_unfiltered_total() {
        let with = |c| {
            let mut r = report(OK, &[]);
            r.runs[0].counts = c;
            r.runs[0].filtered = true;
            r
        };
        assert_eq!(filter_verdict(&with(counts(4, 100)), Some(104)), Ok(()));
        for (c, total) in [(counts(0, 104), Some(104)), (counts(104, 0), Some(104)), (counts(4, 99), Some(104))] {
            assert!(filter_verdict(&with(c), total).unwrap_err().contains("expected both > 0"), "{c:?}");
        }
        assert!(filter_verdict(&with(counts(4, 100)), None).unwrap_err().contains("no unfiltered total"));
        assert!(filter_verdict(&with(None), Some(104)).unwrap_err().contains("no counts"));
        assert_eq!(Stage::QemuTestsFilter.filter(), Some(CI_FILTER));
        assert!(CI_STAGES.iter().filter(|s| **s != Stage::QemuTestsFilter).all(|s| s.filter().is_none()));
    }

    /// The unfiltered QEMU stages and the self-test split the lib run in two (also `check`'s, which is `qemu-tests`);
    /// the filtered run stays whole, so its single-run verdict still holds.
    #[test]
    fn the_unfiltered_qemu_stages_split_the_lib_run() {
        let shards: Vec<_> = CI_STAGES.iter().filter(|s| s.qemu().is_some()).map(|s| (s.name(), s.shards())).collect();
        assert_eq!(
            shards,
            [
                ("qemu-tests", 2),
                ("qemu-tests-filter", 1),
                ("qemu-tests-release", 2),
                ("qemu-tests-xapic", 2),
                ("harness-selftest", 2)
            ]
        );
    }

    /// A stage whose shards all passed but do not add up says so; a failed shard is a failed executable.
    #[test]
    fn qemu_verdict_names_shards_that_do_not_add_up() {
        let shard = |index, c: qemu_test::Counts| {
            let mut r = report(OK, &[]).runs.remove(0);
            r.shard = Some(qemu_test::Shard { index, count: 2 });
            r.counts = Some(c);
            r
        };
        let c = |passed, other, total| qemu_test::Counts { passed, filtered: 0, other, total };
        let mut r = report(OK, &[OK]);
        r.runs[0] = shard(0, c(5, 4, 9));
        r.runs.insert(1, shard(1, c(4, 5, 9)));
        assert_eq!(qemu_verdict(&r), Ok(()));
        assert_eq!(r.lib_total(), Some(9));
        r.runs[1] = shard(1, c(5, 5, 10));
        assert_eq!(
            qemu_verdict(&r),
            Err("the lib shards do not add up: the shards report different totals: 9, 10".to_owned())
        );
        r.runs[1] = shard(1, c(4, 5, 9));
        r.runs[1].result = Ok(FAILED);
        assert!(qemu_verdict(&r).unwrap_err().contains("did not report success"));
        assert_eq!(r.lib_total(), None);
    }

    #[test]
    fn guarded_turns_a_panic_into_a_stage_failure() {
        assert_eq!(guarded(|| Ok(())), Ok(()));
        assert_eq!(guarded(|| Err("x".to_owned())), Err("x".to_owned()));
        assert_eq!(guarded(|| panic!("boom {}", 1)), Err("xtask panicked: boom 1".to_owned()));
        assert_eq!(guarded(|| panic!("static")), Err("xtask panicked: static".to_owned()));
    }

    #[test]
    fn logs_are_per_process_and_loom_and_miri_leave_cpus_to_the_vms() {
        let dir = logs_dir();
        assert_eq!(dir.file_name().unwrap().to_str().unwrap(), std::process::id().to_string());
        assert_eq!(log_path(Stage::Loom), dir.join("loom.log"));
        // Skipped loom/miri leave their CPUs to the VMs.
        assert_eq!(vm_slots(24, true, true, false), sched::vm_slots(24, LOOM_TEST_THREADS + MIRI_RUNS + 1));
        assert_eq!(vm_slots(24, false, false, false), sched::vm_slots(24, 1));
        assert!(vm_slots(24, false, false, false) >= vm_slots(24, true, false, false));
        assert_eq!(miri_runs(&["x"], None, Path::new("/t")).len(), MIRI_RUNS);
    }
}
