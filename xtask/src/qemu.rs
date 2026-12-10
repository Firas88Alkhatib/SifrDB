//! Boots a UEFI image in QEMU, headless, with OVMF firmware.

use std::{
    fs::{self, OpenOptions},
    path::Path,
    process::{Command, ExitCode},
};

use ovmf_prebuilt::{Arch, FileType, Prebuilt, Source};

use crate::{Result, target_dir};

/// Boots `image` with serial (and the QEMU monitor, multiplexed) on stdio, and returns QEMU's exit status.
pub fn run(image: &Path) -> Result<ExitCode> {
    // The first run downloads OVMF (needs network); later runs use the cached copy.
    let ovmf = Prebuilt::fetch(Source::LATEST, target_dir().join("ovmf")).map_err(|e| format!("fetching OVMF: {e}"))?;
    let code = ovmf.get_file(Arch::X64, FileType::Code);
    // OVMF writes to its variable store, so each run gets a fresh, writable copy, kept next to the image so runs of
    // different images don't share one.
    let vars = image.with_file_name("OVMF_VARS.fd");
    fs::copy(ovmf.get_file(Arch::X64, FileType::Vars), &vars).map_err(|e| format!("copying OVMF_VARS.fd: {e}"))?;

    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-machine", "q35", "-m", "4G", "-smp", "4", "-nographic", "-no-reboot"]);
    if kvm_available() {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    } else {
        eprintln!("xtask: /dev/kvm is not usable, falling back to TCG (slow)");
        cmd.args(["-accel", "tcg", "-cpu", "max"]);
    }
    cmd.arg("-drive").arg(format!("if=pflash,format=raw,readonly=on,file={}", code.display()));
    cmd.arg("-drive").arg(format!("if=pflash,format=raw,file={}", vars.display()));
    cmd.arg("-drive").arg(format!("format=raw,file={}", image.display()));
    // Lets the kernel end the run with an exit code (used by the test harness).
    cmd.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);

    let status = cmd.status().map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

fn kvm_available() -> bool {
    OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}
