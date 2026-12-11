//! Running Cargo from xtask, and discovering the workspace members with `cargo metadata`.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

use crate::{Result, output::Log, workspace_root};

/// A `cargo` command run from the workspace root. Uses `CARGO` (set under `cargo xtask`, it points at the toolchain's
/// cargo) and falls back to `cargo` on `PATH`.
///
/// Drops the per-package variables `cargo run` set for xtask itself (`CARGO_PKG_NAME=xtask`, `CARGO_MANIFEST_DIR`, ...):
/// build scripts such as `ring`'s declare `rerun-if-env-changed` on them, so inheriting xtask's values made every
/// `cargo xtask ...` rebuild `ring` and `rustls` (and xtask) after `ci` had built them without them.
pub fn cargo() -> Command {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.current_dir(workspace_root());
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(is_package_var) {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// Whether `name` is one of the variables Cargo sets for the package it runs (not configuration such as `CARGO`,
/// `CARGO_HOME` or `CARGO_TARGET_DIR`).
fn is_package_var(name: &str) -> bool {
    name.starts_with("CARGO_PKG_")
        || name.starts_with("CARGO_MANIFEST_")
        || matches!(name, "CARGO_CRATE_NAME" | "CARGO_BIN_NAME" | "CARGO_PRIMARY_PACKAGE")
}

/// Runs `cmd` with its stdout and stderr going to `log`. `Ok(false)` if it ran and failed; `Err` if it could not be
/// started.
pub fn run_status(cmd: &mut Command, log: &Log) -> Result<bool> {
    cmd.stdout(log.stdio()?).stderr(log.stdio()?);
    let status = cmd.status().map_err(|e| format!("running {:?}: {e}", cmd.get_program()))?;
    Ok(status.success())
}

/// A workspace member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub manifest_path: PathBuf,
}

/// The workspace's members, split into the kernel (bare metal, tested in QEMU) and the host crates.
#[derive(Debug, PartialEq, Eq)]
pub struct Members {
    pub kernel: Package,
    /// Every member except the kernel (`xtask`, `crates/*`), in `cargo metadata` order.
    pub host: Vec<Package>,
}

impl Members {
    /// Every member, kernel first.
    pub fn all(&self) -> impl Iterator<Item = &Package> {
        std::iter::once(&self.kernel).chain(&self.host)
    }
}

/// Asks Cargo for the workspace members.
pub fn members() -> Result<Members> {
    let output = cargo()
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|e| format!("running cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(
            format!("cargo metadata failed ({}):\n{}", output.status, String::from_utf8_lossy(&output.stderr)).into()
        );
    }
    let json = std::str::from_utf8(&output.stdout).map_err(|e| format!("cargo metadata output is not UTF-8: {e}"))?;
    parse_members(json)
}

/// Parses `cargo metadata --format-version 1 --no-deps` output. The kernel is the member whose manifest is
/// `<workspace_root>/kernel/Cargo.toml` (matching on the path is independent of package names and Cargo's id format).
fn parse_members(json: &str) -> Result<Members> {
    let metadata: Value = serde_json::from_str(json).map_err(|e| format!("parsing cargo metadata: {e}"))?;
    let root = metadata["workspace_root"].as_str().ok_or("cargo metadata has no `workspace_root`")?;
    let kernel_manifest = Path::new(root).join("kernel").join("Cargo.toml");
    let member_ids: Vec<&str> = metadata["workspace_members"]
        .as_array()
        .ok_or("cargo metadata has no `workspace_members`")?
        .iter()
        .filter_map(Value::as_str)
        .collect();

    let mut kernel = None;
    let mut host = Vec::new();
    for package in metadata["packages"].as_array().ok_or("cargo metadata has no `packages`")? {
        // `--no-deps` lists only members, but path dependencies outside the workspace would also appear; skip them.
        if !package["id"].as_str().is_some_and(|id| member_ids.contains(&id)) {
            continue;
        }
        let name = package["name"].as_str().ok_or("a cargo metadata package has no `name`")?;
        let manifest = package["manifest_path"].as_str().ok_or("a cargo metadata package has no `manifest_path`")?;
        let package = Package { name: name.to_owned(), manifest_path: PathBuf::from(manifest) };
        if package.manifest_path == kernel_manifest {
            kernel = Some(package);
        } else {
            host.push(package);
        }
    }
    let kernel = kernel.ok_or_else(|| format!("no workspace member has the manifest {}", kernel_manifest.display()))?;
    Ok(Members { kernel, host })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, manifest: &str) -> Package {
        Package { name: name.to_owned(), manifest_path: PathBuf::from(manifest) }
    }

    /// The shape of real `cargo metadata --no-deps` output, trimmed, plus a future `crates/*` member.
    const METADATA: &str = r#"{
        "packages": [
            {"name": "SifrDB-kernel", "id": "path+file:///w/kernel#SifrDB-kernel@0.1.0",
             "manifest_path": "/w/kernel/Cargo.toml"},
            {"name": "xtask", "id": "path+file:///w/xtask#0.1.0", "manifest_path": "/w/xtask/Cargo.toml"},
            {"name": "resp", "id": "path+file:///w/crates/resp#0.1.0", "manifest_path": "/w/crates/resp/Cargo.toml"}
        ],
        "workspace_members": [
            "path+file:///w/crates/resp#0.1.0",
            "path+file:///w/kernel#SifrDB-kernel@0.1.0",
            "path+file:///w/xtask#0.1.0"
        ],
        "workspace_root": "/w",
        "version": 1
    }"#;

    #[test]
    fn package_vars_from_cargo_run_are_not_passed_on() {
        for var in [
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION_MAJOR",
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "CARGO_CRATE_NAME",
        ] {
            assert!(is_package_var(var), "{var}");
        }
        for var in ["CARGO", "CARGO_HOME", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS", "RUSTFLAGS", "PATH"] {
            assert!(!is_package_var(var), "{var}");
        }
    }

    #[test]
    fn splits_kernel_from_host_members() {
        let members = parse_members(METADATA).unwrap();
        assert_eq!(members.kernel, package("SifrDB-kernel", "/w/kernel/Cargo.toml"));
        assert_eq!(
            members.host,
            [package("xtask", "/w/xtask/Cargo.toml"), package("resp", "/w/crates/resp/Cargo.toml")]
        );
    }

    #[test]
    fn all_lists_every_member_kernel_first() {
        let members = parse_members(METADATA).unwrap();
        let names: Vec<_> = members.all().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["SifrDB-kernel", "xtask", "resp"]);
    }

    #[test]
    fn kernel_is_found_by_manifest_not_by_name() {
        let json = METADATA.replace(r#""name": "SifrDB-kernel""#, r#""name": "renamed""#);
        assert_eq!(parse_members(&json).unwrap().kernel.name, "renamed");
    }

    #[test]
    fn skips_packages_that_are_not_members() {
        // Drop `resp` from `workspace_members`, keeping it in `packages` (like an out-of-workspace path dependency).
        let json = METADATA.replace("\n            \"path+file:///w/crates/resp#0.1.0\",", "");
        assert_ne!(json, METADATA, "the fixture edit did not apply");
        let names: Vec<_> = parse_members(&json).unwrap().host.into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["xtask"]);
    }

    #[test]
    fn missing_kernel_is_an_error() {
        let json = METADATA.replace("/w/kernel/Cargo.toml", "/w/other/Cargo.toml");
        assert!(parse_members(&json).unwrap_err().to_string().contains("/w/kernel/Cargo.toml"));
    }

    #[test]
    fn malformed_metadata_is_an_error() {
        assert!(parse_members("not json").is_err());
        assert!(parse_members(r#"{"packages": [], "workspace_members": []}"#).is_err());
    }
}
