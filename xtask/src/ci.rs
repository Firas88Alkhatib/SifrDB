//! `ci`: the local gate (ADR 0008). Runs every stage, even after a failure, then prints a summary table.

use std::{
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    BuildOptions, Profile, Result,
    qemu::QemuOptions,
    qemu_test, target_dir,
    workspace::{self, Members, cargo, run_status},
};

/// Kernel feature that adds a deliberately failing in-QEMU test (see `kernel/Cargo.toml`).
const HARNESS_SELFTEST_FEATURE: &str = "harness-selftest-fail";

/// Host crates with lock-free code: model-checked with loom (they support `cfg(loom)`) and run under miri. Each has a
/// `tests/stress.rs`, which miri also runs with several scheduler seeds.
const CONCURRENT_CRATES: &[&str] = &["spsc-ring"];

/// `no_std` crates the kernel uses (or will): built for the kernel's target, so a `std` use fails CI before the kernel
/// depends on them.
const NO_STD_CRATES: &[&str] = &["spsc-ring", "timeconv"];

/// The kernel's target triple.
const KERNEL_TARGET: &str = "x86_64-unknown-none";

/// A cargo command: its arguments and the environment variables it sets.
#[derive(Debug, PartialEq, Eq)]
struct CargoRun {
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

impl CargoRun {
    fn run(&self) -> Result<bool> {
        let env: String = self.env.iter().map(|(k, v)| format!("{k}={v:?} ")).collect();
        println!("xtask: {env}cargo {}", self.args.join(" "));
        let mut cmd = cargo();
        cmd.args(&self.args).envs(self.env.iter().map(|(k, v)| (k, v)));
        run_status(&mut cmd)
    }
}

/// Runs every command, also after a failure; `Ok(true)` if all succeeded.
fn run_all(runs: &[CargoRun]) -> Result<bool> {
    let mut ok = true;
    for run in runs {
        ok &= run.run()?;
    }
    Ok(ok)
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

struct StageReport {
    name: &'static str,
    result: StageResult,
    elapsed: Duration,
}

/// Runs every stage in order and prints the summary. Returns whether all stages passed.
pub fn run(timeout: Duration) -> bool {
    // Looked up once; if it fails, the stages that need it fail with the reason.
    let members = workspace::members().map_err(|e| e.to_string());
    let debug = BuildOptions { profile: Profile::Debug, features: None };
    let release = BuildOptions { profile: Profile::Release, features: None };
    let selftest = BuildOptions { profile: Profile::Debug, features: Some(HARNESS_SELFTEST_FEATURE.to_owned()) };

    let x2apic = QemuOptions::default();
    let xapic = QemuOptions { no_x2apic: true };

    type Stage<'a> = (&'static str, Box<dyn Fn() -> StageResult + 'a>);
    let stages: [Stage; 10] = [
        ("fmt", Box::new(fmt_check)),
        ("clippy", Box::new(|| clippy(members.as_ref()?))),
        ("host-tests", Box::new(|| check(host_tests(members.as_ref()?), "a host test failed"))),
        ("no-std-build", Box::new(|| check(no_std_build(NO_STD_CRATES).run(), "a no_std crate failed to build"))),
        ("loom", Box::new(loom_stage)),
        (
            "miri",
            Box::new(|| {
                check(
                    run_all(&miri_runs(CONCURRENT_CRATES, env_var("MIRIFLAGS").as_deref())),
                    "a test failed under miri",
                )
            }),
        ),
        ("qemu-tests", Box::new(|| qemu_tests(&debug, x2apic, timeout))),
        ("qemu-tests-release", Box::new(|| qemu_tests(&release, x2apic, timeout))),
        // The same debug tests with x2APIC hidden, so the xAPIC (MMIO) LAPIC and IPI paths run too.
        ("qemu-tests-xapic", Box::new(|| qemu_tests(&debug, xapic, timeout))),
        ("harness-selftest", Box::new(|| selftest_verdict(qemu_test::run(&selftest, x2apic, timeout)))),
    ];

    let mut reports = Vec::with_capacity(stages.len());
    for (name, stage) in &stages {
        println!("\n==> ci: {name}");
        let start = Instant::now();
        let result = stage();
        reports.push(StageReport { name, result, elapsed: start.elapsed() });
    }
    print!("\n{}", format_summary(&reports));
    reports.iter().all(|r| r.result.is_ok())
}

/// Host unit tests: `cargo test` for every workspace member except the kernel, in one Cargo command. The kernel is
/// never included: it only builds for bare metal, and a mixed command would unify its features with host crates'.
pub fn host_tests(members: &Members) -> Result<bool> {
    if members.host.is_empty() {
        return Err("the workspace has no host crates to test".into());
    }
    let mut cmd = cargo();
    cmd.arg("test");
    for package in &members.host {
        cmd.args(["-p", &package.name]);
    }
    run_status(&mut cmd)
}

/// `cargo build --target x86_64-unknown-none -p <crate>...`: the crates build without `std`. Only `no_std` crates
/// without dependencies are listed, so building them in one command unifies no features with the host's.
fn no_std_build(crates: &[&str]) -> CargoRun {
    let mut args: Vec<String> = ["build", "--target", KERNEL_TARGET].map(str::to_owned).to_vec();
    args.extend(package_args(crates));
    CargoRun { args, env: Vec::new() }
}

fn loom_stage() -> StageResult {
    let run = loom_run(CONCURRENT_CRATES, &target_dir().join("loom"), env_var("RUSTFLAGS").as_deref());
    check(run.run(), "a loom test failed")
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
    ];
    CargoRun { args, env }
}

/// The crates' tests under miri (undefined behaviour, data races, leaks), three times: all tests with the default
/// Stacked Borrows model, all tests again with Tree Borrows, and the two-thread stress tests with 4 scheduler seeds
/// (`-Zmiri-many-seeds=0..4`, different interleavings). Flags are appended to the user's `MIRIFLAGS`. Miri keeps its
/// artifacts in its own subdirectory of the target directory.
fn miri_runs(crates: &[&str], miriflags: Option<&str>) -> Vec<CargoRun> {
    let run = |extra_args: &[&str], flags: Option<&str>| {
        let mut args: Vec<String> = ["miri", "test"].map(str::to_owned).to_vec();
        args.extend(package_args(crates));
        args.extend(extra_args.iter().map(|a| (*a).to_owned()));
        let flags = match flags {
            Some(added) => Some(append_flags(miriflags, added)),
            None => miriflags.map(str::to_owned),
        };
        CargoRun { args, env: flags.map(|f| ("MIRIFLAGS", f)).into_iter().collect() }
    };
    vec![
        run(&[], None),
        run(&[], Some("-Zmiri-tree-borrows")),
        run(&["--test", "stress"], Some("-Zmiri-many-seeds=0..4")),
    ]
}

fn fmt_check() -> StageResult {
    check(run_status(cargo().args(["fmt", "--all", "--", "--check"])), "files need formatting (run `cargo fmt`)")
}

/// One `cargo clippy` per member (never `--workspace`, see ADR 0008), plus the kernel again with the self-test feature
/// so that code is linted too. Continues past failures.
fn clippy(members: &Members) -> StageResult {
    let mut failed = Vec::new();
    for (label, args) in clippy_invocations(members) {
        println!("xtask: cargo {}", args.join(" "));
        if !run_status(cargo().args(&args)).map_err(|e| e.to_string())? {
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

fn qemu_tests(opts: &BuildOptions, qemu_opts: QemuOptions, timeout: Duration) -> StageResult {
    let report = qemu_test::run(opts, qemu_opts, timeout).map_err(|e| e.to_string())?;
    if report.passed() { Ok(()) } else { Err("a kernel test executable did not report success".to_owned()) }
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

fn format_summary(reports: &[StageReport]) -> String {
    let width = reports.iter().map(|r| r.name.len()).max().unwrap_or(0).max("stage".len());
    let mut out = String::from("ci summary:\n");
    // `write!` to a `String` cannot fail.
    let _ = writeln!(out, "  {:<width$}  {:<6}  {:>7}", "stage", "result", "seconds");
    for r in reports {
        let result = if r.result.is_ok() { "ok" } else { "FAILED" };
        let _ = writeln!(out, "  {:<width$}  {result:<6}  {:>7.1}", r.name, r.elapsed.as_secs_f64());
    }
    for r in reports {
        if let Err(reason) = &r.result {
            let _ = writeln!(out, "  {}: {reason}", r.name);
        }
    }
    let failed = reports.iter().filter(|r| r.result.is_err()).count();
    let _ = writeln!(out, "{} of {} stages passed", reports.len() - failed, reports.len());
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        qemu::{Outcome, TestRun},
        qemu_test::tests::{FAILED, OK, report},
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
            [("RUSTFLAGS", "--cfg loom".to_owned()), ("CARGO_TARGET_DIR", "/w/target/loom".to_owned())]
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
        let runs = miri_runs(&["spsc-ring", "shard"], None);
        let lines: Vec<String> = runs.iter().map(|r| r.args.join(" ")).collect();
        assert_eq!(
            lines,
            [
                "miri test -p spsc-ring -p shard",
                "miri test -p spsc-ring -p shard",
                "miri test -p spsc-ring -p shard --test stress",
            ]
        );
        assert!(runs[0].env.is_empty());
        assert_eq!(runs[1].env, [("MIRIFLAGS", "-Zmiri-tree-borrows".to_owned())]);
        assert_eq!(runs[2].env, [("MIRIFLAGS", "-Zmiri-many-seeds=0..4".to_owned())]);
    }

    #[test]
    fn miri_keeps_existing_miriflags() {
        let runs = miri_runs(&["spsc-ring"], Some("-Zmiri-strict-provenance"));
        assert_eq!(runs[0].env, [("MIRIFLAGS", "-Zmiri-strict-provenance".to_owned())]);
        assert_eq!(runs[1].env, [("MIRIFLAGS", "-Zmiri-strict-provenance -Zmiri-tree-borrows".to_owned())]);
        assert_eq!(runs[2].env, [("MIRIFLAGS", "-Zmiri-strict-provenance -Zmiri-many-seeds=0..4".to_owned())]);
    }

    #[test]
    fn no_std_crates_build_for_the_kernel_target() {
        let run = no_std_build(&["spsc-ring", "timeconv"]);
        assert_eq!(run.args.join(" "), "build --target x86_64-unknown-none -p spsc-ring -p timeconv");
        assert!(run.env.is_empty());
        assert!(NO_STD_CRATES.contains(&"spsc-ring"));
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
            StageReport { name: "fmt", result: Ok(()), elapsed: Duration::from_millis(300) },
            StageReport {
                name: "qemu-tests-release",
                result: Err("a kernel test executable did not report success".to_owned()),
                elapsed: Duration::from_secs(12),
            },
        ];
        assert_eq!(
            format_summary(&reports),
            "ci summary:\n\
             \x20 stage               result  seconds\n\
             \x20 fmt                 ok          0.3\n\
             \x20 qemu-tests-release  FAILED     12.0\n\
             \x20 qemu-tests-release: a kernel test executable did not report success\n\
             1 of 2 stages passed\n"
        );
    }
}
