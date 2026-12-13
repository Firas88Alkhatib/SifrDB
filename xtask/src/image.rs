//! Builds the kernel for bare metal and wraps each kernel executable in a bootable UEFI disk image.
//!
//! Kernel executables are found from Cargo's JSON messages (`compiler-artifact` with an `executable`), not by guessing
//! paths: test executables land in `deps/<name>-<hash>`.

use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
};

use bootloader::UefiBoot;
use serde_json::Value;

use crate::{BuildOptions, Profile, Result, output::Log, workspace::cargo, workspace_root};

const KERNEL_PACKAGE: &str = "SifrDB-kernel";

/// Builds the kernel binary and its UEFI image; returns the image path.
pub fn build(opts: &BuildOptions) -> Result<PathBuf> {
    build_logged(opts, &Log::Terminal)
}

/// `build` with Cargo's diagnostics in `log`. Fails if a kernel function's stack frame is over the budget
/// (`frames::check`): the image would boot and then overflow a kernel stack.
pub fn build_logged(opts: &BuildOptions, log: &Log) -> Result<PathBuf> {
    let artifacts = cargo_kernel(&["build"], opts, log)?;
    let mut bins = artifacts.into_iter().filter(|a| !a.test && a.kinds.iter().any(|k| k == "bin"));
    let kernel = bins.next().ok_or("cargo reported no kernel executable")?;
    if bins.next().is_some() {
        return Err("cargo reported more than one kernel executable".into());
    }
    crate::frames::check(&kernel.executable)?;
    create_image(&kernel.executable)
}

/// A kernel test executable and its UEFI image.
pub struct TestExecutable {
    pub executable: PathBuf,
    /// Cargo's target name: `sifrdb_kernel` for the lib's unit tests, the file stem for `tests/*.rs` (e.g. `page_fault`).
    pub name: String,
    pub image: PathBuf,
    /// The lib's unit-test executable (`kind: ["lib"]`), not a `tests/*.rs` binary.
    pub lib_unit_tests: bool,
}

/// Builds every kernel test executable and an image for each. Cargo's diagnostics go to `log`.
pub fn build_tests(opts: &BuildOptions, log: &Log) -> Result<Vec<TestExecutable>> {
    let artifacts = cargo_kernel(&["test", "--no-run"], opts, log)?;
    let tests: Vec<_> = artifacts.into_iter().filter(|a| a.test).collect();
    if tests.is_empty() {
        return Err("cargo reported no kernel test executables".into());
    }
    tests
        .into_iter()
        .map(|a| {
            let image = create_image(&a.executable)?;
            let lib_unit_tests = a.kinds.iter().any(|k| k == "lib");
            Ok(TestExecutable { executable: a.executable, name: a.name, image, lib_unit_tests })
        })
        .collect()
}

/// Writes `<executable>.img` next to the executable, so every executable has its own image. Written to a per-process
/// temporary file, then renamed over the image: a QEMU of a concurrent xtask run that has the old image open keeps
/// reading the old file instead of a half-written one.
///
/// Skipped when `<executable>.img.stamp` records exactly the identity (see `FileId`) of the executable and of the xtask
/// binary (which carries the `bootloader` crate that makes the image) as they are now. The stamp is written (temp file,
/// then rename) only after the image, and only if the executable's identity was the same before and after imaging, so
/// an executable rewritten while it was being imaged is never stamped as matching.
fn create_image(executable: &Path) -> Result<PathBuf> {
    let mut name = OsString::from(executable.as_os_str());
    name.push(".img");
    let image = PathBuf::from(&name);
    let mut stamp_name = name.clone();
    stamp_name.push(".stamp");
    let stamp = PathBuf::from(stamp_name);

    let xtask = std::env::current_exe().ok().and_then(|exe| FileId::of(&exe));
    let before = FileId::of(executable);
    let expected = stamp_text(before, xtask);
    let stored = fs::read_to_string(&stamp).ok();
    if reusable(image.exists(), stored.as_deref(), expected.as_deref()) {
        return Ok(image);
    }
    // From here the old stamp no longer describes the image.
    let _ = fs::remove_file(&stamp);

    let pid = std::process::id();
    name.push(format!(".{pid}.tmp"));
    let tmp = PathBuf::from(name);
    let created = UefiBoot::new(executable)
        .create_disk_image(&tmp)
        .map_err(|e| format!("creating UEFI image for {}: {e}", executable.display()))
        .and_then(|()| {
            fs::rename(&tmp, &image).map_err(|e| format!("renaming {} to {}: {e}", tmp.display(), image.display()))
        });
    if created.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    created?;

    // Stamp only if the executable did not change while it was read; otherwise the next run images it again.
    if let Some(text) = expected.filter(|_| FileId::of(executable) == before) {
        let mut tmp_stamp = stamp.clone().into_os_string();
        tmp_stamp.push(format!(".{pid}.tmp"));
        let tmp_stamp = PathBuf::from(tmp_stamp);
        // A failed stamp write only costs a re-image next time.
        if fs::write(&tmp_stamp, text).and_then(|()| fs::rename(&tmp_stamp, &stamp)).is_err() {
            let _ = fs::remove_file(&tmp_stamp);
        }
    }
    Ok(image)
}

/// A file's identity: length, modification time (ns) and inode/device. Cargo writes a rebuilt executable as a new file
/// (new inode, new mtime), and any content change made in place changes the mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    len: u64,
    mtime_ns: i128,
    ino: u64,
    dev: u64,
}

impl FileId {
    fn of(path: &Path) -> Option<FileId> {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(path).ok()?;
        let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
        Some(FileId { len: m.len(), mtime_ns, ino: m.ino(), dev: m.dev() })
    }
}

/// The stamp for an image of `executable` made by `xtask`, or `None` if either identity is unknown (then no stamp is
/// trusted or written).
fn stamp_text(executable: Option<FileId>, xtask: Option<FileId>) -> Option<String> {
    let line = |label: &str, id: FileId| {
        format!("{label} len={} mtime_ns={} ino={} dev={}\n", id.len, id.mtime_ns, id.ino, id.dev)
    };
    Some(format!("sifrdb image stamp v1\n{}{}", line("executable", executable?), line("xtask", xtask?)))
}

/// Reuse the image only if it exists and its stamp is exactly the expected one.
fn reusable(image_exists: bool, stored: Option<&str>, expected: Option<&str>) -> bool {
    image_exists && expected.is_some() && stored == expected
}

/// A kernel executable reported by Cargo.
struct Artifact {
    executable: PathBuf,
    /// The target's name (`target.name`).
    name: String,
    /// Built with the test harness (`profile.test`).
    test: bool,
    /// Target kinds (`bin`, `lib`, ...).
    kinds: Vec<String>,
}

/// Runs `cargo <subcommand> -p SifrDB-kernel` with JSON messages on stdout (human diagnostics still go to stderr) and
/// returns the kernel package's executables. Diagnostics and any non-JSON output go to `log`.
fn cargo_kernel(subcommand: &[&str], opts: &BuildOptions, log: &Log) -> Result<Vec<Artifact>> {
    let mut cmd = cargo();
    cmd.args(subcommand)
        .args(["--package", KERNEL_PACKAGE, "--message-format=json-render-diagnostics"])
        .stdout(Stdio::piped())
        .stderr(log.stdio()?);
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
            Err(_) => log.line(&line),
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
    let name = msg["target"]["name"].as_str().unwrap_or_default().to_owned();
    let test = msg["profile"]["test"].as_bool().unwrap_or(false);
    let kinds = msg["target"]["kind"]
        .as_array()
        .map(|kinds| kinds.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    Some(Artifact { executable, name, test, kinds })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "/w/kernel/Cargo.toml";

    #[test]
    fn a_stamp_must_match_exactly() {
        let exe = FileId { len: 4096, mtime_ns: 1_700_000_000_123_456_789, ino: 42, dev: 7 };
        let xtask = FileId { len: 9000, mtime_ns: 1_600_000_000_000_000_000, ino: 43, dev: 7 };
        let expected = stamp_text(Some(exe), Some(xtask)).unwrap();
        assert!(reusable(true, Some(&expected), Some(&expected)));
        assert!(!reusable(false, Some(&expected), Some(&expected)), "no image");
        assert!(!reusable(true, None, Some(&expected)), "no stamp");
        assert!(!reusable(true, None, None), "identity unknown");
        assert!(stamp_text(None, Some(xtask)).is_none() && stamp_text(Some(exe), None).is_none());
        // Any change of either identity is a mismatch, including a 1 ns mtime step and a same-size rewrite.
        for changed in [
            FileId { len: 4097, ..exe },
            FileId { mtime_ns: exe.mtime_ns + 1, ..exe },
            FileId { ino: 99, ..exe },
            FileId { dev: 8, ..exe },
        ] {
            let other = stamp_text(Some(changed), Some(xtask)).unwrap();
            assert!(!reusable(true, Some(&expected), Some(&other)), "{changed:?}");
        }
        let new_xtask = stamp_text(Some(exe), Some(FileId { mtime_ns: 1, ..xtask })).unwrap();
        assert!(!reusable(true, Some(&expected), Some(&new_xtask)));
    }

    #[test]
    fn file_ids_change_when_a_file_is_replaced() {
        let path = std::env::temp_dir().join(format!("xtask-fileid-{}", std::process::id()));
        fs::write(&path, b"kernel v1").unwrap();
        let first = FileId::of(&path).unwrap();
        assert_eq!(FileId::of(&path), Some(first), "stable while unchanged");
        // Like Cargo: a new file renamed over the old one.
        let new = path.with_extension("new");
        fs::write(&new, b"kernel v2").unwrap();
        fs::rename(&new, &path).unwrap();
        assert_ne!(FileId::of(&path), Some(first));
        fs::remove_file(&path).unwrap();
        assert_eq!(FileId::of(&path), None);
    }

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
                "target":{"kind":["test"],"name":"page_fault"},"profile":{"test":true},
                "executable":"/t/out/page_fault-3c4d"}"#,
        )
        .unwrap();
        assert!(integration.test);
        assert_eq!(integration.name, "page_fault");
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
