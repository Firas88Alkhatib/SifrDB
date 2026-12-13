//! Which host crates `ci` must model-check (loom) and run under miri, from the uncommitted changes.
//!
//! loom and miri are the slowest `ci` stages (miri alone sets the wall time), and most tasks touch none of the crates
//! they check. `ci` therefore runs them only for the crates whose files changed since `HEAD` (tracked or untracked),
//! and for every crate when a change could affect them all (toolchain, lockfile, workspace manifest, Cargo config, the
//! `ci` code itself) or when the changes cannot be read. `cargo xtask ci --full` always runs everything. The rule errs
//! toward running: any changed file under a crate's directory selects that crate.

use std::path::Path;
use std::process::Command;

/// What loom and miri cover in this `ci` run.
#[derive(Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every listed crate, and why.
    Full(String),
    /// Only these crates' directories (workspace-relative, e.g. `crates/ring`) have changes.
    Dirs(Vec<String>),
}

/// Paths (workspace-relative) whose change makes every crate's checks run.
const GLOBAL: &[&str] =
    &["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/", "xtask/src/ci.rs", "xtask/src/changes.rs"];

/// The scope for `ci`: everything with `full`, else from `git status` in `root`.
pub fn scope(root: &Path, full: bool) -> Scope {
    if full {
        return Scope::Full("--full".to_owned());
    }
    match changed_paths(root) {
        Ok(paths) => scope_of(&paths),
        Err(e) => Scope::Full(format!("could not list the changes ({e})")),
    }
}

/// The scope for these changed paths (workspace-relative, `/`-separated).
pub fn scope_of(paths: &[String]) -> Scope {
    if let Some(p) =
        paths.iter().find(|p| GLOBAL.iter().any(|g| if g.ends_with('/') { p.starts_with(g) } else { p == g }))
    {
        return Scope::Full(format!("{p} changed"));
    }
    let mut dirs: Vec<String> = paths
        .iter()
        .filter_map(|p| {
            let rest = p.strip_prefix("crates/")?;
            let (dir, _) = rest.split_once('/')?;
            Some(format!("crates/{dir}"))
        })
        .collect();
    dirs.sort();
    dirs.dedup();
    Scope::Dirs(dirs)
}

impl Scope {
    /// The crates of `candidates` (package name, workspace-relative directory) this scope selects.
    pub fn select<'a>(&self, candidates: &[(&'a str, String)]) -> Vec<&'a str> {
        match self {
            Scope::Full(_) => candidates.iter().map(|(name, _)| *name).collect(),
            Scope::Dirs(dirs) => {
                candidates.iter().filter(|(_, dir)| dirs.contains(dir)).map(|(name, _)| *name).collect()
            }
        }
    }

    /// One line for the log: what was selected and why.
    pub fn describe(&self) -> String {
        match self {
            Scope::Full(why) => format!("every crate ({why})"),
            Scope::Dirs(dirs) if dirs.is_empty() => "no crate under crates/ changed".to_owned(),
            Scope::Dirs(dirs) => format!("changed: {}", dirs.join(", ")),
        }
    }
}

/// Uncommitted changes (staged, unstaged and untracked, renames' both sides) relative to `HEAD`.
fn changed_paths(root: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !output.status.success() {
        return Err(format!("git status exited with {}", output.status));
    }
    Ok(parse_porcelain(&output.stdout))
}

/// Parses `git status --porcelain=v1 -z`: `XY <path>\0`, and for a rename or copy `XY <new>\0<old>\0`.
fn parse_porcelain(out: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (status, path) = (&entry[..2], &entry[3..]);
        paths.push(String::from_utf8_lossy(path).into_owned());
        if (status.contains(&b'R') || status.contains(&b'C'))
            && let Some(old) = fields.next()
        {
            paths.push(String::from_utf8_lossy(old).into_owned());
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    fn candidates() -> Vec<(&'static str, String)> {
        vec![("spsc-ring", "crates/ring".to_owned()), ("dma-pool", "crates/pool".to_owned())]
    }

    #[test]
    fn a_kernel_only_change_selects_no_crate() {
        let scope = scope_of(&paths(&["kernel/src/net/mod.rs", "docs/roadmap.md", "xtask/src/e2e.rs"]));
        assert_eq!(scope, Scope::Dirs(vec![]));
        assert!(scope.select(&candidates()).is_empty());
        assert_eq!(scope.describe(), "no crate under crates/ changed");
    }

    #[test]
    fn any_file_under_a_crate_selects_it_and_only_it() {
        let scope =
            scope_of(&paths(&["crates/ring/tests/stress.rs", "crates/ring/Cargo.toml", "crates/resp/src/lib.rs"]));
        assert_eq!(scope, Scope::Dirs(vec!["crates/resp".to_owned(), "crates/ring".to_owned()]));
        assert_eq!(scope.select(&candidates()), vec!["spsc-ring"]);
    }

    #[test]
    fn a_crate_dir_prefix_does_not_select_a_sibling() {
        // `crates/ringbuf/...` must not select `crates/ring`.
        let scope = scope_of(&paths(&["crates/ringbuf/src/lib.rs"]));
        assert!(scope.select(&candidates()).is_empty());
    }

    #[test]
    fn global_files_select_everything() {
        for p in ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml", "xtask/src/ci.rs"] {
            let scope = scope_of(&paths(&["kernel/src/lib.rs", p]));
            assert!(matches!(&scope, Scope::Full(why) if why.contains(p)), "{p}: {scope:?}");
            assert_eq!(scope.select(&candidates()), vec!["spsc-ring", "dma-pool"]);
        }
        // A crate's own manifest is not the workspace manifest.
        assert!(matches!(scope_of(&paths(&["crates/pool/Cargo.toml"])), Scope::Dirs(_)));
    }

    #[test]
    fn full_flag_selects_everything() {
        let scope = scope(Path::new("/nonexistent"), true);
        assert_eq!(scope, Scope::Full("--full".to_owned()));
    }

    #[test]
    fn unreadable_changes_select_everything() {
        let scope = scope(Path::new("/nonexistent-dir-for-xtask-test"), false);
        assert!(matches!(scope, Scope::Full(why) if why.contains("could not list")));
    }

    #[test]
    fn porcelain_parses_untracked_modified_and_both_sides_of_a_rename() {
        let out =
            b" M kernel/src/lib.rs\0?? crates/resp/src/lib.rs\0R  crates/pool/src/new.rs\0crates/ring/src/old.rs\0";
        assert_eq!(
            parse_porcelain(out),
            paths(&["kernel/src/lib.rs", "crates/resp/src/lib.rs", "crates/pool/src/new.rs", "crates/ring/src/old.rs"])
        );
        assert!(parse_porcelain(b"").is_empty());
    }
}
