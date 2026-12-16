//! `qemu-test`: build every kernel test executable, boot each headless in QEMU (several at once), and report per
//! executable.
//!
//! `--filter <s>` selects tests by substring without rebuilding: the lib's unit-test executable is booted with the filter
//! in the fw_cfg file `opt/sifrdb/test-filter` and runs only the `#[test_case]`s whose full name (e.g.
//! `sifrdb_kernel::time::tests::busy_wait_10ms_matches_the_pm_timer`) contains it. A `harness = false` executable
//! (`kernel/tests/*.rs`) is one test named after its target (e.g. `page_fault`): it boots only if that name contains
//! the filter, and ignores the filter otherwise.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    BuildOptions, Result,
    image::{self, TestExecutable},
    output::Log,
    qemu::{self, Outcome, QemuOptions, TestRun},
    sched,
};

/// Longest `--filter` accepted, in bytes (the kernel's buffer: `testing::MAX_FILTER_LEN`).
pub const MAX_FILTER_LEN: usize = 128;

/// Rejects filters the kernel could not take: empty, longer than `MAX_FILTER_LEN`, or with control characters.
pub fn check_filter(filter: &str) -> Result<()> {
    if filter.is_empty() {
        return Err("`--filter` needs a non-empty substring".into());
    }
    if filter.len() > MAX_FILTER_LEN {
        return Err(format!("`--filter` is {} bytes; at most {MAX_FILTER_LEN}", filter.len()).into());
    }
    if filter.chars().any(char::is_control) {
        return Err("`--filter` must not contain control characters".into());
    }
    Ok(())
}

/// Whether `test` is booted under `filter`: the lib's unit tests always (the kernel applies the filter per test); a
/// `harness = false` executable only if its target name contains the filter.
pub fn boots(test: &TestExecutable, filter: Option<&str>) -> bool {
    test.lib_unit_tests || filter.is_none_or(|f| test.name.contains(f))
}

/// The executables to boot under `filter`, the lib's unit tests first (they run longest, so they should start first),
/// and the executables skipped.
pub fn select<'a>(tests: &'a [TestExecutable], filter: Option<&str>) -> (Vec<&'a TestExecutable>, Vec<PathBuf>) {
    let (mut boot, skip): (Vec<_>, Vec<_>) = tests.iter().partition(|t| boots(t, filter));
    boot.sort_by_key(|t| !t.lib_unit_tests);
    (boot, skip.into_iter().map(|t| t.executable.clone()).collect())
}

/// One kernel test executable's run.
#[derive(Debug)]
pub struct Run {
    pub executable: PathBuf,
    /// The kernel lib's unit-test executable (the `#[test_case]` tests), as opposed to a `tests/*.rs` binary.
    pub lib_unit_tests: bool,
    /// `Err` if QEMU could not be started or supervised for this executable.
    pub result: std::result::Result<TestRun, String>,
    /// Booted with a filter.
    pub filtered: bool,
    /// From the lib runner's last line (`test result: ok. ...`), if it printed one.
    pub counts: Option<Counts>,
    pub elapsed: Duration,
}

/// The lib runner's result line: `test result: ok. <passed> passed; <filtered> filtered out; <total> total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub passed: u32,
    pub filtered: u32,
    pub total: u32,
}

impl Run {
    fn is(&self, outcome: Outcome) -> bool {
        matches!(self.result, Ok(TestRun::Finished(o)) if o == outcome)
    }

    /// The kernel reported success, and (for the lib's unit tests) its result line proves the tests ran: see
    /// `count_problem`.
    pub fn succeeded(&self) -> bool {
        self.is(Outcome::Success) && self.count_problem().is_none()
    }

    /// Why a lib unit-test run that exited with success does not count as a pass: no result line, counts that don't
    /// add up, or, without a filter, a skipped test or no test at all. `None` for other runs.
    pub fn count_problem(&self) -> Option<String> {
        if !self.lib_unit_tests || !self.is(Outcome::Success) {
            return None;
        }
        let Some(Counts { passed, filtered, total }) = self.counts else {
            return Some("no `test result` line".to_owned());
        };
        if u64::from(passed) + u64::from(filtered) != u64::from(total) {
            Some(format!("{passed} passed + {filtered} filtered out != {total} total"))
        } else if !self.filtered && filtered != 0 {
            Some(format!("{filtered} tests filtered out without a filter"))
        } else if !self.filtered && passed == 0 {
            Some("ran no test".to_owned())
        } else {
            None
        }
    }

    /// Tests this executable ran and passed: the lib's count, or 1 for a `tests/*.rs` executable that succeeded.
    fn tests_passed(&self) -> u32 {
        match (self.succeeded(), self.lib_unit_tests) {
            (false, _) => 0,
            (true, true) => self.counts.map_or(0, |c| c.passed),
            (true, false) => 1,
        }
    }
}

/// One VM to boot: a test executable, the VM options and the filter for it.
pub struct Job<'a> {
    pub test: &'a TestExecutable,
    pub qemu: QemuOptions,
    pub filter: Option<&'a str>,
}

/// A finished job: its run, everything QEMU printed, and when it ran.
pub struct Finished {
    pub run: Run,
    pub output: Vec<u8>,
    pub start: Instant,
    pub end: Instant,
}

impl Finished {
    /// What the run adds to a log: a header line, then QEMU's output (or why it could not run).
    pub fn block(&self) -> Vec<u8> {
        let mut block = format!("\nxtask: running {}\n", display_name(&self.run.executable)).into_bytes();
        block.extend_from_slice(&self.output);
        if !block.ends_with(b"\n") {
            block.push(b'\n');
        }
        if let Err(e) = &self.run.result {
            block.extend_from_slice(format!("xtask: {e}\n").as_bytes());
        }
        block
    }
}

/// Boots every job, at most `workers` VMs at once, starting them in order; calls `done(job index, run)` (from a worker
/// thread) as each finishes. Returns the runs in job order.
pub fn run_jobs(
    jobs: &[Job],
    timeout: Duration,
    workers: usize,
    done: impl Fn(usize, &Finished) + Sync,
) -> Vec<Finished> {
    sched::parallel_map(jobs, workers, |i, job| {
        let start = Instant::now();
        let files = extra_fw_cfg(&job.test.name);
        let opts = test_options(&job.test.name, job.qemu);
        let (result, output) = match qemu::run_test(&job.test.image, opts, job.filter, &files, timeout) {
            Ok(out) => (Ok(out.run), out.output),
            Err(e) => (Err(e.to_string()), Vec::new()),
        };
        let end = Instant::now();
        let counts = if job.test.lib_unit_tests { result_counts(&output) } else { None };
        let run = Run {
            executable: job.test.executable.clone(),
            lib_unit_tests: job.test.lib_unit_tests,
            result,
            filtered: job.filter.is_some(),
            counts,
            elapsed: end - start,
        };
        let finished = Finished { run, output, start, end };
        done(i, &finished);
        finished
    })
}

/// fw_cfg files (`(name, contents)`) a test executable gets besides the filter and the probe: the `net_config_*`
/// expected-panic tests get a broken `opt/sifrdb/net` (an invalid one, and one longer than the kernel's 64-byte
/// `MAX_NET_CONFIG_LEN`). Every other executable gets none, so it boots on slirp's addresses.
pub fn extra_fw_cfg(test_name: &str) -> Vec<(&'static str, String)> {
    match test_name {
        "net_config_bad" => vec![(qemu::NET_CONFIG_FW_CFG, "10.0.3.2/24 10.0.4.1".to_owned())],
        "net_config_oversize" => {
            vec![(qemu::NET_CONFIG_FW_CFG, format!("{}{}", qemu::tap_net_config(), " ".repeat(64)))]
        }
        _ => Vec::new(),
    }
}

/// The QEMU options of a test executable: `base` (the stage's), plus a virtio-net device offering multiqueue for
/// `virtio_net_mq` (its control queue tests need `CTRL_VQ | MQ`, which slirp's default device does not offer).
pub fn test_options(test_name: &str, base: QemuOptions) -> QemuOptions {
    QemuOptions { user_mq: test_name == "virtio_net_mq", ..base }
}

/// The counts in the last `test result: ok. <passed> passed; <filtered> filtered out; <total> total` line of `output`.
pub fn result_counts(output: &[u8]) -> Option<Counts> {
    let text = String::from_utf8_lossy(output);
    text.lines().rev().find_map(|line| {
        let rest = line.trim().strip_prefix("test result: ok. ")?;
        let (passed, rest) = rest.split_once(" passed; ")?;
        let (filtered, rest) = rest.split_once(" filtered out; ")?;
        let total = rest.strip_suffix(" total")?;
        Some(Counts { passed: passed.parse().ok()?, filtered: filtered.parse().ok()?, total: total.parse().ok()? })
    })
}

/// How each kernel test executable's run ended.
pub struct Report {
    pub runs: Vec<Run>,
    /// Executables not booted because the filter excludes them.
    pub skipped: Vec<PathBuf>,
    pub filter: Option<String>,
    pub timeout: Duration,
}

impl Report {
    /// Every executable reported success, and a filter, if given, selected at least one test.
    pub fn passed(&self) -> bool {
        self.runs.iter().all(Run::succeeded) && self.filter_matched()
    }

    /// No filter, or the filter selected at least one test that ran and passed (the guard against a typo that
    /// would otherwise "pass" with no test run).
    fn filter_matched(&self) -> bool {
        self.filter.is_none() || self.runs.iter().map(Run::tests_passed).sum::<u32>() > 0
    }

    /// The harness self-test shape: the lib's unit-test executable reported a failed test through isa-debug-exit, and
    /// every other executable succeeded (so a failure elsewhere, a timeout or a silent exit doesn't count).
    pub fn only_lib_unit_tests_failed(&self) -> bool {
        let mut lib_failed = false;
        for run in &self.runs {
            if run.lib_unit_tests && run.is(Outcome::Failed) {
                lib_failed = true;
            } else if !run.succeeded() {
                return false;
            }
        }
        lib_failed
    }

    /// Lines worth a `warning:`: with a filter, a lib executable that ran no test (the filter matched nothing in it),
    /// and a filter that matched nothing anywhere (which also fails the report).
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for run in self.runs.iter().filter(|r| r.lib_unit_tests && r.succeeded()) {
            if let (Some(Counts { passed: 0, .. }), Some(filter)) = (run.counts, &self.filter) {
                warnings.push(format!("filter `{filter}` matched no test in {}", display_name(&run.executable)));
            }
        }
        if !self.filter_matched() {
            let filter = self.filter.as_deref().unwrap_or_default();
            warnings.push(format!("filter `{filter}` matched no test in any executable (typo?)"));
        }
        warnings
    }

    /// The summary block: one line per executable, the totals, and the warnings.
    pub fn summary(&self) -> String {
        let mut out = String::from("\nqemu-test summary:\n");
        // `write!` to a `String` cannot fail.
        for run in &self.runs {
            let mut verdict = verdict(&run.result, self.timeout);
            if let Some(problem) = run.count_problem() {
                verdict = format!("FAILED (exited with success, but {problem})");
            } else if let (Some(Counts { passed, filtered, .. }), true) = (run.counts, run.succeeded()) {
                let _ = write!(verdict, " ({passed} passed, {filtered} filtered out)");
            }
            let _ =
                writeln!(out, "  {}: {verdict} [{:.1} s]", display_name(&run.executable), run.elapsed.as_secs_f64());
        }
        for skipped in &self.skipped {
            let _ = writeln!(out, "  {}: skipped (its name does not contain the filter)", display_name(skipped));
        }
        let failed = self.runs.iter().filter(|run| !run.succeeded()).count();
        let _ = write!(out, "{} passed, {failed} failed", self.runs.len() - failed);
        if !self.skipped.is_empty() {
            let _ = write!(out, ", {} skipped", self.skipped.len());
        }
        out.push('\n');
        for warning in self.warnings() {
            let _ = writeln!(out, "warning: {warning}");
        }
        out
    }
}

/// Builds every kernel test executable, boots the selected ones in QEMU (`workers` at once; each run's output is
/// printed whole when it ends) and prints a summary. `Err` means nothing could be run (a build error, ...);
/// per-executable failures, including QEMU errors, are in the report.
pub fn run(
    opts: &BuildOptions,
    qemu_opts: QemuOptions,
    filter: Option<&str>,
    timeout: Duration,
    workers: usize,
) -> Result<Report> {
    let log = Log::Terminal;
    let tests = image::build_tests(opts, &log)?;
    let (boot, skipped) = select(&tests, filter);
    let jobs: Vec<Job> = boot.into_iter().map(|test| Job { test, qemu: qemu_opts, filter }).collect();
    let finished = run_jobs(&jobs, timeout, workers, |_, f| log.block(&f.block()));
    let report = Report {
        runs: finished.into_iter().map(|f| f.run).collect(),
        skipped,
        filter: filter.map(str::to_owned),
        timeout,
    };
    log.block(report.summary().as_bytes());
    Ok(report)
}

fn verdict(result: &std::result::Result<TestRun, String>, timeout: Duration) -> String {
    match result {
        Ok(TestRun::Finished(Outcome::Success)) => "ok".to_owned(),
        Ok(TestRun::Finished(Outcome::Failed)) => "FAILED (a test failed)".to_owned(),
        Ok(TestRun::Finished(Outcome::NoReport(Some(code)))) => {
            format!("FAILED (exited without reporting, status {code})")
        }
        Ok(TestRun::Finished(Outcome::NoReport(None))) => {
            "FAILED (exited without reporting, killed by a signal)".to_owned()
        }
        Ok(TestRun::TimedOut) => format!("FAILED (timed out after {} s)", timeout.as_secs()),
        Err(e) => format!("FAILED (could not run: {e})"),
    }
}

fn display_name(executable: &Path) -> String {
    executable.file_name().map_or_else(|| executable.display().to_string(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const OK: TestRun = TestRun::Finished(Outcome::Success);
    pub const FAILED: TestRun = TestRun::Finished(Outcome::Failed);

    /// A report whose first run is the lib's unit-test executable and the rest are `tests/*.rs` binaries.
    pub fn report(lib: TestRun, others: &[TestRun]) -> Report {
        let mut runs = vec![run(true, "/t/deps/sifrdb_kernel", lib, Some((3, 0)))];
        for (i, result) in others.iter().enumerate() {
            runs.push(run(false, &format!("/t/deps/t{i}"), *result, None));
        }
        Report { runs, skipped: Vec::new(), filter: None, timeout: Duration::from_secs(5) }
    }

    /// `Counts` from `(passed, filtered)`, with a consistent total.
    pub fn counts(passed: u32, filtered: u32) -> Option<Counts> {
        Some(Counts { passed, filtered, total: passed + filtered })
    }

    fn run(lib_unit_tests: bool, executable: &str, result: TestRun, counts: Option<(u32, u32)>) -> Run {
        Run {
            executable: PathBuf::from(executable),
            lib_unit_tests,
            result: Ok(result),
            filtered: false,
            counts: counts.and_then(|(p, f)| super::tests::counts(p, f)),
            elapsed: Duration::from_millis(1500),
        }
    }

    #[test]
    fn passes_only_when_every_executable_succeeds() {
        assert!(report(OK, &[OK]).passed());
        assert!(!report(OK, &[TestRun::TimedOut]).passed());
        assert!(!report(TestRun::Finished(Outcome::NoReport(Some(0))), &[]).passed());
        let mut errored = report(OK, &[OK]);
        errored.runs[1].result = Err("running qemu-system-x86_64: not found".to_owned());
        assert!(!errored.passed());
    }

    #[test]
    fn selftest_shape_needs_the_lib_to_fail_and_everything_else_to_pass() {
        assert!(report(FAILED, &[OK]).only_lib_unit_tests_failed());
        assert!(report(FAILED, &[]).only_lib_unit_tests_failed());
        // A failure in another binary does not count, with or without the lib failing.
        assert!(!report(OK, &[FAILED]).only_lib_unit_tests_failed());
        assert!(!report(FAILED, &[FAILED]).only_lib_unit_tests_failed());
        // Timeouts and silent exits are not reported failures.
        assert!(!report(TestRun::TimedOut, &[OK]).only_lib_unit_tests_failed());
        assert!(!report(TestRun::Finished(Outcome::NoReport(Some(0))), &[OK]).only_lib_unit_tests_failed());
        assert!(!report(FAILED, &[TestRun::TimedOut]).only_lib_unit_tests_failed());
        assert!(!report(OK, &[OK]).only_lib_unit_tests_failed());
    }

    #[test]
    fn verdicts_name_the_cause() {
        let t = Duration::from_secs(7);
        assert_eq!(verdict(&Ok(OK), t), "ok");
        assert_eq!(verdict(&Ok(FAILED), t), "FAILED (a test failed)");
        assert_eq!(verdict(&Ok(TestRun::TimedOut), t), "FAILED (timed out after 7 s)");
        assert_eq!(
            verdict(&Ok(TestRun::Finished(Outcome::NoReport(Some(0)))), t),
            "FAILED (exited without reporting, status 0)"
        );
        assert_eq!(verdict(&Err("no qemu".to_owned()), t), "FAILED (could not run: no qemu)");
    }

    /// Only `virtio_net_mq` (which exists as a test binary) gets the multiqueue device; the rest keep the stage's
    /// options.
    #[test]
    fn only_the_multiqueue_test_gets_a_multiqueue_device() {
        let root = crate::workspace_root();
        assert!(root.join("kernel/tests/virtio_net_mq.rs").is_file());
        let base = QemuOptions { no_x2apic: true, ..QemuOptions::default() };
        assert_eq!(test_options("virtio_net_mq", base), QemuOptions { user_mq: true, ..base });
        for other in ["sifrdb_kernel", "virtio_net", "net_config_bad", "virtio_net_mq_x"] {
            assert_eq!(test_options(other, base), base, "{other}");
        }
    }

    /// The broken net files reach only their tests, with the sizes and texts the kernel tests expect.
    #[test]
    fn only_the_net_config_tests_get_a_net_file() {
        let root = crate::workspace_root();
        let read = |name: &str| std::fs::read_to_string(root.join("kernel/tests").join(name)).unwrap();
        let bad = extra_fw_cfg("net_config_bad");
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].0, "opt/sifrdb/net");
        assert!(read("net_config_bad.rs").contains(&format!("fw_cfg opt/sifrdb/net is `{}`: ", bad[0].1)));
        let oversize = extra_fw_cfg("net_config_oversize");
        assert_eq!(oversize[0].0, "opt/sifrdb/net");
        assert!(oversize[0].1.trim_end_matches(['\0', '\n']).len() > 64, "must exceed MAX_NET_CONFIG_LEN");
        let message = format!("fw_cfg opt/sifrdb/net is {} bytes, max 64", oversize[0].1.len());
        assert!(read("net_config_oversize.rs").contains(&message), "{message}");
        for other in ["sifrdb_kernel", "page_fault", "net_config", "ap_panic"] {
            assert!(extra_fw_cfg(other).is_empty(), "{other}");
        }
    }

    #[test]
    fn display_name_is_the_file_name() {
        assert_eq!(display_name(Path::new("/t/deps/sifrdb_kernel-1a2b")), "sifrdb_kernel-1a2b");
    }

    fn executable(name: &str, lib_unit_tests: bool) -> TestExecutable {
        TestExecutable {
            executable: PathBuf::from(format!("/t/deps/{name}-1a2b")),
            name: name.to_owned(),
            image: PathBuf::from(format!("/t/deps/{name}-1a2b.img")),
            lib_unit_tests,
        }
    }

    #[test]
    fn filters_must_be_non_empty_short_and_printable() {
        assert!(check_filter("time::tests").is_ok());
        assert!(check_filter("a,b").is_ok());
        assert!(check_filter(&"x".repeat(MAX_FILTER_LEN)).is_ok());
        assert!(check_filter("").unwrap_err().to_string().contains("non-empty"));
        assert!(check_filter(&"x".repeat(MAX_FILTER_LEN + 1)).unwrap_err().to_string().contains("at most 128"));
        assert!(check_filter("a\nb").is_err());
        assert!(check_filter("a\0b").is_err());
    }

    /// The rule for `harness = false` executables: booted only if their target name contains the filter. The lib's
    /// unit tests always boot (the kernel filters), and come first.
    #[test]
    fn integration_executables_boot_only_when_their_name_matches() {
        let tests = [
            executable("page_fault", false),
            executable("sifrdb_kernel", true),
            executable("ap_panic", false),
            executable("stack_guard", false),
        ];
        let names = |filter| {
            let (boot, skipped) = select(&tests, filter);
            let boot: Vec<String> = boot.iter().map(|t| t.name.clone()).collect();
            (boot, skipped.len())
        };
        assert_eq!(
            names(None),
            (vec!["sifrdb_kernel".into(), "page_fault".into(), "ap_panic".into(), "stack_guard".into()], 0)
        );
        assert_eq!(names(Some("fault")), (vec!["sifrdb_kernel".into(), "page_fault".into()], 2));
        assert_eq!(names(Some("time::tests")), (vec!["sifrdb_kernel".into()], 3));
        // A `::` path into an integration test is not its name: the filter is on the target name only.
        assert_eq!(names(Some("page_fault::x")), (vec!["sifrdb_kernel".into()], 3));
    }

    #[test]
    fn result_counts_come_from_the_last_result_line() {
        let out = b"running 9 tests, filter `x`\r\na... [ok]\r\ntest result: ok. 2 passed; 7 filtered out; 9 total\r\n";
        assert_eq!(result_counts(out), Some(Counts { passed: 2, filtered: 7, total: 9 }));
        assert_eq!(
            result_counts(b"test result: ok. 102 passed; 0 filtered out; 102 total"),
            Some(Counts { passed: 102, filtered: 0, total: 102 })
        );
        assert_eq!(result_counts(b"running 3 tests\na... [failed]\n"), None);
        assert_eq!(result_counts(b"test result: ok. x passed; 0 filtered out; 0 total\n"), None);
        // The old two-count line is not accepted.
        assert_eq!(result_counts(b"test result: ok. 2 passed; 0 filtered out\n"), None);
    }

    fn filtered(lib_counts: Option<(u32, u32)>, others: &[TestRun], skipped: usize) -> Report {
        let mut report = report(OK, others);
        report.runs[0].counts = lib_counts.and_then(|(p, f)| counts(p, f));
        report.runs[0].filtered = true;
        report.filter = Some("time".to_owned());
        report.skipped = (0..skipped).map(|i| PathBuf::from(format!("/t/deps/s{i}"))).collect();
        report
    }

    #[test]
    fn a_filter_that_matches_nothing_anywhere_fails() {
        let none = filtered(Some((0, 102)), &[], 4);
        assert!(!none.passed());
        let warnings = none.warnings();
        assert!(warnings.iter().any(|w| w.contains("matched no test in sifrdb_kernel")), "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("matched no test in any executable")), "{warnings:?}");
        // A missing result line is not a match either: it fails the run.
        let missing = filtered(None, &[], 4);
        assert!(!missing.passed());
        assert_eq!(missing.runs[0].count_problem().as_deref(), Some("no `test result` line"));
    }

    #[test]
    fn a_filter_that_matches_only_an_integration_executable_passes_with_a_warning() {
        let report = filtered(Some((0, 102)), &[OK], 3);
        assert!(report.passed());
        assert_eq!(report.warnings(), ["filter `time` matched no test in sifrdb_kernel"]);
        // ...but not if that executable failed.
        assert!(!filtered(Some((0, 102)), &[FAILED], 3).passed());
    }

    #[test]
    fn a_filter_that_matches_lib_tests_passes_without_warnings() {
        let matched = filtered(Some((5, 97)), &[], 4);
        assert!(matched.passed());
        assert!(matched.warnings().is_empty());
    }

    /// Without a filter, a lib run that exited with success must prove its tests ran: a result line, counts that add
    /// up, nothing filtered out, at least one test.
    #[test]
    fn an_unfiltered_lib_run_passes_only_with_a_complete_result_line() {
        let with = |c: Option<Counts>| {
            let mut r = report(OK, &[OK]);
            r.runs[0].counts = c;
            r
        };
        assert!(with(counts(104, 0)).passed());
        for (c, why) in [
            (None, "no `test result` line"),
            (counts(0, 0), "ran no test"),
            (counts(100, 4), "4 tests filtered out without a filter"),
            (Some(Counts { passed: 100, filtered: 0, total: 104 }), "100 passed + 0 filtered out != 104 total"),
        ] {
            let r = with(c);
            assert!(!r.passed(), "{c:?}");
            assert_eq!(r.runs[0].count_problem().as_deref(), Some(why));
            assert!(r.summary().contains(&format!("FAILED (exited with success, but {why})")), "{}", r.summary());
            assert!(!r.only_lib_unit_tests_failed());
        }
        // Integration executables print no result line and need none.
        assert_eq!(report(OK, &[OK]).runs[1].count_problem(), None);
        // Filtered: counts must still add up.
        let mut bad = filtered(Some((1, 1)), &[], 0);
        bad.runs[0].counts = Some(Counts { passed: 1, filtered: 1, total: 3 });
        assert!(!bad.passed());
    }

    #[test]
    fn summary_shows_counts_times_and_skips() {
        let summary = filtered(Some((5, 97)), &[OK], 2).summary();
        assert_eq!(
            summary,
            "\nqemu-test summary:\n\
             \x20 sifrdb_kernel: ok (5 passed, 97 filtered out) [1.5 s]\n\
             \x20 t0: ok [1.5 s]\n\
             \x20 s0: skipped (its name does not contain the filter)\n\
             \x20 s1: skipped (its name does not contain the filter)\n\
             2 passed, 0 failed, 2 skipped\n"
        );
        assert!(report(FAILED, &[]).summary().ends_with("0 passed, 1 failed\n"));
    }

    #[test]
    fn a_finished_block_has_a_header_and_ends_with_a_newline() {
        let mut finished = Finished {
            run: run(true, "/t/deps/sifrdb_kernel-1a", OK, None),
            output: b"serial".to_vec(),
            start: Instant::now(),
            end: Instant::now(),
        };
        assert_eq!(finished.block(), b"\nxtask: running sifrdb_kernel-1a\nserial\n");
        finished.run.result = Err("no qemu".to_owned());
        finished.output.clear();
        assert_eq!(finished.block(), b"\nxtask: running sifrdb_kernel-1a\nxtask: no qemu\n");
    }
}
