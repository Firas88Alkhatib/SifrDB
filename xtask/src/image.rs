//! Builds the kernel for bare metal and wraps it in a bootable UEFI disk image.

use std::{env, path::PathBuf, process::Command};

use bootloader::UefiBoot;

use crate::{Profile, Result, target_dir, workspace_root};

const KERNEL_PACKAGE: &str = "SifrDB-kernel";
const KERNEL_TARGET: &str = "x86_64-unknown-none";

/// Builds the kernel and its UEFI image; returns the image path.
pub fn build(profile: Profile) -> Result<PathBuf> {
    let kernel = build_kernel(profile)?;
    let image = kernel.with_file_name("uefi.img");
    UefiBoot::new(&kernel).create_disk_image(&image).map_err(|e| format!("creating UEFI image: {e}"))?;
    Ok(image)
}

fn build_kernel(profile: Profile) -> Result<PathBuf> {
    // `CARGO` is set when running under `cargo xtask`; it points at the toolchain's cargo.
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(workspace_root()).args(["build", "--package", KERNEL_PACKAGE]);
    if let Profile::Release = profile {
        cmd.arg("--release");
    }

    let status = cmd.status().map_err(|e| format!("running cargo: {e}"))?;
    if !status.success() {
        return Err(format!("kernel build failed ({status})").into());
    }

    // The kernel's `forced-target` puts its artifacts under the target-triple directory.
    let kernel = target_dir().join(KERNEL_TARGET).join(profile.dir()).join(KERNEL_PACKAGE);
    if !kernel.is_file() {
        return Err(format!("kernel binary not found at {}", kernel.display()).into());
    }
    Ok(kernel)
}
