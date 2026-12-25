//! Host-side build driver for SifrDB (ADR 0008). Invoked as `cargo xtask <command>`.

mod bench;
mod bench_guest;
mod changes;
mod ci;
mod e2e;
mod e2e_crash;
mod e2e_overwrite;
mod e2e_restart;
mod e2e_tap;
mod frames;
mod fuzz;
mod image;
mod output;
mod qemu;
mod qemu_test;
mod redis;
mod redis_guest;
mod sched;
mod workspace;

use std::{env, path::PathBuf, process::ExitCode, time::Duration};

use qemu::{Net, QemuOptions, Wal};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build       build the kernel and its UEFI disk image
  run         build, then boot the image headless in QEMU (serial on stdio; Ctrl-C or Ctrl-A X quits)
  test        host unit tests: `cargo test` for every workspace member except the kernel
  qemu-test   build every kernel test executable, boot them headless in QEMU (several VMs at once; each run's output
              is printed whole when it ends), report pass/fail per executable
  e2e         build the release image, boot it with a host port forwarded to the guest's TCP echo server (port 7),
              and test it from the host: echoes small and 1 MiB, concurrent connections, a client that closes
              mid-stream, reconnects; logs round-trip times and throughput; restart keeps the data (writes, SIGKILL,
              reboot on the same private NVMe image, every acknowledged write read back); the crash loop (SIGKILL
              while 4 clients write, boots killed during format or recovery, reboot, nothing acknowledged lost;
              3 iterations, seed printed). With `--net tap`: the
              release image on the host tap with a queue pair per core: connections spread over the cores, flows
              that change queue
  bench       build the release image, boot it with the Redis server forwarded to a free host port, fill the keys and
              run redis-benchmark over a fixed matrix (PING_MBULK, SET, GET; 1, 8, 12 clients; pipeline 1 and 16);
              then two GET cases over a larger key space (the tables with --wal on); writes target/bench/latest.json,
              prints a table, compares with bench/baseline.json (throughput -10%, p99 +20% flagged); with --wal on
              target/bench/latest-wal.json and bench/baseline-wal.json; about 1.5 min on KVM; not part of ci
  fuzz        build the cargo-fuzz targets of fuzz/ (release, debug assertions, ASan) and run each for --time seconds,
              several at once (`fuzz [target...]`, default all); new inputs go to target/fuzz-corpus/<target>/ (the
              seeds in fuzz/corpus/ are only read), crashes to fuzz/artifacts/<target>/; exit 1 on a crash, naming the
              artifact. Needs `cargo install cargo-fuzz`
  check       the fast inner-loop gate: fmt check, clippy (as ci), host tests and the debug QEMU tests; prints a
              summary
  ci          the local gate: fmt check, clippy (-D warnings, per package), host tests, a bare-metal build of
              the no_std crates, loom model checks and miri for the lock-free crates, QEMU tests (debug, release, and
              debug with x2APIC hidden), the end-to-end tests (e2e), and a harness self-test that must fail; runs
              every stage (loom, miri and the
              QEMU stages concurrently, their logs in target/xtask-logs/), then prints a summary

options:
  --release           build, run, qemu-test: optimized build
  --features <list>   build, run, qemu-test: kernel cargo features (comma-separated)
  --timeout <secs>    qemu-test, check, ci: kill a QEMU test run after this many seconds (default 120); e2e: wait
                      this long for the echo server to come up; bench: for the Redis server
  --repeat <n>        bench: run the matrix n times and keep each metric's median (default 1)
  --strict            bench: exit nonzero if a case regressed against bench/baseline.json (default: only flagged)
  --save-baseline     bench: also write the run to bench/baseline.json (keeps its `redis` section unless the run
                      has one)
  --redis-baseline    bench: also run the matrix against Redis (Debian 12's redis-server) in a Linux guest of the
                      same VM shape, as the `redis` section; the first run downloads the Debian cloud image (~350 MB)
                      into target/bench/ and installs Redis in it (~2 min)
  --crash-iterations <n>
                      e2e: run only the crash loop, n iterations (1-10000; about 6 s each on KVM), on the release
                      image
  --seed <u64>        e2e: the crash loop's seed (printed by every run; with the same --crash-iterations it replays
                      the same plan and commands)
  --no-x2apic         run, qemu-test: hide x2APIC from the guest CPU (the kernel then uses xAPIC MMIO)
  --full              ci: run loom and miri for every crate (default: only for the crates under crates/ with
                      uncommitted changes, or all when the toolchain, lockfile, workspace manifest or ci code changed)
  --net user|tap      run, bench, e2e: the guest's network (default user): `user` is QEMU's user network (slirp; the host
                      reaches the guest through forwarded ports); `tap` is the host tap device sifr0 (create it once
                      per host boot with `sudo scripts/tap-setup.sh`): the guest is 10.0.3.2, the host 10.0.3.1, no
                      forwards (`run --net tap`, then `redis-cli -h 10.0.3.2`); one VM at a time
  --hostfwd <port>    run: forward 127.0.0.1:<port> on the host to the guest's TCP echo server (10.0.2.15:7), e.g.
                      `cargo xtask run --hostfwd 5555`, then `nc 127.0.0.1 5555` and type a line
  --redis <port>      run: forward 127.0.0.1:<port> on the host to the guest's Redis server (10.0.2.15:6379), e.g.
                      `cargo xtask run --redis 6380`, then `redis-cli -p 6380`
  --wal on|off        run, qemu-test, bench: the key-value service's durability (default on; bench: off): `on`
                      acknowledges a write only once its write-ahead log record is on the NVMe disk; `off` keeps no
                      log. bench --wal on boots on a fresh persistent image whose flushes reach the host, and its
                      Redis baseline runs AOF with appendfsync always on a data disk of the same kind
  --memtable <MiB>    run, qemu-test, e2e: the memtable size at which a core freezes its store and flushes it to an
                      SSTable (1-1024; default 16, at most a third of a core's log); e2e's restart check and crash
                      loop default to 1 so that every run flushes
  --cache <MiB>       run, qemu-test, e2e: the block cache of SSTable blocks per core (0-1024, 0: none; default 64);
                      e2e passes it to the restart check, the crash loop and the overwrite run
  --time <secs>       fuzz: seconds per target (default 60)
  --jobs <n>          fuzz: targets at once (default: all, up to the CPUs)
  --list              fuzz: print the targets
  --replay <file>     fuzz: rerun one input against the one target given (`cargo xtask fuzz <target> --replay <file>`)
  --filter <substr>   qemu-test, check: run only the kernel tests whose full name contains <substr> (e.g.
                      `time::tests`), without rebuilding (passed through QEMU fw_cfg). A kernel/tests/*.rs executable
                      runs only if its name (e.g. `page_fault`) contains <substr>. Fails if nothing matches.
  --shards <n>        qemu-test: split the lib's unit tests over <n> VMs at once (1-16, default 1; test k runs in
                      shard k % n, passed through fw_cfg); ci and check split them in 2

environment:
  SIFRDB_ACCEL=kvm|tcg  force the QEMU accelerator (default: KVM if /dev/kvm is usable, else TCG)
  SIFRDB_JOBS=<n>       host CPUs to plan for (default: all); test VMs at once = n / 4 (ci: (n - 4) / 4), at least 1";

const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Most runs of the bench matrix `--repeat` takes (each about a minute).
const MAX_REPEAT: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Debug,
    Release,
}

/// How to build the kernel.
#[derive(Debug, PartialEq, Eq)]
pub struct BuildOptions {
    pub profile: Profile,
    /// Passed to the kernel build as `--features <list>`.
    pub features: Option<String>,
}

/// `e2e`'s crash loop options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct E2eCrash {
    iterations: Option<usize>,
    seed: Option<u64>,
    /// `--memtable` for the restart check and the crash loop (`None`: `e2e_crash::E2E_MEMTABLE_MIB`).
    memtable: Option<u32>,
    /// `--cache` for the restart check, the crash loop and the overwrite run (`None`: the kernel's default).
    cache: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Build(BuildOptions),
    Run(BuildOptions, QemuOptions),
    Test,
    /// The build, the VM options, the filter, the lib executable's shards, the timeout per run.
    QemuTest(BuildOptions, QemuOptions, Option<String>, u32, Duration),
    Check(Option<String>, Duration),
    /// The boot timeout, the network, the crash loop (`iterations`: only the loop, that many times; else the default
    /// inside the full run).
    E2e(Duration, Net, E2eCrash),
    Bench(bench::BenchOptions),
    Ci(Duration, bool),
    Fuzz(fuzz::FuzzOptions),
    Help,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).peekable();
    if args.peek().is_none() {
        // No command is a usage error (failure); an explicit `help` succeeds.
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    }
    match parse_args(args).and_then(execute) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn execute(command: Command) -> Result<ExitCode> {
    match command {
        Command::Build(opts) => {
            let image = image::build(&opts)?;
            println!("UEFI image: {}", image.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::Run(opts, qemu_opts) => {
            let image = image::build(&opts)?;
            qemu::run(&image, qemu_opts)
        }
        Command::Test => Ok(exit_code(ci::host_tests(&workspace::members()?, &output::Log::Terminal)?)),
        Command::QemuTest(opts, qemu_opts, filter, shards, timeout) => {
            let workers = sched::vm_slots(sched::jobs()?, 0);
            Ok(exit_code(qemu_test::run(&opts, qemu_opts, filter.as_deref(), shards, timeout, workers)?.passed()))
        }
        Command::E2e(timeout, Net::Tap, _) => {
            let n = e2e_tap::run(timeout, &output::Log::Terminal)?;
            println!("e2e (tap): ok: {}", e2e_tap::summary(&n));
            Ok(ExitCode::SUCCESS)
        }
        Command::E2e(timeout, Net::User, E2eCrash { iterations: Some(iterations), seed, memtable, cache }) => {
            let memtable = memtable.unwrap_or(e2e_crash::E2E_MEMTABLE_MIB);
            let opts = e2e_crash::CrashOptions { iterations, seed, memtable, cache };
            let n = e2e_crash::run_standalone(timeout, opts, &output::Log::Terminal)?;
            println!("e2e (crash): ok: {}", e2e_crash::summary(&n));
            Ok(ExitCode::SUCCESS)
        }
        Command::E2e(timeout, Net::User, E2eCrash { iterations: None, seed, memtable, cache }) => {
            let memtable = memtable.unwrap_or(e2e_crash::E2E_MEMTABLE_MIB);
            let crash = e2e_crash::CrashOptions { seed, memtable, cache, ..e2e_crash::CrashOptions::default() };
            for (profile, n) in e2e::run(timeout, crash, &output::Log::Terminal)? {
                println!("e2e ({}): ok: {}", e2e::profile_name(profile), e2e::summary(&n));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Bench(opts) => bench::run(opts),
        Command::Fuzz(opts) => fuzz::run(opts),
        Command::Check(filter, timeout) => Ok(exit_code(ci::check_gate(filter.as_deref(), timeout, sched::jobs()?))),
        Command::Ci(timeout, full) => Ok(exit_code(ci::run(timeout, full, sched::jobs()?))),
        Command::Help => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn exit_code(success: bool) -> ExitCode {
    if success { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Parses `<command> [options]` and rejects options the command does not take.
fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Command> {
    let command = args.next().ok_or_else(|| format!("missing command\n\n{USAGE}"))?;
    // `fuzz` takes target names and options of its own.
    if command == "fuzz" {
        return Ok(Command::Fuzz(fuzz::parse_args(args).map_err(|e| format!("{e}\n\n{USAGE}"))?));
    }

    let mut opts = BuildOptions { profile: Profile::Debug, features: None };
    let mut timeout = None;
    let mut qemu_opts = QemuOptions::default();
    let mut filter = None;
    let mut shards = 1;
    let mut full = false;
    let mut repeat = 1;
    let mut strict = false;
    let mut save_baseline = false;
    let mut redis_baseline = false;
    let mut crash = E2eCrash::default();
    let mut given = Vec::new();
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
            "--no-x2apic" => qemu_opts.no_x2apic = true,
            "--full" => full = true,
            "--strict" => strict = true,
            "--save-baseline" => save_baseline = true,
            "--redis-baseline" => redis_baseline = true,
            "--repeat" => {
                let value = args.next().ok_or_else(|| format!("`--repeat` needs a value\n\n{USAGE}"))?;
                repeat = value
                    .parse()
                    .ok()
                    .filter(|&n| (1..=MAX_REPEAT).contains(&n))
                    .ok_or_else(|| format!("`--repeat` needs a number 1-{MAX_REPEAT}, got `{value}`"))?;
            }
            "--hostfwd" => {
                let value = args.next().ok_or_else(|| format!("`--hostfwd` needs a port\n\n{USAGE}"))?;
                let port: u16 = value
                    .parse()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| format!("`--hostfwd` needs a TCP port 1-65535, got `{value}`"))?;
                qemu_opts.hostfwd = Some(port);
            }
            "--redis" => {
                let value = args.next().ok_or_else(|| format!("`--redis` needs a port\n\n{USAGE}"))?;
                let port: u16 = value
                    .parse()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| format!("`--redis` needs a TCP port 1-65535, got `{value}`"))?;
                qemu_opts.redis_fwd = Some(port);
            }
            "--net" => {
                let value = args.next().ok_or_else(|| format!("`--net` needs `user` or `tap`\n\n{USAGE}"))?;
                qemu_opts.net = Net::parse(&value)?;
            }
            "--wal" => {
                let value = args.next().ok_or_else(|| format!("`--wal` needs `on` or `off`\n\n{USAGE}"))?;
                qemu_opts.wal = Wal::parse(&value)?;
            }
            "--memtable" => {
                let value = args.next().ok_or_else(|| format!("`--memtable` needs a size in MiB\n\n{USAGE}"))?;
                let mib = qemu::parse_memtable(&value)?;
                qemu_opts.memtable = Some(mib);
                crash.memtable = Some(mib);
            }
            "--cache" => {
                let value = args.next().ok_or_else(|| format!("`--cache` needs a size in MiB\n\n{USAGE}"))?;
                let mib = qemu::parse_cache(&value)?;
                qemu_opts.cache = Some(mib);
                crash.cache = Some(mib);
            }
            "--crash-iterations" => {
                let value = args.next().ok_or_else(|| format!("`--crash-iterations` needs a value\n\n{USAGE}"))?;
                let max = e2e_crash::MAX_ITERATIONS;
                crash.iterations = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|n| (1..=max).contains(n))
                        .ok_or_else(|| format!("`--crash-iterations` needs a number 1-{max}, got `{value}`"))?,
                );
            }
            "--seed" => {
                let value = args.next().ok_or_else(|| format!("`--seed` needs a value\n\n{USAGE}"))?;
                crash.seed = Some(
                    value.parse().map_err(|_| format!("`--seed` needs an unsigned 64-bit number, got `{value}`"))?,
                );
            }
            "--shards" => {
                let value = args.next().ok_or_else(|| format!("`--shards` needs a value\n\n{USAGE}"))?;
                let max = qemu_test::MAX_SHARDS;
                shards = value
                    .parse()
                    .ok()
                    .filter(|n| (1..=max).contains(n))
                    .ok_or_else(|| format!("`--shards` needs a number 1-{max}, got `{value}`"))?;
            }
            "--filter" => {
                let value = args.next().ok_or_else(|| format!("`--filter` needs a value\n\n{USAGE}"))?;
                qemu_test::check_filter(&value)?;
                filter = Some(value);
            }
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}").into()),
        }
        given.push(arg);
    }

    let (parsed, accepted): (Command, &[&str]) = match command.as_str() {
        "build" => (Command::Build(opts), &["--release", "--features"]),
        "run" => {
            if qemu_opts.net == Net::Tap && (qemu_opts.hostfwd.is_some() || qemu_opts.redis_fwd.is_some()) {
                return Err(format!(
                    "`--hostfwd` and `--redis` forward ports of QEMU's user network; with `--net tap` reach the guest \
                     directly at {}",
                    qemu::TAP_GUEST_IP
                )
                .into());
            }
            (
                Command::Run(opts, qemu_opts),
                &[
                    "--release",
                    "--features",
                    "--no-x2apic",
                    "--hostfwd",
                    "--redis",
                    "--net",
                    "--wal",
                    "--memtable",
                    "--cache",
                ],
            )
        }
        "test" => (Command::Test, &[]),
        "qemu-test" => (
            Command::QemuTest(opts, qemu_opts, filter, shards, timeout.unwrap_or(DEFAULT_TEST_TIMEOUT)),
            &[
                "--release",
                "--features",
                "--timeout",
                "--no-x2apic",
                "--filter",
                "--shards",
                "--wal",
                "--memtable",
                "--cache",
            ],
        ),
        "check" => (Command::Check(filter, timeout.unwrap_or(DEFAULT_TEST_TIMEOUT)), &["--timeout", "--filter"]),
        "ci" => (Command::Ci(timeout.unwrap_or(DEFAULT_TEST_TIMEOUT), full), &["--timeout", "--full"]),
        "e2e" => {
            if qemu_opts.net == Net::Tap && crash != E2eCrash::default() {
                return Err("`--crash-iterations`, `--seed`, `--memtable` and `--cache` are for the crash loop, the \
                            restart check and the overwrite run, which run on the user network"
                    .to_owned()
                    .into());
            }
            (
                Command::E2e(timeout.unwrap_or(DEFAULT_TEST_TIMEOUT), qemu_opts.net, crash),
                &["--timeout", "--net", "--crash-iterations", "--seed", "--memtable", "--cache"],
            )
        }
        "bench" => (
            Command::Bench(bench::BenchOptions {
                boot_timeout: timeout.unwrap_or(DEFAULT_TEST_TIMEOUT),
                repeat,
                strict,
                save_baseline,
                redis_baseline,
                net: qemu_opts.net,
                // Off unless asked for: the bench's default compares with Redis without persistence.
                wal: if given.iter().any(|g| g == "--wal") { qemu_opts.wal } else { Wal::Off },
            }),
            &["--timeout", "--repeat", "--strict", "--save-baseline", "--redis-baseline", "--net", "--wal"],
        ),
        "help" | "-h" | "--help" => (Command::Help, &[]),
        other => return Err(format!("unknown command `{other}`\n\n{USAGE}").into()),
    };
    if let Some(option) = given.iter().find(|o| !accepted.contains(&o.as_str())) {
        return Err(format!("`{option}` does not apply to `{command}`\n\n{USAGE}").into());
    }
    Ok(parsed)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> std::result::Result<Command, String> {
        parse_args(args.split_whitespace().map(str::to_owned)).map_err(|e| e.to_string())
    }

    const DEBUG: BuildOptions = BuildOptions { profile: Profile::Debug, features: None };

    #[test]
    fn parses_commands_with_defaults() {
        assert_eq!(parse("build").unwrap(), Command::Build(DEBUG));
        assert_eq!(parse("run").unwrap(), Command::Run(DEBUG, QemuOptions::default()));
        assert_eq!(parse("test").unwrap(), Command::Test);
        assert_eq!(
            parse("qemu-test").unwrap(),
            Command::QemuTest(DEBUG, QemuOptions::default(), None, 1, DEFAULT_TEST_TIMEOUT)
        );
        assert_eq!(parse("check").unwrap(), Command::Check(None, DEFAULT_TEST_TIMEOUT));
        assert_eq!(parse("ci").unwrap(), Command::Ci(DEFAULT_TEST_TIMEOUT, false));
        assert_eq!(parse("ci --full").unwrap(), Command::Ci(DEFAULT_TEST_TIMEOUT, true));
        assert!(parse("check --full").unwrap_err().contains("`--full` does not apply to `check`"));
        let no_crash = E2eCrash::default();
        assert_eq!(parse("e2e").unwrap(), Command::E2e(DEFAULT_TEST_TIMEOUT, Net::User, no_crash));
        assert_eq!(parse("e2e --timeout 30").unwrap(), Command::E2e(Duration::from_secs(30), Net::User, no_crash));
        assert_eq!(parse("e2e --net tap").unwrap(), Command::E2e(DEFAULT_TEST_TIMEOUT, Net::Tap, no_crash));
        assert!(parse("e2e --release").unwrap_err().contains("`--release` does not apply to `e2e`"));
        assert_eq!(parse("--help").unwrap(), Command::Help);
        let bench = bench::BenchOptions {
            boot_timeout: DEFAULT_TEST_TIMEOUT,
            repeat: 1,
            strict: false,
            save_baseline: false,
            redis_baseline: false,
            net: Net::User,
            wal: Wal::Off,
        };
        assert_eq!(parse("bench").unwrap(), Command::Bench(bench));
        assert_eq!(parse("bench --net tap").unwrap(), Command::Bench(bench::BenchOptions { net: Net::Tap, ..bench }));
        assert_eq!(parse("bench --net user").unwrap(), Command::Bench(bench));
        assert_eq!(
            parse("bench --repeat 3 --strict --save-baseline --timeout 30").unwrap(),
            Command::Bench(bench::BenchOptions {
                boot_timeout: Duration::from_secs(30),
                repeat: 3,
                strict: true,
                save_baseline: true,
                redis_baseline: false,
                net: Net::User,
                wal: Wal::Off,
            })
        );
        assert_eq!(
            parse("bench --redis-baseline").unwrap(),
            Command::Bench(bench::BenchOptions { redis_baseline: true, ..bench })
        );
        assert!(parse("e2e --redis-baseline").unwrap_err().contains("does not apply to `e2e`"));
        assert!(parse("bench --release").unwrap_err().contains("`--release` does not apply to `bench`"));
        assert!(parse("bench --repeat").unwrap_err().contains("`--repeat` needs a value"));
        assert!(parse("bench --repeat 0").unwrap_err().contains("1-20"));
        assert!(parse("bench --repeat 21").unwrap_err().contains("1-20"));
        assert!(parse("bench --repeat x").unwrap_err().contains("1-20"));
        assert!(parse("e2e --strict").unwrap_err().contains("`--strict` does not apply to `e2e`"));
        assert!(parse("ci --save-baseline").unwrap_err().contains("does not apply to `ci`"));
        assert!(parse("run --repeat 2").unwrap_err().contains("`--repeat` does not apply to `run`"));
        let Command::Fuzz(f) = parse("fuzz wal_log --time 5").unwrap() else { panic!("not fuzz") };
        assert_eq!((f.targets, f.time), (vec!["wal_log".to_owned()], 5));
        assert!(parse("fuzz --release").unwrap_err().contains("does not apply to `fuzz`"));
        assert!(parse("ci --time 5").unwrap_err().contains("unknown argument"));
    }

    #[test]
    fn parses_options() {
        let opts = BuildOptions { profile: Profile::Release, features: Some("a,b".to_owned()) };
        assert_eq!(
            parse("qemu-test --release --features a,b --timeout 30").unwrap(),
            Command::QemuTest(opts, QemuOptions::default(), None, 1, Duration::from_secs(30))
        );
        let no_x2apic = QemuOptions { no_x2apic: true, ..QemuOptions::default() };
        assert_eq!(parse("run --no-x2apic").unwrap(), Command::Run(DEBUG, no_x2apic));
        let fwd = QemuOptions { hostfwd: Some(5555), ..QemuOptions::default() };
        assert_eq!(parse("run --hostfwd 5555").unwrap(), Command::Run(DEBUG, fwd));
        assert!(parse("run --hostfwd").unwrap_err().contains("`--hostfwd` needs a port"));
        assert!(parse("run --hostfwd 0").unwrap_err().contains("1-65535"));
        assert!(parse("run --hostfwd 70000").unwrap_err().contains("1-65535"));
        assert!(parse("qemu-test --hostfwd 5555").unwrap_err().contains("does not apply to `qemu-test`"));
        let both = QemuOptions { hostfwd: Some(5555), redis_fwd: Some(6380), ..QemuOptions::default() };
        assert_eq!(parse("run --hostfwd 5555 --redis 6380").unwrap(), Command::Run(DEBUG, both));
        assert!(parse("run --redis").unwrap_err().contains("`--redis` needs a port"));
        assert!(parse("run --redis 0").unwrap_err().contains("1-65535"));
        assert!(parse("qemu-test --redis 6380").unwrap_err().contains("does not apply to `qemu-test`"));
        assert_eq!(
            parse("qemu-test --no-x2apic").unwrap(),
            Command::QemuTest(DEBUG, no_x2apic, None, 1, DEFAULT_TEST_TIMEOUT)
        );
        assert_eq!(parse("ci --timeout 9").unwrap(), Command::Ci(Duration::from_secs(9), false));
    }

    #[test]
    fn parses_the_wal_switch() {
        let off = QemuOptions { wal: Wal::Off, ..QemuOptions::default() };
        assert_eq!(parse("run --wal off").unwrap(), Command::Run(DEBUG, off));
        assert_eq!(parse("run --wal on").unwrap(), Command::Run(DEBUG, QemuOptions::default()));
        assert_eq!(parse("qemu-test --wal off").unwrap(), Command::QemuTest(DEBUG, off, None, 1, DEFAULT_TEST_TIMEOUT));
        assert!(parse("run --wal").unwrap_err().contains("`--wal` needs `on` or `off`"));
        assert!(parse("run --wal maybe").unwrap_err().contains("got `maybe`"));
        // bench: off unless `--wal` is given (unlike run and qemu-test).
        let Command::Bench(bench) = parse("bench").unwrap() else { panic!("not bench") };
        assert_eq!(bench.wal, Wal::Off);
        assert_eq!(parse("bench --wal on").unwrap(), Command::Bench(bench::BenchOptions { wal: Wal::On, ..bench }));
        assert_eq!(parse("bench --wal off").unwrap(), Command::Bench(bench));
        assert_eq!(
            parse("bench --wal on --redis-baseline --save-baseline").unwrap(),
            Command::Bench(bench::BenchOptions { wal: Wal::On, redis_baseline: true, save_baseline: true, ..bench })
        );
        assert!(parse("e2e --wal off").unwrap_err().contains("`--wal` does not apply to `e2e`"));
    }

    #[test]
    fn parses_the_memtable_size() {
        let small = QemuOptions { memtable: Some(2), ..QemuOptions::default() };
        assert_eq!(parse("run --memtable 2").unwrap(), Command::Run(DEBUG, small));
        assert_eq!(
            parse("qemu-test --memtable 2").unwrap(),
            Command::QemuTest(DEBUG, small, None, 1, DEFAULT_TEST_TIMEOUT)
        );
        let crash = E2eCrash { memtable: Some(3), ..E2eCrash::default() };
        assert_eq!(parse("e2e --memtable 3").unwrap(), Command::E2e(DEFAULT_TEST_TIMEOUT, Net::User, crash));
        assert!(parse("run --memtable").unwrap_err().contains("`--memtable` needs a size in MiB"));
        assert!(parse("run --memtable 0").unwrap_err().contains("got `0`"));
        assert!(parse("bench --memtable 1").unwrap_err().contains("`--memtable` does not apply to `bench`"));
        assert!(parse("e2e --net tap --memtable 1").unwrap_err().contains("`--memtable`"));
    }

    #[test]
    fn parses_the_cache_budget() {
        let off = QemuOptions { cache: Some(0), ..QemuOptions::default() };
        assert_eq!(parse("run --cache 0").unwrap(), Command::Run(DEBUG, off));
        let big = QemuOptions { cache: Some(256), ..QemuOptions::default() };
        assert_eq!(
            parse("qemu-test --cache 256").unwrap(),
            Command::QemuTest(DEBUG, big, None, 1, DEFAULT_TEST_TIMEOUT)
        );
        let crash = E2eCrash { cache: Some(8), ..E2eCrash::default() };
        assert_eq!(parse("e2e --cache 8").unwrap(), Command::E2e(DEFAULT_TEST_TIMEOUT, Net::User, crash));
        assert!(parse("run --cache").unwrap_err().contains("`--cache` needs a size in MiB"));
        assert!(parse("run --cache 1025").unwrap_err().contains("got `1025`"));
        assert!(parse("bench --cache 1").unwrap_err().contains("`--cache` does not apply to `bench`"));
        assert!(parse("e2e --net tap --cache 1").unwrap_err().contains("`--cache`"));
    }

    #[test]
    fn parses_the_crash_loop_options() {
        let e2e = |iterations, seed| {
            Command::E2e(DEFAULT_TEST_TIMEOUT, Net::User, E2eCrash { iterations, seed, memtable: None, cache: None })
        };
        assert_eq!(parse("e2e --crash-iterations 40").unwrap(), e2e(Some(40), None));
        assert_eq!(parse("e2e --seed 18446744073709551615").unwrap(), e2e(None, Some(u64::MAX)));
        assert_eq!(parse("e2e --crash-iterations 1 --seed 7").unwrap(), e2e(Some(1), Some(7)));
        assert!(parse("e2e --crash-iterations").unwrap_err().contains("needs a value"));
        assert!(parse("e2e --crash-iterations 0").unwrap_err().contains("1-10000"));
        assert!(parse("e2e --crash-iterations 10001").unwrap_err().contains("1-10000"));
        assert!(parse("e2e --seed -1").unwrap_err().contains("unsigned 64-bit"));
        assert!(parse("e2e --seed").unwrap_err().contains("needs a value"));
        assert!(parse("e2e --net tap --seed 1").unwrap_err().contains("user network"));
        assert!(parse("ci --seed 1").unwrap_err().contains("`--seed` does not apply to `ci`"));
        assert!(parse("run --crash-iterations 2").unwrap_err().contains("does not apply to `run`"));
    }

    #[test]
    fn parses_the_network() {
        let tap = QemuOptions { net: Net::Tap, ..QemuOptions::default() };
        assert_eq!(parse("run --net tap").unwrap(), Command::Run(DEBUG, tap));
        assert_eq!(parse("run --net user").unwrap(), Command::Run(DEBUG, QemuOptions::default()));
        let fwd = QemuOptions { redis_fwd: Some(6380), ..QemuOptions::default() };
        assert_eq!(parse("run --net user --redis 6380").unwrap(), Command::Run(DEBUG, fwd));
        assert!(parse("run --net").unwrap_err().contains("`--net` needs `user` or `tap`"));
        assert!(parse("run --net bridge").unwrap_err().contains("got `bridge`"));
        assert!(parse("run --net tap --redis 6380").unwrap_err().contains("reach the guest directly at 10.0.3.2"));
        assert!(parse("run --hostfwd 5555 --net tap").unwrap_err().contains("with `--net tap`"));
        // The kernel tests run on the user network (their addresses are slirp's); `ci` runs the tap stage itself.
        for command in ["qemu-test", "check", "ci", "build"] {
            let e = parse(&format!("{command} --net tap")).unwrap_err();
            assert!(e.contains(&format!("`--net` does not apply to `{command}`")), "{e}");
        }
    }

    #[test]
    fn rejects_options_a_command_does_not_take() {
        assert!(parse("build --timeout 5").unwrap_err().contains("`--timeout` does not apply to `build`"));
        assert!(parse("ci --release").unwrap_err().contains("`--release` does not apply to `ci`"));
        assert!(parse("ci --features x").unwrap_err().contains("`--features` does not apply to `ci`"));
        assert!(parse("test --release").is_err());
        assert!(parse("ci --no-x2apic").unwrap_err().contains("`--no-x2apic` does not apply to `ci`"));
        assert!(parse("build --no-x2apic").is_err());
        assert!(parse("ci --filter x").unwrap_err().contains("`--filter` does not apply to `ci`"));
        assert!(parse("run --filter x").unwrap_err().contains("`--filter` does not apply to `run`"));
        assert!(parse("check --release").unwrap_err().contains("`--release` does not apply to `check`"));
        assert!(parse("check --no-x2apic").is_err());
        assert!(parse("check --features x").is_err());
    }

    #[test]
    fn parses_filters() {
        assert_eq!(
            parse("qemu-test --filter time::tests --release").unwrap(),
            Command::QemuTest(
                BuildOptions { profile: Profile::Release, ..DEBUG },
                QemuOptions::default(),
                Some("time::tests".to_owned()),
                1,
                DEFAULT_TEST_TIMEOUT
            )
        );
        assert_eq!(
            parse("qemu-test --shards 2 --filter lsm").unwrap(),
            Command::QemuTest(DEBUG, QemuOptions::default(), Some("lsm".to_owned()), 2, DEFAULT_TEST_TIMEOUT)
        );
        assert_eq!(
            parse("qemu-test --shards 16").unwrap(),
            Command::QemuTest(DEBUG, QemuOptions::default(), None, 16, DEFAULT_TEST_TIMEOUT)
        );
        for bad in ["0", "17", "x", "-1"] {
            let e = parse(&format!("qemu-test --shards {bad}")).unwrap_err();
            assert!(e.contains("`--shards` needs a number 1-16"), "{e}");
        }
        assert!(parse("qemu-test --shards").unwrap_err().contains("`--shards` needs a value"));
        assert!(parse("check --shards 2").unwrap_err().contains("`--shards` does not apply to `check`"));
        assert_eq!(
            parse("check --timeout 9 --filter mesh").unwrap(),
            Command::Check(Some("mesh".to_owned()), Duration::from_secs(9))
        );
        assert!(parse("qemu-test --filter").unwrap_err().contains("`--filter` needs a value"));
        let too_long = format!("qemu-test --filter {}", "x".repeat(qemu_test::MAX_FILTER_LEN + 1));
        assert!(parse(&too_long).unwrap_err().contains("at most"));
        // An empty value can't come from `split_whitespace`; check it directly.
        let empty = parse_args(["check", "--filter", ""].map(str::to_owned).into_iter()).unwrap_err().to_string();
        assert!(empty.contains("non-empty"));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse("").unwrap_err().contains("missing command"));
        assert!(parse("frobnicate").unwrap_err().contains("unknown command"));
        assert!(parse("build --verbose").unwrap_err().contains("unknown argument"));
        assert!(parse("qemu-test --timeout 0").unwrap_err().contains("positive"));
        assert!(parse("qemu-test --timeout").unwrap_err().contains("needs a value"));
        assert!(parse("build --features").unwrap_err().contains("needs a value"));
    }
}
