//! `cargo xtask fuzz` (ADR 0006 layer 4, roadmap 7.2b): builds the cargo-fuzz targets of `fuzz/` once, then runs
//! each for a while, several at once, and reports crashes with their artifacts. Also `ci`'s `fuzz` stage (a short run
//! of every target).
//!
//! Layout: targets are `fuzz/fuzz_targets/<name>.rs`; the committed seeds are `fuzz/corpus/<name>/` (read, never
//! written: libFuzzer adds new inputs to its first corpus directory only), the corpus a run grows is
//! `target/fuzz-corpus/<name>/`, crashes go to `fuzz/artifacts/<name>/`, each run's output to
//! `target/fuzz-logs/<name>.log`. The build goes to `target/fuzz/` (release with debug assertions and ASan, the
//! cargo-fuzz defaults).

use std::{
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    time::Instant,
};

use crate::{
    Result,
    output::Log,
    sched, target_dir,
    workspace::{cargo, run_status},
    workspace_root,
};

/// Seconds per target of `cargo xtask fuzz` unless `--time` says otherwise.
pub const DEFAULT_TIME: u64 = 60;

/// Seconds per target of `ci`'s `fuzz` stage.
pub const CI_TIME: u64 = 10;

/// Targets `ci` runs at once (the CPUs `ci` leaves to them, next to the test VMs).
pub const CI_WORKERS: usize = 6;

/// Longest one input may take before libFuzzer reports it as a hang (seconds; its default is 1200).
const INPUT_TIMEOUT: u64 = 10;

/// The host triple cargo-fuzz builds for.
const HOST: &str = "x86_64-unknown-linux-gnu";

/// The hint when cargo-fuzz is not installed.
pub const INSTALL_HINT: &str = "cargo-fuzz is not installed: run `cargo install cargo-fuzz`";

/// `cargo xtask fuzz`'s options.
#[derive(Debug, PartialEq, Eq)]
pub struct FuzzOptions {
    /// Targets to run (empty: all).
    pub targets: Vec<String>,
    /// Seconds per target.
    pub time: u64,
    /// Targets at once (`None`: every target at once, up to the CPU budget).
    pub jobs: Option<usize>,
    pub list: bool,
    /// Rerun this one input (an artifact) against the one target given.
    pub replay: Option<PathBuf>,
}

/// Parses `fuzz [target...] [--time <secs>] [--jobs <n>] [--list] [--replay <file>]`.
pub fn parse_args(mut args: impl Iterator<Item = String>) -> Result<FuzzOptions> {
    let mut o = FuzzOptions { targets: Vec::new(), time: DEFAULT_TIME, jobs: None, list: false, replay: None };
    let positive = |flag: &str, value: Option<String>| -> Result<u64> {
        let value = value.ok_or_else(|| format!("`{flag}` needs a value"))?;
        value
            .parse()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("`{flag}` needs a positive number, got `{value}`").into())
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--time" => o.time = positive("--time", args.next())?,
            "--jobs" => o.jobs = Some(positive("--jobs", args.next())? as usize),
            "--list" => o.list = true,
            "--replay" => o.replay = Some(args.next().ok_or("`--replay` needs a file")?.into()),
            flag if flag.starts_with('-') => return Err(format!("`{flag}` does not apply to `fuzz`").into()),
            _ => o.targets.push(arg),
        }
    }
    if o.replay.is_some() && o.targets.len() != 1 {
        return Err("`--replay <file>` needs exactly one target: `cargo xtask fuzz <target> --replay <file>`".into());
    }
    Ok(o)
}

fn fuzz_dir() -> PathBuf {
    workspace_root().join("fuzz")
}

/// The targets: the stems of `fuzz/fuzz_targets/*.rs`, sorted.
pub fn targets() -> Result<Vec<String>> {
    targets_in(&fuzz_dir().join("fuzz_targets"))
}

fn targets_in(dir: &Path) -> Result<Vec<String>> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    let mut names: Vec<String> =
        entries.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".rs").map(str::to_owned)).collect();
    names.sort();
    Ok(names)
}

/// `Err(reason)` unless `cargo fuzz` runs.
pub fn available() -> std::result::Result<(), String> {
    let ok = cargo()
        .args(["fuzz", "--version"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err(INSTALL_HINT.to_owned()) }
}

/// The build's arguments: `cargo fuzz build`, release with debug assertions (ASan is cargo-fuzz's default), into
/// `<target>/fuzz`; one target, or all.
fn build_args(target_dir: &Path, only: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> =
        ["fuzz", "build", "--release", "--debug-assertions", "--target-dir"].map(str::to_owned).to_vec();
    args.push(target_dir.join("fuzz").display().to_string());
    args.extend(only.map(str::to_owned));
    args
}

fn build(only: Option<&str>, log: &Log) -> std::result::Result<(), String> {
    let args = build_args(&target_dir(), only);
    log.line(&format!("xtask: cargo {}", args.join(" ")));
    match run_status(cargo().args(&args), log) {
        Ok(true) => Ok(()),
        Ok(false) => Err("`cargo fuzz build` failed".to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// The fuzz crate's own gate (it is its own workspace, so the root `fmt`, `clippy` and `test` stages miss it): fmt
/// check, clippy `-D warnings` and its tests (the seeds are current), into `<target>/fuzz-host`.
fn lint(log: &Log) -> std::result::Result<(), String> {
    let manifest = fuzz_dir().join("Cargo.toml").display().to_string();
    let target = target_dir().join("fuzz-host").display().to_string();
    let steps: [&[&str]; 3] = [
        &["fmt", "--manifest-path", &manifest, "--check"],
        &["clippy", "--manifest-path", &manifest, "--target-dir", &target, "--all-targets", "--", "-D", "warnings"],
        &["test", "--manifest-path", &manifest, "--target-dir", &target],
    ];
    for args in steps {
        log.line(&format!("xtask: cargo {}", args.join(" ")));
        match run_status(cargo().args(args), log) {
            Ok(true) => {}
            Ok(false) => return Err(format!("the fuzz crate's `cargo {}` failed", args[0])),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

fn binary(target: &str) -> PathBuf {
    target_dir().join("fuzz").join(HOST).join("release").join(target)
}

/// libFuzzer's arguments for a timed run: the growing corpus first (new inputs go there), the seeds second.
fn run_args(target: &str, secs: u64, corpus: &Path, seeds: &Path, artifacts: &Path) -> Vec<String> {
    vec![
        corpus.display().to_string(),
        seeds.display().to_string(),
        format!("-max_total_time={secs}"),
        format!("-timeout={INPUT_TIMEOUT}"),
        format!("-artifact_prefix={}/", artifacts.join(target).display()),
        "-print_final_stats=1".to_owned(),
    ]
}

/// One target's run.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub target: String,
    pub passed: bool,
    pub runs: u64,
    pub secs: f64,
    /// The last coverage count printed (`cov:`).
    pub cov: u64,
    /// The crash input libFuzzer wrote.
    pub artifact: Option<PathBuf>,
    pub log: PathBuf,
}

impl Outcome {
    pub fn line(&self) -> String {
        let rate = if self.secs > 0.0 { self.runs as f64 / self.secs } else { 0.0 };
        let stats = format!("{} runs in {:.0} s ({:.0} exec/s), cov {}", self.runs, self.secs, rate, self.cov);
        match (&self.artifact, self.passed) {
            (_, true) => format!("{}: ok: {stats}", self.target),
            (Some(a), false) => format!(
                "{}: CRASH: {} (log: {}; replay: `cargo xtask fuzz {} --replay {}`)",
                self.target,
                a.display(),
                self.log.display(),
                self.target,
                a.display()
            ),
            (None, false) => {
                format!("{}: FAILED without an artifact: {stats} (log: {})", self.target, self.log.display())
            }
        }
    }
}

/// Reads libFuzzer's output: `Done <n> runs in <s> second(s)`, the last `cov: <n>`, `Test unit written to <path>`.
fn parse_output(text: &str, outcome: &mut Outcome) {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Done ") {
            let mut w = rest.split_whitespace();
            if let (Some(n), Some("runs"), Some("in"), Some(s)) = (w.next(), w.next(), w.next(), w.next()) {
                outcome.runs = n.parse().unwrap_or(0);
                outcome.secs = s.parse().unwrap_or(0.0);
            }
        }
        if let Some(cov) = line.split("cov: ").nth(1).and_then(|c| c.split_whitespace().next()?.parse().ok()) {
            outcome.cov = cov;
        }
        if let Some(path) = line.split("Test unit written to ").nth(1) {
            outcome.artifact = Some(PathBuf::from(path.trim()));
        }
    }
}

/// Runs one built target for `secs` seconds into its own log in `logs`.
fn run_target(target: &str, secs: u64, logs: &Path) -> Outcome {
    let log_path = logs.join(format!("{target}.log"));
    let mut outcome = Outcome { target: target.to_owned(), log: log_path.clone(), ..Outcome::default() };
    let corpus = target_dir().join("fuzz-corpus").join(target);
    let seeds = fuzz_dir().join("corpus").join(target);
    let artifacts = fuzz_dir().join("artifacts");
    let prepared = [&corpus, &seeds, &artifacts.join(target)]
        .iter()
        .try_for_each(|d| std::fs::create_dir_all(d).map_err(|e| format!("creating {}: {e}", d.display())));
    let log = match prepared.and_then(|()| Log::file(&log_path).map_err(|e| e.to_string())) {
        Ok(log) => log,
        Err(e) => {
            eprintln!("xtask: fuzz {target}: {e}");
            return outcome;
        }
    };
    let mut cmd = Command::new(binary(target));
    cmd.args(run_args(target, secs, &corpus, &seeds, &artifacts)).current_dir(workspace_root());
    outcome.passed = run_status(&mut cmd, &log).unwrap_or_else(|e| {
        log.line(&format!("xtask: {e}"));
        false
    });
    if let Some((_, text)) = log.contents() {
        parse_output(&String::from_utf8_lossy(&text), &mut outcome);
    }
    outcome
}

/// Builds, then runs `targets` for `secs` each, `workers` at once; one line per target in `log` as each ends.
pub fn run_all(
    targets: &[String],
    secs: u64,
    workers: usize,
    logs: &Path,
    log: &Log,
) -> std::result::Result<Vec<Outcome>, String> {
    build(None, log)?;
    log.line(&format!(
        "xtask: fuzzing {} targets for {secs} s each, {workers} at once (logs in {})",
        targets.len(),
        logs.display()
    ));
    Ok(sched::parallel_map(targets, workers, |_, t| {
        let o = run_target(t, secs, logs);
        log.line(&format!("xtask: fuzz {}", o.line()));
        o
    }))
}

/// `Ok` when every target passed; else the failed targets.
pub fn verdict(outcomes: &[Outcome]) -> std::result::Result<(), String> {
    let failed: Vec<&str> = outcomes.iter().filter(|o| !o.passed).map(|o| o.target.as_str()).collect();
    if failed.is_empty() { Ok(()) } else { Err(format!("crashed: {}", failed.join(", "))) }
}

/// Checks the named targets exist; all of them when none is named.
fn select(given: &[String], all: Vec<String>) -> Result<Vec<String>> {
    if given.is_empty() {
        return Ok(all);
    }
    match given.iter().find(|t| !all.contains(t)) {
        Some(t) => Err(format!("no fuzz target `{t}` (targets: {})", all.join(", ")).into()),
        None => Ok(given.to_vec()),
    }
}

/// `cargo xtask fuzz`.
pub fn run(o: FuzzOptions) -> Result<ExitCode> {
    let all = targets()?;
    if o.list {
        for t in &all {
            println!("{t}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let targets = select(&o.targets, all)?;
    available()?;
    let logs = target_dir().join("fuzz-logs");
    if let Some(input) = &o.replay {
        let target = &targets[0];
        build(Some(target), &Log::Terminal)?;
        let status = Command::new(binary(target)).arg(input).status().map_err(|e| format!("running {target}: {e}"))?;
        println!(
            "xtask: fuzz {target} --replay {}: {}",
            input.display(),
            if status.success() { "no crash" } else { "CRASH" }
        );
        return Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }
    let workers = o.jobs.unwrap_or_else(|| sched::jobs().unwrap_or(1)).min(targets.len()).max(1);
    let start = Instant::now();
    let outcomes = run_all(&targets, o.time, workers, &logs, &Log::Terminal)?;
    println!("\nfuzz summary ({:.0} s):", start.elapsed().as_secs_f64());
    for outcome in &outcomes {
        println!("  {}", outcome.line());
    }
    Ok(match verdict(&outcomes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: fuzz: {e}");
            ExitCode::FAILURE
        }
    })
}

/// `ci`'s `fuzz` stage: every target for `CI_TIME` seconds, `CI_WORKERS` at once; the brief lists them.
pub fn ci_stage(log: &Log, logs: &Path, brief: &mut String) -> std::result::Result<(), String> {
    lint(log)?;
    let targets = targets().map_err(|e| e.to_string())?;
    let outcomes = run_all(&targets, CI_TIME, CI_WORKERS, logs, log)?;
    let runs: u64 = outcomes.iter().map(|o| o.runs).sum();
    *brief = format!("  {} targets, {CI_TIME} s each, {runs} runs in total\n", outcomes.len());
    for o in outcomes.iter().filter(|o| !o.passed) {
        brief.push_str(&format!("  {}\n", o.line()));
    }
    verdict(&outcomes).map_err(|e| {
        format!("{e} ({})", outcomes.iter().filter(|o| !o.passed).map(Outcome::line).collect::<Vec<_>>().join("; "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> std::result::Result<FuzzOptions, String> {
        parse_args(args.split_whitespace().map(str::to_owned)).map_err(|e| e.to_string())
    }

    #[test]
    fn parses_targets_and_options() {
        let o = parse("").unwrap();
        assert_eq!(o, FuzzOptions { targets: vec![], time: 60, jobs: None, list: false, replay: None });
        let o = parse("resp_parse wal_log --time 300 --jobs 4").unwrap();
        assert_eq!((o.targets, o.time, o.jobs), (vec!["resp_parse".to_owned(), "wal_log".to_owned()], 300, Some(4)));
        assert!(parse("--list").unwrap().list);
        let o = parse("resp_parse --replay fuzz/artifacts/resp_parse/crash-1").unwrap();
        assert_eq!(o.replay, Some(PathBuf::from("fuzz/artifacts/resp_parse/crash-1")));
        assert!(parse("--replay x").unwrap_err().contains("exactly one target"));
        assert!(parse("a b --replay x").unwrap_err().contains("exactly one target"));
        assert!(parse("--time 0").unwrap_err().contains("positive"));
        assert!(parse("--time").unwrap_err().contains("needs a value"));
        assert!(parse("--jobs x").unwrap_err().contains("positive"));
        assert!(parse("--release").unwrap_err().contains("does not apply to `fuzz`"));
    }

    #[test]
    fn every_target_has_a_bin_and_seeds() {
        let all = targets().unwrap();
        assert!(all.len() >= 10 && all.contains(&"resp_parse".to_owned()) && all.contains(&"sstable_diff".to_owned()));
        let manifest = std::fs::read_to_string(fuzz_dir().join("Cargo.toml")).unwrap();
        for t in &all {
            assert!(manifest.contains(&format!("name = \"{t}\"\npath = \"fuzz_targets/{t}.rs\"")), "{t}: no [[bin]]");
            let seeds = std::fs::read_dir(fuzz_dir().join("corpus").join(t)).map(|d| d.count()).unwrap_or(0);
            assert!(seeds > 0, "{t}: no seeds in fuzz/corpus/{t}");
        }
        assert!(select(&["nope".to_owned()], all.clone()).unwrap_err().to_string().contains("no fuzz target `nope`"));
        assert_eq!(select(&[], all.clone()).unwrap(), all);
    }

    #[test]
    fn builds_once_and_runs_with_the_seeds_as_a_second_corpus() {
        let args = build_args(Path::new("/w/target"), None);
        assert_eq!(args.join(" "), "fuzz build --release --debug-assertions --target-dir /w/target/fuzz");
        assert_eq!(build_args(Path::new("/t"), Some("wal_log")).last().map(String::as_str), Some("wal_log"));
        let run = run_args("wal_log", 10, Path::new("/c/wal_log"), Path::new("/s/wal_log"), Path::new("/a"));
        assert_eq!(
            run,
            [
                "/c/wal_log",
                "/s/wal_log",
                "-max_total_time=10",
                "-timeout=10",
                "-artifact_prefix=/a/wal_log/",
                "-print_final_stats=1"
            ]
        );
    }

    #[test]
    fn reads_libfuzzer_output() {
        let text = "#2\tINITED cov: 12 ft: 13 corp: 1/1b exec/s: 0 rss: 30Mb\n\
                    #4096\tpulse  cov: 120 ft: 200 corp: 9/99b lim: 4 exec/s: 2048 rss: 31Mb\n\
                    Done 123456 runs in 11 second(s)\n";
        let mut o = Outcome::default();
        parse_output(text, &mut o);
        assert_eq!((o.runs, o.secs, o.cov, o.artifact.clone()), (123456, 11.0, 120, None));
        parse_output("==1== ERROR: libFuzzer: deadly signal\nTest unit written to fuzz/artifacts/x/crash-ab\n", &mut o);
        assert_eq!(o.artifact, Some(PathBuf::from("fuzz/artifacts/x/crash-ab")));
        o.target = "x".to_owned();
        assert!(o.line().contains("CRASH: fuzz/artifacts/x/crash-ab") && o.line().contains("--replay"));
        assert_eq!(verdict(&[o]), Err("crashed: x".to_owned()));
        assert_eq!(verdict(&[Outcome { passed: true, ..Outcome::default() }]), Ok(()));
    }
}
