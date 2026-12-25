//! `cargo xtask e2e` (roadmap 4.2, ADR 0006): boots the normal kernel image, debug and release at once (`PROFILES`),
//! each in QEMU with user networking and a host port forwarded to the guest's TCP echo server (10.0.2.15:7), waits
//! for its serial marker, then talks to it from the host:
//!
//! 1. a small echo;
//! 2. round trips of 32 bytes on one connection (RTT median and p99 logged);
//! 3. 1 MiB of pseudo-random bytes, written and read at once (so neither side's window deadlocks), byte-exact, then
//!    the client's FIN and the server's FIN back (throughput logged);
//! 4. waves of concurrent connections, more in total than the server has sockets (sockets are reused);
//! 5. a client that closes mid-stream with echo unread (the server must recover its socket), then every server
//!    socket held open at once (fails if that socket leaked);
//! 6. a reconnect right after a close;
//! 7. the Redis server on port 6379 (a second forwarded port) with the real `redis-cli` and a raw client
//!    (`crate::redis`: every command and its errors, pipelining across cores, large values, protocol errors, figures).
//!
//! Alongside, on the release image: the restart check (`crate::e2e_restart`: writes, SIGKILL, reboot on the same
//! disk, every acknowledged write read back), the crash loop (`crate::e2e_crash`: SIGKILL while clients write, a
//! few times over, boots killed too; nothing acknowledged may be lost) and the overwrite run (`crate::e2e_overwrite`:
//! a key set of 40 % of the table areas overwritten until each was flushed three times over, never a full disk, the
//! levels within a space bound). Every boot runs with the write-ahead log on
//! (the kernel's default).
//!
//! A connection the server could not take (all sockets busy: slirp accepts on the host, then the guest resets it) is
//! retried until a deadline; one that got any echo back is never retried. Then the guest's own report (printed once
//! it is idle) gives its time per pass with input, the guest's share of a round trip. QEMU is stopped at the end, on
//! every path (`qemu::Service`'s drop); on Ctrl-C the terminal sends SIGINT to the whole foreground process group,
//! QEMU included; if xtask is killed outright, `timeout` ends QEMU after `boot_timeout + CHECKS_BUDGET`. Measurements
//! are logged, never asserted.

use std::{
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::{
    BuildOptions, Profile, Result, e2e_crash, e2e_overwrite, e2e_restart, image,
    output::Log,
    qemu::{self, QemuOptions, Service, Wait},
    redis::{self, RedisNumbers},
};

/// The serial line the kernel prints once the echo server listens (`kernel/src/net/echo.rs`).
pub const MARKER: &str = "echo: listening on 10.0.2.15:7";

/// The marker of a guest at `ip` (`MARKER` on the user network).
pub fn marker(ip: &str) -> String {
    format!("echo: listening on {ip}:{}", qemu::GUEST_ECHO_PORT)
}
/// Listening sockets of the kernel's echo server (`ECHO_SOCKETS` in `kernel/src/net/echo.rs`; a unit test checks).
pub const ECHO_SOCKETS: usize = 6;
/// Host ports tried: a port picked free can be taken by someone else before QEMU binds it.
const PORT_ATTEMPTS: usize = 3;
/// Socket read/write timeout: a stalled server fails the run instead of hanging it.
const IO_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a connection the server refused (all sockets busy) is retried.
const RETRY_FOR: Duration = Duration::from_secs(30);
/// Small round trips measured.
const ROUND_TRIPS: usize = 2000;
const BULK: usize = 1 << 20;
/// Bytes the mid-stream client sends before it closes (see `abandon_mid_stream`).
const ABANDONED: usize = 128 * 1024;
/// QEMU's lifetime past the boot timeout: the checks take seconds, but each retry loop may wait `RETRY_FOR`.
const CHECKS_BUDGET: Duration = Duration::from_secs(300);
/// The start of the guest's report line (`print_report` in `kernel/src/net/echo.rs`).
pub const REPORT: &str = "echo: report: ";
/// How long the guest's report may take after the checks (it prints after 500 ms without traffic).
const REPORT_WAIT: Duration = Duration::from_secs(10);

/// What the run measured.
#[derive(Debug)]
pub struct Numbers {
    pub rtt_median: Duration,
    pub rtt_p99: Duration,
    pub bulk_elapsed: Duration,
    /// Connections that completed an echo.
    pub connections: usize,
    /// The guest's own counters.
    pub guest: GuestReport,
    /// The Redis stage.
    pub redis: RedisNumbers,
    /// The run's payload seed (logged).
    pub seed: u64,
}

/// The guest's report (`REPORT`): the stack's passes that received something, and their mean and longest time from
/// the pass start to the flush of what they sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestReport {
    pub connections: u64,
    pub bytes: u64,
    pub rx_passes: u64,
    pub pass_mean: Duration,
    pub pass_max: Duration,
}

/// The images every run boots, at once: debug (what `cargo xtask run` boots, so its boot path is tested: 4.2's first
/// version overflowed the boot CPU's stack in debug builds only) and release (whose numbers count).
pub const PROFILES: [Profile; 2] = [Profile::Debug, Profile::Release];

/// The normal (non-test) kernel of `profile`.
pub fn build_options(profile: Profile) -> BuildOptions {
    BuildOptions { profile, features: None }
}

pub fn profile_name(profile: Profile) -> &'static str {
    match profile {
        Profile::Debug => "debug",
        Profile::Release => "release",
    }
}

/// Builds the `PROFILES` images and runs every check against each (module docs); `boot_timeout` bounds the wait for
/// the marker.
/// `crash`: the crash loop's options.
pub fn run(boot_timeout: Duration, crash: e2e_crash::CrashOptions, log: &Log) -> Result<Vec<(Profile, Numbers)>> {
    redis::redis_cli_available()?;
    let mut images = Vec::new();
    for profile in PROFILES {
        images.push((profile, image::build_logged(&build_options(profile), log)?));
    }
    run_images(&images, boot_timeout, crash, log)
}

/// The restart check's outcome, as its thread hands it back.
type RestartResult = std::result::Result<e2e_restart::RestartNumbers, String>;
/// What `run_images`' threads hand back: each image's run, the restart check's, the crash loop's and the overwrite
/// run's failures.
type Outcomes = (Vec<(Profile, Result<Numbers>)>, Option<RestartResult>, Option<String>, Option<String>);

/// `run_image` for every image at once (each its own VM and host port), and alongside them the restart check
/// (`e2e_restart`), the crash loop (`e2e_crash`, with `crash`) and the overwrite run (`e2e_overwrite`) on the release
/// image; the numbers in the order given, or every failure.
pub fn run_images(
    images: &[(Profile, PathBuf)],
    boot_timeout: Duration,
    crash: e2e_crash::CrashOptions,
    log: &Log,
) -> Result<Vec<(Profile, Numbers)>> {
    redis::redis_cli_available()?;
    let release = images.iter().find(|(p, _)| *p == Profile::Release).map(|(_, image)| image);
    let (results, restart, crashed, overwrote): Outcomes = thread::scope(|s| {
        let overwrote = release.map(|image| {
            let log = Tagged::new(log, "overwrite");
            s.spawn(move || match e2e_overwrite::run(image, boot_timeout, crash.cache, &log) {
                Ok(n) => {
                    log.line(&format!("e2e: ok: {}", e2e_overwrite::summary(&n)));
                    None
                }
                Err(e) => Some(e.to_string()),
            })
        });
        let crashed = release.map(|image| {
            let log = Tagged::new(log, "crash");
            s.spawn(move || match e2e_crash::run(image, boot_timeout, crash, &log) {
                Ok(n) => {
                    log.line(&format!("e2e: ok: {}", e2e_crash::summary(&n)));
                    None
                }
                Err(e) => Some(e.to_string()),
            })
        });
        let restart = release.map(|image| {
            let log = Tagged::new(log, "restart");
            s.spawn(move || {
                let n = e2e_restart::run(image, boot_timeout, crash.memtable, crash.cache, &log)
                    .map_err(|e| e.to_string())?;
                log.line(&format!(
                    "e2e: ok: {} keys read back after SIGKILL and reboot; {} records replayed on {} cores, {} tables; \
                     reboot to marker {:.1} s",
                    n.keys,
                    n.replayed,
                    n.cores,
                    n.tables,
                    secs(n.reboot)
                ));
                Ok(n)
            })
        });
        let runs: Vec<_> = images
            .iter()
            .map(|(profile, image)| {
                let log = Tagged::new(log, profile_name(*profile));
                (*profile, s.spawn(move || run_image(image, boot_timeout, &log).map_err(|e| e.to_string())))
            })
            .collect();
        let results = runs
            .into_iter()
            .map(|(profile, run)| {
                let result = run.join().unwrap_or_else(|_| Err("the run panicked".to_owned()));
                (profile, result.map_err(Into::into))
            })
            .collect();
        let restart = restart.map(|r| r.join().unwrap_or_else(|_| Err("the restart check panicked".to_owned())));
        let crashed = crashed.and_then(|c| c.join().unwrap_or_else(|_| Some("the crash loop panicked".to_owned())));
        let overwrote =
            overwrote.and_then(|o| o.join().unwrap_or_else(|_| Some("the overwrite run panicked".to_owned())));
        (results, restart, crashed, overwrote)
    });
    let mut failures: Vec<String> = results
        .iter()
        .filter_map(|(profile, r)| r.as_ref().err().map(|e| format!("{}: {e}", profile_name(*profile))))
        .collect();
    if let Some(Err(e)) = restart {
        failures.push(e);
    }
    failures.extend(crashed);
    failures.extend(overwrote);
    if !failures.is_empty() {
        return Err(failures.join("; ").into());
    }
    Ok(results.into_iter().filter_map(|(profile, r)| r.ok().map(|n| (profile, n))).collect())
}

/// One run's log: its lines say which image they are about (`e2e (debug): ...`); runs share the terminal or file.
pub struct Tagged<'a> {
    log: &'a Log,
    prefix: String,
}

impl<'a> Tagged<'a> {
    pub fn new(log: &'a Log, tag: &str) -> Tagged<'a> {
        Tagged { log, prefix: format!("e2e ({tag}):") }
    }

    /// A log whose `e2e:` lines start with `prefix` instead (e.g. `bench:` for `cargo xtask bench`, which boots
    /// through `boot`).
    pub fn with_prefix(log: &'a Log, prefix: &str) -> Tagged<'a> {
        Tagged { log, prefix: prefix.to_owned() }
    }

    /// Writes `line`, its leading `e2e:` replaced by the tagged prefix.
    pub fn line(&self, line: &str) {
        match line.strip_prefix("e2e:") {
            Some(rest) => self.log.line(&format!("{}{rest}", self.prefix)),
            None => self.log.line(line),
        }
    }

    pub fn block(&self, bytes: &[u8]) {
        self.log.block(bytes);
    }
}

/// One line of a run's numbers (`cargo xtask e2e`'s result, `ci`'s summary).
pub fn summary(n: &Numbers) -> String {
    format!(
        "{} connections echoed; RTT median {} us, p99 {} us; 1 MiB in {:.1} ms; guest pass mean {:.1} us; redis: {} \
         checks, GET median {} us, p99 {} us, pipelined {:.0} k/s",
        n.connections,
        n.rtt_median.as_micros(),
        n.rtt_p99.as_micros(),
        n.bulk_elapsed.as_secs_f64() * 1000.0,
        n.guest.pass_mean.as_secs_f64() * 1e6,
        n.redis.checks,
        n.redis.get_median.as_micros(),
        n.redis.get_p99.as_micros(),
        n.redis.pipelined_per_sec / 1000.0
    )
}

/// Boots `image` and runs the checks; QEMU's output goes to `log` if anything failed.
pub fn run_image(image: &Path, boot_timeout: Duration, log: &Tagged) -> Result<Numbers> {
    let start = Instant::now();
    let (mut service, port, redis_port) =
        boot(image, QemuOptions::default(), boot_timeout, boot_timeout + CHECKS_BUDGET, log)?;
    log.line(&format!(
        "e2e: echo server up after {:.1} s, forwarded from 127.0.0.1:{port} (Redis from 127.0.0.1:{redis_port})",
        secs(start.elapsed())
    ));
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let result = checks(addr, log).and_then(|mut numbers| {
        numbers.redis = redis::checks(redis_port, numbers.seed, log)?;
        numbers.guest = guest_report(&mut service, &numbers)?;
        // The Redis server's own counters and pass time (printed just before the echo report).
        let output = String::from_utf8_lossy(&service.output()).into_owned();
        if let Some(line) = output.lines().rev().find_map(|l| l.find(KV_REPORT).map(|at| &l[at..])) {
            log.line(&format!("e2e: guest {line}"));
        }
        let g = numbers.guest;
        log.line(&format!(
            "e2e: guest time per pass with input: mean {:.1} us, max {:.1} us over {} passes ({} connections, {} bytes \
             counted by the guest); the host's RTT median is {} us",
            g.pass_mean.as_secs_f64() * 1e6,
            g.pass_max.as_secs_f64() * 1e6,
            g.rx_passes,
            g.connections,
            g.bytes,
            numbers.rtt_median.as_micros()
        ));
        Ok(numbers)
    });
    let output = service.stop();
    match result {
        Ok(numbers) => {
            log.line(&format!("e2e: all checks passed in {:.1} s", secs(start.elapsed())));
            Ok(numbers)
        }
        Err(e) => {
            log.line("e2e: QEMU output:");
            log.block(&output);
            Err(e)
        }
    }
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Boots QEMU (`base`: its options apart from the forwards) with two free host ports forwarded (to the echo server and
/// to the Redis server), until the marker appears (both servers listen by then); retries with other ports if QEMU
/// could not bind the ones picked. QEMU's `timeout` ends it after `lifetime` at the latest. Returns the service, the
/// echo port and the Redis port.
pub fn boot(
    image: &Path,
    base: QemuOptions,
    boot_timeout: Duration,
    lifetime: Duration,
    log: &Tagged,
) -> Result<(Service, u16, u16)> {
    match boot_timed(image, base, boot_timeout, lifetime, log, &[]) {
        Ok(b) => Ok((b.service, b.port, b.redis_port)),
        Err(f) => {
            log.block(&f.output);
            Err(f.message.into())
        }
    }
}

/// A boot of `boot_timed`.
pub struct Booted {
    pub service: Service,
    pub port: u16,
    pub redis_port: u16,
    /// Per line of `watch`: the time from its first appearance to the marker's, `None` if it never appeared.
    pub before_marker: Vec<Option<Duration>>,
}

/// A failed `boot_timed`: why, and what the last QEMU printed (empty if none started).
#[derive(Debug)]
pub struct BootFailure {
    pub message: String,
    pub output: Vec<u8>,
}

impl BootFailure {
    fn new(message: impl ToString) -> BootFailure {
        BootFailure { message: message.to_string(), output: Vec::new() }
    }
}

/// `boot`, also noting how long before the marker each line of `watch` appeared (one deadline for all, polled every
/// 5 ms); a failure hands back QEMU's output instead of logging it.
pub fn boot_timed(
    image: &Path,
    base: QemuOptions,
    boot_timeout: Duration,
    lifetime: Duration,
    log: &Tagged,
    watch: &[&str],
) -> std::result::Result<Booted, BootFailure> {
    for attempt in 1..=PORT_ATTEMPTS {
        let port = free_port().map_err(BootFailure::new)?;
        let redis_port = loop {
            let p = free_port().map_err(BootFailure::new)?;
            if p != port {
                break p;
            }
        };
        let opts = QemuOptions { hostfwd: Some(port), redis_fwd: Some(redis_port), ..base };
        let mut service = qemu::spawn_service(image, opts, lifetime).map_err(BootFailure::new)?;
        let (wait, seen) = service.wait_watching(MARKER, watch, boot_timeout);
        match wait {
            Wait::Found => {
                let marker = Instant::now();
                let before_marker = seen.iter().map(|t| t.map(|t| marker.saturating_duration_since(t))).collect();
                return Ok(Booted { service, port, redis_port, before_marker });
            }
            Wait::Exited(code) => {
                let output = service.stop();
                if forward_failed(&output) && attempt < PORT_ATTEMPTS {
                    log.line(&format!("e2e: QEMU could not bind 127.0.0.1:{port} or {redis_port}; trying others"));
                    continue;
                }
                let message = format!("QEMU exited (status {code:?}) before the echo server was up");
                return Err(BootFailure { message, output });
            }
            Wait::TimedOut => {
                let message = format!("no `{MARKER}` within {} s", boot_timeout.as_secs());
                return Err(BootFailure { message, output: service.stop() });
            }
        }
    }
    Err(BootFailure::new("no host port could be forwarded"))
}

/// Boots QEMU on the host tap device (`Net::Tap`: no forwards, the guest is `qemu::TAP_GUEST_IP`) until the marker
/// appears. QEMU's `timeout` ends it after `lifetime` at the latest. A QEMU that cannot attach the tap gets a hint.
///
/// On this host OVMF sometimes stalls before it loads the boot disk when the tap was just used by another VM (seen in
/// about a third of boots right after one, with or without vhost and multiqueue; never on the user network): a boot
/// whose firmware does not reach `FIRMWARE_MARKER` within `FIRMWARE_WAIT` is stopped and retried, up to
/// `TAP_BOOT_ATTEMPTS` times, each logged.
///
/// `lease`: the tap lease the caller already holds (claimed here if `None`); the retries keep it, so no other run can
/// take the tap between them. `base`: the rest of the VM's options (durability switch, NVMe disk); its network is
/// replaced by the tap.
pub fn boot_tap(
    image: &Path,
    base: QemuOptions,
    boot_timeout: Duration,
    lifetime: Duration,
    log: &Tagged,
    mut lease: Option<qemu::TapLease>,
) -> Result<Service> {
    let opts = QemuOptions { net: qemu::Net::Tap, ..base };
    let marker = marker(opts.net.guest_ip());
    for attempt in 1..=TAP_BOOT_ATTEMPTS {
        let mut service = qemu::spawn_service_leased(image, opts, lifetime, lease.take())?;
        match service.wait_for(FIRMWARE_MARKER, FIRMWARE_WAIT.min(boot_timeout)) {
            Wait::Found => {}
            Wait::TimedOut if attempt < TAP_BOOT_ATTEMPTS => {
                lease = service.stop_keeping_tap().1;
                log.line(&format!(
                    "e2e: the firmware did not load the boot disk within {} s (attempt {attempt}); booting again",
                    FIRMWARE_WAIT.as_secs()
                ));
                // Let the host finish tearing down the stopped VM's tap queues.
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            Wait::TimedOut | Wait::Exited(_) => {}
        }
        return match service.wait_for(&marker, boot_timeout) {
            Wait::Found => Ok(service),
            Wait::Exited(code) => {
                let output = service.stop();
                log.block(&output);
                let hint = qemu::tap_failure_hint(&output).map_or(String::new(), |h| format!(": {h}"));
                Err(format!("QEMU exited (status {code:?}) before the echo server was up{hint}").into())
            }
            Wait::TimedOut => {
                log.block(&service.stop());
                Err(format!("no `{marker}` within {} s", boot_timeout.as_secs()).into())
            }
        };
    }
    unreachable!("the last attempt returns")
}

/// OVMF's line when it starts loading the boot disk (`boot_tap`).
pub const FIRMWARE_MARKER: &str = "BdsDxe: loading";
/// How long OVMF may take to get there (about 1 s under KVM; TCG is slower).
pub const FIRMWARE_WAIT: Duration = Duration::from_secs(20);
/// Boots `boot_tap` (and `cargo xtask run --net tap`) tries.
pub const TAP_BOOT_ATTEMPTS: usize = 3;

/// A TCP port on 127.0.0.1 that was free a moment ago (bound, read, released).
pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("binding 127.0.0.1:0: {e}"))?;
    Ok(listener.local_addr().map_err(|e| format!("reading the bound port: {e}"))?.port())
}

/// Whether QEMU's output says it could not set up the port forward (the port was taken meanwhile).
pub fn forward_failed(output: &[u8]) -> bool {
    qemu::contains(output, b"host forwarding rule")
}

type Check<T> = std::result::Result<T, String>;

/// Connections the server refused (retried), for the log. Shared by the runs of `run_images` (so a run's count may
/// include the other's); only logged.
static REFUSALS: AtomicUsize = AtomicUsize::new(0);

/// Runs `f` as the named check, logging its time and the refusals it retried.
fn step<T>(log: &Tagged, name: &str, f: impl FnOnce() -> Check<T>) -> Result<T> {
    let start = Instant::now();
    let refused = REFUSALS.load(Ordering::Relaxed);
    let value = f().map_err(|e| format!("e2e check `{name}` failed: {e}"))?;
    log.line(&format!(
        "e2e: {name}: ok ({:.0} ms, {} refused connections retried)",
        start.elapsed().as_secs_f64() * 1000.0,
        REFUSALS.load(Ordering::Relaxed) - refused
    ));
    Ok(value)
}

fn checks(addr: SocketAddr, log: &Tagged) -> Result<Numbers> {
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let seed = clock.as_nanos() as u64 ^ u64::from(std::process::id()) << 32;
    log.line(&format!("e2e: payload seed {seed:#x}"));
    let mut connections = 0;
    step(log, "small echo", || retried(addr, b"hello, SifrDB\n"))?;
    connections += 1;
    let mut rtts = step(log, "round trips", || round_trips(addr, ROUND_TRIPS))?;
    connections += 1;
    rtts.sort_unstable();
    let (median, p99) = (percentile(&rtts, 50), percentile(&rtts, 99));
    log.line(&format!(
        "e2e: {ROUND_TRIPS} round trips of 32 B: median {} us, p99 {} us, max {} us",
        median.as_micros(),
        p99.as_micros(),
        rtts.last().map_or(0, Duration::as_micros)
    ));
    let payload = pseudo_random(BULK, seed);
    let bulk_start = Instant::now();
    // Written and read at once, with our FIN right behind the last byte (a half-close while the echo is in flight).
    step(log, "1 MiB echo", || echo_on(open_retried(addr)?, &payload, Close::Early))?;
    let bulk_elapsed = bulk_start.elapsed();
    connections += 1;
    log.line(&format!(
        "e2e: 1 MiB echoed in {:.1} ms ({:.1} MiB/s each way)",
        bulk_elapsed.as_secs_f64() * 1000.0,
        1.0 / bulk_elapsed.as_secs_f64()
    ));
    let waves = 4;
    let per_wave = ECHO_SOCKETS - 1;
    connections += step(log, "concurrent waves", || concurrent_waves(addr, waves, per_wave, seed))?;
    step(log, "client closes mid-stream", || abandon_mid_stream(addr, seed))?;
    connections += 1;
    connections += step(log, "every socket at once", || hold_every_socket(addr))?;
    step(log, "reconnect after close", || {
        retried(addr, b"first")?;
        retried(addr, b"second")
    })?;
    connections += 2;
    log.line(&format!("e2e: {connections} connections served"));
    Ok(Numbers {
        rtt_median: median,
        rtt_p99: p99,
        bulk_elapsed,
        connections,
        guest: GuestReport::default(),
        redis: RedisNumbers::default(),
        seed,
    })
}

/// Waits for the guest's report printed after the checks (it reports once idle) and parses it; the guest must have
/// counted at least the connections the checks completed.
fn guest_report(service: &mut Service, numbers: &Numbers) -> Result<GuestReport> {
    let from = service.output().len();
    let deadline = Instant::now() + REPORT_WAIT;
    loop {
        if service.wait_for_from(from, REPORT, REPORT_WAIT) != Wait::Found {
            return Err(format!("no `{REPORT}` line within {} s after the checks", REPORT_WAIT.as_secs()).into());
        }
        let output = service.output();
        let text = String::from_utf8_lossy(&output[from..]);
        // The last complete report line (a line still being written has no newline yet).
        let complete = text.lines().zip(text.split_inclusive('\n')).filter(|(_, raw)| raw.ends_with('\n'));
        if let Some(report) = complete.filter_map(|(line, _)| parse_report(line)).last() {
            if report.connections < numbers.connections as u64 {
                return Err(format!(
                    "the guest counted {} connections, the checks completed {}",
                    report.connections, numbers.connections
                )
                .into());
            }
            return Ok(report);
        }
        if Instant::now() >= deadline {
            return Err(format!("an unreadable `{REPORT}` line: {text}").into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The Redis server's report line (`kernel/src/net/echo.rs`), logged as is.
const KV_REPORT: &str = "kv: report:";

/// Parses `echo: report: <c> connections, <b> bytes, <p> passes with input, guest pass mean <m> ns, max <x> ns`
/// (anything may come before the prefix on the line).
pub fn parse_report(line: &str) -> Option<GuestReport> {
    let rest = &line[line.find(REPORT)? + REPORT.len()..];
    let mut numbers = rest.split(|c: char| !c.is_ascii_digit()).filter(|w| !w.is_empty()).map(str::parse::<u64>);
    let mut next = || numbers.next()?.ok();
    let report = GuestReport {
        connections: next()?,
        bytes: next()?,
        rx_passes: next()?,
        pass_mean: Duration::from_nanos(next()?),
        pass_max: Duration::from_nanos(next()?),
    };
    let shape = "connections, bytes, passes with input, guest pass mean ns, max ns";
    let words: String = rest.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
    (words.split_whitespace().collect::<Vec<_>>().join(" ") == shape).then_some(report)
}

/// The `pct` percentile of sorted `values` (nearest rank).
pub fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let rank = (sorted.len() * pct).div_ceil(100).clamp(1, sorted.len());
    sorted[rank - 1]
}

/// `len` bytes of xorshift64* output from `seed` (any value: it is mixed into a nonzero state).
pub fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut x = (seed ^ 0x9E37_79B9_7F4A_7C15).max(1);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn connect(addr: SocketAddr) -> Check<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| format!("connect: {e}"))?;
    stream.set_nodelay(true).map_err(|e| format!("nodelay: {e}"))?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(|e| format!("read timeout: {e}"))?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(|e| format!("write timeout: {e}"))?;
    Ok(stream)
}

/// The probe byte `open` sends first.
const PROBE: u8 = b'?';

/// A connection a server socket took, proven by echoing one probe byte; `None` if the connection ended before the
/// echo (the server had no free socket: slirp accepts on the host, then the guest resets it).
///
/// Connections are opened one after another (each `open` returns once slirp accepted it): slirp listens with a
/// backlog of 1, so connects at once overflow it and the host kernel retries the SYN a second later.
fn open(addr: SocketAddr) -> Check<Option<TcpStream>> {
    let Ok(mut stream) = connect(addr) else { return Ok(None) };
    Ok(probe(&mut stream)?.then_some(stream))
}

/// Echoes one probe byte: whether it came back (false: the connection ended first).
fn probe(stream: &mut TcpStream) -> Check<bool> {
    if stream.write_all(&[PROBE]).is_err() {
        return Ok(false);
    }
    let mut back = [0u8; 1];
    match stream.read(&mut back) {
        Ok(1) if back[0] == PROBE => Ok(true),
        Ok(1) => Err(format!("the probe came back as {:#04x}", back[0])),
        Ok(_) => Ok(false),
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => Ok(false),
        Err(e) => Err(format!("reading the probe: {e}")),
    }
}

/// `open`, retried while the server refuses, up to `RETRY_FOR`.
fn open_retried(addr: SocketAddr) -> Check<TcpStream> {
    let deadline = Instant::now() + RETRY_FOR;
    let mut refusals = 0;
    loop {
        if let Some(stream) = open(addr)? {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(format!("refused {refusals} times in {} s", RETRY_FOR.as_secs()));
        }
        refusals += 1;
        REFUSALS.fetch_add(1, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(10));
    }
}

/// When `echo_on` sends its FIN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Close {
    /// Right after the last byte is written, while the echo is still in flight (a half-close).
    ///
    /// Under slirp this can cost one retransmission timeout (1 s): slirp (BSD-derived) sets FIN again on every ACK
    /// until its FIN is acknowledged, and smoltcp drops those segments as old (RFC 9293 acceptability; the FIN is not
    /// counted), ACK field included, so its unacknowledged data waits for the timeout. Linux peers send plain ACKs.
    Early,
    /// Once the whole echo is back.
    AfterEcho,
}

/// On an open connection: sends `payload` while reading the echo (a writer thread, so neither side's window fills
/// while the other waits), closes our side (`close`), and reads until the server's FIN. The echo must equal
/// `payload`.
fn echo_on(stream: TcpStream, payload: &[u8], close: Close) -> Check<()> {
    let mut reader = stream;
    let mut writer = reader.try_clone().map_err(|e| format!("clone: {e}"))?;
    let shutdown = reader.try_clone().map_err(|e| format!("clone: {e}"))?;
    if close == Close::AfterEcho && payload.is_empty() {
        shutdown.shutdown(Shutdown::Write).map_err(|e| format!("shutdown: {e}"))?;
    }
    let mut received = Vec::with_capacity(payload.len());
    let (read, write) = thread::scope(|s| {
        let write = s.spawn(move || {
            writer.write_all(payload)?;
            if close == Close::Early { writer.shutdown(Shutdown::Write) } else { Ok(()) }
        });
        let mut buf = vec![0u8; 64 * 1024];
        let read = loop {
            match reader.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    received.extend_from_slice(&buf[..n]);
                    if close == Close::AfterEcho && received.len() == payload.len() {
                        // Everything is back: now our FIN; the server answers with its own (EOF next).
                        if let Err(e) = shutdown.shutdown(Shutdown::Write) {
                            break Err(e);
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        (read, write.join().unwrap_or_else(|_| Err(std::io::Error::other("writer panicked"))))
    });
    read.map_err(|e| format!("read after {} of {} bytes: {e}", received.len(), payload.len()))?;
    write.map_err(|e| format!("write: {e}"))?;
    if received != payload {
        let at = received.iter().zip(payload).position(|(a, b)| a != b).unwrap_or(received.len().min(payload.len()));
        return Err(format!("echo differs at byte {at} ({} bytes back, {} sent)", received.len(), payload.len()));
    }
    Ok(())
}

/// A new connection that echoes `payload` and closes once it is back.
fn retried(addr: SocketAddr, payload: &[u8]) -> Check<()> {
    echo_on(open_retried(addr)?, payload, Close::AfterEcho)
}

/// `n` round trips of 32 bytes on one connection; each one's time.
fn round_trips(addr: SocketAddr, n: usize) -> Check<Vec<Duration>> {
    let mut stream = open_retried(addr)?;
    let mut times = Vec::with_capacity(n);
    let mut msg = [0u8; 32];
    let mut back = [0u8; 32];
    for i in 0..n {
        msg[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let start = Instant::now();
        stream.write_all(&msg).map_err(|e| format!("write {i}: {e}"))?;
        stream.read_exact(&mut back).map_err(|e| format!("read {i}: {e}"))?;
        times.push(start.elapsed());
        if back != msg {
            return Err(format!("round trip {i} echoed different bytes"));
        }
    }
    Ok(times)
}

/// `waves` waves of `per_wave` connections, opened one after another and then all echoing 64 KiB of their own bytes
/// at once; returns how many.
fn concurrent_waves(addr: SocketAddr, waves: usize, per_wave: usize, seed: u64) -> Check<usize> {
    for wave in 0..waves {
        let streams = (0..per_wave).map(|_| open_retried(addr)).collect::<Check<Vec<TcpStream>>>()?;
        let results: Vec<Check<()>> = thread::scope(|s| {
            let handles: Vec<_> = streams
                .into_iter()
                .enumerate()
                .map(|(i, stream)| {
                    let payload = pseudo_random(64 * 1024, seed.wrapping_add((wave * per_wave + i) as u64 * 7919));
                    s.spawn(move || echo_on(stream, &payload, Close::AfterEcho))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("client thread panicked".to_owned()))).collect()
        });
        for (i, r) in results.into_iter().enumerate() {
            r.map_err(|e| format!("wave {wave}, connection {i}: {e}"))?;
        }
    }
    Ok(waves * per_wave)
}

/// A client sends `ABANDONED` bytes without reading, checks the first echoed bytes, then closes with the rest of the
/// echo unread (the host resets the connection, slirp passes the close on). The server must then still echo.
///
/// Bounded on purpose: a client that stops reading until every buffer between it and the guest is full makes
/// libslirp (4.9.1) abort QEMU (`soread: Assertion 'buf_len != 0' failed`). The server's reaping of such a deadlocked
/// connection (`echo::STALL`) is therefore not exercised here.
fn abandon_mid_stream(addr: SocketAddr, seed: u64) -> Check<()> {
    let chunk = pseudo_random(ABANDONED, seed ^ 0xABAD);
    let mut stream = open_retried(addr)?;
    stream.write_all(&chunk).map_err(|e| format!("write: {e}"))?;
    let mut back = vec![0u8; 1024];
    stream.read_exact(&mut back).map_err(|e| format!("reading the echo mid-stream: {e}"))?;
    if back != chunk[..1024] {
        return Err("mid-stream echo differs".to_owned());
    }
    // Close with unread data: the host sends a reset.
    drop(stream);
    retried(addr, b"still serving after an abandoned connection")
}

/// Every server socket at once: `ECHO_SOCKETS` connections opened (each proven by its probe) and held, then each
/// echoes once more while all are open. Fails if a server socket did not come back from earlier connections (the
/// last `open` is refused until the deadline). Returns how many.
fn hold_every_socket(addr: SocketAddr) -> Check<usize> {
    let mut held = Vec::with_capacity(ECHO_SOCKETS);
    for i in 0..ECHO_SOCKETS {
        let stream = open_retried(addr).map_err(|e| format!("only {i} of {ECHO_SOCKETS} sockets free at once: {e}"))?;
        held.push(stream);
    }
    for (i, stream) in held.iter_mut().enumerate() {
        let msg = format!("client {i:02} holds a socket");
        let mut back = vec![0u8; msg.len()];
        stream.write_all(msg.as_bytes()).map_err(|e| format!("client {i}: {e}"))?;
        stream.read_exact(&mut back).map_err(|e| format!("client {i}: {e}"))?;
        if back != msg.as_bytes() {
            return Err(format!("client {i}: wrong echo"));
        }
    }
    Ok(ECHO_SOCKETS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_ports_are_bindable_and_vary() {
        // Free again after release: bind it ourselves. Another test running in parallel may take that very port in
        // between (the race every user of `free_port` retries on), so a few attempts, each with a fresh port.
        let rebound = (0..5).any(|_| {
            let a = free_port().unwrap();
            assert_ne!(a, 0);
            TcpListener::bind((Ipv4Addr::LOCALHOST, a)).is_ok()
        });
        assert!(rebound, "no port from free_port could be bound again in 5 attempts");
        let ports: std::collections::HashSet<u16> = (0..8).map(|_| free_port().unwrap()).collect();
        assert!(ports.len() > 1, "the OS handed out one port every time");
    }

    #[test]
    fn a_failed_forward_is_recognized() {
        let qemu = b"qemu-system-x86_64: -netdev user,id=n0,hostfwd=tcp:127.0.0.1:5555-10.0.2.15:7: \
                     Could not set up host forwarding rule 'tcp:127.0.0.1:5555-10.0.2.15:7'\n";
        assert!(forward_failed(qemu));
        assert!(!forward_failed(b"qemu-system-x86_64: some other error\n"));
    }

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let v: Vec<Duration> = (1..=100).map(Duration::from_micros).collect();
        assert_eq!(percentile(&v, 50), Duration::from_micros(50));
        assert_eq!(percentile(&v, 99), Duration::from_micros(99));
        assert_eq!(percentile(&v, 100), Duration::from_micros(100));
        assert_eq!(percentile(&v[..1], 99), Duration::from_micros(1));
        assert_eq!(percentile(&[], 50), Duration::ZERO);
    }

    #[test]
    fn payloads_are_deterministic_per_seed_and_not_trivial() {
        let a = pseudo_random(1000, 42);
        assert_eq!(a.len(), 1000);
        assert_eq!(a, pseudo_random(1000, 42));
        assert_ne!(a, pseudo_random(1000, 43));
        assert_eq!(pseudo_random(13, 42), a[..13]);
        let distinct: std::collections::HashSet<u8> = a.iter().copied().collect();
        assert!(distinct.len() > 200, "not random-looking");
    }

    #[test]
    fn the_guest_report_parses_exactly_its_own_shape() {
        let line = "[INFO] x echo: report: 32 connections, 2117633 bytes, 5021 passes with input, guest pass mean 4210 \
                    ns, max 91234 ns";
        assert_eq!(
            parse_report(line),
            Some(GuestReport {
                connections: 32,
                bytes: 2_117_633,
                rx_passes: 5021,
                pass_mean: Duration::from_nanos(4210),
                pass_max: Duration::from_nanos(91_234)
            })
        );
        for bad in [
            "echo: report: 32 connections, 2 bytes, 5 passes with input, guest pass mean 4 ns",
            "echo: report: 32 connections, 2 bytes, 5 passes with input, guest pass mean 4 us, max 9 us",
            "echo: report: 32 connections, x bytes, 5 passes with input, guest pass mean 4 ns, max 9 ns",
            "echo: listening on 10.0.2.15:7",
            "",
        ] {
            assert_eq!(parse_report(bad), None, "{bad}");
        }
    }

    #[test]
    fn constants_match_the_kernel() {
        let root = crate::workspace_root();
        let echo = std::fs::read_to_string(root.join("kernel/src/net/echo.rs")).unwrap();
        assert!(echo.contains(&format!("pub const ECHO_SOCKETS: usize = {ECHO_SOCKETS};")));
        assert!(echo.contains("s_println!(\"echo: listening on {a}.{b}.{c}.{d}:{ECHO_PORT}\")"));
        let report = format!(
            "\"{REPORT}{{}} connections, {{}} bytes, {{}} passes with input, guest pass mean {{}} ns, max {{}} ns\""
        );
        assert!(echo.contains(&report), "kernel/src/net/echo.rs lacks {report}");
        assert_eq!(MARKER, format!("echo: listening on {}:{}", qemu::GUEST_IP, qemu::GUEST_ECHO_PORT));
        assert_eq!(MARKER, marker(qemu::Net::User.guest_ip()));
        assert_eq!(marker(qemu::Net::Tap.guest_ip()), "echo: listening on 10.0.3.2:7");
    }

    /// Against small host-side servers: one that closes without echoing is a refusal (`open` → `None`), one that
    /// echoes passes, and wrong or missing bytes fail.
    #[test]
    fn open_and_echo_classify_refusals_mismatches_and_echoes() {
        fn serve(behaviour: fn(TcpStream)) -> SocketAddr {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            thread::spawn(move || {
                if let Ok((s, _)) = listener.accept() {
                    behaviour(s)
                }
            });
            addr
        }
        /// Echoes as it reads, passing each byte through `mangle(offset, byte)`; `None` ends the connection.
        fn echo_with(mut s: TcpStream, mangle: fn(usize, u8) -> Option<u8>) {
            let mut buf = [0u8; 4096];
            let mut offset = 0;
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    return;
                }
                let mut out = Vec::new();
                for &b in &buf[..n] {
                    match mangle(offset, b) {
                        Some(b) => out.push(b),
                        None => {
                            let _ = s.write_all(&out);
                            return;
                        }
                    }
                    offset += 1;
                }
                if s.write_all(&out).is_err() {
                    return;
                }
            }
        }
        assert!(open(serve(drop)).unwrap().is_none(), "a closed connection is a refusal");
        let wrong_probe = serve(|mut s| {
            let _ = s.write_all(b"!");
            thread::sleep(Duration::from_millis(100));
        });
        assert!(open(wrong_probe).unwrap_err().contains("probe came back"));
        let echo = serve(|s| echo_with(s, |_, b| Some(b)));
        let stream = open(echo).unwrap().expect("the echo server took the probe");
        assert_eq!(echo_on(stream, b"hello", Close::AfterEcho), Ok(()));
        let echo = serve(|s| echo_with(s, |_, b| Some(b)));
        assert_eq!(echo_on(open(echo).unwrap().unwrap(), b"hello", Close::Early), Ok(()));
        let corrupt = serve(|s| echo_with(s, |i, b| Some(if i == 3 { b ^ 1 } else { b })));
        let err = echo_on(open(corrupt).unwrap().unwrap(), b"hello", Close::AfterEcho).unwrap_err();
        assert!(err.contains("differs at byte 2"), "{err}");
        let short = serve(|s| echo_with(s, |i, b| (i < 4).then_some(b)));
        let err = echo_on(open(short).unwrap().unwrap(), b"hello", Close::AfterEcho).unwrap_err();
        assert!(err.contains("3 bytes back, 5 sent"), "{err}");
    }

    /// The 1 MiB check is byte-exact against a full-size stream: one flipped bit deep inside, two swapped bytes, one
    /// extra byte and one missing byte each fail with the right position; an exact echo passes. The servers run the
    /// mangling on the whole stream (offset counted across reads).
    #[test]
    fn the_bulk_echo_check_catches_any_corruption_of_a_mebibyte() {
        use std::sync::{Arc, Mutex};
        /// Echoes everything back through `mangle(whole stream so far)`, which returns what to send for it; sends the
        /// rest once the client's FIN arrives.
        fn server(mangle: fn(&mut Vec<u8>)) -> SocketAddr {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                // The probe.
                let mut probe = [0u8; 1];
                s.read_exact(&mut probe).unwrap();
                s.write_all(&probe).unwrap();
                let all = Arc::new(Mutex::new(Vec::new()));
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => all.lock().unwrap().extend_from_slice(&buf[..n]),
                    }
                }
                let mut out = std::mem::take(&mut *all.lock().unwrap());
                mangle(&mut out);
                let _ = s.write_all(&out);
            });
            addr
        }
        let payload = pseudo_random(BULK, 0x5eed);
        let run = |mangle: fn(&mut Vec<u8>)| {
            let stream = open(server(mangle)).unwrap().expect("probe");
            echo_on(stream, &payload, Close::Early)
        };
        assert_eq!(run(|_| {}), Ok(()));
        let err = run(|v| v[777_777] ^= 0x10).unwrap_err();
        assert!(err.contains("differs at byte 777777"), "{err}");
        let err = run(|v| v.swap(BULK - 2, BULK - 1)).unwrap_err();
        assert!(err.contains(&format!("differs at byte {}", BULK - 2)), "{err}");
        let err = run(|v| v.push(0)).unwrap_err();
        assert!(err.contains(&format!("{} bytes back, {} sent", BULK + 1, BULK)), "{err}");
        let err = run(|v| {
            v.remove(500_000);
        })
        .unwrap_err();
        assert!(err.contains(&format!("{} bytes back", BULK - 1)), "{err}");
    }
}
