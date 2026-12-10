//! Builds the kernel for bare metal and wraps each kernel executable in a bootable UEFI disk image.
//!
//! Kernel executables are found from Cargo's JSON messages (`compiler-artifact` with an `executable`), not by guessing
//! paths: test executables land in `deps/<name>-<hash>`.

use std::{
    ffi::OsString,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
};

use bootloader::UefiBoot;
use serde_json::Value;

use crate::{BuildOptions, Profile, Result, workspace::cargo, workspace_root};

const KERNEL_PACKAGE: &str = "SifrDB-kernel";

/// Builds the kernel binary and its UEFI image; returns the image path.
pub fn build(opts: &BuildOptions) -> Result<PathBuf> {
    let artifacts = cargo_kernel(&["build"], opts)?;
    let mut bins = artifacts.into_iter().filter(|a| !a.test && a.kinds.iter().any(|k| k == "bin"));
    let kernel = bins.next().ok_or("cargo reported no kernel executable")?;
    if bins.next().is_some() {
        return Err("cargo reported more than one kernel executable".into());
    }
    create_image(&kernel.executable)
}

/// A kernel test executable and its UEFI image.
pub struct TestExecutable {
    pub executable: PathBuf,
    pub image: PathBuf,
    /// The lib's unit-test executable (`kind: ["lib"]`), not a `tests/*.rs` binary.
    pub lib_unit_tests: bool,
}

/// Builds every kernel test executable and an image for each.
pub fn build_tests(opts: &BuildOptions) -> Result<Vec<TestExecutable>> {
    let artifacts = cargo_kernel(&["test", "--no-run"], opts)?;
    let tests: Vec<_> = artifacts.into_iter().filter(|a| a.test).collect();
    if tests.is_empty() {
        return Err("cargo reported no kernel test executables".into());
    }
    tests
        .into_iter()
        .map(|a| {
            let image = create_image(&a.executable)?;
            let lib_unit_tests = a.kinds.iter().any(|k| k == "lib");
            Ok(TestExecutable { executable: a.executable, image, lib_unit_tests })
        })
        .collect()
}

/// Writes `<executable>.img` next to the executable, so every executable has its own image. Written to a per-process
/// temporary file, then renamed over the image: a QEMU of a concurrent xtask run that has the old image open keeps
/// reading the old file instead of a half-written one.
fn create_image(executable: &Path) -> Result<PathBuf> {
    let mut name = OsString::from(executable.as_os_str());
    name.push(".img");
    let image = PathBuf::from(&name);
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(name);
    let created = UefiBoot::new(executable)
        .create_disk_image(&tmp)
        .map_err(|e| format!("creating UEFI image for {}: {e}", executable.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, &image).map_err(|e| format!("renaming {} to {}: {e}", tmp.display(), image.display()))
        });
    if created.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    created?;
    Ok(image)
}

/// A kernel executable reported by Cargo.
struct Artifact {
    executable: PathBuf,
    /// Built with the test harness (`profile.test`).
    test: bool,
    /// Target kinds (`bin`, `lib`, ...).
    kinds: Vec<String>,
}

/// Runs `cargo <subcommand> -p SifrDB-kernel` with JSON messages on stdout (human diagnostics still go to stderr) and
/// returns the kernel package's executables.
fn cargo_kernel(subcommand: &[&str], opts: &BuildOptions) -> Result<Vec<Artifact>> {
    let mut cmd = cargo();
    cmd.args(subcommand)
        .args(["--package", KERNEL_PACKAGE, "--message-format=json-render-diagnostics"])
        .stdout(Stdio::piped());
    if let Profile::Release = opts.profile {
        cmd.arg("--release");
    }
    if let Some(features) = &opts.features {
        cmd.args(["--features", features]);
    }

    let mut child = cmd.spawn().map_err(|e| format!("running cargo: {e}"))?;
    let stdout = child.stdout.take().ok_or("cargo stdout was not captured")?;
    let manifest = workspace_root().join("kernel").join("Cargo.toml");
    let mut artifacts = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("reading cargo output: {e}").into());
            }
        };
        match serde_json::from_str::<Value>(&line) {
            Ok(msg) => artifacts.extend(parse_artifact(&msg, &manifest)),
            // Not a JSON message (e.g. text a build script printed); pass it on.
            Err(_) => println!("{line}"),
        }
    }

    let status = child.wait().map_err(|e| format!("waiting for cargo: {e}"))?;
    if !status.success() {
        return Err(format!("kernel build failed ({status})").into());
    }
    Ok(artifacts)
}

/// Extracts a kernel executable from one Cargo JSON message, if it is one.
fn parse_artifact(msg: &Value, kernel_manifest: &Path) -> Option<Artifact> {
    if msg["reason"] != "compiler-artifact" {
        return None;
    }
    // Matching on the manifest path is independent of Cargo's package-id format.
    if Path::new(msg["manifest_path"].as_str()?) != kernel_manifest {
        return None;
    }
    let executable = PathBuf::from(msg["executable"].as_str()?);
    let test = msg["profile"]["test"].as_bool().unwrap_or(false);
    let kinds = msg["target"]["kind"]
        .as_array()
        .map(|kinds| kinds.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    Some(Artifact { executable, test, kinds })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "/w/kernel/Cargo.toml";

    fn artifact(json: &str) -> Option<Artifact> {
        parse_artifact(&serde_json::from_str(json).unwrap(), Path::new(MANIFEST))
    }

    #[test]
    fn takes_kernel_test_executable() {
        let a = artifact(
            r#"{"reason":"compiler-artifact","manifest_path":"/w/kernel/Cargo.toml",
                "target":{"kind":["bin"]},"profile":{"test":true},"executable":"/t/deps/SifrDB_kernel-1a2b"}"#,
        )
        .unwrap();
        assert_eq!(a.executable, Path::new("/t/deps/SifrDB_kernel-1a2b"));
        assert!(a.test);
        assert_eq!(a.kinds, ["bin"]);
    }

    /// Shapes cargo reports for `cargo test --no-run` since the lib/bin split (checked against real output): the lib's
    /// unit-test binary (`kind: ["lib"]`) and a `harness = false` integration test (`kind: ["test"]`) both have
    /// `profile.test: true`; the bin built alongside for integration tests has `profile.test: false`.
    #[test]
    fn takes_lib_unit_tests_and_harness_false_integration_tests() {
        let lib = artifact(
            r#"{"reason":"compiler-artifact","manifest_path":"/w/kernel/Cargo.toml",
                "target":{"kind":["lib"]},"profile":{"test":true},"executable":"/t/out/sifrdb_kernel-1a2b"}"#,
        )
        .unwrap();
        assert!(lib.test);
        assert_eq!(lib.kinds, ["lib"]);

        let integration = artifact(
            r#"{"reason":"compiler-artifact","manifest_path":"/w/kernel/Cargo.toml",
                "target":{"kind":["test"]},"profile":{"test":true},"executable":"/t/out/page_fault-3c4d"}"#,
        )
        .unwrap();
        assert!(integration.test);
        assert_eq!(integration.kinds, ["test"]);
        assert_eq!(integration.executable, Path::new("/t/out/page_fault-3c4d"));

        let bin = artifact(
            r#"{"reason":"compiler-artifact","manifest_path":"/w/kernel/Cargo.toml",
                "target":{"kind":["bin"]},"profile":{"test":false},"executable":"/t/SifrDB-kernel"}"#,
        )
        .unwrap();
        assert!(!bin.test, "the plain bin must not be run as a test binary");
    }

    #[test]
    fn skips_other_packages_libraries_and_messages() {
        // Another package.
        assert!(
            artifact(
                r#"{"reason":"compiler-artifact","manifest_path":"/r/spin/Cargo.toml",
                    "target":{"kind":["lib"]},"profile":{"test":false},"executable":"/x"}"#
            )
            .is_none()
        );
        // The kernel, but no executable.
        assert!(
            artifact(
                r#"{"reason":"compiler-artifact","manifest_path":"/w/kernel/Cargo.toml",
                    "target":{"kind":["lib"]},"profile":{"test":false},"executable":null}"#
            )
            .is_none()
        );
        // Not an artifact.
        assert!(artifact(r#"{"reason":"build-finished","success":true}"#).is_none());
    }
}
