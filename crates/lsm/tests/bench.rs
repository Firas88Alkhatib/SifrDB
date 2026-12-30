//! Micro-benchmarks, logged and not asserted: `cargo test -p lsm --release --test bench -- --ignored --nocapture`.
//! Flush throughput (entries to pages handed out, the writes themselves discarded), the step sort's cost per key
//! over a frozen store's random order, and `Get` per table with the pages in memory (a key in the oldest of N
//! overlapping tables: N - 1 filter probes, then one block decode); recovery of a full 64 MiB manifest; compaction
//! throughput, `Get` with the block cache cold and warm, and a cache hit against a block decode.

mod common;

use std::hint::black_box;
use std::time::Instant;

use common::*;
use lsm::{BlockCache, CachedStep, Checkpoint, CompactStep, Engine, FlushPlan, GetStep, Io, KeepAll, Lookup, StepSort};
use wal::{Crc32c, Position};

fn crc() -> (&'static str, Crc32c) {
    if std::is_x86_feature_detected!("sse4.2") {
        // SAFETY: just detected.
        ("sse4.2", unsafe { Crc32c::sse42() })
    } else {
        ("software", Crc32c::SOFTWARE)
    }
}

fn bkey(i: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[..4].copy_from_slice(b"user");
    k[4..].copy_from_slice(&format!("{i:012}").as_bytes()[..12]);
    k
}

fn order(n: u64) -> Vec<u64> {
    let mut v: Vec<u64> = (0..n).collect();
    let mut r = Rng(0x1234_5678);
    for i in (1..v.len()).rev() {
        v.swap(i, r.below(i as u64 + 1) as usize);
    }
    v
}

/// Flushes `n` entries `key(i)` with `vlen`-byte values; every I/O goes to `io`. Returns the seconds taken.
fn flush(
    e: &mut Engine,
    n: u64,
    key: impl Fn(u64) -> [u8; 16],
    vlen: usize,
    lsn: u64,
    mut io: impl FnMut(Io<'_>),
) -> f64 {
    let value = vec![0x5Au8; vlen];
    let checkpoint = Checkpoint { position: Position { seq: 0, next_lsn: lsn + 1, chain: 0 }, lsn };
    let plan = FlushPlan {
        entries: n,
        key_bytes: 16 * n,
        value_bytes: vlen as u64 * n,
        expiring: 0,
        min_lsn: lsn,
        max_lsn: lsn,
        checkpoint,
    };
    let t = Instant::now();
    let mut f = e.begin_flush(plan).unwrap();
    let mut drain = |f: &mut lsm::Flush, e: &mut Engine| -> bool {
        while let Some(x) = f.io(e) {
            io(x);
            if f.io_done(e).unwrap().is_some() {
                return true;
            }
        }
        false
    };
    for i in 0..n {
        f.add(&key(i), Lookup::plain(&value)).unwrap();
        drain(&mut f, e);
    }
    f.finish(e).unwrap();
    assert!(drain(&mut f, e));
    t.elapsed().as_secs_f64()
}

#[test]
#[ignore = "benchmark"]
fn bench() {
    let (name, crc) = crc();
    eprintln!("CRC: {name}");
    let mut cfg = config(layout(8, 64, 1 << 16));
    cfg.crc = crc;
    cfg.restart_interval = 16;

    // Flush throughput.
    for (n, vlen) in [(100_000u64, 64usize), (1_000_000, 64), (20_000, 1024)] {
        let mut e = Engine::format(cfg).unwrap();
        let s = flush(&mut e, n, bkey, vlen, 10, |io| {
            black_box(io);
        });
        let bytes = n as f64 * (16 + vlen) as f64;
        let pages = e.version().tables()[0].extent().pages;
        eprintln!(
            "flush {n} x (16 + {vlen}) B: {:.0} MB/s of entries, {:.0} ns per entry, {pages} pages",
            bytes / s / 1e6,
            s * 1e9 / n as f64
        );
    }

    // The step sort over a frozen store's order (indices compared through their keys).
    for n in [100_000u64, 1_000_000] {
        let keys: Vec<[u8; 16]> = order(n).into_iter().map(bkey).collect();
        let idx: Vec<u32> = (0..n as u32).collect();
        let t = Instant::now();
        let mut s = StepSort::new(idx.clone()).unwrap();
        let mut steps = 0u64;
        let mut times = Vec::new();
        loop {
            let st = Instant::now();
            let done = s.step(256, |a, b| keys[*a as usize].cmp(&keys[*b as usize]));
            times.push(st.elapsed().as_secs_f64());
            steps += 1;
            if done {
                break;
            }
        }
        let total = t.elapsed().as_secs_f64();
        times.sort_by(f64::total_cmp);
        let p99 = times[times.len() * 99 / 100];
        let worst = times[times.len() - 1];
        let mut std_sorted = idx;
        let t = Instant::now();
        std_sorted.sort_by(|a, b| keys[*a as usize].cmp(&keys[*b as usize]));
        let std_s = t.elapsed().as_secs_f64();
        assert_eq!(s.sorted().unwrap(), &std_sorted[..]);
        eprintln!(
            "step sort {n} keys: {:.0} ns per key, {steps} steps of 256, step p99 {:.1} us, slowest {:.1} us \
             (std sort_by {:.0} ns per key)",
            total * 1e9 / n as f64,
            p99 * 1e6,
            worst * 1e6,
            std_s * 1e9 / n as f64
        );
    }

    // Get per table: N overlapping tables of 10k keys each in memory; a key of the oldest.
    for tables in [1u64, 4, 16] {
        let mut db = Db::format(cfg);
        db.disk = SimDisk::new(disk_bytes(&cfg.layout));
        for t in 0..tables {
            let disk = &mut db.disk;
            flush(
                &mut db.engine,
                10_000,
                |i| bkey(i * tables + t),
                64,
                10 + t,
                |io| match io {
                    Io::Write { lba, bytes } => disk.write(lba, bytes).unwrap(),
                    Io::Flush => disk.flush().unwrap(),
                },
            );
        }
        let n = 10_000u64;
        let probes: Vec<[u8; 16]> = order(n).into_iter().map(|i| bkey(i * tables)).collect();
        let mut buf = vec![0u8; 4096];
        let t = Instant::now();
        let mut found = 0;
        for k in &probes {
            let mut g = db.engine.get(k);
            loop {
                match g.step() {
                    GetStep::Absent => break,
                    GetStep::Read { lba, blocks } => {
                        buf.resize(blocks as usize * BLOCK, 0);
                        let at = lba as usize * BLOCK;
                        let len = buf.len();
                        buf.copy_from_slice(&db.disk.view()[at..at + len]);
                        if g.feed(&buf).unwrap().is_some() {
                            found += 1;
                            break;
                        }
                    }
                }
            }
        }
        let s = t.elapsed().as_secs_f64();
        assert_eq!(found, n);
        eprintln!(
            "get, key in the oldest of {tables} tables (pages in memory, a 4 KiB copy per read): {:.0} ns, \
             {:.0} ns per table",
            s * 1e9 / n as f64,
            s * 1e9 / n as f64 / tables as f64
        );
    }
}

/// A disk without a cache model: writes land at once (the bench's disk is large).
struct FlatDisk(Vec<u8>);

impl lsm::ReadDisk for FlatDisk {
    type Error = ();

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), ()> {
        let at = lba as usize * BLOCK;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
}

/// Recovery of a full 64 MiB manifest: one-entry tables flushed until the current half (8192 pages, one commit
/// each, the first the generation 1 snapshot) is full, so recovery replays 8192 commits and opens 8192 tables; also the cost of a commit as the table
/// count grows (staging checks the edits against the state without copying it).
#[test]
#[ignore = "benchmark"]
fn recovery_of_a_full_manifest() {
    let (_, crc) = crc();
    let mut cfg = config(layout(16_384, 64, 33_000));
    cfg.crc = crc;
    let mut disk = FlatDisk(vec![0u8; disk_bytes(&cfg.layout)]);
    let mut e = Engine::format(cfg).unwrap();
    let mut i = 0u64;
    let mut commit_us = Vec::new();
    while e.manifest().free_pages() > 0 || e.manifest().commits().0 == 0 {
        let t = Instant::now();
        flush(
            &mut e,
            1,
            |_| bkey(i),
            8,
            10 + i,
            |io| {
                if let Io::Write { lba, bytes } = io {
                    let at = lba as usize * BLOCK;
                    disk.0[at..at + bytes.len()].copy_from_slice(bytes);
                }
            },
        );
        commit_us.push(t.elapsed().as_secs_f64() * 1e6);
        i += 1;
    }
    assert_eq!(e.manifest().commits(), (i, 1), "no snapshot but the first");
    let avg = |s: &[f64]| s.iter().sum::<f64>() / s.len() as f64;
    let t = Instant::now();
    let r = lsm::recover(cfg, 4, &mut disk).unwrap();
    let s = t.elapsed().as_secs_f64();
    assert_eq!(r.engine.version().tables().len() as u64, i);
    eprintln!(
        "recovery of a full 64 MiB manifest ({i} commits, {i} tables): {:.0} ms, {:.1} us per table; a flush of one \
         entry with its commit: {:.1} us with the first 100 tables, {:.1} us with the last 100",
        s * 1e3,
        s * 1e6 / i as f64,
        avg(&commit_us[..100]),
        avg(&commit_us[commit_us.len() - 100..])
    );
}

/// Compaction of 4 overlapping L0 tables (keys interleaved: key `i` in table `i % 4`, no overwrites, so the merge
/// alternates between all four runs on every entry) into the bottom level, pages in memory: MB/s of input entries. Then `Get` of random
/// keys from the result without a cache (a 4 KiB copy and a block decode with its CRC per read) and with a warm block
/// cache (a hit: no copy, no CRC); and a cache hit (lookup, trailer parse, search) against a block decode and search
/// of the same block.
#[test]
#[ignore = "benchmark"]
fn compaction_and_block_cache() {
    let (name, crc) = crc();
    eprintln!("CRC: {name}");
    let mut cfg = config(layout(8, 64, 1 << 16));
    cfg.crc = crc;
    cfg.restart_interval = 16;
    let mut disk = FlatDisk(vec![0u8; disk_bytes(&cfg.layout)]);
    let mut e = Engine::format(cfg).unwrap();
    let per = 250_000u64;
    let vlen = 64;
    for t in 0..4u64 {
        // Table t: keys t, t + 4, t + 8, ...
        let write = |io: Io<'_>, disk: &mut FlatDisk| {
            if let Io::Write { lba, bytes } = io {
                let at = lba as usize * BLOCK;
                disk.0[at..at + bytes.len()].copy_from_slice(bytes);
            }
        };
        flush(&mut e, per, |i| bkey(i * 4 + t), vlen, 10 + t, |io| write(io, &mut disk));
    }
    let input_bytes = 4.0 * per as f64 * (16 + vlen) as f64;
    let t0 = Instant::now();
    let mut c = e.begin_compaction(false).unwrap().expect("L0 at its trigger");
    let mut buf = Vec::new();
    let (mut reads, mut writes) = (0u64, 0u64);
    let done = loop {
        match c.step(&mut e, 4096, &KeepAll).unwrap() {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
                reads += 1;
            }
            CompactStep::Io => {
                if let Some(Io::Write { lba, bytes }) = c.io(&e) {
                    let at = lba as usize * BLOCK;
                    disk.0[at..at + bytes.len()].copy_from_slice(bytes);
                    writes += 1;
                }
                c.io_done(&mut e).unwrap();
            }
            CompactStep::Yield | CompactStep::Committed(_) => {}
            CompactStep::Done(d) => break d,
        }
    };
    let s = t0.elapsed().as_secs_f64();
    eprintln!(
        "compaction of 4 x {per} entries (16 + {vlen} B) into {} tables of level {}: {:.0} ms, {:.0} MB/s of input \
         entries, {reads} reads, {writes} writes ({} pages)",
        done.outputs.len(),
        done.out_level,
        s * 1e3,
        input_bytes / s / 1e6,
        done.stats.pages_written
    );

    // Get: random keys of the compacted range.
    let n = 200_000u64;
    let probes: Vec<[u8; 16]> = order(4 * per).into_iter().take(n as usize).map(bkey).collect();
    let get = |e: &Engine, disk: &mut FlatDisk, cached: bool| -> f64 {
        let mut buf = vec![0u8; 4096];
        let t = Instant::now();
        let mut found = 0;
        for k in &probes {
            let mut g = e.get(k);
            if cached {
                match g.step_cached(e.cache()).unwrap() {
                    CachedStep::Found(_) => found += 1,
                    other => panic!("a miss in a warm cache: {other:?}"),
                }
                continue;
            }
            loop {
                match g.step() {
                    GetStep::Absent => break,
                    GetStep::Read { lba, blocks } => {
                        buf.resize(blocks as usize * BLOCK, 0);
                        lsm::ReadDisk::read(disk, lba, &mut buf).unwrap();
                        if g.feed(&buf).unwrap().is_some() {
                            found += 1;
                            break;
                        }
                    }
                }
            }
        }
        assert_eq!(found, n);
        t.elapsed().as_secs_f64() * 1e9 / n as f64
    };
    let cold = get(&e, &mut disk, false);
    // Warm: every block of the result in the cache.
    e.set_cache(BlockCache::new(256 << 20, None).unwrap());
    let v = e.version();
    let mut blocks = 0;
    for t in 0..v.tables().len() {
        for b in 0..v.blocks(t) {
            let (lba, nb) = v.block_read(t, b).unwrap();
            let mut bytes = vec![0u8; nb as usize * BLOCK];
            lsm::ReadDisk::read(&mut disk, lba, &mut bytes).unwrap();
            let page = ((lba - cfg.layout.tables.start) / 8 - v.tables()[t].extent().page) as u32;
            assert!(e.cache_mut().insert(v.tables()[t].id(), page, &bytes));
            blocks += 1;
        }
    }
    drop(v);
    let warm = get(&e, &mut disk, true);
    eprintln!(
        "get of a random key, {} tables in level {}: cold (4 KiB copy, decode with CRC) {cold:.0} ns, warm cache \
         ({blocks} blocks, {} KiB charged) {warm:.0} ns",
        e.version().tables().len(),
        done.out_level,
        e.cache().used() >> 10
    );

    // One block: a cache hit (lookup, trailer parse, search) against a decode with its CRC and the same search.
    let v = e.version();
    let (lba, nb) = v.block_read(0, 3).unwrap();
    let mut bytes = vec![0u8; nb as usize * BLOCK];
    lsm::ReadDisk::read(&mut disk, lba, &mut bytes).unwrap();
    let id = v.tables()[0].id();
    let page = ((lba - cfg.layout.tables.start) / 8 - v.tables()[0].extent().page) as u32;
    let handle = sstable::BlockHandle { page, pages: (nb / 8) as u32 };
    let key = {
        let mut k = Vec::new();
        v.for_each_entry(0, 3, &bytes, |key, _| k = key.to_vec()).unwrap();
        k
    };
    let rounds = 1_000_000;
    let t = Instant::now();
    for _ in 0..rounds {
        let b = e.cache().get(black_box(id), black_box(page)).unwrap();
        let blk = sstable::Block::parse(b).unwrap();
        black_box(blk.get(black_box(&key)).unwrap());
    }
    let hit = t.elapsed().as_secs_f64() * 1e9 / rounds as f64;
    let t = Instant::now();
    for _ in 0..rounds / 10 {
        let blk = sstable::Block::decode(crc, black_box(id), handle, black_box(&bytes)).unwrap();
        black_box(blk.get(black_box(&key)).unwrap());
    }
    let decode = t.elapsed().as_secs_f64() * 1e9 / (rounds / 10) as f64;
    eprintln!("one block: cache hit and search {hit:.0} ns, decode with CRC and search {decode:.0} ns");
}
