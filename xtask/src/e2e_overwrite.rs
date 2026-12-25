//! `cargo xtask e2e`'s long overwrite run (roadmap 7.4b-i): compaction keeps the disk from filling while the live data
//! fits. The release image boots on a private persistent NVMe image of `IMAGE_SIZE` (a smaller range per core than the
//! other checks', so the run fills a core's table area many times over in seconds; the guest's flush commands not
//! passed on to the host, `qemu::NvmeDisk::PersistentNoHostFlush`: the run measures space, not durability), with the
//! write-ahead log on and a 1 MiB memtable. `WRITERS` raw clients overwrite a fixed key set, about `LIVE_PERCENT` % of
//! each core's table area (the keys hash over the cores), round after round of fresh `VALUE_LEN`-byte values, until
//! every core flushed `PASSES` times its table area in tables (summed from its `flushed ... (<n> pages)` lines; the
//! writers stop part way through a round once it did). Every reply must be `+OK` (an `-ERR disk full` fails the run),
//! no core may print that its table area is full, and every compaction line (`compacted ...; table area <used>/<total>
//! pages, levels <p> pages, ...`) must show the levels below L0 within `live · 3/2 + 2 · T` pages (`live`: a core's
//! share of the key set with `SHARE_SLACK`; `T`: the area's target table pages). At the end a sample of keys reads back
//! as its last value. The numbers (rounds, flushed and compacted pages, the worst levels-to-live ratio, the most pages
//! used, the time) are logged.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::{
    Result,
    e2e::{self, Tagged},
    qemu::{self, PersistentImage, QemuOptions, contains},
    redis::{Check, connect_served, exchange, resp},
};

/// The NVMe image: 64 MiB per core, so a core's range is 1 MiB of header, 1 MiB of manifest, 16 MiB of log and
/// `AREA_PAGES` of tables (`wal::superblock::layout`). (A 48 MiB range was slower per byte written: more compaction
/// per flush with L0 a larger share of the area.)
const IMAGE_SIZE: u64 = (64 << 20) * qemu::VM_SMP as u64;
/// A core's table area in 4 KiB pages, as the kernel lays out a range of `IMAGE_SIZE / VM_SMP`.
const AREA_PAGES: u64 = ((64 - 1 - 1 - 16) << 20) / PAGE;
const PAGE: u64 = 4096;
/// The guests' memtable size in MiB.
const MEMTABLE_MIB: u32 = 1;
/// The target table size of a core's area (`lsm::LevelConfig::for_area`: an area's 128th, 16-16384 pages): the
/// bound allows two target tables over 1.5x the live data, as 7.4a states it.
const TARGET_PAGES: u64 = {
    let t = AREA_PAGES / 128;
    if t < 16 {
        16
    } else if t > 16384 {
        16384
    } else {
        t
    }
};
/// The key set's share of the table areas, in percent.
const LIVE_PERCENT: u64 = 40;
/// A core's share of the hashed keys is taken as its even share times this, in percent (the hash spreads thousands
/// of keys within a few percent).
const SHARE_SLACK: u64 = 110;
/// Each value's length; key and value of an entry fill about a page of a table this way.
const VALUE_LEN: usize = 4000;
/// How many times every core's table area must have been flushed.
const PASSES: u64 = 3;
/// Writer connections (of the kernel's 16 sockets: a connection's throughput is bounded by its window over the round
/// trip, durable replies included), and SETs per pipeline.
const WRITERS: usize = 12;
const PIPELINE: usize = 64;
/// One key in this many is read back at the end.
const SAMPLE: usize = 7;
/// QEMU's lifetime past the boot timeout.
const BUDGET: Duration = Duration::from_secs(240);
/// The run fails past this.
const RUN_LIMIT: Duration = Duration::from_secs(180);
/// The kernel's lines (`kernel/src/kv/lsm.rs`): after a flush, after a compaction, when the table area is full.
const FLUSHED: &str = ": flushed ";
const COMPACTED: &str = ": compacted L";
const AREA_FULL: &str = ": the table area is full";

/// What the run counted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OverwriteNumbers {
    pub keys: usize,
    pub rounds: u32,
    /// SETs acknowledged.
    pub sets: u64,
    /// Table pages flushed and compactions committed, over the cores.
    pub flushed_pages: u64,
    pub compactions: usize,
    /// The most pages below L0 of a core over its estimated live pages, and the most table-area pages a core used.
    pub worst: f64,
    pub max_used: u64,
    pub elapsed: Duration,
}

/// One line of the run's numbers.
pub fn summary(n: &OverwriteNumbers) -> String {
    format!(
        "overwrite run: {} keys ({LIVE_PERCENT} % of {} table pages per core), {} rounds, {} SETs, {} MiB of tables \
         flushed, {} compactions, worst {:.2}x live below L0 (bound 1.5x + {} pages), at most {} of {} pages used, \
         {:.1} s",
        n.keys,
        AREA_PAGES,
        n.rounds,
        n.sets,
        (n.flushed_pages * PAGE) >> 20,
        n.compactions,
        n.worst,
        2 * TARGET_PAGES,
        n.max_used,
        AREA_PAGES,
        n.elapsed.as_secs_f64()
    )
}

/// A core's figures from its lines so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Core {
    flushed_pages: u64,
    /// Time the core's flushes and compactions took, in us (from their lines).
    flush_us: u64,
    compact_us: u64,
    compactions: usize,
    /// The most pages below L0 and the most pages used any compaction line showed, and the area's total.
    max_levels: u64,
    max_used: u64,
    total: u64,
}

/// Per core: what its `FLUSHED` and `COMPACTED` lines add up to.
fn cores(output: &str) -> Vec<Core> {
    let mut cores = vec![Core::default(); qemu::VM_SMP as usize];
    for line in output.lines() {
        let Some(cpu) = line.split("kv: CPU ").nth(1).and_then(|r| r.split(':').next()?.parse::<usize>().ok()) else {
            continue;
        };
        let Some(c) = cores.get_mut(cpu) else { continue };
        if line.contains(FLUSHED) {
            if let Some(p) = line.rsplit(" pages)").nth(1).and_then(|r| r.rsplit('(').next()?.parse::<u64>().ok()) {
                c.flushed_pages += p;
            }
            c.flush_us += micros(line.rsplit(" in ").next().unwrap_or(""));
        } else if line.contains(COMPACTED)
            && let Some((used, total, levels)) = compacted(line)
        {
            c.compactions += 1;
            c.compact_us +=
                micros(line.split("; table area").next().and_then(|l| l.rsplit(" in ").next()).unwrap_or(""));
            c.max_levels = c.max_levels.max(levels);
            c.max_used = c.max_used.max(used);
            c.total = total;
        }
    }
    cores
}

/// `<t> us` as `t` (0 if it is not that).
fn micros(s: &str) -> u64 {
    s.trim().strip_suffix(" us").and_then(|t| t.parse().ok()).unwrap_or(0)
}

/// A `COMPACTED` line's `table area <used>/<total> pages, levels <p> pages`.
fn compacted(line: &str) -> Option<(u64, u64, u64)> {
    let area = line.split("table area ").nth(1)?;
    let (used, rest) = area.split_once('/')?;
    let total = rest.split(' ').next()?;
    let levels = area.split("levels ").nth(1)?.split(' ').next()?;
    Some((used.parse().ok()?, total.parse().ok()?, levels.parse().ok()?))
}

/// The value of key `i` in `round`: names both, so a stale or mixed read never matches.
fn value(i: usize, round: u32) -> Vec<u8> {
    let mut v = format!("ow:{i}:{round}:").into_bytes();
    v.resize(VALUE_LEN, b'a' + (round % 26) as u8);
    v
}

fn key(i: usize) -> Vec<u8> {
    format!("ow:{i}").into_bytes()
}

/// Keys for `LIVE_PERCENT` % of every core's table area (an entry takes about its key and value in a table).
fn key_count() -> usize {
    let per_entry = (VALUE_LEN + key(99_999).len()) as u64;
    (AREA_PAGES * PAGE * LIVE_PERCENT / 100 / per_entry * u64::from(qemu::VM_SMP)) as usize
}

/// A core's live pages as the bound counts them: its even share of the key set, with `SHARE_SLACK`.
fn live_pages(keys: usize) -> u64 {
    let bytes = keys as u64 * (VALUE_LEN + key(keys).len()) as u64;
    (bytes / u64::from(qemu::VM_SMP) * SHARE_SLACK / 100).div_ceil(PAGE)
}

/// The most pages below L0 a core may hold for `live` live pages.
fn bound(live: u64) -> u64 {
    live * 3 / 2 + 2 * TARGET_PAGES
}

/// One writer's SETs of `keys` in `round`, in pipelines, until `done` is set; how many of `keys` (a prefix) it set.
fn write_round(addr: SocketAddr, keys: &[usize], round: u32, done: &AtomicBool) -> Check<usize> {
    // A new connection each round: proven served first (right after the last round's closes a connect may be reset).
    let (mut s, _) = connect_served(addr)?;
    let mut set = 0;
    for chunk in keys.chunks(PIPELINE) {
        if done.load(Ordering::Acquire) {
            break;
        }
        let input: Vec<u8> = chunk.iter().flat_map(|&i| resp(&[b"SET", &key(i), &value(i, round)])).collect();
        let want = b"+OK\r\n".repeat(chunk.len());
        let got = exchange(&mut s, &input, want.len())?;
        if got != want {
            let at = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
            let reply = String::from_utf8_lossy(&got[at..]);
            return Err(format!("round {round}: a SET was answered {:?}", reply.lines().next().unwrap_or("")));
        }
        set += chunk.len();
    }
    Ok(set)
}

/// Every `SAMPLE`th key reads back as its value of the round `last` says it was last set in.
fn verify(addr: SocketAddr, last: &[u32]) -> Check<()> {
    let mut input = Vec::new();
    let mut want = Vec::new();
    for i in (0..last.len()).step_by(SAMPLE) {
        input.extend(resp(&[b"GET", &key(i)]));
        want.extend(format!("${VALUE_LEN}\r\n").into_bytes());
        want.extend(value(i, last[i]));
        want.extend_from_slice(b"\r\n");
    }
    let (mut s, _) = connect_served(addr)?;
    let got = exchange(&mut s, &input, want.len())?;
    if got != want {
        let at = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
        return Err(format!("a key read back differently after the run (byte {at} of the replies)"));
    }
    Ok(())
}

/// Runs the check (module docs) on `image` (the release kernel); `cache`: the guests' block cache (`--cache`).
pub fn run(image: &Path, boot_timeout: Duration, cache: Option<u32>, log: &Tagged) -> Result<OverwriteNumbers> {
    let disk = PersistentImage::create_sized(IMAGE_SIZE)?;
    let opts = QemuOptions {
        disk: disk.disk_without_host_flushes(),
        memtable: Some(MEMTABLE_MIB),
        cache,
        ..QemuOptions::default()
    };
    let (service, _, port) = e2e::boot(image, opts, boot_timeout, boot_timeout + BUDGET, log)?;
    let result = overwrite(&service, port, log);
    let output = service.stop();
    match result {
        Ok(mut n) => {
            let text = String::from_utf8_lossy(&output);
            if let Err(e) = check(&text, &mut n) {
                log.line("e2e: overwrite: QEMU output:");
                log.block(&output);
                return Err(format!("overwrite: {e}").into());
            }
            Ok(n)
        }
        Err(e) => {
            log.line("e2e: overwrite: QEMU output:");
            log.block(&output);
            Err(format!("overwrite: {e}").into())
        }
    }
}

/// The writes and the final reads; what the lines show is checked by `check`.
fn overwrite(service: &qemu::Service, port: u16, log: &Tagged) -> Check<OverwriteNumbers> {
    if !contains(&service.output(), b"kv: listening on ") {
        return Err("the key-value server is not listening (see `kv:` in the output)".into());
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let keys = key_count();
    let all: Vec<usize> = (0..keys).collect();
    let parts: Vec<&[usize]> = all.chunks(keys.div_ceil(WRITERS)).collect();
    let start = Instant::now();
    let mut n = OverwriteNumbers { keys, ..OverwriteNumbers::default() };
    let goal = PASSES * AREA_PAGES;
    // The round each key was last set in.
    let mut last = vec![0u32; keys];
    let done = AtomicBool::new(false);
    let reached = |text: &str| cores(text).iter().all(|c| c.flushed_pages >= goal);
    loop {
        let round = n.rounds;
        let sets: Vec<Check<usize>> = thread::scope(|s| {
            let done = &done;
            let handles: Vec<_> = parts.iter().map(|p| s.spawn(move || write_round(addr, p, round, done))).collect();
            // The writers stop part way through a round once every core flushed its goal.
            while !handles.iter().all(|h| h.is_finished()) {
                if reached(&String::from_utf8_lossy(&service.output())) {
                    done.store(true, Ordering::Release);
                }
                thread::sleep(Duration::from_millis(100));
            }
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("a writer panicked".into()))).collect()
        });
        for (part, r) in parts.iter().zip(sets) {
            let set = r?;
            n.sets += set as u64;
            for &i in &part[..set] {
                last[i] = round;
            }
        }
        n.rounds += 1;
        let text = String::from_utf8_lossy(&service.output()).into_owned();
        if text.contains(AREA_FULL) {
            return Err(format!("round {round}: a core's table area filled up"));
        }
        let per_core = cores(&text);
        log.line(&format!(
            "e2e: overwrite: round {round} at {:.1} s: table pages flushed per core {:?} (goal {goal}); ms flushing \
             {:?}, compacting {:?}",
            start.elapsed().as_secs_f64(),
            per_core.iter().map(|c| c.flushed_pages).collect::<Vec<_>>(),
            per_core.iter().map(|c| c.flush_us / 1000).collect::<Vec<_>>(),
            per_core.iter().map(|c| c.compact_us / 1000).collect::<Vec<_>>()
        ));
        if reached(&text) {
            break;
        }
        if start.elapsed() > RUN_LIMIT {
            let flushed: Vec<u64> = per_core.iter().map(|c| c.flushed_pages).collect();
            return Err(format!(
                "too slow: {} rounds in {} s, table pages flushed per core {flushed:?} of {goal}",
                n.rounds,
                RUN_LIMIT.as_secs()
            ));
        }
    }
    n.elapsed = start.elapsed();
    verify(addr, &last)?;
    Ok(n)
}

/// What the run's lines must show (module docs); fills in the numbers.
fn check(output: &str, n: &mut OverwriteNumbers) -> Check<()> {
    if output.contains(AREA_FULL) {
        return Err("a core's table area filled up".into());
    }
    let live = live_pages(n.keys);
    let per_core = cores(output);
    for (cpu, c) in per_core.iter().enumerate() {
        if c.compactions == 0 {
            return Err(format!("CPU {cpu} committed no compaction"));
        }
        if c.total != AREA_PAGES {
            return Err(format!("CPU {cpu}'s table area is {} pages, expected {AREA_PAGES}", c.total));
        }
        if c.max_levels > bound(live) {
            return Err(format!(
                "CPU {cpu} held {} pages below L0 for about {live} live (bound {})",
                c.max_levels,
                bound(live)
            ));
        }
    }
    n.flushed_pages = per_core.iter().map(|c| c.flushed_pages).sum();
    n.compactions = per_core.iter().map(|c| c.compactions).sum();
    n.worst = per_core.iter().map(|c| c.max_levels as f64 / live as f64).fold(0.0, f64::max);
    n.max_used = per_core.iter().map(|c| c.max_used).max().unwrap_or(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_summed_per_core_and_match_the_kernel() {
        let out = "[INFO] kv: CPU 1: flushed 46 entries (23 KiB) into table Some(1) (10 pages) in 3954 us\n\
                   [INFO] kv: CPU 1: flushed 2 entries (1 KiB) into table Some(2) (2 pages) in 10 us\n\
                   [INFO] kv: CPU 1: compacted L0 into L1: 4 tables (480 KiB) into 1 tables (300 KiB), 10 older \
                   copies and 2 tombstones dropped, in 4321 us; table area 900/11776 pages, levels 700 pages, L0 1 \
                   tables\n\
                   [INFO] kv: CPU 1: compacted L1 into L2: 4 tables (480 KiB) into 1 tables (300 KiB), 10 older \
                   copies and 2 tombstones dropped, in 4321 us; table area 800/11776 pages, levels 750 pages, L0 0 \
                   tables\n\
                   [INFO] kv: CPU 3: flushed 1 entries (1 KiB) into table Some(1) (1 pages) in 1 us\nnoise\n";
        let c = cores(out);
        assert_eq!(
            c[1],
            Core {
                flushed_pages: 12,
                flush_us: 3964,
                compact_us: 8642,
                compactions: 2,
                max_levels: 750,
                max_used: 900,
                total: 11776
            }
        );
        assert_eq!((c[3].flushed_pages, c[3].compactions, c[0]), (1, 0, Core::default()));
        let read = |p: &str| std::fs::read_to_string(crate::workspace_root().join(p)).unwrap();
        let lsm = read("kernel/src/kv/lsm.rs");
        assert!(lsm.contains("\"kv: CPU {}: flushed {entries} entries ({} KiB) into table {:?} ({table} pages) in"));
        assert!(lsm.contains(&format!("\"kv: CPU {{}}{COMPACTED}{{level}} into L{{out_level}}: ")));
        assert!(lsm.contains("us; table area {used}/{total} pages, levels {levels} pages, L0 {l0} \\"));
        assert!(lsm.contains(&format!("\"kv: CPU {{}}{AREA_FULL} ({{why}})")));
    }

    #[test]
    fn the_key_set_and_bound_fit_the_area() {
        // The layout of a 64 MiB range (`wal::superblock::layout`): 1 MiB header, 1 MiB manifest, a quarter log.
        assert_eq!(IMAGE_SIZE / u64::from(qemu::VM_SMP), 64 << 20);
        assert_eq!(AREA_PAGES, 46 << 8);
        let keys = key_count();
        let live = live_pages(keys);
        // About 40 % of an area per core (44 % with the slack), the bound well inside the area.
        assert!((AREA_PAGES * 40 / 100..=AREA_PAGES * 45 / 100).contains(&live), "{live}");
        assert!(bound(live) < AREA_PAGES * 3 / 4);
        // The kernel's target table for this area (`LevelConfig::for_area`).
        assert_eq!(TARGET_PAGES, 92);
        let levels = std::fs::read_to_string(crate::workspace_root().join("crates/lsm/src/levels.rs")).unwrap();
        assert!(levels.contains("let target = (pages / 128).clamp(16, 16384);"));
        assert!(value(3, 7).starts_with(b"ow:3:7:") && value(3, 7).len() == VALUE_LEN);
        assert_ne!(value(3, 7), value(3, 8));
        const { assert!(IMAGE_SIZE >= qemu::MIN_NVME_IMAGE_SIZE) };
    }
}
