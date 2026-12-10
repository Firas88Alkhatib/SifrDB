//! Host-side build driver for SifrDB (ADR 0008). Invoked as `cargo xtask <command>`.

mod image;
mod qemu;

use std::{
    env,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use qemu::{Outcome, TestRun};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build       build the kernel and its UEFI disk image
  run         build, then boot the image headless in QEMU (serial on stdio; Ctrl-A X quits)
  qemu-test   build every kernel test executable, boot each headless in QEMU, report pass/fail

options:
  --release           optimized build
  --features <list>   kernel cargo features (comma-separated), passed to the kernel build
  --timeout <secs>    qemu-test only: kill a test run after this many seconds (default 120)";

const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub enum Profile {
    Debug,
    Release,
}

/// How to build the kernel.
pub struct BuildOptions {
    pub profile: Profile,
    /// Passed to the kernel build as `--features <list>`.
    pub features: Option<String>,
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli() -> Result<ExitCode> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        // No command is a usage error (failure); an explicit `help` succeeds.
        eprintln!("{USAGE}");
        return Ok(ExitCode::FAILURE);
    };

    let mut opts = BuildOptions { profile: Profile::Debug, features: None };
    let mut timeout = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--release" => opts.profile = Profile::Release,
            "--features" => {
                opts.features = Some(args.next().ok_or_else(|| format!("`--features` needs a value\n\n{USAGE}"))?)
            }
            "--timeout" => {
                let value = args.next().ok_or_else(|| format!("`--timeout` needs a value\n\n{USAGE}"))?;
                let secs: u64 = value
                    .parse()
                    .ok()
                    .filter(|&s| s > 0)
                    .ok_or_else(|| format!("`--timeout` needs a positive number of seconds, got `{value}`"))?;
                timeout = Some(Duration::from_secs(secs));
            }
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}").into()),
        }
    }
    if timeout.is_some() && command != "qemu-test" {
        return Err(format!("`--timeout` only applies to qemu-test\n\n{USAGE}").into());
    }

    match command.as_str() {
        "build" => {
            let image = image::build(&opts)?;
            println!("UEFI image: {}", image.display());
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let image = image::build(&opts)?;
            qemu::run(&image)
        }
        "qemu-test" => qemu_test(&opts, timeout.unwrap_or(DEFAULT_TEST_TIMEOUT)),
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command `{other}`\n\n{USAGE}").into()),
    }
}

/// Builds every kernel test executable, runs each in QEMU, prints one summary line per executable, and fails if any
/// test executable did not report success.
fn qemu_test(opts: &BuildOptions, timeout: Duration) -> Result<ExitCode> {
    let tests = image::build_tests(opts)?;
    let mut results = Vec::with_capacity(tests.len());
    for (executable, image) in &tests {
        println!("\nxtask: running {}", display_name(executable));
        let run = qemu::run_test(image, timeout)?;
        results.push((executable, run));
    }

    println!("\nqemu-test summary:");
    let mut failed = 0;
    for (executable, run) in &results {
        let verdict = match run {
            TestRun::Finished(Outcome::Success) => "ok".to_owned(),
            TestRun::Finished(Outcome::Failed) => "FAILED (a test failed)".to_owned(),
            TestRun::Finished(Outcome::NoReport(code)) => match code {
                Some(code) => format!("FAILED (exited without reporting, status {code})"),
                None => "FAILED (exited without reporting, killed by a signal)".to_owned(),
            },
            TestRun::TimedOut => format!("FAILED (timed out after {} s)", timeout.as_secs()),
        };
        if !matches!(run, TestRun::Finished(Outcome::Success)) {
            failed += 1;
        }
        println!("  {}: {verdict}", display_name(executable));
    }
    println!("{} passed, {failed} failed", results.len() - failed);
    Ok(if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn display_name(executable: &Path) -> String {
    executable.file_name().map_or_else(|| executable.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// Root of the Cargo workspace (the parent of this crate's directory).
pub fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives inside the workspace").to_path_buf()
}

/// Cargo's target directory. Honours `CARGO_TARGET_DIR`, resolving a relative value against the workspace root because
/// the kernel build runs there. A `build.target-dir` set in a Cargo config file is not supported.
pub fn target_dir() -> PathBuf {
    let root = workspace_root();
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |dir| root.join(dir))
}
