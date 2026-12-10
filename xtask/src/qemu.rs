//! Boots a UEFI image in QEMU, headless, with OVMF firmware, and decodes how the run ended.

use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use ovmf_prebuilt::{Arch, FileType, Prebuilt, Source};

use crate::{Result, target_dir};

/// How a QEMU run ended, decoded from its exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The kernel wrote `QemuExitCode::Success` (0x10) to isa-debug-exit.
    Success,
    /// The kernel wrote `QemuExitCode::Failed` (0x11) to isa-debug-exit.
    Failed,
    /// QEMU ended without the kernel reporting: the user quit or a triple fault with `-no-reboot` (both exit 0), a QEMU
    /// error, or a signal (`None`).
    NoReport(Option<i32>),
}

impl Outcome {
    /// The only place the isa-debug-exit encoding is decoded: QEMU exits with `(value << 1) | 1`.
    pub fn from_status(status: ExitStatus) -> Self {
        match status.code() {
            Some(33) => Outcome::Success, // (0x10 << 1) | 1
            Some(35) => Outcome::Failed,  // (0x11 << 1) | 1
            code => Outcome::NoReport(code),
        }
    }
}

/// Result of one headless test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRun {
    Finished(Outcome),
    TimedOut,
}

/// Boots `image` with serial (and the QEMU monitor, multiplexed) on stdio. Success when the user quits (exit 0) or the
/// kernel reports success.
pub fn run(image: &Path) -> Result<ExitCode> {
    let status = command(image)?.status().map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
    Ok(match Outcome::from_status(status) {
        Outcome::Success | Outcome::NoReport(Some(0)) => ExitCode::SUCCESS,
        Outcome::Failed => {
            eprintln!("xtask: kernel reported failure");
            ExitCode::FAILURE
        }
        Outcome::NoReport(code) => {
            eprintln!("xtask: QEMU exited without reporting ({status})");
            ExitCode::from(code.and_then(|c| u8::try_from(c).ok()).filter(|&c| c != 0).unwrap_or(1))
        }
    })
}

/// Boots `image` headless with no stdin, killing QEMU if it runs longer than `timeout`.
pub fn run_test(image: &Path, timeout: Duration) -> Result<TestRun> {
    let mut child =
        command(image)?.stdin(Stdio::null()).spawn().map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(TestRun::Finished(Outcome::from_status(status))),
            Ok(None) => {}
            Err(e) => {
                // Don't leave an unsupervised QEMU behind.
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("waiting for QEMU: {e}").into());
            }
        }
        if Instant::now() >= deadline {
            // QEMU may exit on its own between `try_wait` and `kill`; then `kill` fails harmlessly.
            let _ = child.kill();
            child.wait().map_err(|e| format!("waiting for killed QEMU: {e}"))?;
            return Ok(TestRun::TimedOut);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The QEMU command line shared by `run` and `qemu-test`.
fn command(image: &Path) -> Result<Command> {
    // The first run downloads OVMF (needs network); later runs use the cached copy.
    let ovmf = Prebuilt::fetch(Source::LATEST, target_dir().join("ovmf")).map_err(|e| format!("fetching OVMF: {e}"))?;
    let code = ovmf.get_file(Arch::X64, FileType::Code);
    // OVMF writes to its variable store, so each run gets a fresh, writable copy named after the image, so images in
    // the same directory don't share one.
    let vars = vars_path(image);
    fs::copy(ovmf.get_file(Arch::X64, FileType::Vars), &vars)
        .map_err(|e| format!("copying OVMF vars to {}: {e}", vars.display()))?;

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-machine", "q35", "-m", "4G", "-smp", "4", "-nographic", "-no-reboot"]);
    let forced = env::var(ACCEL_ENV).ok();
    let accel = choose_accel(forced.as_deref(), kvm_available())?;
    if accel == Accel::Tcg && forced.is_none() {
        eprintln!("xtask: /dev/kvm is not usable, falling back to TCG (slow)");
    }
    cmd.args(accel.qemu_args());
    cmd.arg("-drive").arg(format!("if=pflash,format=raw,readonly=on,file={}", code.display()));
    cmd.arg("-drive").arg(format!("if=pflash,format=raw,file={}", vars.display()));
    cmd.arg("-drive").arg(format!("format=raw,file={}", image.display()));
    // Lets the kernel end the run with an exit code (see `Outcome`).
    cmd.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    Ok(cmd)
}

/// `<image>.vars.fd`.
fn vars_path(image: &Path) -> PathBuf {
    let mut name = OsString::from(image.as_os_str());
    name.push(".vars.fd");
    PathBuf::from(name)
}

/// Environment variable that forces the accelerator: `kvm` or `tcg` (e.g. to check the kernel's TCG fallbacks on a
/// machine with KVM). Unset or empty: KVM when `/dev/kvm` is usable, else TCG.
pub const ACCEL_ENV: &str = "SIFRDB_ACCEL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accel {
    Kvm,
    Tcg,
}

impl Accel {
    fn qemu_args(self) -> [&'static str; 4] {
        match self {
            // `+invtsc` exposes the invariant-TSC bit (CPUID 0x80000007 EDX[8]); it blocks live migration, which we
            // don't use. With it, QEMU also fills the hypervisor timing leaf 0x40000010 (TSC and LAPIC kHz).
            Accel::Kvm => ["-accel", "kvm", "-cpu", "host,+invtsc"],
            // TCG can't provide invtsc (QEMU warns and drops it), so it is not requested.
            Accel::Tcg => ["-accel", "tcg", "-cpu", "max"],
        }
    }
}

fn choose_accel(forced: Option<&str>, kvm_available: bool) -> Result<Accel> {
    match forced.map(str::trim) {
        None | Some("") => Ok(if kvm_available { Accel::Kvm } else { Accel::Tcg }),
        Some("tcg") => Ok(Accel::Tcg),
        Some("kvm") if kvm_available => Ok(Accel::Kvm),
        Some("kvm") => Err(format!("{ACCEL_ENV}=kvm but /dev/kvm is not usable").into()),
        Some(other) => Err(format!("{ACCEL_ENV} must be `kvm` or `tcg`, got `{other}`").into()),
    }
}

fn kvm_available() -> bool {
    OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    /// A wait status for a normal exit with `code` (the code sits in bits 8..16).
    fn exited(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn decodes_isa_debug_exit_codes() {
        assert_eq!(Outcome::from_status(exited(33)), Outcome::Success);
        assert_eq!(Outcome::from_status(exited(35)), Outcome::Failed);
    }

    #[test]
    fn other_exits_are_unreported() {
        assert_eq!(Outcome::from_status(exited(0)), Outcome::NoReport(Some(0)));
        assert_eq!(Outcome::from_status(exited(1)), Outcome::NoReport(Some(1)));
        // Killed by SIGKILL: no exit code.
        assert_eq!(Outcome::from_status(ExitStatus::from_raw(9)), Outcome::NoReport(None));
    }

    #[test]
    fn accel_defaults_to_kvm_when_available() {
        assert_eq!(choose_accel(None, true).unwrap(), Accel::Kvm);
        assert_eq!(choose_accel(Some(""), true).unwrap(), Accel::Kvm);
        assert_eq!(choose_accel(None, false).unwrap(), Accel::Tcg);
    }

    #[test]
    fn accel_can_be_forced() {
        assert_eq!(choose_accel(Some("tcg"), true).unwrap(), Accel::Tcg);
        assert_eq!(choose_accel(Some("kvm"), true).unwrap(), Accel::Kvm);
        assert!(choose_accel(Some("kvm"), false).unwrap_err().to_string().contains("not usable"));
        assert!(choose_accel(Some("hvf"), true).unwrap_err().to_string().contains("must be `kvm` or `tcg`"));
    }

    #[test]
    fn kvm_requests_invariant_tsc() {
        assert_eq!(Accel::Kvm.qemu_args(), ["-accel", "kvm", "-cpu", "host,+invtsc"]);
        assert_eq!(Accel::Tcg.qemu_args(), ["-accel", "tcg", "-cpu", "max"]);
    }

    #[test]
    fn vars_file_is_per_image() {
        assert_eq!(vars_path(Path::new("/t/deps/k-abc.img")), Path::new("/t/deps/k-abc.img.vars.fd"));
    }
}
