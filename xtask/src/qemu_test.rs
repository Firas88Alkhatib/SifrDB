//! `qemu-test`: build every kernel test executable, boot each headless in QEMU, and report per executable.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    BuildOptions, Result, image,
    qemu::{self, Outcome, QemuOptions, TestRun},
};

/// One kernel test executable's run.
#[derive(Debug)]
pub struct Run {
    pub executable: PathBuf,
    /// The kernel lib's unit-test executable (the `#[test_case]` tests), as opposed to a `tests/*.rs` binary.
    pub lib_unit_tests: bool,
    /// `Err` if QEMU could not be started or supervised for this executable.
    pub result: std::result::Result<TestRun, String>,
}

impl Run {
    fn is(&self, outcome: Outcome) -> bool {
        matches!(self.result, Ok(TestRun::Finished(o)) if o == outcome)
    }
}

/// How each kernel test executable's run ended.
pub struct Report {
    pub runs: Vec<Run>,
    pub timeout: Duration,
}

impl Report {
    /// Every executable reported success.
    pub fn passed(&self) -> bool {
        self.runs.iter().all(|run| run.is(Outcome::Success))
    }

    /// The harness self-test shape: the lib's unit-test executable reported a failed test through isa-debug-exit, and
    /// every other executable succeeded (so a failure elsewhere, a timeout or a silent exit doesn't count).
    pub fn only_lib_unit_tests_failed(&self) -> bool {
        let mut lib_failed = false;
        for run in &self.runs {
            if run.lib_unit_tests && run.is(Outcome::Failed) {
                lib_failed = true;
            } else if !run.is(Outcome::Success) {
                return false;
            }
        }
        lib_failed
    }

    pub fn print_summary(&self) {
        println!("\nqemu-test summary:");
        for run in &self.runs {
            println!("  {}: {}", display_name(&run.executable), verdict(&run.result, self.timeout));
        }
        let failed = self.runs.iter().filter(|run| !run.is(Outcome::Success)).count();
        println!("{} passed, {failed} failed", self.runs.len() - failed);
    }
}

/// Builds every kernel test executable, runs each in QEMU and prints a summary. `Err` means nothing could be run (a
/// build error, ...); per-executable failures, including QEMU errors, are in the report.
pub fn run(opts: &BuildOptions, qemu_opts: QemuOptions, timeout: Duration) -> Result<Report> {
    let tests = image::build_tests(opts)?;
    let mut runs = Vec::with_capacity(tests.len());
    for test in tests {
        println!("\nxtask: running {}", display_name(&test.executable));
        let result = qemu::run_test(&test.image, qemu_opts, timeout).map_err(|e| e.to_string());
        if let Err(e) = &result {
            eprintln!("xtask: {e}");
        }
        runs.push(Run { executable: test.executable, lib_unit_tests: test.lib_unit_tests, result });
    }
    let report = Report { runs, timeout };
    report.print_summary();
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
        let mut runs =
            vec![Run { executable: PathBuf::from("/t/deps/sifrdb_kernel"), lib_unit_tests: true, result: Ok(lib) }];
        for (i, run) in others.iter().enumerate() {
            runs.push(Run {
                executable: PathBuf::from(format!("/t/deps/t{i}")),
                lib_unit_tests: false,
                result: Ok(*run),
            });
        }
        Report { runs, timeout: Duration::from_secs(5) }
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

    #[test]
    fn display_name_is_the_file_name() {
        assert_eq!(display_name(Path::new("/t/deps/sifrdb_kernel-1a2b")), "sifrdb_kernel-1a2b");
    }
}
