//! Host-side build driver for SifrDB (ADR 0008). Invoked as `cargo xtask <command>`.

mod image;
mod qemu;

use std::{env, path::PathBuf, process::ExitCode};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "\
usage: cargo xtask <command> [--release]

commands:
  build   build the kernel and its UEFI disk image
  run     build, then boot the image headless in QEMU (serial on stdio; Ctrl-A X quits)";

#[derive(Clone, Copy)]
pub enum Profile {
    Debug,
    Release,
}

impl Profile {
    /// Name of the directory Cargo puts this profile's artifacts in.
    pub fn dir(self) -> &'static str {
        match self {
            Profile::Debug => "debug",
            Profile::Release => "release",
        }
    }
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

    let mut profile = Profile::Debug;
    for arg in args {
        match arg.as_str() {
            "--release" => profile = Profile::Release,
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}").into()),
        }
    }

    match command.as_str() {
        "build" => {
            let image = image::build(profile)?;
            println!("UEFI image: {}", image.display());
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let image = image::build(profile)?;
            qemu::run(&image)
        }
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command `{other}`\n\n{USAGE}").into()),
    }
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
