//! `cargo xtask e2e`'s crash loop (roadmap 6.3): QEMU is killed with SIGKILL while clients write, again and again on
//! the same disk, and after every reboot nothing acknowledged may be missing.
//!
//! # The loop
//!
//! The release image boots with the write-ahead log on, on a private persistent NVMe image (`qemu::PersistentImage`:
//! blank at the start, deleted at the end, stale ones of dead runs swept). Each iteration:
//!
//! 1. Sometimes (the schedule's `boot_kill`) a boot is killed before the server listens: at a random moment after the
//!    kernel's NVMe line (`EARLY`), spread over the last measured time from that line to the server's marker (a bit
//!    past it, `KILL_SPAN_PERMILLE`), so the kill lands in recovery or just after. On a blank disk the kill comes
//!    within the measured format time after the kernel's line before its first superblock write (`SUPERBLOCKS`),
//!    retried (`format_kill`) until one lands mid-format: the next boot must then finish that format (`RESUMING`).
//!    Where each kill landed is counted (`Phase`).
//!    The next boot must come up anyway (finish the format or recover again), never refuse.
//! 2. A boot waits for the marker and checks that the key-value server listens, then verifies every key (below).
//! 3. `WRITERS` clients (threads, plain RESP over TCP, pipelines of 1 to `MAX_DEPTH` commands) write for a random
//!    time (`WRITE_MS`); then QEMU gets SIGKILL (`qemu::Service::crash`) while they are writing. The state carries on
//!    into the next iteration, which writes on top of it.
//!
//! After the last iteration one more boot verifies. The guests run with a small memtable (`CrashOptions::memtable`,
//! 1 MiB by default, fw_cfg `opt/sifrdb/memtable`): every core freezes its store and flushes it into an SSTable again
//! and again (the big values alone are several memtables), so write kills land before, during and after flushes and
//! manifest commits, recovery replays the log from a table's checkpoint and reads keys back from tables, and the
//! flushes free log space, so a log wraps instead of filling (`-ERR WAL full` or `-ERR disk full` fails the check).
//! Each write kill is either at a random time or anchored on a flush (`FLUSH_KILL_ODDS`): once the writers' time is up
//! the loop waits for the next `FLUSH_BEGINS` line and kills within the last flush's duration after it, so the kill
//! tends to land inside that flush or its manifest commit (counted from the killed boot's lines: `kill_in_flush`).
//! Half the anchored kills wait for a compaction's `COMPACTION_BEGINS` line instead (`COMPACTION_KILL_ODDS`) and kill
//! within the last compaction's duration (`kill_in_compaction` counts those inside one and inside its commit). With
//! the default 1 MiB memtable every written-to boot must begin a compaction: the writers go on past their time until
//! one began (at most `COMPACTION_WAIT`). A disk whose busiest log passed
//! `ROTATE_AT` sectors (two laps of a
//! core's log: the wraps were exercised) is replaced by a fresh one after its verification: its first boot is killed
//! mid-format (`format_kill`), and the writers start from an empty model. Format kills also run when the schedule
//! kills the very first boot (always, in runs of `LONG_RUN` iterations or more).
//!
//! The write timer of step 3 starts once every writer has had a reply (so a slow first big value under TCG is not a
//! writer without acknowledgements). Runs of `LONG_RUN` iterations or more must also show at least one kill in
//! recovery (the last iteration retries kills until one lands there), one finished format, unanswered commands at
//! every write kill, and kills inside a flush, inside a compaction and inside a compaction's commit.
//!
//! # The oracle
//!
//! Each key belongs to exactly one writer (`w<writer>:<kind><index>`), so one connection writes it, in order. Per key
//! the writer keeps the last acknowledged state (`KeyModel::acked`: the state after every command whose reply it
//! read) and the commands sent after it whose reply never came (`KeyModel::pending`, in order). The kernel executes a
//! connection's commands to one core in order and logs them in that order, and a reply leaves only once its record
//! is durable, so after a crash the key must read back as the acknowledged state or as that state with a prefix of
//! the unanswered commands applied, in order. Anything else fails: an older state (an acknowledged write lost), a
//! value never sent, a torn or mixed value (every SET value names its writer, key and version and every APPEND is a
//! unique version stamp, so these never repeat; a counter can come back to an earlier number, which only makes the
//! check more lenient on counters), or a skipped command. Commands: SET of a versioned value (small; on the
//! `big` keys sometimes 64 KiB to 1 MiB), INCR and INCRBY on counters, APPEND, DEL, and a multi-key DEL, an MSET and an
//! MSETNX over keys of one writer. Those are atomic per core only: each of their keys follows the same rule on its own,
//! and besides, an unanswered one's keys of one core must have it applied all or none, whichever cores' shares
//! survived (`check_shares`). Which core owns a key the host computes as the guest does, from the hash seed in the
//! disk's superblock (`owner_of`), checked each time against the guest's own order of `KEYS *` (`check_owners`).
//! Whether an MSETNX sets anything is known when it is sent (the writer's commands before it run first); one that does
//! not touches no key. Every acknowledged reply is also checked against the model (INCR's result, APPEND's length,
//! DEL's count). After the verification each key's model is what was read (the unanswered commands resolved).
//!
//! # Randomness and replay
//!
//! Everything random comes from one seed (printed first; `cargo xtask e2e --crash-iterations <n> --seed <seed>`
//! replays it): the schedule (`schedule`) and each writer's commands (a stream per iteration and writer). Where the
//! kill lands relative to the commands depends on timing, so a replay repeats the plan, not the exact interleaving.
//!
//! A failure names the seed, the iteration, the key, the states it could have had and the one read, and keeps the
//! serial output of the boots involved under `target/e2e-crash/` (the paths are in the error).

use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    Profile, Result,
    e2e::{self, Tagged, pseudo_random},
    image,
    output::Log,
    qemu::{self, PersistentImage, QemuOptions, Service, Wait, contains},
    redis::{self, resp},
    target_dir,
};

/// Iterations `cargo xtask e2e` (and so `ci`) runs.
pub const DEFAULT_ITERATIONS: usize = 3;
/// The most `--crash-iterations` takes.
pub const MAX_ITERATIONS: usize = 10_000;
/// Concurrent writer connections (the kernel has 16 Redis sockets).
const WRITERS: usize = 4;
/// Keys per writer, by kind: strings (SET, APPEND, DEL), counters (INCR, INCRBY, DEL), big values (large and small
/// SET, DEL). 4 · 62 keys hashed over 4 cores leave a core without keys with odds of 4 · (3/4)^248.
const STRING_KEYS: usize = 48;
const COUNTER_KEYS: usize = 12;
const BIG_KEYS: usize = 2;
const KEYS: usize = STRING_KEYS + COUNTER_KEYS + BIG_KEYS;
/// How long the writers write before the kill, in ms (inclusive range).
const WRITE_MS: (u64, u64) = (300, 1500);
/// A big value's length (inclusive range); at most `BIGS` per writer and iteration.
const BIG_LEN: (usize, usize) = (64 << 10, 1 << 20);
/// Big values per writer and iteration, at most: with `WRITERS` writers up to ~16 MiB an iteration, so every core
/// flushes several 1 MiB memtables per iteration and a long run's logs wrap.
const BIGS: usize = 8;
/// The deepest pipeline a writer sends (half its batches are single commands).
const MAX_DEPTH: u64 = 24;
/// One command in this many is a multi-key DEL, and one in this many an MSET or MSETNX.
const DEL_MANY_ODDS: u64 = 40;
const SET_MANY_ODDS: u64 = 12;
/// Odds that an iteration starts with a boot that is killed (numerator, denominator).
const BOOT_KILL_ODDS: (u64, u64) = (1, 3);
/// A boot kill lands up to this many thousandths of the measured window past the NVMe line (a bit past the marker).
const KILL_SPAN_PERMILLE: u64 = 1250;
/// The window assumed before a boot measured one.
const DEFAULT_WINDOW: Duration = Duration::from_millis(500);
/// The format time (from `SUPERBLOCKS` to `WAL_ON`) assumed before a boot measured one, and its floor.
const DEFAULT_FORMAT_WINDOW: Duration = Duration::from_millis(24);
const MIN_FORMAT_WINDOW: Duration = Duration::from_millis(4);
/// Boots `format_kill` may kill to land one mid-format, and the last iteration of a long run to land one in recovery.
const KILL_ATTEMPTS: u64 = 8;
/// Runs of this many iterations or more must show a kill in recovery and a finished format (module docs).
pub const LONG_RUN: usize = 20;
/// The kernel's line once its NVMe queues are up, before the key-value service reads its log
/// (`kernel/src/drivers/nvme/storage.rs`).
const EARLY: &str = "I/O queue pairs of";
/// What the kernel prints when its key-value server listens (`kernel/src/net/echo.rs`).
const KV_LISTENING: &str = "kv: listening on ";
/// The kernel's line per core once its log started (`kernel/src/kv/wal.rs`, `start`).
const RECOVERED: &str = ": WAL recovered ";
/// The kernel's lines when it formats a blank disk, or finishes a format a crash interrupted.
const FORMATTING: &str = "kv: blank disk: formatting";
const RESUMING: &str = "kv: the last format stopped part way: finishing it";
/// The kernel's line right before its first superblock write, and once every core's log started.
const SUPERBLOCKS: &str = "kv: writing the superblocks of ";
const WAL_ON: &str = "kv: WAL on: ";
/// QEMU's lifetime past the boot timeout, per boot.
const BUDGET: Duration = Duration::from_secs(120);
/// How long the writers may take to connect and get their first replies (a 1 MiB SET first, under TCG).
const READY_WAIT: Duration = Duration::from_secs(60);
/// How long a writer waits for a reply before the guest counts as stuck.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Log sectors of one core: a quarter of its range (the image split over the cores; `wal::superblock::layout`, ADR
/// 0010), in 4 KiB sectors.
const LOG_SECTORS: u64 = (qemu::NVME_IMAGE_SIZE / qemu::VM_SMP as u64) / 4 / 4096;
/// A disk whose busiest log reached this sector (its second lap ended: flushes released the log and it wrapped) is
/// replaced after its verification, so long runs also format again. Recovery reads only from the last table's
/// checkpoint, so boots stay short however far a log went.
const ROTATE_AT: u64 = 2 * LOG_SECTORS;
/// The memtable size of the guests by default (MiB; `--memtable`): small, so every iteration flushes.
pub const E2E_MEMTABLE_MIB: u32 = 1;
/// Odds that a write kill is anchored on a flush rather than at a random time.
const FLUSH_KILL_ODDS: (u64, u64) = (1, 2);
/// How long an anchored write kill waits for the next flush line before it kills anyway.
const FLUSH_WAIT: Duration = Duration::from_secs(1);
/// What the kernel prints after a flush's manifest commit (`kernel/src/kv/lsm.rs`, `flush_one`): `kv: CPU <c>:
/// flushed <n> entries (<k> KiB) into table ... in <t> us`.
const FLUSHED: &str = ": flushed ";
/// What the kernel prints when a flush begins (after `begin_flush`) and when its commit begins (its table built:
/// the last table pages, the device flush, the manifest write): `kv: CPU <c>: flush of table <id> begins|commits`.
const FLUSH_BEGINS: &str = " begins";
const FLUSH_COMMITS: &str = " commits";
const FLUSH_OF: &str = ": flush of table ";
/// What the kernel prints when a compaction begins (`kernel/src/kv/lsm.rs`, `compact_one`: `kv: CPU <c>: compaction
/// of L<a> into L<b> begins (...)`), when its commit begins (merged: the last output pages, the device flush and the
/// manifest write follow: `... commits`), when it committed (`kv: CPU <c>: compacted L<a> into L<b>: ... in <t> us;
/// table area ...`) and when it was given up (`... abandoned (<why>)`).
const COMPACTION_OF: &str = ": compaction of L";
const COMPACTION_BEGINS: &str = " begins (";
const COMPACTION_COMMITS: &str = " commits";
const COMPACTION_ABANDONED: &str = " abandoned (";
const COMPACTED: &str = ": compacted L";
/// How long the writers go on past their time for a compaction to begin (with the default memtable).
const COMPACTION_WAIT: Duration = Duration::from_secs(30);
/// Odds that an anchored write kill is anchored on a compaction rather than a flush.
const COMPACTION_KILL_ODDS: (u64, u64) = (1, 2);
/// Where a failing run keeps the serial output of its boots.
const KEPT_LOGS: &str = "e2e-crash";

/// What `run` is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrashOptions {
    pub iterations: usize,
    /// `None`: a fresh seed (printed).
    pub seed: Option<u64>,
    /// The guests' memtable size in MiB (also the restart check's).
    pub memtable: u32,
    /// The guests' block cache per core in MiB (`--cache`; also the restart check's and the overwrite run's; `None`:
    /// the kernel's default).
    pub cache: Option<u32>,
}

impl Default for CrashOptions {
    fn default() -> Self {
        CrashOptions { iterations: DEFAULT_ITERATIONS, seed: None, memtable: E2E_MEMTABLE_MIB, cache: None }
    }
}

/// What the loop counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrashNumbers {
    pub seed: u64,
    pub iterations: usize,
    /// Boots killed before the server listened, and where the kills landed (by `Phase`).
    pub boot_kills: usize,
    pub phases: [usize; PHASES],
    /// Boots that finished a format a kill interrupted, and boots that replayed records.
    pub resumed: usize,
    pub recoveries: usize,
    /// Write kills with no command in flight (none expected).
    pub idle_kills: usize,
    /// Disks replaced because a log passed `ROTATE_AT`.
    pub rotations: usize,
    /// Commands sent and acknowledged, over every iteration.
    pub sent: u64,
    pub acked: u64,
    /// Unanswered commands found at verifications, and how many of them had taken effect.
    pub unanswered: u64,
    pub applied: u64,
    /// Unanswered multi-key commands that took effect on some keys only (each core's share checked: `check_shares`).
    pub split: u64,
    /// Keys verified per verification.
    pub keys: usize,
    /// Cores that replayed records in at least one boot (every core's log was exercised).
    pub cores_replayed: usize,
    /// The busiest log's next sector seen at any boot.
    pub max_sector: u64,
    /// Flushes the written-to boots printed, write kills anchored on a flush, and the most tables a boot recovered
    /// (over the cores).
    pub flushes: usize,
    pub flush_kills: usize,
    pub max_tables: usize,
    /// Write kills that landed inside a flush (a core had printed `FLUSH_BEGINS` and not `FLUSHED` after it), and
    /// those of them in its commit (`FLUSH_COMMITS` printed too). The boot after each verifies every key.
    pub in_flush_kills: usize,
    pub in_commit_kills: usize,
    /// Compactions the written-to boots began and committed, write kills anchored on a compaction, those that landed
    /// inside one (a core had printed `COMPACTION_BEGINS` and neither `COMPACTED` nor `COMPACTION_ABANDONED` after
    /// it), and those of them in its commit (`COMPACTION_COMMITS` printed too).
    pub compactions_begun: usize,
    pub compactions: usize,
    pub compaction_kills: usize,
    pub in_compaction_kills: usize,
    pub in_compaction_commit_kills: usize,
    /// Boots where a core replayed log records on top of recovered tables (manifest + log tail), and boots where a
    /// core skipped records of its checkpoint's batch that its tables already hold (the LSN skip of a freeze without
    /// a seal).
    pub table_replays: usize,
    pub skip_replays: usize,
    pub elapsed: Duration,
}

/// One line of the loop's numbers.
pub fn summary(n: &CrashNumbers) -> String {
    format!(
        "crash loop: seed {}, {} iterations ({} boot kills: {}; {} boots finished an interrupted format, {} recovered \
         records; {} fresh disks) in {:.1} s ({:.1} s each); {} commands acknowledged of {} sent; {} unanswered at \
         the kills, {} of them applied; {} multi-key writes split between cores; {} keys \
         verified each time; {} cores replayed records; busiest log reached \
         sector {} ({LOG_SECTORS} per lap); {} flushes, {} kills anchored on one, {} kills inside a flush ({} in its \
         commit), up to {} tables recovered; {} compactions begun, {} committed, {} kills anchored on one, {} kills \
         inside a compaction ({} in its commit); {} boots replayed a log over tables, {} skipped records already in \
         tables",
        n.seed,
        n.iterations,
        n.boot_kills,
        Phase::ALL.iter().map(|p| format!("{} {}", n.phases[*p as usize], p.name())).collect::<Vec<_>>().join(", "),
        n.resumed,
        n.recoveries,
        n.rotations,
        n.elapsed.as_secs_f64(),
        n.elapsed.as_secs_f64() / n.iterations.max(1) as f64,
        n.acked,
        n.sent,
        n.unanswered,
        n.applied,
        n.split,
        n.keys,
        n.cores_replayed,
        n.max_sector,
        n.flushes,
        n.flush_kills,
        n.in_flush_kills,
        n.in_commit_kills,
        n.max_tables,
        n.compactions_begun,
        n.compactions,
        n.compaction_kills,
        n.in_compaction_kills,
        n.in_compaction_commit_kills,
        n.table_replays,
        n.skip_replays
    )
}

/// `cargo xtask e2e --crash-iterations <n>`: builds the release image and runs only the loop.
pub fn run_standalone(boot_timeout: Duration, opts: CrashOptions, log: &Log) -> Result<CrashNumbers> {
    let image = image::build_logged(&e2e::build_options(Profile::Release), log)?;
    run(&image, boot_timeout, opts, &Tagged::new(log, "crash"))
}

/// Runs the loop (module docs) on `image` (the release kernel).
pub fn run(image: &Path, boot_timeout: Duration, opts: CrashOptions, log: &Tagged) -> Result<CrashNumbers> {
    if opts.iterations == 0 || opts.iterations > MAX_ITERATIONS {
        return Err(format!("the crash loop runs 1-{MAX_ITERATIONS} iterations, not {}", opts.iterations).into());
    }
    let seed = opts.seed.unwrap_or_else(fresh_seed);
    let replay = format!("cargo xtask e2e --crash-iterations {} --seed {seed}", opts.iterations);
    log.line(&format!("e2e: crash loop: seed {seed}, {} iterations (replay: `{replay}`)", opts.iterations));
    let start = Instant::now();
    let mut run = Loop {
        image,
        boot_timeout,
        log,
        seed,
        steps: schedule(seed, opts.iterations),
        disk: PersistentImage::create()?,
        memtable: opts.memtable,
        cache: opts.cache,
        image_boots: 0,
        writers: (0..WRITERS).map(Writer::new).collect(),
        window: DEFAULT_WINDOW,
        format_window: DEFAULT_FORMAT_WINDOW,
        expect_resume: false,
        iteration: 0,
        current: None,
        kept: Kept::default(),
        replayed: [false; qemu::VM_SMP as usize],
        numbers: CrashNumbers { seed, iterations: opts.iterations, keys: WRITERS * KEYS, ..CrashNumbers::default() },
    };
    match run.all() {
        Ok(()) => {
            run.numbers.elapsed = start.elapsed();
            Ok(run.numbers)
        }
        Err(e) => {
            let iteration = run.iteration;
            let logs = run.keep_logs();
            Err(format!(
                "crash loop (seed {seed}, iteration {iteration}): {e}; serial output kept in {logs}; replay: `{replay}`"
            )
            .into())
        }
    }
}

/// A seed from the clock and the process id.
fn fresh_seed() -> u64 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    Rng::derive(nanos, u64::from(std::process::id()), 0).next()
}

// ---------------------------------------------------------------------------------------------------------------------
// Randomness and the schedule

/// SplitMix64: small, fast, and every seed gives a good stream.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    #[cfg(test)]
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    /// The stream for `(seed, a, b)` (an iteration and a writer), independent of the others.
    pub fn derive(seed: u64, a: u64, b: u64) -> Rng {
        let mut r = Rng(seed
            ^ a.wrapping_add(1).wrapping_mul(0xA24B_AED4_963E_E407)
            ^ b.wrapping_add(1).wrapping_mul(0x9FB2_1C65_1E98_DF25));
        r.next();
        r
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n` > 0; the modulo bias is below 2^-40 for the `n` used here).
    pub fn below(&mut self, n: u64) -> u64 {
        assert!(n > 0, "Rng::below(0)");
        self.next() % n
    }

    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }

    /// True with odds `num / den`.
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }
}

/// One iteration's plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Kill a boot first, this many thousandths of the measured window after the NVMe line.
    pub boot_kill: Option<u64>,
    /// How long the writers write before the kill.
    pub write: Duration,
}

/// The plan of `iterations` iterations from `seed`: a boot kill with odds `BOOT_KILL_ODDS` each, at least one when
/// there are two iterations or more, and one on the first boot (a format) in runs of `LONG_RUN` or more.
pub fn schedule(seed: u64, iterations: usize) -> Vec<Step> {
    let mut rng = Rng::derive(seed, u64::MAX, u64::MAX);
    let mut steps = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let kill = rng.chance(BOOT_KILL_ODDS.0, BOOT_KILL_ODDS.1);
        let at = rng.below(KILL_SPAN_PERMILLE);
        let write = Duration::from_millis(rng.range(WRITE_MS.0, WRITE_MS.1));
        steps.push(Step { boot_kill: kill.then_some(at), write });
    }
    if iterations >= 2 && steps.iter().all(|s| s.boot_kill.is_none()) {
        let i = rng.below(iterations as u64) as usize;
        steps[i].boot_kill = Some(rng.below(KILL_SPAN_PERMILLE));
    }
    if iterations >= LONG_RUN && steps[0].boot_kill.is_none() {
        steps[0].boot_kill = Some(rng.below(KILL_SPAN_PERMILLE));
    }
    steps
}

// ---------------------------------------------------------------------------------------------------------------------
// The oracle

/// A key's state: its value, or `None` when it is absent.
pub type Value = Option<Vec<u8>>;

/// What one command does to one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Set(Vec<u8>),
    IncrBy(i64),
    Append(Vec<u8>),
    Del,
}

/// `op` applied to `state`, as Redis does it (an INCRBY on a value that is not an integer, or that would overflow,
/// changes nothing: Redis answers it with an error).
pub fn apply(state: &Value, op: &Op) -> Value {
    match op {
        Op::Set(v) => Some(v.clone()),
        Op::IncrBy(by) => match integer(state).and_then(|n| n.checked_add(*by)) {
            Some(n) => Some(n.to_string().into_bytes()),
            None => state.clone(),
        },
        Op::Append(tail) => {
            let mut v = state.clone().unwrap_or_default();
            v.extend_from_slice(tail);
            Some(v)
        }
        Op::Del => None,
    }
}

/// A counter's value (absent is 0), `None` if it is not an integer.
fn integer(state: &Value) -> Option<i64> {
    match state {
        None => Some(0),
        Some(v) => std::str::from_utf8(v).ok()?.parse().ok(),
    }
}

/// The model of one key (module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyModel {
    pub name: Vec<u8>,
    /// The state after every command whose reply came.
    pub acked: Value,
    /// Commands sent after those, in order, with no reply yet.
    pub pending: VecDeque<Op>,
}

impl KeyModel {
    pub fn new(name: Vec<u8>) -> KeyModel {
        KeyModel { name, acked: None, pending: VecDeque::new() }
    }

    /// `op` is about to be sent.
    pub fn send(&mut self, op: Op) {
        self.pending.push_back(op);
    }

    /// The reply to the oldest unanswered command came: it took effect. Returns that command.
    pub fn ack(&mut self) -> Option<Op> {
        let op = self.pending.pop_front()?;
        self.acked = apply(&self.acked, &op);
        Some(op)
    }

    /// The states the key may legitimately have after a crash: the acknowledged one, then one per prefix of the
    /// unanswered commands.
    pub fn candidates(&self) -> Vec<Value> {
        let mut out = vec![self.acked.clone()];
        for op in &self.pending {
            let next = apply(out.last().expect("never empty"), op);
            out.push(next);
        }
        out
    }

    /// How many of the unanswered commands may have taken effect for the key to read `observed`: the fewest and the
    /// most (`None`: no number of them; `resolve` says so).
    fn applied_range(&self, observed: &Value) -> Option<(usize, usize)> {
        let states = self.candidates();
        let first = states.iter().position(|s| s == observed)?;
        Some((first, states.iter().rposition(|s| s == observed)?))
    }

    /// Checks `observed` (read after a reboot) against the candidates; on a match the model becomes `observed`
    /// with nothing pending, and the result is how many unanswered commands had taken effect (the shortest prefix
    /// that gives `observed`).
    pub fn resolve(&mut self, observed: Value) -> std::result::Result<usize, String> {
        let mut state = self.acked.clone();
        for applied in 0..=self.pending.len() {
            if applied > 0 {
                state = apply(&state, &self.pending[applied - 1]);
            }
            if state == observed {
                self.acked = observed;
                self.pending.clear();
                return Ok(applied);
            }
        }
        let ops: Vec<String> = self.pending.iter().take(8).map(describe_op).collect();
        let states: Vec<String> = self.candidates().iter().take(9).map(describe).collect();
        Err(format!(
            "key {:?} reads {}; expected the last acknowledged state or a prefix of the {} unanswered commands \
             applied to it, in order: states [{}{}]; unanswered [{}{}]",
            String::from_utf8_lossy(&self.name),
            describe(&observed),
            self.pending.len(),
            states.join(", "),
            if self.pending.len() > 8 { ", ..." } else { "" },
            ops.join(", "),
            if self.pending.len() > 8 { ", ..." } else { "" },
        ))
    }
}

/// A value for a message: short ones whole, long ones by length, ends and hash.
pub fn describe(v: &Value) -> String {
    match v {
        None => "(absent)".to_owned(),
        Some(b) if b.len() <= 48 => format!("{:?}", String::from_utf8_lossy(b)),
        Some(b) => format!(
            "{} bytes {:?}..{:?} (FNV-1a {:016x})",
            b.len(),
            String::from_utf8_lossy(&b[..20]),
            String::from_utf8_lossy(&b[b.len() - 20..]),
            fnv1a(b)
        ),
    }
}

fn describe_op(op: &Op) -> String {
    match op {
        Op::Set(v) => format!("SET {}", describe(&Some(v.clone()))),
        Op::IncrBy(n) => format!("INCRBY {n}"),
        Op::Append(t) => format!("APPEND {}", describe(&Some(t.clone()))),
        Op::Del => "DEL".to_owned(),
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3))
}

// ---------------------------------------------------------------------------------------------------------------------
// Writers

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Str,
    Counter,
    Big,
}

fn kind(key: usize) -> Kind {
    if key < STRING_KEYS {
        Kind::Str
    } else if key < STRING_KEYS + COUNTER_KEYS {
        Kind::Counter
    } else {
        Kind::Big
    }
}

/// One command: the writer's key indices it touches and what it does to each.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    One(usize, Op),
    /// `DEL k1 k2 ...` over distinct keys.
    DelMany(Vec<usize>),
    /// `MSET k1 v1 k2 v2 ...` over distinct keys.
    MSet(Vec<(usize, Vec<u8>)>),
    /// MSETNX, and whether it sets them (no key exists when it runs).
    MSetNx(Vec<(usize, Vec<u8>)>, bool),
}

impl Entry {
    /// What it does to each key it changes.
    fn ops(&self) -> Vec<(usize, Op)> {
        match self {
            Entry::One(k, op) => vec![(*k, op.clone())],
            Entry::DelMany(keys) => keys.iter().map(|k| (*k, Op::Del)).collect(),
            Entry::MSet(pairs) | Entry::MSetNx(pairs, true) => {
                pairs.iter().map(|(k, v)| (*k, Op::Set(v.clone()))).collect()
            }
            Entry::MSetNx(_, false) => Vec::new(),
        }
    }
}

/// A RESP reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Simple(String),
    Error(String),
    Int(i64),
    Bulk(Value),
}

/// One writer's keys and its version counter (every value it writes is unique).
pub struct Writer {
    id: usize,
    keys: Vec<KeyModel>,
    version: u64,
    /// The commands sent and not answered, in order.
    unanswered: VecDeque<Entry>,
}

impl Writer {
    pub fn new(id: usize) -> Writer {
        let keys = (0..KEYS)
            .map(|j| {
                let tag = match kind(j) {
                    Kind::Str => 's',
                    Kind::Counter => 'c',
                    Kind::Big => 'b',
                };
                KeyModel::new(format!("w{id}:{tag}{j}").into_bytes())
            })
            .collect();
        Writer { id, keys, version: 0, unanswered: VecDeque::new() }
    }

    /// A value no other command writes: `w<writer>:k<key>:v<version>:` and `len` letters.
    fn value(&self, key: usize, len: usize, rng: &mut Rng) -> Vec<u8> {
        let mut v = format!("w{}:k{key}:v{}:", self.id, self.version).into_bytes();
        v.extend(pseudo_random(len, rng.next()).into_iter().map(|b| b'a' + b % 26));
        v
    }

    /// The next random command; `bigs_left`: big values this iteration may still send.
    fn next_entry(&mut self, rng: &mut Rng, bigs_left: &mut usize) -> Entry {
        if rng.chance(1, DEL_MANY_ODDS) {
            let n = rng.range(2, 5) as usize;
            let mut keys = Vec::with_capacity(n);
            while keys.len() < n {
                let k = rng.below(KEYS as u64) as usize;
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
            return Entry::DelMany(keys);
        }
        if rng.chance(1, SET_MANY_ODDS) {
            return self.next_set_many(rng, bigs_left);
        }
        let key = rng.below(KEYS as u64) as usize;
        self.version += 1;
        let op = match kind(key) {
            Kind::Str => match rng.below(10) {
                0 => Op::Del,
                1..=4 => Op::Set(self.value(key, rng.below(120) as usize, rng)),
                _ => Op::Append(format!("{},", self.version).into_bytes()),
            },
            Kind::Counter => match rng.below(10) {
                0 => Op::Del,
                1..=3 => Op::IncrBy(1),
                _ => {
                    let n = rng.range(1, 1000) as i64;
                    Op::IncrBy(if rng.chance(1, 2) { n } else { -n })
                }
            },
            Kind::Big => {
                if *bigs_left > 0 && rng.chance(1, 2) {
                    *bigs_left -= 1;
                    let len = rng.range(BIG_LEN.0 as u64, BIG_LEN.1 as u64) as usize;
                    Op::Set(self.value(key, len, rng))
                } else if rng.chance(1, 4) {
                    Op::Del
                } else {
                    Op::Set(self.value(key, rng.below(120) as usize, rng))
                }
            }
        };
        Entry::One(key, op)
    }

    /// Whether key `k` will exist once every command sent so far ran.
    fn will_exist(&self, k: usize) -> bool {
        self.keys[k].candidates().last().is_some_and(Option::is_some)
    }

    /// A random MSET, or an MSETNX (mostly over keys that do not exist, else it would nearly always do nothing).
    fn next_set_many(&mut self, rng: &mut Rng, bigs_left: &mut usize) -> Entry {
        let n = rng.range(2, 6) as usize;
        let nx = rng.chance(1, 2);
        let mut from: Vec<usize> = (0..KEYS).collect();
        if nx && rng.chance(3, 4) {
            let absent: Vec<usize> = from.iter().copied().filter(|&k| !self.will_exist(k)).collect();
            if absent.len() >= 2 {
                from = absent;
            }
        }
        let mut pairs = Vec::with_capacity(n);
        while pairs.len() < n && !from.is_empty() {
            let key = from.swap_remove(rng.below(from.len() as u64) as usize);
            self.version += 1;
            let value = match kind(key) {
                Kind::Counter => rng.range(1, 1 << 40).to_string().into_bytes(),
                Kind::Big if *bigs_left > 0 && rng.chance(1, 2) => {
                    *bigs_left -= 1;
                    let len = rng.range(BIG_LEN.0 as u64, BIG_LEN.1 as u64) as usize;
                    self.value(key, len, rng)
                }
                _ => self.value(key, rng.below(120) as usize, rng),
            };
            pairs.push((key, value));
        }
        if nx {
            let sets = pairs.iter().all(|(k, _)| !self.will_exist(*k));
            Entry::MSetNx(pairs, sets)
        } else {
            Entry::MSet(pairs)
        }
    }

    /// The RESP request for `entry`.
    fn command(&self, entry: &Entry) -> Vec<u8> {
        match entry {
            Entry::One(k, op) => {
                let name = self.keys[*k].name.as_slice();
                match op {
                    Op::Set(v) => resp(&[b"SET", name, v]),
                    Op::IncrBy(1) => resp(&[b"INCR", name]),
                    Op::IncrBy(n) => resp(&[b"INCRBY", name, n.to_string().as_bytes()]),
                    Op::Append(t) => resp(&[b"APPEND", name, t]),
                    Op::Del => resp(&[b"DEL", name]),
                }
            }
            Entry::DelMany(keys) => {
                let mut args: Vec<&[u8]> = vec![b"DEL"];
                args.extend(keys.iter().map(|k| self.keys[*k].name.as_slice()));
                resp(&args)
            }
            Entry::MSet(pairs) | Entry::MSetNx(pairs, _) => {
                let name: &[u8] = if matches!(entry, Entry::MSet(_)) { b"MSET" } else { b"MSETNX" };
                let mut args = vec![name];
                args.extend(pairs.iter().flat_map(|(k, v)| [self.keys[*k].name.as_slice(), v.as_slice()]));
                resp(&args)
            }
        }
    }

    /// `entry` is about to be sent: it is pending on every key it changes.
    fn send(&mut self, entry: &Entry) {
        for (k, op) in entry.ops() {
            self.keys[k].send(op);
        }
        self.unanswered.push_back(entry.clone());
    }

    /// The reply Redis gives to `entry` on the acknowledged state.
    fn expected(&self, entry: &Entry) -> Reply {
        match entry {
            Entry::One(k, op) => {
                let before = &self.keys[*k].acked;
                match op {
                    Op::Set(_) => Reply::Simple("OK".to_owned()),
                    Op::IncrBy(by) => match integer(before).and_then(|n| n.checked_add(*by)) {
                        Some(n) => Reply::Int(n),
                        None => Reply::Error("ERR value is not an integer or out of range".to_owned()),
                    },
                    Op::Append(t) => Reply::Int((before.as_ref().map_or(0, Vec::len) + t.len()) as i64),
                    Op::Del => Reply::Int(i64::from(before.is_some())),
                }
            }
            Entry::DelMany(keys) => Reply::Int(keys.iter().filter(|k| self.keys[**k].acked.is_some()).count() as i64),
            Entry::MSet(_) => Reply::Simple("OK".to_owned()),
            Entry::MSetNx(pairs, _) => Reply::Int(i64::from(pairs.iter().all(|(k, _)| self.keys[*k].acked.is_none()))),
        }
    }

    /// `reply` came for `entry`, the oldest unanswered command: checks it and moves the model past it.
    fn answer(&mut self, entry: &Entry, reply: &Reply) -> std::result::Result<(), String> {
        let want = self.expected(entry);
        if *reply != want {
            let hint = match reply {
                Reply::Error(e) if e.contains("WAL full") => " (a log filled up: flushes did not release it)",
                Reply::Error(e) if e.contains("disk full") => " (a core's table area filled up)",
                Reply::Error(e) if e.contains("WAL I/O error") => " (the guest's log hit an I/O error)",
                _ => "",
            };
            let request = self.command(entry);
            let shown = String::from_utf8_lossy(&request[..request.len().min(120)]).into_owned();
            return Err(format!("{shown:?} was answered {reply:?}, expected {want:?}{hint}"));
        }
        if self.unanswered.pop_front().as_ref() != Some(entry) {
            return Err("model out of step: the answered command was not the oldest unanswered one".to_owned());
        }
        for (k, op) in entry.ops() {
            match self.keys[k].ack() {
                Some(got) if got == op => {}
                other => return Err(format!("model out of step on key {k}: acked {other:?}, expected {op:?}")),
            }
        }
        Ok(())
    }
}

/// What a crash did to one unanswered multi-key command on one of its keys (`Verified::split`'s input).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Took {
    Yes,
    No,
    /// What the key reads allows both.
    Either,
}

/// An unanswered multi-key command that took effect on some of its keys and not on others: the command, for messages,
/// and each key's name.
#[derive(Clone, Debug)]
struct Split {
    what: String,
    keys: Vec<(Vec<u8>, Took)>,
}

impl Writer {
    /// The unanswered multi-key commands that a crash split, `observed` being what each key reads now. Before the keys
    /// are resolved.
    fn split_by(&self, observed: &[Value]) -> Vec<Split> {
        let applied: Vec<_> = self.keys.iter().zip(observed).map(|(k, v)| k.applied_range(v)).collect();
        // Commands before this one on each key.
        let mut before = [0usize; KEYS];
        let mut out = Vec::new();
        for entry in &self.unanswered {
            let mut keys = Vec::new();
            for (k, _) in entry.ops() {
                let took = match applied[k] {
                    Some((fewest, _)) if fewest > before[k] => Took::Yes,
                    Some((_, most)) if most <= before[k] => Took::No,
                    _ => Took::Either,
                };
                before[k] += 1;
                keys.push((self.keys[k].name.clone(), took));
            }
            if keys.iter().any(|(_, t)| *t == Took::Yes) && keys.iter().any(|(_, t)| *t == Took::No) {
                let request = self.command(entry);
                let what = String::from_utf8_lossy(&request[..request.len().min(120)]).into_owned();
                out.push(Split { what, keys });
            }
        }
        out
    }
}

/// Every core's share of a split command must have taken effect whole or not at all (one record per core).
fn check_shares(splits: &[Split], owner: impl Fn(&[u8]) -> usize) -> std::result::Result<(), String> {
    for s in splits {
        let mut shares: HashMap<usize, Vec<&(Vec<u8>, Took)>> = HashMap::new();
        for key in &s.keys {
            shares.entry(owner(&key.0)).or_default().push(key);
        }
        for (core, share) in shares {
            let has = |t: Took| share.iter().any(|(_, took)| *took == t);
            if has(Took::Yes) && has(Took::No) {
                let share: Vec<String> =
                    share.iter().map(|(k, t)| format!("{} {t:?}", String::from_utf8_lossy(k))).collect();
                return Err(format!(
                    "the share of {:?} of core {core} is torn: applied to [{}]",
                    s.what,
                    share.join(", ")
                ));
            }
        }
    }
    Ok(())
}

/// Where a superblock holds the key hash's seed (`crates/wal/src/superblock.rs`, `encode`); core 0's starts the disk.
const SEED_AT: u64 = 32;

/// The key hash's seed on a formatted disk.
fn disk_seed(image: &Path) -> std::result::Result<u64, String> {
    let read = || -> io::Result<([u8; 8], [u8; 8])> {
        let mut f = std::fs::File::open(image)?;
        let (mut magic, mut seed) = ([0; 8], [0; 8]);
        f.read_exact(&mut magic)?;
        f.seek(io::SeekFrom::Start(SEED_AT))?;
        f.read_exact(&mut seed)?;
        Ok((magic, seed))
    };
    match read() {
        Ok((magic, seed)) if &magic == b"SIFRSUPR" => Ok(u64::from_le_bytes(seed)),
        Ok(_) => Err(format!("{} holds no superblock", image.display())),
        Err(e) => Err(format!("reading the superblock of {}: {e}", image.display())),
    }
}

/// The core (of `VM_SMP`) that owns `key`, of 4 to 16 bytes (every writer's key is): `shard::owner` of
/// `shard::KeyHasher`'s hash, that length's branch only (`crates/shard/src/lib.rs`; `check_owners` compares it with the
/// guest's).
fn owner_of(seed: u64, key: &[u8]) -> usize {
    const P0: u64 = 0xa076_1d64_78bd_642f;
    const P1: u64 = 0xe703_7ed1_a0b4_28db;
    let len = key.len();
    assert!((4..=16).contains(&len), "owner_of hashes keys of 4 to 16 bytes, not {len}");
    let mul = |a: u64, b: u64| {
        let r = u128::from(a) * u128::from(b);
        (r as u64, (r >> 64) as u64)
    };
    let mix = |a: u64, b: u64| {
        let (lo, hi) = mul(a, b);
        lo ^ hi
    };
    let r4 = |i: usize| u64::from(u32::from_le_bytes(key[i..i + 4].try_into().expect("4 bytes")));
    let seed = seed ^ mix(seed ^ P0, P1);
    let q = (len >> 3) << 2;
    let (a, b) = mul((r4(0) << 32 | r4(q)) ^ P1, (r4(len - 4) << 32 | r4(len - 4 - q)) ^ seed);
    let hash = mix(a ^ P0 ^ len as u64, b ^ P1);
    ((u64::from((hash >> 24) as u32) * u64::from(qemu::VM_SMP)) >> 32) as usize
}

/// Checks `owner` against the guest: `KEYS *` lists the cores' parts one after the other, in core order.
fn check_owners(
    stream: &mut std::net::TcpStream,
    reader: &mut impl BufRead,
    owner: impl Fn(&[u8]) -> usize,
) -> std::result::Result<(), String> {
    stream.write_all(&resp(&[b"KEYS", b"*"])).map_err(|e| format!("sending KEYS: {e}"))?;
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| format!("KEYS: {e}"))?;
    let n: usize = line
        .strip_prefix('*')
        .and_then(|l| l.trim_end().parse().ok())
        .ok_or_else(|| format!("KEYS was answered {line:?}"))?;
    let mut cores = Vec::with_capacity(n);
    for _ in 0..n {
        match read_reply(reader) {
            Ok(Reply::Bulk(Some(k))) => cores.push(owner(&k)),
            other => return Err(format!("KEYS: {other:?}")),
        }
    }
    if !cores.is_sorted() {
        return Err(format!(
            "the guest's KEYS does not list the keys by the core `owner_of` gives them (does it still hash as \
             crates/shard?): {cores:?}"
        ));
    }
    Ok(())
}

/// Reads one RESP reply. A reply cut short by the connection's end is `UnexpectedEof`; one that is not RESP is
/// `InvalidData` (never caused by a crash).
pub fn read_reply(r: &mut impl BufRead) -> io::Result<Reply> {
    let mut line = Vec::new();
    r.read_until(b'\n', &mut line)?;
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    if !line.ends_with(b"\n") {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("reply cut after {} bytes", line.len())));
    }
    if !line.ends_with(b"\r\n") {
        return Err(bad("a reply line ending in a bare LF"));
    }
    if line.len() < 3 {
        return Err(bad("an empty reply line"));
    }
    let text = String::from_utf8_lossy(&line[1..line.len() - 2]).into_owned();
    match line[0] {
        b'+' => Ok(Reply::Simple(text)),
        b'-' => Ok(Reply::Error(text)),
        b':' => text.parse().map(Reply::Int).map_err(|_| bad(&format!("integer reply {text:?}"))),
        b'$' => {
            let len: i64 = text.parse().map_err(|_| bad(&format!("bulk length {text:?}")))?;
            if len == -1 {
                return Ok(Reply::Bulk(None));
            }
            let len = usize::try_from(len).map_err(|_| bad(&format!("bulk length {len}")))?;
            let mut v = vec![0; len + 2];
            r.read_exact(&mut v)?;
            if !v.ends_with(b"\r\n") {
                return Err(bad("bulk string without its CRLF"));
            }
            v.truncate(len);
            Ok(Reply::Bulk(Some(v)))
        }
        other => Err(bad(&format!("reply type byte {other:#04x}"))),
    }
}

/// The flags a write phase's threads share.
#[derive(Default)]
struct Flags {
    /// Writers connected, and writers that had a reply.
    ready: AtomicUsize,
    answered: AtomicUsize,
    /// Set before QEMU is killed: a connection that ends after it ended by the crash.
    crashed: AtomicBool,
    /// Stop writing (set by a writer that failed or exited, and after the crash).
    stop: AtomicBool,
}

/// Sets the stop flag when a writer exits, by any path (a panic included), so nothing waits on a dead writer.
struct StopOnExit<'a>(&'a AtomicBool);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// What one writer did in a write phase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Written {
    sent: u64,
    acked: u64,
    /// A check failed (a wrong reply, or the connection ended before the crash).
    failure: Option<String>,
}

/// One writer's phase: connects, then sends random pipelines and checks every reply until its connection ends (by
/// the crash) or `stop`.
fn write_phase(w: &mut Writer, addr: SocketAddr, mut rng: Rng, flags: &Flags) -> Written {
    let _stop = StopOnExit(&flags.stop);
    let mut out = Written::default();
    let id = w.id;
    let fail = |mut out: Written, what: String| {
        out.failure = Some(format!("writer {id}: {what}"));
        out
    };
    let ended = |out: Written, what: String| {
        if flags.crashed.load(Ordering::Acquire) {
            out
        } else {
            fail(out, format!("connection ended before the crash: {what}"))
        }
    };
    let stream = match redis::connect_served(addr) {
        Ok((s, _)) => s,
        Err(e) => return fail(out, format!("connecting: {e}")),
    };
    let reader = stream.set_read_timeout(Some(REPLY_TIMEOUT)).and_then(|()| stream.try_clone());
    let mut reader = match reader {
        Ok(r) => BufReader::new(r),
        Err(e) => return fail(out, format!("setting up the connection: {e}")),
    };
    let mut stream = stream;
    flags.ready.fetch_add(1, Ordering::AcqRel);
    let mut bigs_left = BIGS;
    let mut entries = Vec::new();
    let mut request = Vec::new();
    while !flags.stop.load(Ordering::Acquire) {
        entries.clear();
        request.clear();
        let depth = if rng.chance(1, 2) { 1 } else { rng.range(2, MAX_DEPTH) };
        for _ in 0..depth {
            let e = w.next_entry(&mut rng, &mut bigs_left);
            // Pending before a byte of it leaves: a command cut off mid-send is never executed, which the prefix
            // rule allows.
            w.send(&e);
            request.extend(w.command(&e));
            entries.push(e);
        }
        out.sent += depth;
        if let Err(e) = stream.write_all(&request) {
            return ended(out, format!("write: {e}"));
        }
        for e in &entries {
            match read_reply(&mut reader) {
                Ok(reply) => match w.answer(e, &reply) {
                    Ok(()) => {
                        if out.acked == 0 {
                            flags.answered.fetch_add(1, Ordering::AcqRel);
                        }
                        out.acked += 1;
                    }
                    Err(m) => return fail(out, m),
                },
                Err(err) if err.kind() == io::ErrorKind::InvalidData => return fail(out, format!("bad reply: {err}")),
                Err(err) => return ended(out, format!("reading a reply: {err}")),
            }
        }
    }
    out
}

/// Totals of a verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Verified {
    keys: usize,
    present: usize,
    unanswered: u64,
    applied: u64,
    /// `CrashNumbers::split`.
    split: u64,
}

/// Reads every key of `writers` (one pipeline of GETs) and resolves each against its model (`KeyModel::resolve`); then
/// checks the cores' shares of the multi-key commands the crash split (`check_shares`).
fn verify(addr: SocketAddr, writers: &mut [Writer], image: &Path) -> std::result::Result<Verified, String> {
    let (mut stream, _) = redis::connect_served(addr)?;
    let mut input = Vec::new();
    for k in writers.iter().flat_map(|w| &w.keys) {
        input.extend(resp(&[b"GET", &k.name]));
    }
    stream.write_all(&input).map_err(|e| format!("sending the GETs: {e}"))?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut v = Verified::default();
    let mut splits = Vec::new();
    for w in writers.iter_mut() {
        let mut observed = Vec::with_capacity(w.keys.len());
        for k in &w.keys {
            let reply =
                read_reply(&mut reader).map_err(|e| format!("GET {}: {e}", String::from_utf8_lossy(&k.name)))?;
            let Reply::Bulk(value) = reply else {
                return Err(format!("GET {} was answered {reply:?}", String::from_utf8_lossy(&k.name)));
            };
            observed.push(value);
        }
        splits.extend(w.split_by(&observed));
        w.unanswered.clear();
        for (k, value) in w.keys.iter_mut().zip(observed) {
            v.unanswered += k.pending.len() as u64;
            v.present += usize::from(value.is_some());
            v.applied += k.resolve(value)? as u64;
            v.keys += 1;
        }
    }
    v.split = splits.len() as u64;
    let seed = disk_seed(image)?;
    let owner = |key: &[u8]| owner_of(seed, key);
    check_owners(&mut stream, &mut reader, owner)?;
    check_shares(&splits, owner)?;
    Ok(v)
}

// ---------------------------------------------------------------------------------------------------------------------
// Boots

/// A core's recovery line (`kv: CPU <c>: WAL recovered <n> records (...) in ...; <t> tables, ...; next sector <s>,
/// LSN <l>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recovery {
    cpu: usize,
    records: u64,
    skipped: u64,
    tables: usize,
    next_sector: u64,
}

fn recoveries(output: &str) -> Vec<Recovery> {
    output
        .lines()
        .filter_map(|l| {
            let cpu = l.split("kv: CPU ").nth(1)?.split(':').next()?.parse().ok()?;
            let records = l.split(RECOVERED).nth(1)?.split(' ').next()?.parse().ok()?;
            let next_sector = l.split("next sector ").nth(1)?.split(',').next()?.parse().ok()?;
            let tables = l.split(" tables, ").next()?.rsplit(' ').next()?.parse().ok()?;
            let skipped = l.split(" records (").nth(1)?.split(' ').next()?.parse().ok()?;
            Some(Recovery { cpu, records, skipped, tables, next_sector })
        })
        .collect()
}

/// How many lines of `output` contain `what`.
fn count(output: &[u8], what: &str) -> usize {
    String::from_utf8_lossy(output).lines().filter(|l| l.contains(what)).count()
}

/// Whether a kill that ended `output` landed inside a flush: some core's last `FLUSH_BEGINS` line has no `FLUSHED`
/// line of that core after it; `Some(true)` if its `FLUSH_COMMITS` line came too (the kill was in the commit).
fn kill_in_flush(output: &[u8]) -> Option<bool> {
    let text = String::from_utf8_lossy(output);
    // Per core: `None` outside a flush, `Some(committing)` inside one.
    let mut state: Vec<Option<bool>> = vec![None; qemu::VM_SMP as usize];
    for line in text.lines() {
        let Some(cpu) = line.split("kv: CPU ").nth(1).and_then(|r| r.split(':').next()?.parse::<usize>().ok()) else {
            continue;
        };
        let Some(s) = state.get_mut(cpu) else { continue };
        if line.contains(FLUSH_OF) && line.ends_with(FLUSH_BEGINS) {
            *s = Some(false);
        } else if line.contains(FLUSH_OF) && line.ends_with(FLUSH_COMMITS) {
            *s = Some(true);
        } else if line.contains(FLUSHED) {
            *s = None;
        }
    }
    state.into_iter().flatten().reduce(|a, b| a || b)
}

/// Whether a kill that ended `output` landed inside a compaction: some core's last `COMPACTION_BEGINS` line has no
/// `COMPACTED` or `COMPACTION_ABANDONED` line of that core after it; `Some(true)` if its `COMPACTION_COMMITS` line
/// came too (the kill was in the commit).
fn kill_in_compaction(output: &[u8]) -> Option<bool> {
    let text = String::from_utf8_lossy(output);
    let mut state: Vec<Option<bool>> = vec![None; qemu::VM_SMP as usize];
    for line in text.lines() {
        let Some(cpu) = line.split("kv: CPU ").nth(1).and_then(|r| r.split(':').next()?.parse::<usize>().ok()) else {
            continue;
        };
        let Some(s) = state.get_mut(cpu) else { continue };
        if line.contains(COMPACTION_OF) && line.contains(COMPACTION_BEGINS) {
            *s = Some(false);
        } else if line.contains(COMPACTION_OF) && line.ends_with(COMPACTION_COMMITS) {
            *s = Some(true);
        } else if line.contains(COMPACTED) || (line.contains(COMPACTION_OF) && line.contains(COMPACTION_ABANDONED)) {
            *s = None;
        }
    }
    state.into_iter().flatten().reduce(|a, b| a || b)
}

/// How many compactions `output` shows begun and committed.
fn compaction_counts(output: &[u8]) -> (usize, usize) {
    let text = String::from_utf8_lossy(output);
    let begun = text.lines().filter(|l| l.contains(COMPACTION_OF) && l.contains(COMPACTION_BEGINS)).count();
    (begun, text.lines().filter(|l| l.contains(COMPACTED)).count())
}

/// The duration a `COMPACTED` line reports (`... in <t> us; table area ...`).
fn compaction_micros(line: &str) -> Option<u64> {
    line.split("; table area").next()?.rsplit(" in ").next()?.strip_suffix(" us")?.trim().parse().ok()
}

/// What an anchored kill waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KillAnchor {
    Flush,
    Compaction,
}

/// The duration a `FLUSHED` line reports (`... in <t> us`).
fn flush_micros(line: &str) -> Option<u64> {
    line.rsplit(" in ").next()?.strip_suffix(" us")?.trim().parse().ok()
}

/// Waits (at most `FLUSH_WAIT`) for the next line of `service` that begins a flush (`FLUSH_BEGINS`) or a compaction
/// (`COMPACTION_BEGINS`), by `anchor`, then for a random part of the last finished one's duration (1 ms before any),
/// so the kill that follows tends to land inside it or its manifest commit. Whether one began.
fn kill_anchor(service: &Service, rng: &mut Rng, anchor: KillAnchor) -> bool {
    let begins = |l: &str| match anchor {
        KillAnchor::Flush => l.contains(FLUSH_OF) && l.ends_with(FLUSH_BEGINS),
        KillAnchor::Compaction => l.contains(COMPACTION_OF) && l.contains(COMPACTION_BEGINS),
    };
    let took = |l: &str| match anchor {
        KillAnchor::Flush => l.contains(FLUSHED).then(|| flush_micros(l)).flatten(),
        KillAnchor::Compaction => l.contains(COMPACTED).then(|| compaction_micros(l)).flatten(),
    };
    let before = String::from_utf8_lossy(&service.output()).lines().filter(|l| begins(l)).count();
    let deadline = Instant::now() + FLUSH_WAIT;
    while Instant::now() < deadline {
        let out = service.output();
        let text = String::from_utf8_lossy(&out);
        if text.lines().filter(|l| begins(l)).count() > before {
            let took = text.lines().rev().find_map(took).unwrap_or(1000);
            thread::sleep(Duration::from_micros(rng.below(took + 1)));
            return true;
        }
        thread::sleep(Duration::from_micros(200));
    }
    false
}

/// Where a boot kill landed, from what the killed boot printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Before any core started its log (and before a format was decided).
    BeforeLogs,
    /// While cores recovered their logs (some had, not all).
    Recovery,
    /// A format (or the end of one) was decided, no superblock write started yet.
    BeforeSuperblocks,
    /// While the superblocks were written.
    Format,
    /// Every core's log started, the server did not listen yet.
    AfterLogs,
    AfterListening,
}

/// The number of `Phase`s.
const PHASES: usize = 6;

impl Phase {
    const ALL: [Phase; PHASES] = [
        Phase::BeforeLogs,
        Phase::Recovery,
        Phase::BeforeSuperblocks,
        Phase::Format,
        Phase::AfterLogs,
        Phase::AfterListening,
    ];

    fn name(self) -> &'static str {
        match self {
            Phase::BeforeLogs => "before the logs",
            Phase::Recovery => "in recovery",
            Phase::BeforeSuperblocks => "before the superblocks",
            Phase::Format => "mid-format",
            Phase::AfterLogs => "after the logs",
            Phase::AfterListening => "after listening",
        }
    }
}

/// Where a kill landed, and how many cores had started their log (formatted or recovered) by then.
fn kill_phase(output: &[u8]) -> (Phase, usize) {
    let started = recoveries(&String::from_utf8_lossy(output)).len();
    let phase = if contains(output, KV_LISTENING.as_bytes()) {
        Phase::AfterListening
    } else if started == qemu::VM_SMP as usize {
        Phase::AfterLogs
    } else if contains(output, SUPERBLOCKS.as_bytes()) {
        Phase::Format
    } else if contains(output, FORMATTING.as_bytes()) || contains(output, RESUMING.as_bytes()) {
        Phase::BeforeSuperblocks
    } else if started > 0 {
        Phase::Recovery
    } else {
        Phase::BeforeLogs
    };
    (phase, started)
}

/// What `format_kill` does after a kill on a disk it is formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormatNext {
    /// The format stopped part way (some cores' superblocks written, not all): the next boot must finish it.
    Partial,
    /// Too early (nothing written, as far as the output shows): again on the same disk, with a longer window.
    Again,
    /// Too late (every log started): again on a fresh disk, with a shorter window.
    FreshDisk,
}

fn after_format_kill(phase: Phase, started: usize) -> FormatNext {
    match phase {
        Phase::Format if started > 0 => FormatNext::Partial,
        Phase::AfterLogs | Phase::AfterListening => FormatNext::FreshDisk,
        _ => FormatNext::Again,
    }
}

/// Whether a disk whose busiest log reached `sectors` is replaced.
fn rotation_due(sectors: u64) -> bool {
    sectors >= ROTATE_AT
}

/// Serial output kept for a failure.
#[derive(Default)]
struct Kept {
    /// The boot before the current one (it wrote and was killed).
    previous: Vec<u8>,
    /// This iteration's last killed boot.
    killed: Option<Vec<u8>>,
    /// The current boot, once it ended.
    current: Option<Vec<u8>>,
}

/// Where a boot kill counts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    /// `at` thousandths of the recovery window after `EARLY`.
    Recovery,
    /// `at` thousandths of the format window after `SUPERBLOCKS` (looked for every ms).
    Format,
}

struct Loop<'a> {
    image: &'a Path,
    boot_timeout: Duration,
    log: &'a Tagged<'a>,
    seed: u64,
    steps: Vec<Step>,
    disk: PersistentImage,
    /// The guests' memtable size in MiB, and block cache in MiB.
    memtable: u32,
    cache: Option<u32>,
    /// Boots on `disk` so far (killed ones included).
    image_boots: usize,
    writers: Vec<Writer>,
    /// The last recovering boot's time from `EARLY` to the marker, and the last format's from `SUPERBLOCKS` to
    /// `WAL_ON` (adjusted by `format_kill`).
    window: Duration,
    format_window: Duration,
    /// A kill stopped a format part way: the next boot must finish it.
    expect_resume: bool,
    iteration: usize,
    current: Option<Service>,
    kept: Kept,
    replayed: [bool; qemu::VM_SMP as usize],
    numbers: CrashNumbers,
}

impl Loop<'_> {
    fn options(&self) -> QemuOptions {
        QemuOptions {
            disk: self.disk.disk(),
            memtable: Some(self.memtable),
            cache: self.cache,
            ..QemuOptions::default()
        }
    }

    fn long(&self) -> bool {
        self.steps.len() >= LONG_RUN
    }

    fn all(&mut self) -> Result<()> {
        let iterations = self.steps.len();
        for i in 0..=iterations {
            self.iteration = i;
            self.kept.killed = None;
            if let Some(at) = self.steps.get(i).and_then(|s| s.boot_kill) {
                if self.image_boots == 0 {
                    self.format_kill()?;
                } else {
                    self.boot_kill(Anchor::Recovery, at)?;
                }
            }
            if i == iterations && self.long() {
                // A long run must have killed a boot in recovery: retry until one lands there.
                let mut rng = Rng::derive(self.seed, i as u64, 2000);
                for _ in 0..KILL_ATTEMPTS {
                    if self.numbers.phases[Phase::Recovery as usize] > 0 {
                        break;
                    }
                    let at = rng.range(100, 900);
                    self.boot_kill(Anchor::Recovery, at)?;
                }
            }
            let (port, sectors) = self.boot()?;
            let v = verify(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), &mut self.writers, &self.disk.path())?;
            self.numbers.unanswered += v.unanswered;
            self.numbers.applied += v.applied;
            self.numbers.split += v.split;
            self.log.line(&format!(
                "e2e: iteration {i}: verified {} keys ({} present): {} unanswered commands, {} of them applied; {} \
                 multi-key ones split between cores",
                v.keys, v.present, v.unanswered, v.applied, v.split
            ));
            let Some(step) = self.steps.get(i).copied() else { break };
            let port = if rotation_due(sectors) { self.rotate(sectors)? } else { port };
            self.write_and_crash(port, step)?;
        }
        if let Some(service) = self.current.take() {
            service.stop();
        }
        self.check_totals()
    }

    /// What the whole run must have shown.
    fn check_totals(&mut self) -> Result<()> {
        let n = &mut self.numbers;
        n.cores_replayed = self.replayed.iter().filter(|r| **r).count();
        if n.cores_replayed != qemu::VM_SMP as usize {
            return Err(format!(
                "only {} of {} cores ever replayed records (the keys did not reach every core's log)",
                n.cores_replayed,
                qemu::VM_SMP
            )
            .into());
        }
        if n.flushes == 0 {
            return Err(format!("no boot flushed a memtable (memtable {} MiB)", self.memtable).into());
        }
        if n.table_replays == 0 {
            return Err("no boot replayed a log on top of recovered tables (manifest + log tail)".into());
        }
        if self.steps.len() >= LONG_RUN {
            if n.flush_kills == 0 {
                return Err("no write kill was anchored on a flush".into());
            }
            if n.in_flush_kills == 0 {
                return Err("no write kill landed inside a flush".into());
            }
            if n.compaction_kills == 0 {
                return Err("no write kill was anchored on a compaction".into());
            }
            if n.in_compaction_kills == 0 {
                return Err("no write kill landed inside a compaction".into());
            }
            if n.in_compaction_commit_kills == 0 {
                return Err("no write kill landed inside a compaction's commit".into());
            }
            if n.split == 0 {
                return Err("no multi-key write was split between cores (`check_shares` checked nothing)".into());
            }
            if n.skip_replays == 0 {
                return Err("no boot skipped log records already in tables (a checkpoint inside a batch)".into());
            }
            if n.max_sector < LOG_SECTORS {
                return Err(
                    format!("no log wrapped (the busiest reached sector {} of {LOG_SECTORS})", n.max_sector).into()
                );
            }
            if n.phases[Phase::Recovery as usize] == 0 {
                return Err("no boot kill landed in recovery".into());
            }
            if n.resumed == 0 {
                return Err("no boot finished an interrupted format (no format kill landed mid-format)".into());
            }
            if n.idle_kills > 0 {
                return Err(format!("{} write kills found no command in flight", n.idle_kills).into());
            }
        }
        Ok(())
    }

    /// Boots and kills the boot `at` thousandths of the anchor's window after its line. Returns where it landed.
    fn boot_kill(&mut self, anchor: Anchor, at: u64) -> Result<(Phase, usize)> {
        let mut service = qemu::spawn_service(self.image, self.options(), self.boot_timeout + BUDGET)?;
        self.image_boots += 1;
        let (line, window, wait) = match anchor {
            Anchor::Recovery => (EARLY, self.window, service.wait_for(EARLY, self.boot_timeout)),
            Anchor::Format => {
                (SUPERBLOCKS, self.format_window, service.wait_for_closely(SUPERBLOCKS, self.boot_timeout))
            }
        };
        if wait != Wait::Found {
            self.kept.killed = Some(service.stop());
            return Err(format!("a boot to kill never printed `{line}` ({wait:?})").into());
        }
        let delay = window * at as u32 / 1000;
        thread::sleep(delay);
        let output = service.crash();
        let (phase, started) = kill_phase(&output);
        self.numbers.boot_kills += 1;
        self.numbers.phases[phase as usize] += 1;
        self.log.line(&format!(
            "e2e: iteration {}: killed a boot {} us after `{line}` ({} us window): {} ({started} of {} cores started)",
            self.iteration,
            delay.as_micros(),
            window.as_micros(),
            phase.name(),
            qemu::VM_SMP
        ));
        self.kept.killed = Some(output);
        Ok((phase, started))
    }

    /// Kills boots on a blank disk until one stops the format part way (at most `KILL_ATTEMPTS`): a kill too early
    /// tries again with twice the window, one too late on a fresh disk with half. The writers' model must be empty
    /// (a fresh disk loses everything).
    fn format_kill(&mut self) -> Result<()> {
        let mut rng = Rng::derive(self.seed, self.iteration as u64, 1000);
        for _ in 0..KILL_ATTEMPTS {
            let (phase, started) = self.boot_kill(Anchor::Format, rng.below(1000))?;
            match after_format_kill(phase, started) {
                FormatNext::Partial => {
                    self.expect_resume = true;
                    return Ok(());
                }
                FormatNext::Again => self.format_window *= 2,
                FormatNext::FreshDisk => {
                    self.format_window = (self.format_window / 2).max(MIN_FORMAT_WINDOW);
                    self.fresh_disk()?;
                }
            }
        }
        self.log.line(&format!("e2e: no kill stopped a format part way in {KILL_ATTEMPTS} attempts"));
        Ok(())
    }

    /// A new blank disk; the writers start from an empty model.
    fn fresh_disk(&mut self) -> Result<()> {
        self.disk = PersistentImage::create()?;
        self.image_boots = 0;
        self.expect_resume = false;
        self.writers = (0..WRITERS).map(Writer::new).collect();
        Ok(())
    }

    /// Boots until the server listens; checks that it formatted a fresh disk, finished a format a kill stopped, and
    /// that every core started its log. Returns the Redis port and the busiest log's next sector.
    fn boot(&mut self) -> Result<(u16, u64)> {
        let start = Instant::now();
        let booted = e2e::boot_timed(
            self.image,
            self.options(),
            self.boot_timeout,
            self.boot_timeout + BUDGET,
            self.log,
            &[EARLY, SUPERBLOCKS, WAL_ON],
        );
        let e2e::Booted { service, redis_port: port, before_marker, .. } = match booted {
            Ok(b) => b,
            Err(f) => {
                self.kept.current = Some(f.output);
                return Err(format!("a reboot failed: {}", f.message).into());
            }
        };
        let took = start.elapsed();
        let first = self.image_boots == 0;
        self.image_boots += 1;
        let output = service.output();
        self.current = Some(service);
        let resumed = contains(&output, RESUMING.as_bytes());
        let formatted = contains(&output, FORMATTING.as_bytes()) || resumed;
        let gap = before_marker[0].unwrap_or(DEFAULT_WINDOW).max(Duration::from_millis(40));
        if !formatted {
            self.window = gap;
        }
        if let (Some(sb), Some(on)) = (before_marker[1], before_marker[2]) {
            self.format_window = sb.saturating_sub(on).max(MIN_FORMAT_WINDOW);
        }
        if !contains(&output, KV_LISTENING.as_bytes()) {
            return Err("the key-value server is not listening after the reboot (see `kv:` in the output)".into());
        }
        if first && !contains(&output, FORMATTING.as_bytes()) {
            return Err("the first boot on a blank disk did not format it".into());
        }
        if std::mem::take(&mut self.expect_resume) && !resumed {
            return Err("a kill stopped a format part way, and the next boot did not finish it".into());
        }
        let lines = recoveries(&String::from_utf8_lossy(&output));
        let mut cpus: Vec<usize> = lines.iter().map(|r| r.cpu).collect();
        cpus.sort_unstable();
        if cpus != (0..qemu::VM_SMP as usize).collect::<Vec<_>>() {
            return Err(format!("recovery lines for CPUs {cpus:?}, expected one per core").into());
        }
        for r in &lines {
            self.replayed[r.cpu] |= r.records > 0;
        }
        self.numbers.resumed += usize::from(resumed);
        self.numbers.recoveries += usize::from(lines.iter().any(|r| r.records > 0));
        let sectors = lines.iter().map(|r| r.next_sector).max().unwrap_or(0);
        self.numbers.max_sector = self.numbers.max_sector.max(sectors);
        let tables: usize = lines.iter().map(|r| r.tables).sum();
        self.numbers.max_tables = self.numbers.max_tables.max(tables);
        self.numbers.table_replays += usize::from(lines.iter().any(|r| r.tables > 0 && r.records > 0));
        self.numbers.skip_replays += usize::from(lines.iter().any(|r| r.skipped > 0));
        self.log.line(&format!(
            "e2e: iteration {}: up in {:.1} s ({} ms from the NVMe line); records replayed per core {:?}; busiest log \
             at sector {sectors}; tables per core {:?}{}",
            self.iteration,
            took.as_secs_f64(),
            gap.as_millis(),
            lines.iter().map(|r| r.records).collect::<Vec<_>>(),
            lines.iter().map(|r| r.tables).collect::<Vec<_>>(),
            if resumed { "; finished an interrupted format" } else { "" }
        ));
        Ok((port, sectors))
    }

    /// Replaces the disk with a fresh one (the busiest log reached `sectors`) and boots on it after `format_kill`; the
    /// writers start over. Returns the new boot's Redis port.
    fn rotate(&mut self, sectors: u64) -> Result<u16> {
        if let Some(service) = self.current.take() {
            service.stop();
        }
        self.log.line(&format!("e2e: a log reached sector {sectors} (of {LOG_SECTORS}): a fresh disk"));
        self.fresh_disk()?;
        self.numbers.rotations += 1;
        self.format_kill()?;
        self.boot().map(|(port, _)| port)
    }

    /// The writers write on the current boot for `step.write`, then QEMU is killed under them.
    fn write_and_crash(&mut self, port: u16, step: Step) -> Result<()> {
        let service = self.current.take().ok_or("no boot to write to")?;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let flags = Flags::default();
        let seed = self.seed;
        let iteration = self.iteration as u64;
        let must_compact = self.memtable <= E2E_MEMTABLE_MIB;
        let (output, results, wrote, anchored) = thread::scope(|s| {
            let flags = &flags;
            let handles: Vec<_> = self
                .writers
                .iter_mut()
                .enumerate()
                .map(|(n, w)| {
                    let rng = Rng::derive(seed, iteration, n as u64);
                    s.spawn(move || write_phase(w, addr, rng, flags))
                })
                .collect();
            // The timer starts once every writer had a reply.
            let deadline = Instant::now() + READY_WAIT;
            while flags.answered.load(Ordering::Acquire) < WRITERS
                && !flags.stop.load(Ordering::Acquire)
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            let start = Instant::now();
            while flags.answered.load(Ordering::Acquire) == WRITERS
                && !flags.stop.load(Ordering::Acquire)
                && start.elapsed() < step.write
            {
                thread::sleep(Duration::from_millis(2));
            }
            // Every iteration compacts: the writers go on until a compaction began.
            let deadline = Instant::now() + COMPACTION_WAIT;
            while must_compact
                && flags.answered.load(Ordering::Acquire) == WRITERS
                && !flags.stop.load(Ordering::Acquire)
                && Instant::now() < deadline
                && compaction_counts(&service.output()).0 == 0
            {
                thread::sleep(Duration::from_millis(10));
            }
            let mut rng = Rng::derive(seed, iteration, 3000);
            let anchor = if rng.chance(COMPACTION_KILL_ODDS.0, COMPACTION_KILL_ODDS.1) {
                KillAnchor::Compaction
            } else {
                KillAnchor::Flush
            };
            let anchored = (rng.chance(FLUSH_KILL_ODDS.0, FLUSH_KILL_ODDS.1) && !flags.stop.load(Ordering::Acquire))
                .then(|| kill_anchor(&service, &mut rng, anchor).then_some(anchor))
                .flatten();
            let wrote = start.elapsed();
            flags.crashed.store(true, Ordering::Release);
            let output = service.crash();
            flags.stop.store(true, Ordering::Release);
            let results: Vec<Written> = handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Written { failure: Some("a writer panicked".into()), ..Written::default() })
                })
                .collect();
            (output, results, wrote, anchored)
        });
        self.numbers.flushes += count(&output, FLUSHED);
        self.numbers.flush_kills += usize::from(anchored == Some(KillAnchor::Flush));
        self.numbers.compaction_kills += usize::from(anchored == Some(KillAnchor::Compaction));
        let in_flush = kill_in_flush(&output);
        self.numbers.in_flush_kills += usize::from(in_flush.is_some());
        self.numbers.in_commit_kills += usize::from(in_flush == Some(true));
        let in_compaction = kill_in_compaction(&output);
        self.numbers.in_compaction_kills += usize::from(in_compaction.is_some());
        self.numbers.in_compaction_commit_kills += usize::from(in_compaction == Some(true));
        let (begun, compacted) = compaction_counts(&output);
        self.numbers.compactions_begun += begun;
        self.numbers.compactions += compacted;
        self.kept.current = Some(output.clone());
        let failures: Vec<&str> = results.iter().filter_map(|r| r.failure.as_deref()).collect();
        if !failures.is_empty() {
            return Err(failures.join("; ").into());
        }
        let ready = flags.ready.load(Ordering::Acquire);
        if ready != WRITERS {
            return Err(format!("only {ready} of {WRITERS} writers connected within {} s", READY_WAIT.as_secs()).into());
        }
        let sent: u64 = results.iter().map(|r| r.sent).sum();
        let acked: u64 = results.iter().map(|r| r.acked).sum();
        if results.iter().any(|r| r.acked == 0) {
            return Err(format!("a writer had no reply within {} s: {results:?}", READY_WAIT.as_secs()).into());
        }
        self.numbers.idle_kills += usize::from(sent == acked);
        self.numbers.sent += sent;
        self.numbers.acked += acked;
        self.log.line(&format!(
            "e2e: iteration {}: wrote {} ms: {acked} commands acknowledged, {} unanswered at the kill{}{}; {} \
             flushes, {begun} compactions begun, {compacted} committed",
            self.iteration,
            wrote.as_millis(),
            sent - acked,
            match anchored {
                Some(KillAnchor::Flush) => " (anchored on a flush)",
                Some(KillAnchor::Compaction) => " (anchored on a compaction)",
                None => "",
            },
            match in_compaction {
                Some(true) => ", inside a compaction's commit",
                Some(false) => ", inside a compaction",
                None => "",
            },
            count(&output, FLUSHED)
        ));
        if begun == 0 && self.memtable <= E2E_MEMTABLE_MIB {
            return Err(format!(
                "iteration {}: no compaction began (memtable {} MiB: every iteration should compact)",
                self.iteration, self.memtable
            )
            .into());
        }
        self.kept.previous = output;
        self.kept.current = None;
        Ok(())
    }

    /// Writes the kept serial output to `target/e2e-crash/` and returns the paths (or why they could not be written).
    fn keep_logs(&mut self) -> String {
        if let Some(service) = self.current.take() {
            self.kept.current = Some(service.stop());
        }
        let dir = target_dir().join(KEPT_LOGS);
        let base = format!("{}-seed{}-iter{}", std::process::id(), self.seed, self.iteration);
        let mut files: Vec<(&str, &[u8])> = Vec::new();
        if !self.kept.previous.is_empty() {
            files.push(("previous-boot", &self.kept.previous));
        }
        if let Some(k) = &self.kept.killed {
            files.push(("killed-boot", k));
        }
        if let Some(c) = &self.kept.current {
            files.push(("this-boot", c));
        }
        let mut paths: Vec<PathBuf> = Vec::new();
        for (what, bytes) in files {
            let path = dir.join(format!("{base}-{what}.log"));
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, bytes)) {
                return format!("(none: writing {}: {e})", path.display());
            }
            paths.push(path);
        }
        if paths.is_empty() {
            return "(none: no boot printed anything)".to_owned();
        }
        paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};

    use super::*;

    fn some(s: &str) -> Value {
        Some(s.as_bytes().to_vec())
    }

    #[test]
    fn ops_apply_as_redis_does() {
        assert_eq!(apply(&None, &Op::Set(b"x".to_vec())), some("x"));
        assert_eq!(apply(&some("y"), &Op::Set(b"x".to_vec())), some("x"));
        assert_eq!(apply(&None, &Op::IncrBy(1)), some("1"));
        assert_eq!(apply(&some("41"), &Op::IncrBy(1)), some("42"));
        assert_eq!(apply(&some("5"), &Op::IncrBy(-7)), some("-2"));
        // Not an integer, or an overflow: unchanged (Redis's error reply).
        assert_eq!(apply(&some("abc"), &Op::IncrBy(1)), some("abc"));
        assert_eq!(apply(&some(&i64::MAX.to_string()), &Op::IncrBy(1)), some(&i64::MAX.to_string()));
        assert_eq!(apply(&None, &Op::Append(b"ab".to_vec())), some("ab"));
        assert_eq!(apply(&some("ab"), &Op::Append(b"c".to_vec())), some("abc"));
        assert_eq!(apply(&some("ab"), &Op::Del), None);
        assert_eq!(apply(&None, &Op::Del), None);
    }

    fn model(acked: Value, pending: &[Op]) -> KeyModel {
        KeyModel { name: b"k".to_vec(), acked, pending: pending.iter().cloned().collect() }
    }

    #[test]
    fn the_acknowledged_state_and_every_prefix_of_the_unanswered_commands_are_accepted() {
        let pending = [Op::Append(b"1,".to_vec()), Op::Set(b"v2".to_vec()), Op::Append(b"3,".to_vec()), Op::Del];
        let m = model(some("v0:"), &pending);
        assert_eq!(m.candidates(), vec![some("v0:"), some("v0:1,"), some("v2"), some("v23,"), None]);
        for (applied, state) in m.candidates().into_iter().enumerate() {
            let mut m = m.clone();
            assert_eq!(m.resolve(state.clone()), Ok(applied));
            // The model becomes what was read, nothing pending.
            assert_eq!(m.acked, state);
            assert!(m.pending.is_empty());
        }
    }

    #[test]
    fn lost_acknowledged_writes_skipped_commands_and_foreign_or_torn_values_are_rejected() {
        let big: Vec<u8> = (0..100_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let m = model(some("v1"), &[Op::Set(b"v2".to_vec()), Op::Append(b"x".to_vec()), Op::Set(big.clone())]);
        let rejected = [
            some("v0"),                            // older than acknowledged
            None,                                  // an acknowledged SET lost entirely
            some("v1x"),                           // the APPEND applied without the SET before it
            some("v3"),                            // never sent
            Some(big[..big.len() / 2].to_vec()),   // torn big value
            Some([big.as_slice(), b"x"].concat()), // big value with a later byte mixed in
        ];
        for observed in rejected {
            let mut m2 = m.clone();
            let e = m2.resolve(observed.clone()).unwrap_err();
            assert!(e.contains("key \"k\" reads"), "{e}");
            assert!(e.contains("3 unanswered"), "{e}");
            assert_eq!(m2, m, "a rejected read leaves the model as it was");
        }
        // Nothing pending: only the acknowledged state.
        let mut m = model(some("7"), &[]);
        assert!(m.resolve(some("6")).is_err());
        assert_eq!(m.resolve(some("7")), Ok(0));
        // Counters: every prefix of INCRBYs, no reordering.
        let mut m = model(some("10"), &[Op::IncrBy(5), Op::IncrBy(-20)]);
        assert!(m.clone().resolve(some("-10")).is_err(), "the second INCRBY without the first");
        assert_eq!(m.resolve(some("-5")), Ok(2));
    }

    #[test]
    fn acks_move_the_acknowledged_state_in_order() {
        let mut m = model(None, &[]);
        m.send(Op::Set(b"a".to_vec()));
        m.send(Op::Append(b"b".to_vec()));
        assert_eq!(m.ack(), Some(Op::Set(b"a".to_vec())));
        assert_eq!(m.acked, some("a"));
        assert_eq!(m.pending.len(), 1);
        // Losing the acked SET is caught, the APPEND may be either way.
        assert!(m.clone().resolve(None).is_err());
        assert!(m.clone().resolve(some("a")).is_ok());
        assert!(m.clone().resolve(some("ab")).is_ok());
        assert_eq!(m.ack(), Some(Op::Append(b"b".to_vec())));
        assert_eq!(m.ack(), None);
    }

    #[test]
    fn a_multi_key_del_resolves_per_key() {
        let mut w = Writer::new(0);
        w.keys[0].acked = some("x");
        w.keys[1].acked = some("y");
        let del = Entry::DelMany(vec![0, 1, 2]);
        w.send(&del);
        assert_eq!(w.command(&del), resp(&[b"DEL", b"w0:s0", b"w0:s1", b"w0:s2"]));
        // Each key on its own: one core applied its part, the other did not.
        assert_eq!(w.keys[0].clone().resolve(None), Ok(1));
        assert_eq!(w.keys[1].clone().resolve(some("y")), Ok(0));
        assert!(w.keys[1].clone().resolve(some("z")).is_err());
        // Acknowledged: the count of present keys, then all gone.
        assert_eq!(w.expected(&del), Reply::Int(2));
        assert!(w.answer(&del, &Reply::Int(3)).unwrap_err().contains("expected Int(2)"));
        w.answer(&del, &Reply::Int(2)).unwrap();
        assert!(w.keys[..3].iter().all(|k| k.acked.is_none() && k.pending.is_empty()));
    }

    #[test]
    fn an_mset_and_an_msetnx_follow_the_model() {
        let mut w = Writer::new(0);
        w.keys[0].acked = some("x");
        let pairs = |v: &str| vec![(0, format!("{v}0").into_bytes()), (1, format!("{v}1").into_bytes())];
        let set = Entry::MSet(pairs("a"));
        assert_eq!(w.command(&set), resp(&[b"MSET", b"w0:s0", b"a0", b"w0:s1", b"a1"]));
        // One that finds a key changes nothing.
        let refused = Entry::MSetNx(pairs("b"), false);
        assert_eq!(w.command(&refused), resp(&[b"MSETNX", b"w0:s0", b"b0", b"w0:s1", b"b1"]));
        let del = Entry::DelMany(vec![0, 1]);
        let taken = Entry::MSetNx(pairs("c"), true);
        for e in [&set, &refused, &del, &taken] {
            w.send(e);
        }
        assert_eq!(w.keys[1].candidates(), [None, some("a1"), None, some("c1")]);
        assert!(w.clone_for_test().answer(&set, &Reply::Int(1)).is_err());
        w.answer(&set, &Reply::Simple("OK".into())).unwrap();
        assert!(w.clone_for_test().answer(&refused, &Reply::Int(1)).is_err());
        w.answer(&refused, &Reply::Int(0)).unwrap();
        w.answer(&del, &Reply::Int(2)).unwrap();
        assert!(w.clone_for_test().answer(&taken, &Reply::Int(0)).is_err());
        w.answer(&taken, &Reply::Int(1)).unwrap();
        assert_eq!((w.keys[0].acked.clone(), w.unanswered.len()), (some("c0"), 0));
    }

    impl Writer {
        fn clone_for_test(&self) -> Writer {
            Writer { id: self.id, keys: self.keys.clone(), version: self.version, unanswered: self.unanswered.clone() }
        }
    }

    /// A crash that keeps some cores' shares of an MSET is fine; one that keeps part of a share is caught, unless what
    /// the keys read leaves it open.
    #[test]
    fn a_torn_share_of_a_multi_key_write_is_caught() {
        let mut w = Writer::new(0);
        let e = Entry::MSet((0..4).map(|k| (k, format!("v{k}").into_bytes())).collect());
        w.send(&Entry::One(3, Op::Set(b"first".to_vec())));
        w.send(&e);
        let names: Vec<Vec<u8>> = w.keys.iter().map(|k| k.name.clone()).collect();
        let owner = |key: &[u8]| names.iter().position(|n| n == key).expect("a writer's key") / 2;
        let observed = |set: [Option<&str>; 4]| -> Vec<Value> {
            let mut all = vec![None; KEYS];
            for (v, s) in all.iter_mut().zip(set) {
                *v = s.and_then(some);
            }
            all
        };
        let check = |w: &Writer, set| {
            let splits = w.split_by(&observed(set));
            (splits.len(), check_shares(&splits, owner))
        };
        assert_eq!(check(&w, [None; 4]), (0, Ok(())));
        assert_eq!(check(&w, [Some("v0"), Some("v1"), Some("v2"), Some("v3")]), (0, Ok(())));
        assert_eq!(check(&w, [Some("v0"), Some("v1"), None, None]), (1, Ok(())));
        assert_eq!(check(&w, [None, None, Some("v2"), Some("v3")]), (1, Ok(())));
        for torn in [[Some("v0"), None, None, None], [Some("v0"), Some("v1"), Some("v2"), Some("first")]] {
            let (n, r) = check(&w, torn);
            assert!(n == 1 && r.unwrap_err().contains("torn"), "{torn:?}");
        }
        // Key 1 deleted after it: absent says nothing about the MSET.
        w.send(&Entry::One(1, Op::Del));
        assert_eq!(check(&w, [Some("v0"), None, None, None]), (1, Ok(())));
    }

    /// Every writer's key has a length `owner_of` hashes, and its constants are `crates/shard`'s; the guest itself is
    /// compared at every verification (`check_owners`).
    #[test]
    fn owner_of_is_the_kernel_s_for_the_writers_keys() {
        let shard = std::fs::read_to_string(crate::workspace_root().join("crates/shard/src/lib.rs")).unwrap();
        assert!(shard.contains("const P0: u64 = 0xa076_1d64_78bd_642f;"));
        assert!(shard.contains("const P1: u64 = 0xe703_7ed1_a0b4_28db;"));
        let superblock = std::fs::read_to_string(crate::workspace_root().join("crates/wal/src/superblock.rs")).unwrap();
        assert!(superblock.contains("b[32..40].copy_from_slice(&self.seed.to_le_bytes());"));
        let mut per_core = [0; qemu::VM_SMP as usize];
        for w in (0..WRITERS).map(Writer::new) {
            w.keys.iter().for_each(|k| per_core[owner_of(7, &k.name)] += 1);
        }
        assert!(per_core.iter().all(|&n| n > 20), "{per_core:?}");
        // The hashes `crates/shard/src/tests.rs` pins for seed 0, routed as `shard::owner` does.
        for (key, hash) in [(&b"abcd"[..], "0x48df_e2b0_9ab5_2113"), (b"0123456789abcdef", "0xc304_e72c_387c_d229")] {
            let pinned = std::fs::read_to_string(crate::workspace_root().join("crates/shard/src/tests.rs")).unwrap();
            assert!(pinned.contains(hash));
            let hash = u64::from_str_radix(&hash[2..].replace('_', ""), 16).unwrap();
            let core = (u64::from((hash >> 24) as u32) * u64::from(qemu::VM_SMP)) >> 32;
            assert_eq!(owner_of(0, key) as u64, core);
        }
    }

    #[test]
    fn replies_are_checked_against_the_model() {
        let mut w = Writer::new(1);
        let c = STRING_KEYS; // the first counter
        w.keys[c].acked = some("10");
        let incr = Entry::One(c, Op::IncrBy(-3));
        assert_eq!(w.command(&incr), resp(&[b"INCRBY", b"w1:c48", b"-3"]));
        assert_eq!(w.command(&Entry::One(c, Op::IncrBy(1))), resp(&[b"INCR", b"w1:c48"]));
        w.send(&incr);
        assert!(w.answer(&incr, &Reply::Int(8)).is_err());
        w.answer(&incr, &Reply::Int(7)).unwrap();
        assert_eq!(w.keys[c].acked, some("7"));
        let app = Entry::One(0, Op::Append(b"12,".to_vec()));
        w.send(&app);
        assert_eq!(w.expected(&app), Reply::Int(3));
        let full = w.answer(&app, &Reply::Error("ERR WAL full".into())).unwrap_err();
        assert!(full.contains("flushes did not release it"), "{full}");
        let del = Entry::One(5, Op::Del);
        assert_eq!(w.expected(&del), Reply::Int(0));
        assert_eq!(w.expected(&Entry::One(5, Op::Set(b"v".to_vec()))), Reply::Simple("OK".into()));
    }

    #[test]
    fn generated_commands_are_unique_per_kind_and_bounded() {
        let mut w = Writer::new(2);
        let mut rng = Rng::new(7);
        let mut bigs_left = BIGS;
        let (mut bigs, mut many, mut values) = (0, 0, std::collections::HashSet::new());
        let mut set_many = [0; 3];
        for _ in 0..20_000 {
            let entry = w.next_entry(&mut rng, &mut bigs_left);
            // Answered at once, so the keys' states are known.
            w.send(&entry);
            let reply = w.expected(&entry);
            w.answer(&entry, &reply).unwrap();
            match entry {
                Entry::MSet(_) | Entry::MSetNx(..) => {
                    let (which, pairs) = match entry {
                        Entry::MSet(p) => (0, p),
                        Entry::MSetNx(p, sets) => {
                            assert_eq!(reply, Reply::Int(i64::from(sets)));
                            (1 + usize::from(sets), p)
                        }
                        _ => unreachable!(),
                    };
                    set_many[which] += 1;
                    assert!((2..=6).contains(&pairs.len()));
                    let distinct: std::collections::HashSet<usize> = pairs.iter().map(|(k, _)| *k).collect();
                    assert_eq!(distinct.len(), pairs.len(), "distinct keys");
                    for (k, v) in pairs {
                        bigs += usize::from(v.len() >= BIG_LEN.0);
                        assert!(kind(k) == Kind::Counter || values.insert(v), "every written value is unique");
                    }
                }
                Entry::DelMany(keys) => {
                    many += 1;
                    assert!((2..=5).contains(&keys.len()));
                    let mut sorted = keys.clone();
                    sorted.sort_unstable();
                    sorted.dedup();
                    assert_eq!(sorted.len(), keys.len(), "distinct keys");
                }
                Entry::One(k, op) => {
                    match (&op, kind(k)) {
                        (Op::Set(v), Kind::Str | Kind::Big) => {
                            bigs += usize::from(v.len() >= BIG_LEN.0);
                            assert!(v.len() <= BIG_LEN.1 + 32);
                        }
                        (Op::Append(_), Kind::Str) | (Op::IncrBy(_), Kind::Counter) | (Op::Del, _) => {}
                        other => panic!("{other:?} on key {k}"),
                    }
                    assert_ne!(op, Op::IncrBy(0));
                    if let Op::Set(v) | Op::Append(v) = op {
                        assert!(values.insert(v), "every written value is unique");
                    }
                }
            }
        }
        assert_eq!(bigs, BIGS, "`BIGS` big values per writer and phase");
        assert!(many > 300, "{many} multi-key DELs");
        assert!(set_many.iter().all(|&n| n > 100), "MSETs, refused and taken MSETNXs: {set_many:?}");
    }

    #[test]
    fn the_rng_is_deterministic_and_in_range() {
        let a: Vec<u64> = (0..5).scan(Rng::new(1), |r, _| Some(r.next())).collect();
        let b: Vec<u64> = (0..5).scan(Rng::new(1), |r, _| Some(r.next())).collect();
        assert_eq!(a, b);
        assert_ne!(Rng::derive(1, 0, 0).next(), Rng::derive(1, 0, 1).next());
        assert_ne!(Rng::derive(1, 0, 1).next(), Rng::derive(1, 1, 0).next());
        let mut r = Rng::new(3);
        let mut seen = [false; 4];
        for _ in 0..1000 {
            let x = r.range(2, 5);
            assert!((2..=5).contains(&x));
            seen[x as usize - 2] = true;
        }
        assert!(seen.iter().all(|s| *s));
    }

    #[test]
    fn schedules_are_reproducible_and_kill_a_boot_at_least_once() {
        assert_eq!(schedule(42, 10), schedule(42, 10));
        assert_ne!(schedule(42, 10), schedule(43, 10));
        assert_eq!(schedule(1, 0), vec![]);
        let mut kills = 0;
        let mut total = 0;
        for seed in 0..500 {
            let steps = schedule(seed, DEFAULT_ITERATIONS);
            assert_eq!(steps.len(), DEFAULT_ITERATIONS);
            assert!(steps.iter().any(|s| s.boot_kill.is_some()), "seed {seed}: no boot kill");
            for s in &steps {
                assert!((WRITE_MS.0..=WRITE_MS.1).contains(&(s.write.as_millis() as u64)));
                assert!(s.boot_kill.is_none_or(|at| at < KILL_SPAN_PERMILLE));
            }
            let long = schedule(seed, 30);
            assert!(long[0].boot_kill.is_some(), "seed {seed}: a long run formats under a kill");
            kills += long.iter().filter(|s| s.boot_kill.is_some()).count();
            total += long.len();
        }
        // About a third of the iterations of long runs.
        assert!((total / 4..total / 2).contains(&kills), "{kills} of {total}");
        // Kills land on both sides of the marker (the span goes past the window).
        let ats: Vec<u64> = (0..200).flat_map(|s| schedule(s, 5)).filter_map(|s| s.boot_kill).collect();
        assert!(ats.iter().any(|&a| a < 200) && ats.iter().any(|&a| a > 1000));
    }

    #[test]
    fn replies_parse_and_cut_ones_are_eof() {
        let mut r: &[u8] = b"+OK\r\n-ERR WAL full\r\n:-12\r\n$3\r\nabc\r\n$-1\r\n$0\r\n\r\n";
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Simple("OK".into()));
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Error("ERR WAL full".into()));
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Int(-12));
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Bulk(some("abc")));
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Bulk(None));
        assert_eq!(read_reply(&mut r).unwrap(), Reply::Bulk(some("")));
        for cut in [&b""[..], b"+O", b":12", b"$5\r\nab", b"$3\r\nabc\r"] {
            let mut r = cut;
            assert_eq!(read_reply(&mut r).unwrap_err().kind(), io::ErrorKind::UnexpectedEof, "{cut:?}");
        }
        for bad in [&b"*1\r\n"[..], b":x\r\n", b"$-2\r\n", b"$1\r\nabc\r\n", b"\n", b"+OK\n", b"\r\n"] {
            let mut r = bad;
            assert_eq!(read_reply(&mut r).unwrap_err().kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
    }

    #[test]
    fn values_are_described_briefly() {
        assert_eq!(describe(&None), "(absent)");
        assert_eq!(describe(&some("ab")), "\"ab\"");
        let long = describe(&Some(vec![b'x'; 1000]));
        assert!(long.starts_with("1000 bytes ") && long.contains("FNV-1a") && long.len() < 120, "{long}");
    }

    #[test]
    fn recovery_lines_and_kernel_strings_match() {
        let out = "[INFO] kv: CPU 0: WAL recovered 12 records (3 skipped: in tables) in 3 batches in 4 ms; 2 tables, \
                   manifest generation 5; next sector 9, LSN 13\n\
                   [INFO] kv: CPU 1: flushed 46 entries (23 KiB) into table Some(1) (10 pages) in 3954 us\n\
                   [INFO] kv: CPU 3: WAL recovered 0 records (0 skipped: in tables) in 0 batches in 1 ms; 0 tables, \
                   manifest generation 0; next sector 0, LSN 1 (padding over a torn batch)\nnoise\n";
        assert_eq!(
            recoveries(out),
            vec![
                Recovery { cpu: 0, records: 12, skipped: 3, tables: 2, next_sector: 9 },
                Recovery { cpu: 3, records: 0, skipped: 0, tables: 0, next_sector: 0 }
            ]
        );
        assert_eq!(count(out.as_bytes(), FLUSHED), 1);
        let begins = "[INFO] kv: CPU 2: flush of table 3 begins\n";
        let commits = "[INFO] kv: CPU 2: flush of table 3 commits\n";
        let done = "[INFO] kv: CPU 2: flushed 5 entries (1 KiB) into table Some(3) (2 pages) in 900 us\n";
        assert_eq!(kill_in_flush(out.as_bytes()), None);
        assert_eq!(kill_in_flush(begins.as_bytes()), Some(false));
        assert_eq!(kill_in_flush(format!("{begins}{commits}").as_bytes()), Some(true));
        assert_eq!(kill_in_flush(format!("{begins}{commits}{done}").as_bytes()), None);
        assert_eq!(kill_in_flush(format!("{begins}{done}{out}").as_bytes()), None);
        let other = "[INFO] kv: CPU 1: flush of table 9 begins\n";
        assert_eq!(kill_in_flush(format!("{other}{begins}{commits}{done}").as_bytes()), Some(false));
        let cb = "[INFO] kv: CPU 1: compaction of L0 into L1 begins (4 tables, 120 pages)\n";
        let cc = "[INFO] kv: CPU 1: compaction of L0 into L1 commits\n";
        let cd = "[INFO] kv: CPU 1: compacted L0 into L1: 4 tables (480 KiB) into 1 tables (300 KiB), 10 older copies \
                  and 2 tombstones dropped, in 4321 us; table area 900/6400 pages, levels 700 pages, L0 1 tables\n";
        let ca = "[INFO] kv: CPU 1: compaction of L0 into L1 abandoned (stale)\n";
        assert_eq!(kill_in_compaction(out.as_bytes()), None);
        assert_eq!(kill_in_compaction(format!("{begins}{commits}").as_bytes()), None);
        assert_eq!(kill_in_compaction(cb.as_bytes()), Some(false));
        assert_eq!(kill_in_compaction(format!("{cb}{cc}").as_bytes()), Some(true));
        assert_eq!(kill_in_compaction(format!("{cb}{cc}{cd}").as_bytes()), None);
        assert_eq!(kill_in_compaction(format!("{cb}{ca}").as_bytes()), None);
        assert_eq!(kill_in_compaction(format!("{cb}{cc}{cd}{cb}").as_bytes()), Some(false));
        // A compaction's lines are not a flush's, and the other way round.
        assert_eq!(kill_in_flush(format!("{cb}{cc}").as_bytes()), None);
        assert_eq!(compaction_counts(format!("{cb}{cc}{cd}{cb}{ca}").as_bytes()), (2, 1));
        assert_eq!(compaction_micros(cd.trim_end()), Some(4321));
        assert_eq!(compaction_micros("kv: CPU 1: compacted L0 into L1"), None);
        let flushed = out.lines().find(|l| l.contains(FLUSHED)).unwrap();
        assert_eq!(flush_micros(flushed), Some(3954));
        assert_eq!(flush_micros("kv: CPU 1: flushed 1 entries"), None);
        let read = |p: &str| std::fs::read_to_string(crate::workspace_root().join(p)).unwrap();
        let wal = read("kernel/src/kv/wal.rs");
        // The parsed words of the kernel's lines (the recovery line's format string spans two source lines).
        assert!(
            wal.contains("\"kv: CPU {c}: WAL recovered {} records ({} skipped: in tables) in {} batches in {} ms; {} ")
        );
        assert!(wal.contains("tables, manifest generation {}; next sector {}, LSN {}{}\","));
        let lsm = read("kernel/src/kv/lsm.rs");
        assert!(lsm.contains(&format!("\"kv: CPU {{}}{FLUSH_OF}{{}}{FLUSH_BEGINS}\"")));
        assert!(lsm.contains(&format!("\"kv: CPU {{}}{FLUSH_OF}{{}}{FLUSH_COMMITS}\"")));
        assert!(lsm.contains(&format!(
            "\"kv: CPU {{}}{COMPACTION_OF}{{level}} into L{{out_level}}{COMPACTION_BEGINS}{{inputs}} tables"
        )));
        assert!(
            lsm.contains(&format!("\"kv: CPU {{}}{COMPACTION_OF}{{level}} into L{{out_level}}{COMPACTION_COMMITS}\""))
        );
        assert!(lsm.contains(&format!(
            "\"kv: CPU {{}}{COMPACTION_OF}{{level}} into L{{out_level}}{COMPACTION_ABANDONED}{{why}})\""
        )));
        assert!(lsm.contains(&format!("\"kv: CPU {{}}{COMPACTED}{{level}} into L{{out_level}}: {{}} tables")));
        assert!(lsm.contains("dropped, in {} us; table area {used}/{total} pages, levels {levels} pages, L0 {l0} \\"));
        assert!(
            lsm.contains("\"kv: CPU {}: flushed {entries} entries ({} KiB) into table {:?} ({table} pages) in {} us\"")
        );
        assert!(wal.contains(&format!("\"{FORMATTING} {{cores}} WAL ranges\"")));
        assert!(wal.contains(RESUMING));
        assert!(wal.contains(&format!("\"{SUPERBLOCKS}{{to_format}} cores\"")));
        assert!(wal.contains(&format!("\"{WAL_ON}{{}} KiB batches")));
        assert!(read("kernel/src/drivers/nvme/storage.rs").contains(&format!("\"nvme: {{}} {EARLY} {{}} entries")));
        assert!(read("kernel/src/net/echo.rs").contains(&format!("\"{KV_LISTENING}{{a}}")));
        // The NVMe line comes before the key-value service starts (the probe is part of `init`).
        assert!(read("kernel/src/lib.rs").contains("drivers::nvme::probe_at_boot();"));
        assert!(read("kernel/src/kv/server.rs").contains("pub const KV_SOCKETS: usize = 16;"));
        const { assert!(WRITERS < 16, "the writers and the verifier fit the sockets") };
        // A log's sectors as the kernel lays it out (`wal::superblock::layout`, ADR 0010): 64 MiB of a 256 MiB range.
        assert_eq!(LOG_SECTORS, 16_384);
    }

    #[test]
    fn kill_phases_are_told_apart() {
        let rec = |c: usize| {
            format!(
                "kv: CPU {c}: WAL recovered 1 records (0 skipped: in tables) in 1 batches in 1 ms; 0 tables, manifest \
                 generation 0; next sector 1, LSN 2\n"
            )
        };
        let phase = |out: String| kill_phase(out.as_bytes());
        assert_eq!(phase("nvme: 4 I/O queue pairs of 64 entries".into()), (Phase::BeforeLogs, 0));
        assert_eq!(phase(rec(0) + &rec(1)), (Phase::Recovery, 2));
        assert_eq!(phase(format!("{FORMATTING} 4 WAL ranges\n")), (Phase::BeforeSuperblocks, 0));
        // Finishing a format: the formatted cores' logs are checked (their lines) before the superblock writes.
        assert_eq!(phase(format!("{RESUMING} (...)\n{}", rec(0))), (Phase::BeforeSuperblocks, 1));
        assert_eq!(phase(format!("{FORMATTING} 4 WAL ranges\n{SUPERBLOCKS}4 cores\n")), (Phase::Format, 0));
        assert_eq!(phase(format!("{FORMATTING} 4 WAL ranges\n{SUPERBLOCKS}4 cores\n{}", rec(0))), (Phase::Format, 1));
        let all: String = (0..4).map(rec).collect();
        assert_eq!(phase(format!("{SUPERBLOCKS}4 cores\n{all}")), (Phase::AfterLogs, 4));
        assert_eq!(phase(format!("{all}{KV_LISTENING}10.0.2.15:6379")), (Phase::AfterListening, 4));
        assert_eq!(Phase::ALL.len(), PHASES);
        assert!(Phase::ALL.iter().enumerate().all(|(i, p)| *p as usize == i));
    }

    #[test]
    fn format_kills_retry_until_a_format_stops_part_way() {
        assert_eq!(after_format_kill(Phase::Format, 1), FormatNext::Partial);
        assert_eq!(after_format_kill(Phase::Format, 3), FormatNext::Partial);
        // No superblock shown written: too early, same disk (a write the output missed makes the next boot resume).
        for p in [Phase::BeforeLogs, Phase::BeforeSuperblocks, Phase::Recovery] {
            assert_eq!(after_format_kill(p, 0), FormatNext::Again, "{p:?}");
        }
        assert_eq!(after_format_kill(Phase::Format, 0), FormatNext::Again);
        // Fully formatted: too late, a fresh disk.
        assert_eq!(after_format_kill(Phase::AfterLogs, 4), FormatNext::FreshDisk);
        assert_eq!(after_format_kill(Phase::AfterListening, 4), FormatNext::FreshDisk);
        assert!(!rotation_due(ROTATE_AT - 1));
        assert!(rotation_due(ROTATE_AT));
    }

    /// One RESP request (an array of bulk strings), `None` when the connection ends or stalls.
    fn read_command(r: &mut impl BufRead) -> Option<Vec<Vec<u8>>> {
        let mut line = Vec::new();
        r.read_until(b'\n', &mut line).ok()?;
        let n: usize = std::str::from_utf8(line.strip_prefix(b"*")?.strip_suffix(b"\r\n")?).ok()?.parse().ok()?;
        let mut args = Vec::new();
        for _ in 0..n {
            line.clear();
            r.read_until(b'\n', &mut line).ok()?;
            let len: usize = std::str::from_utf8(line.strip_prefix(b"$")?.strip_suffix(b"\r\n")?).ok()?.parse().ok()?;
            let mut a = vec![0; len + 2];
            r.read_exact(&mut a).ok()?;
            a.truncate(len);
            args.push(a);
        }
        Some(args)
    }

    type Store = std::sync::Arc<std::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>>;

    /// What the fake server does wrong, or how its crash looks, once it answered `answer` commands.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        /// Applies up to `swallow` more commands without answering (as long as they come within 50 ms), then crashes:
        /// a crash after the log write but before the reply.
        Swallow,
        /// Keeps answering until a command named so (`SET` also stands for APPEND, `INCR` for INCRBY) that changes
        /// the key (a single-key DEL only of a present string key), answers it without applying it, then crashes:
        /// an acknowledged write lost.
        ///
        /// `MSET`: only its first key is lost, the others are applied.
        LoseNext(&'static str),
        /// Keeps answering until an MSET (or an MSETNX that sets its keys) comes with two keys of one core and a key of
        /// another (`owner_of` with `SEED`), applies it without its first key of that share (`true`: torn) or without
        /// that whole share (`false`: a crash that kept the other cores' logs only), then crashes with no reply.
        PartOfMSet(bool),
        /// Like `Swallow`, but skips the first swallowed SET or APPEND and applies the later ones: a later command
        /// applied without an earlier one (`reordered` is set when a later APPEND on that key was applied and no SET
        /// or DEL of it came after the skip, which would hide it).
        Skip,
        /// Answers the next command with this error.
        Error(&'static str),
        /// Applies the next command, sets `crashed`, sends only part of its reply and closes.
        CutReply,
        /// Keeps answering until a SET comes; sets `crashed`, answers it in full without applying it, and closes:
        /// a reply read after the crash flag still counts as acknowledged.
        AckAfterCrash,
    }

    /// The hash seed of the `PartOfMSet` runs.
    const SEED: u64 = 0x5EED;

    /// Applies one command to `m` and returns its reply.
    fn exec(m: &mut HashMap<Vec<u8>, Vec<u8>>, args: &[Vec<u8>]) -> Vec<u8> {
        match args[0].as_slice() {
            b"SET" => {
                m.insert(args[1].clone(), args[2].clone());
                b"+OK\r\n".to_vec()
            }
            b"INCR" | b"INCRBY" => {
                let by: i64 = args.get(2).map_or(1, |a| std::str::from_utf8(a).unwrap().parse().unwrap());
                let now: i64 = m.get(&args[1]).map_or(0, |v| std::str::from_utf8(v).unwrap().parse().unwrap());
                m.insert(args[1].clone(), (now + by).to_string().into_bytes());
                format!(":{}\r\n", now + by).into_bytes()
            }
            b"APPEND" => {
                let v = m.entry(args[1].clone()).or_default();
                v.extend_from_slice(&args[2]);
                format!(":{}\r\n", v.len()).into_bytes()
            }
            b"DEL" => format!(":{}\r\n", args[1..].iter().filter(|k| m.remove(*k).is_some()).count()).into_bytes(),
            b"MSET" | b"MSETNX" => {
                let nx = args[0] == b"MSETNX";
                if nx && args[1..].iter().step_by(2).any(|k| m.contains_key(k)) {
                    return b":0\r\n".to_vec();
                }
                m.extend(args[1..].as_chunks::<2>().0.iter().map(|[k, v]| (k.clone(), v.clone())));
                if nx { b":1\r\n".to_vec() } else { b"+OK\r\n".to_vec() }
            }
            other => panic!("{other:?}"),
        }
    }

    /// The fake's name for a command (`Fault::LoseNext`).
    fn family(name: &[u8]) -> &'static str {
        match name {
            b"SET" | b"APPEND" => "SET",
            b"INCR" | b"INCRBY" => "INCR",
            b"DEL" => "DEL",
            b"MSET" => "MSET",
            _ => "?",
        }
    }

    /// FIN, then reads until the writer closes: closing with its later commands unread would send a reset, which may
    /// discard the last replies before the writer reads them.
    fn finish_replies(s: &mut TcpStream) {
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut sink = [0u8; 4096];
        while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
    }

    /// A RESP server on the host with the commands the writers use, over a map shared with the test; after `answer`
    /// replies it acts out `fault`, sets `crashed` (when it crashes) and closes.
    fn fake_server(
        answer: usize,
        swallow: usize,
        fault: Fault,
        store: Store,
        crashed: &'static AtomicBool,
        reordered: std::sync::Arc<AtomicBool>,
    ) -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_nodelay(true).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut served = 0;
            let mut swallowed = 0;
            let mut skipped: Option<Vec<u8>> = None;
            let mut masked = false;
            let mut applied_after = false;
            while let Some(args) = read_command(&mut r) {
                if args[0] == b"PING" {
                    s.write_all(b"+PONG\r\n").unwrap();
                    continue;
                }
                served += 1;
                let mut m = store.lock().unwrap();
                if served <= answer {
                    let reply = exec(&mut m, &args);
                    drop(m);
                    s.write_all(&reply).unwrap();
                    continue;
                }
                match fault {
                    Fault::LoseNext(f) => {
                        let present = m.contains_key(&args[1]);
                        let changes = match family(&args[0]) {
                            "DEL" => args.len() == 2 && present && args[1].windows(2).any(|w| w == b":s"),
                            other => other == f,
                        };
                        if family(&args[0]) == f && changes {
                            let before = m.get(&args[1]).cloned();
                            let reply = exec(&mut m, &args);
                            match before {
                                Some(v) => m.insert(args[1].clone(), v),
                                None => m.remove(&args[1]),
                            };
                            drop(m);
                            crashed.store(true, Ordering::Release);
                            s.write_all(&reply).unwrap();
                            finish_replies(&mut s);
                            return;
                        }
                        let reply = exec(&mut m, &args);
                        drop(m);
                        s.write_all(&reply).unwrap();
                    }
                    Fault::PartOfMSet(torn) => {
                        let sets = args[0] == b"MSET"
                            || args[0] == b"MSETNX" && args[1..].iter().step_by(2).all(|k| !m.contains_key(k));
                        let core = |k: &[u8]| owner_of(SEED, k);
                        let keys: Vec<&[u8]> = args[1..].iter().step_by(2).map(Vec::as_slice).collect();
                        let of = |c: usize| keys.iter().filter(|k| core(k) == c).count();
                        // The first key whose core has more of them, of a command over several cores. No value
                        // stands for "not applied" too (a counter's might, by chance: strings only).
                        let share = keys.iter().find(|k| (2..keys.len()).contains(&of(core(k))));
                        if let Some(&lost) =
                            share.filter(|_| sets && keys.iter().all(|k| !k.windows(2).any(|w| w == b":n")))
                        {
                            for pair in args[1..].chunks(2) {
                                let gone = if torn { pair[0] == lost } else { core(&pair[0]) == core(lost) };
                                if !gone {
                                    m.insert(pair[0].clone(), pair[1].clone());
                                }
                            }
                            drop(m);
                            crashed.store(true, Ordering::Release);
                            finish_replies(&mut s);
                            return;
                        }
                        let reply = exec(&mut m, &args);
                        drop(m);
                        s.write_all(&reply).unwrap();
                    }
                    Fault::AckAfterCrash => {
                        if args[0] == b"SET" {
                            drop(m);
                            crashed.store(true, Ordering::Release);
                            s.write_all(b"+OK\r\n").unwrap();
                            finish_replies(&mut s);
                            return;
                        }
                        let reply = exec(&mut m, &args);
                        drop(m);
                        s.write_all(&reply).unwrap();
                    }
                    Fault::Error(e) => {
                        drop(m);
                        s.write_all(format!("-{e}\r\n").as_bytes()).unwrap();
                        // The writer fails and closes; the next read ends the loop.
                    }
                    Fault::CutReply => {
                        let reply = exec(&mut m, &args);
                        drop(m);
                        crashed.store(true, Ordering::Release);
                        s.write_all(&reply[..reply.len() - 3]).unwrap();
                        let _ = s.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    Fault::Swallow | Fault::Skip => {
                        let write = matches!(args[0].as_slice(), b"SET" | b"APPEND");
                        if fault == Fault::Skip && skipped.is_none() && write {
                            skipped = Some(args[1].clone());
                        } else if let Some(k) = &skipped {
                            // A SET, MSET or DEL of the key after the skip hides it (legitimately: any prefix ends
                            // there).
                            let touches = args[1..].contains(k);
                            if touches && matches!(args[0].as_slice(), b"SET" | b"DEL" | b"MSET" | b"MSETNX") {
                                masked = true;
                                applied_after = false;
                            }
                            applied_after |= touches && args[0] == b"APPEND" && !masked;
                            exec(&mut m, &args);
                        } else {
                            exec(&mut m, &args);
                        }
                        drop(m);
                        swallowed += 1;
                        if swallowed == 1 {
                            s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
                        }
                        if swallowed >= swallow {
                            break;
                        }
                    }
                }
            }
            reordered.store(applied_after, Ordering::Release);
            crashed.store(true, Ordering::Release);
            let _ = s.shutdown(std::net::Shutdown::Both);
        });
        addr
    }

    /// What `phase_against_fake` saw.
    struct FakeRun {
        written: Written,
        verified: std::result::Result<Verified, String>,
        /// The multi-key commands seen split, and the check of the cores' shares.
        splits: usize,
        shares: std::result::Result<(), String>,
        /// Commands without an answer, and those among them that change no key (a refused MSETNX).
        unanswered: u64,
        idle: u64,
        reordered: bool,
    }

    /// One write phase against `fake_server`, then every key resolved against the server's map.
    fn phase_against_fake(seed: u64, answer: usize, swallow: usize, fault: Fault) -> FakeRun {
        let store = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let flags: &'static Flags = Box::leak(Box::default());
        let reordered = std::sync::Arc::new(AtomicBool::new(false));
        let addr = fake_server(answer, swallow, fault, store.clone(), &flags.crashed, reordered.clone());
        let mut w = Writer::new(0);
        let written = write_phase(&mut w, addr, Rng::new(seed), flags);
        let m = store.lock().unwrap();
        let mut v = Verified::default();
        let observed: Vec<Value> = w.keys.iter().map(|k| m.get(&k.name).cloned()).collect();
        let splits = w.split_by(&observed);
        let shares = check_shares(&splits, |k| owner_of(SEED, k));
        let unanswered = w.unanswered.len() as u64;
        let idle = w.unanswered.iter().filter(|e| e.ops().is_empty()).count() as u64;
        let result = w.keys.iter_mut().try_for_each(|k| {
            v.unanswered += k.pending.len() as u64;
            v.applied += k.resolve(m.get(&k.name).cloned())? as u64;
            Ok::<_, String>(())
        });
        FakeRun {
            written,
            verified: result.map(|()| v),
            splits: splits.len(),
            shares,
            unanswered,
            idle,
            reordered: reordered.load(Ordering::Acquire),
        }
    }

    #[test]
    fn a_write_phase_cut_by_a_crash_resolves() {
        let mut applied = 0;
        for seed in 0..20 {
            let run = phase_against_fake(seed, 300, 5, Fault::Swallow);
            let w = &run.written;
            assert_eq!(w.failure, None, "seed {seed}");
            assert_eq!(w.acked, 300);
            assert!(w.sent > 300);
            let v = run.verified.unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            // Every unanswered command is pending on each key it changes (a multi-key one on several).
            assert_eq!(run.unanswered, w.sent - w.acked, "seed {seed}");
            assert!(v.unanswered >= run.unanswered - run.idle, "seed {seed}: {v:?}");
            applied += v.applied;
        }
        // The swallowed commands the server applied were found applied.
        assert!(applied >= 20, "{applied}");
    }

    #[test]
    fn every_kind_of_lost_acknowledged_write_is_caught() {
        for fault in ["SET", "DEL", "INCR", "MSET"].map(Fault::LoseNext) {
            for seed in 0..20 {
                let run = phase_against_fake(seed, 100 + 13 * seed as usize, 0, fault);
                assert_eq!(run.written.failure, None, "{fault:?} seed {seed}");
                let e = run.verified.expect_err(&format!("{fault:?} seed {seed}: the loss went unnoticed"));
                assert!(e.contains("reads"), "{e}");
            }
        }
    }

    /// An unanswered MSET or MSETNX in a real pipeline, cut by a crash: a core's share kept only in part is caught (each
    /// key on its own is fine: only the shares tell), whole shares of some cores are not an error.
    #[test]
    fn a_share_kept_in_part_is_caught_and_whole_ones_are_not() {
        for seed in 0..20 {
            for torn in [true, false] {
                let run = phase_against_fake(seed, 50 + 7 * seed as usize, 0, Fault::PartOfMSet(torn));
                assert_eq!(run.written.failure, None, "seed {seed}");
                run.verified.unwrap_or_else(|e| panic!("seed {seed} torn {torn}: {e}"));
                assert_eq!(run.splits, 1, "seed {seed} torn {torn}");
                match run.shares {
                    Err(e) if torn => assert!(e.contains("torn"), "{e}"),
                    r => assert_eq!((r, torn), (Ok(()), false), "seed {seed}"),
                }
            }
        }
    }

    /// An acknowledged MSET must be there on every key: gone whole, on one core or on one key, it is a lost write; so
    /// is an acknowledged MSETNX's.
    #[test]
    fn a_lost_acknowledged_mset_is_caught() {
        let pairs: Vec<(usize, Vec<u8>)> = (0..4).map(|k| (k, format!("v{k}").into_bytes())).collect();
        for (e, reply) in
            [(Entry::MSet(pairs.clone()), Reply::Simple("OK".into())), (Entry::MSetNx(pairs, true), Reply::Int(1))]
        {
            let mut w = Writer::new(0);
            w.send(&e);
            w.answer(&e, &reply).unwrap();
            for lost in 0..1usize << 4 {
                let caught = (0..4).filter(|k| {
                    let value = if lost & 1 << k != 0 { None } else { some(&format!("v{k}")) };
                    w.keys[*k].clone().resolve(value).is_err()
                });
                assert_eq!(caught.count(), lost.count_ones() as usize, "{e:?}: lost keys {lost:#b}");
            }
        }
    }

    #[test]
    fn a_later_command_applied_without_an_earlier_one_is_caught() {
        let mut reordered = 0;
        for seed in 0..60 {
            let run = phase_against_fake(seed, 100 + 7 * seed as usize, 30, Fault::Skip);
            assert_eq!(run.written.failure, None, "seed {seed}");
            if run.reordered {
                reordered += 1;
                assert!(run.verified.is_err(), "seed {seed}: a skipped command went unnoticed");
            }
        }
        assert!(reordered >= 3, "only {reordered} runs applied a later APPEND after a skipped write");
    }

    #[test]
    fn wal_error_replies_fail_the_writer_with_a_hint() {
        let run = phase_against_fake(1, 50, 0, Fault::Error("ERR WAL full"));
        let f = run.written.failure.unwrap();
        assert!(f.contains("WAL full") && f.contains("flushes did not release it"), "{f}");
        let run = phase_against_fake(2, 50, 0, Fault::Error("ERR WAL I/O error"));
        let f = run.written.failure.unwrap();
        assert!(f.contains("I/O error") && f.contains("the guest's log hit an I/O error"), "{f}");
        assert_eq!(run.written.acked, 50);
    }

    #[test]
    fn a_reply_cut_by_the_crash_leaves_its_command_unanswered() {
        for seed in 0..10 {
            let run = phase_against_fake(seed, 80 + seed as usize, 0, Fault::CutReply);
            assert_eq!(run.written.failure, None, "seed {seed}");
            assert_eq!(run.written.acked, 80 + seed);
            let v = run.verified.unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            assert!(run.unanswered >= 1, "seed {seed}: the cut command is pending");
            assert!(v.unanswered >= run.unanswered - run.idle, "seed {seed}: {v:?}");
        }
    }

    #[test]
    fn a_reply_read_after_the_crash_flag_is_acknowledged_and_its_loss_caught() {
        for seed in 0..10 {
            let run = phase_against_fake(seed, 60, 0, Fault::AckAfterCrash);
            assert_eq!(run.written.failure, None, "seed {seed}");
            assert!(run.written.acked > 60, "seed {seed}: the SET's reply counted");
            assert!(run.verified.is_err(), "seed {seed}: the SET answered, then lost, went unnoticed");
        }
    }

    #[test]
    fn a_connection_that_ends_before_the_crash_fails_the_writer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0; 14];
            s.read_exact(&mut buf).unwrap();
            s.write_all(b"+PONG\r\n").unwrap();
            // Closes without a crash.
        });
        let flags = Flags::default();
        let mut w = Writer::new(0);
        let out = write_phase(&mut w, addr, Rng::new(1), &flags);
        assert!(out.failure.as_deref().is_some_and(|f| f.contains("ended before the crash")), "{out:?}");
        assert!(flags.stop.load(Ordering::Acquire), "a writer that exits stops the others");
    }
}
