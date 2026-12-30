//! Compaction and the block cache (roadmap 7.4a): space amplification of long overwrite and delete runs, the fill
//! level the headroom guarantees and "disk full" beyond it, the picker's rules, a compaction running alongside a
//! flush (their commits taking turns), a compaction made moot by a removal, the manifest-full fallback, and reads
//! through the block cache (hits, invalidation on compaction).

mod common;

use std::collections::BTreeMap;

use common::*;
use lsm::{
    CachedStep, CommitError, CompactError, CompactStep, Engine, FlushError, Found, Io, KeepAll, LevelConfig, Lookup,
    MAX_LEVEL,
};

/// Pages of one table holding exactly `live` (what the data takes without any LSM overhead).
fn live_pages(live: &BTreeMap<Vec<u8>, Vec<u8>>) -> u64 {
    if live.is_empty() {
        return 0;
    }
    let opts =
        sstable::Options { restart_interval: 4, ..sstable::Options::new(1, live.len() as u64, wal::Crc32c::SOFTWARE) };
    let mut b = sstable::Builder::new(opts).unwrap();
    let mut out = Vec::new();
    for (k, v) in live {
        b.add(&mut out, k, Lookup::plain(v)).unwrap();
    }
    b.finish(&mut out, 0, 0).unwrap();
    (out.len() / PAGE) as u64
}

/// A 16 MiB table area: target tables of 32 pages, base level 256 pages.
fn area_cfg() -> lsm::Config {
    config(layout(64, 256, 4096))
}

/// Steady state of a long run of overwrites and deletes over 2000 keys: the area used outside L0 stays within 1.5x
/// the live data (as one table) plus two target tables, and L0 within its trigger.
#[test]
fn space_amplification_of_overwrites_and_deletes() {
    let cfg = area_cfg();
    let mut db = Db::format_with(cfg, Opts::compacting());
    let lc = *db.engine.level_config();
    assert_eq!((lc.target_table_pages, lc.base_level_pages), (32, 256));
    let mut m = Model::default();
    let mut rng = Rng(0x5BACE);
    let keys = 2000u64;
    for k in 0..keys {
        m.write(&mut db, &key(k), Some(&value(k, 0, 900 + (k % 200) as usize))).unwrap();
    }
    let (mut worst, mut checks, mut max_l0, mut flushes) = (0f64, 0, 0, 0);
    for i in 0..60_000u64 {
        let k = rng.below(keys);
        if rng.below(10) == 0 {
            m.write(&mut db, &key(k), None).unwrap();
        } else {
            m.write(&mut db, &key(k), Some(&value(k, i, 900 + rng.below(200) as usize))).unwrap();
        }
        max_l0 = max_l0.max(db.engine.version().level(0).len());
        if db.counts.flushes != flushes && db.counts.flushes % 10 == 0 && db.counts.flushes > 40 {
            flushes = db.counts.flushes;
            let s = db.engine.level_sizes();
            let used = db.engine.extents().used_pages() - s.pages[0];
            let live = live_pages(&m.acked);
            let ratio = used as f64 / live as f64;
            worst = worst.max(ratio);
            checks += 1;
            assert!(
                used <= live * 3 / 2 + 2 * lc.target_table_pages,
                "flush {flushes}: {used} pages outside L0 for {live} live ({ratio:.2}x): {s:?}"
            );
        }
    }
    let s = db.engine.level_sizes();
    eprintln!(
        "{} flushes, {} compactions (into {:?}), worst {worst:.2}x over {checks} checks, L0 at most {max_l0}, {s:?}",
        db.counts.flushes, db.counts.compactions, db.counts.into
    );
    assert!(checks >= 10 && db.counts.compactions > 50);
    assert!(max_l0 <= lc.l0_trigger, "{max_l0} L0 tables");
    db.check_extents();
    db.check_levels();
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover_with(cfg, image, Opts::compacting()).unwrap();
    assert!(db.scan() == m.acked);
}

/// With the live data at 40 % of the area (as one table) the headroom keeps compactions running: overwrites never
/// meet "disk full". New keys beyond that end in a refused flush (nothing changed, every acknowledged key reads
/// back); removing the tables (FLUSHALL) frees the area again.
#[test]
fn compactions_keep_room_up_to_the_stated_fill_then_disk_full() {
    let cfg = area_cfg();
    let opts = Opts { allow_full: true, ..Opts::compacting() };
    let mut db = Db::format_with(cfg, opts);
    let area = db.engine.extents().total();
    let mut m = Model::default();
    let mut rng = Rng(0xF111);
    let mut keys = 0u64;
    while live_pages(&m.acked) < area * 2 / 5 {
        for _ in 0..200 {
            m.write(&mut db, &key(keys), Some(&value(keys, 0, 1000))).unwrap();
            keys += 1;
        }
    }
    for i in 0..30_000u64 {
        let k = rng.below(keys);
        let r = m.write(&mut db, &key(k), Some(&value(k, i + 1, 1000)));
        assert!(r.is_ok() && !db.full, "write {i}: disk full at {} live pages of {area}", live_pages(&m.acked));
    }
    let at = live_pages(&m.acked);
    eprintln!(
        "40 %: {at} live pages of {area}, {} compactions, {} forced, {} cheaper picks, used {}",
        db.counts.compactions,
        db.counts.forced,
        db.counts.fallbacks,
        db.engine.extents().used_pages()
    );
    assert_eq!(db.counts.no_room, 0, "a compaction found no room at 40 %");
    // Beyond: new keys until a flush is refused.
    let mut refused = false;
    for _ in 0..100_000 {
        if m.write(&mut db, &key(keys), Some(&value(keys, 0, 1000))).is_err() {
            assert!(db.full && !db.disk.is_dead());
            refused = true;
            break;
        }
        keys += 1;
    }
    assert!(refused, "never full");
    let full_at = live_pages(&m.acked);
    eprintln!("disk full at {full_at} live pages of {area} ({:.0} %)", full_at as f64 * 100.0 / area as f64);
    assert!(full_at >= area * 2 / 5);
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
    // A removal of every table (FLUSHALL) frees the area: the memtable flushes and writes go on.
    let ids: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
    db.remove(&ids).unwrap();
    db.engine.reclaim();
    m.acked = db.mem.iter().filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v.data))).collect();
    m.pending.clear();
    db.full = false;
    for k in 0..2000 {
        m.write(&mut db, &key(k), Some(&value(k, 9, 1000))).unwrap();
    }
    assert!(!db.full);
    db.check_extents();
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// Picker rules: L0 compacts at its trigger into the bottom level while the levels are small; a level over its
/// target goes before a lower score; a level above the base level drains; round-robin by key in a level.
#[test]
fn the_picker() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, ..Opts::tiny() });
    let mut m = Model::default();
    assert_eq!(db.engine.pick_compaction(true), None, "nothing to compact");
    for v in 0..2u64 {
        for k in 0..10 {
            m.write(&mut db, &key(v * 100 + k), Some(&value(k, v, 400))).unwrap();
        }
        db.flush().unwrap();
        if v == 0 {
            assert_eq!(db.engine.pick_compaction(false), None, "below the trigger");
            let p = db.engine.pick_compaction(true).expect("forced");
            assert_eq!((p.level, p.out_level, p.score), (0, MAX_LEVEL as usize, 500));
        }
    }
    let p = db.engine.pick_compaction(false).expect("at the trigger");
    assert_eq!((p.level, p.out_level, p.inputs.len()), (0, MAX_LEVEL as usize, 2));
    db.compact(false).unwrap();
    // Grow the bottom level past the base size: the base level moves up and L0 compacts there.
    db.opts.compact = true;
    for v in 2..40u64 {
        for k in 0..10 {
            m.write(&mut db, &key(v * 100 + k), Some(&value(k, v, 400))).unwrap();
        }
        db.flush().unwrap();
    }
    let s = db.engine.level_sizes();
    assert!(s.base < MAX_LEVEL as usize && s.l0_output() == s.base, "{s:?}");
    assert!(s.targets[s.base] <= db.engine.level_config().base_level_pages, "{s:?}");
    // Round-robin: successive compactions of one level start after the last one's largest key.
    db.opts.compact = false;
    let levels = LevelConfig { ratio: 16, l0_trigger: 100, ..*db.engine.level_config() };
    db.engine.set_level_config(levels);
    // Per level, each pick starts past the previous pick's largest key, or wraps to the level's first table.
    let mut last: [Option<Vec<u8>>; lsm::LEVELS] = Default::default();
    let mut followed = 0;
    for _ in 0..12 {
        let Some(p) = db.engine.pick_compaction(false) else { break };
        assert!(p.level >= 1);
        let v = db.engine.version();
        let meta = v.tables().iter().find(|t| t.id() == p.inputs[0]).unwrap().meta().clone();
        let first_of_level = v.level(p.level)[0].id() == meta.id;
        if let Some(prev) = &last[p.level] {
            assert!(meta.largest.key > *prev || first_of_level, "level {}: not round-robin", p.level);
            followed += usize::from(meta.largest.key > *prev);
        }
        last[p.level] = Some(meta.largest.key.clone());
        drop(v);
        db.compact(false).unwrap();
    }
    assert!(followed >= 2, "{followed} picks followed the previous one");
    db.check_levels();
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
}

/// Runs a compaction's steps until it asks for something other than a read (reads served from `db`'s disk).
fn step_until_io(db: &mut Db, c: &mut lsm::Compaction) -> CompactStep {
    let mut buf = Vec::new();
    loop {
        match c.step(&mut db.engine, 8, &KeepAll).unwrap() {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            CompactStep::Yield => return CompactStep::Yield,
            s => return s,
        }
    }
}

/// Carries out the compaction's pending I/O.
fn do_io(db: &mut Db, c: &mut lsm::Compaction) {
    match c.io(&db.engine).unwrap() {
        Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
        Io::Flush => db.disk.flush().unwrap(),
    }
    c.io_done(&mut db.engine).unwrap();
}

/// A compaction runs while flushes go on; their commits take turns: the compaction yields while a flush's commit is
/// staged, and a flush's commit is refused `Busy` (nothing changed, retried) while the compaction's is staged.
#[test]
fn a_compaction_alongside_flushes() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, ..Opts::tiny() });
    let mut m = Model::default();
    for v in 0..3u64 {
        for k in 0..20 {
            m.write(&mut db, &key(k * 3 + v), Some(&value(k, v, 500))).unwrap();
        }
        db.flush().unwrap();
    }
    let mut c = db.engine.begin_compaction(false).unwrap().expect("L0 at its trigger");
    let inputs: Vec<u64> = c.inputs().collect();
    assert_eq!(db.engine.begin_compaction(false).err(), Some(CompactError::Busy));
    // Some merging, then a whole flush in between (its commit while the compaction merges).
    let _ = step_until_io(&mut db, &mut c);
    for k in 0..20 {
        m.write(&mut db, &key(1000 + k), Some(&value(k, 7, 300))).unwrap();
    }
    db.flush().unwrap();
    let newest = db.engine.version().level(0)[0].id();
    // Merge to the end and write the outputs; then, with a flush's commit staged, the compaction yields.
    let mut f = {
        for k in 0..5 {
            m.write(&mut db, &key(2000 + k), Some(&value(k, 8, 100))).unwrap();
        }
        let plan = flush_plan(&db);
        db.engine.begin_flush(plan).unwrap()
    };
    let frozen = std::mem::take(&mut db.mem);
    db.mem_min = 0;
    for (k, v) in &frozen {
        f.add(k, lookup(v)).unwrap();
        while let Some(Io::Write { lba, bytes }) = f.io(&db.engine) {
            db.disk.write(lba, bytes).unwrap();
            f.io_done(&mut db.engine).unwrap();
        }
    }
    f.finish(&mut db.engine).unwrap();
    // The flush's pages and its device flush; the next `io_done` stages its commit.
    loop {
        match f.io(&db.engine).unwrap() {
            Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
            Io::Flush => db.disk.flush().unwrap(),
        }
        f.io_done(&mut db.engine).unwrap();
        if db.engine.manifest().is_busy() {
            break;
        }
    }
    // The compaction reaches its commit and yields while the flush's is staged.
    let mut yielded = 0;
    loop {
        match step_until_io(&mut db, &mut c) {
            CompactStep::Io => do_io(&mut db, &mut c),
            CompactStep::Yield if db.engine.manifest().is_busy() => {
                yielded += 1;
                if yielded > 3 {
                    break;
                }
            }
            CompactStep::Yield => {}
            s => panic!("{s:?}"),
        }
    }
    // The flush's commit completes; the compaction then stages its own.
    let done = loop {
        match f.io(&db.engine).unwrap() {
            Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
            Io::Flush => db.disk.flush().unwrap(),
        }
        if let Some(d) = f.io_done(&mut db.engine).unwrap() {
            break d;
        }
    };
    db.wal.release(done.checkpoint.position).unwrap();
    assert_eq!(step_until_io(&mut db, &mut c), CompactStep::Io);
    assert!(db.engine.manifest().is_busy(), "the compaction's commit is staged");
    // A flush now: its commit is refused `Busy` and retried once the compaction's is durable.
    for k in 0..3 {
        m.write(&mut db, &key(3000 + k), Some(&value(k, 9, 100))).unwrap();
    }
    let plan = flush_plan(&db);
    let mut f = db.engine.begin_flush(plan).unwrap();
    let frozen = std::mem::take(&mut db.mem);
    for (k, v) in &frozen {
        f.add(k, lookup(v)).unwrap();
    }
    f.finish(&mut db.engine).unwrap();
    let mut busy = 0;
    let done = loop {
        match f.io(&db.engine) {
            Some(Io::Write { lba, bytes }) => db.disk.write(lba, bytes).unwrap(),
            Some(Io::Flush) => db.disk.flush().unwrap(),
            None => {
                // Waiting for the manifest: the compaction finishes its commit meanwhile.
                assert!(busy > 0);
                loop {
                    match c.step(&mut db.engine, 8, &KeepAll).unwrap() {
                        CompactStep::Io => do_io(&mut db, &mut c),
                        CompactStep::Done(d) => {
                            assert_eq!(d.level, 0);
                            break;
                        }
                        s => panic!("{s:?}"),
                    }
                }
            }
        }
        match f.io_done(&mut db.engine) {
            Ok(Some(d)) => break d,
            Ok(None) => {}
            Err(FlushError::Commit(CommitError::Busy)) => busy += 1,
            Err(e) => panic!("{e:?}"),
        }
    };
    db.wal.release(done.checkpoint.position).unwrap();
    assert!(busy >= 1);
    // The inputs are gone, both flushes' tables are in (the first one, flushed during the merge, stayed in L0).
    let v = db.engine.version();
    assert!(inputs.iter().all(|id| v.tables().iter().all(|t| t.id() != *id)));
    assert!(v.level(0).iter().any(|t| t.id() == newest));
    assert_eq!(v.level(0).len(), 3);
    db.check_extents();
    db.check_levels();
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover(cfg, image).unwrap();
    db.check_extents();
    assert!(db.scan() == m.acked);
}

/// The plan of a flush of `db`'s memtable now.
fn flush_plan(db: &Db) -> lsm::FlushPlan {
    let checkpoint = lsm::Checkpoint { position: db.wal.durable_position(), lsn: db.wal.durable_lsn() };
    lsm::FlushPlan {
        entries: db.mem.len() as u64,
        key_bytes: db.mem.keys().map(|k| k.len() as u64).sum(),
        value_bytes: db.mem.values().map(|v| v.as_ref().map_or(0, |v| v.data.len() as u64)).sum(),
        expiring: 0,
        min_lsn: if db.mem_min == 0 { checkpoint.lsn } else { db.mem_min },
        max_lsn: checkpoint.lsn,
        checkpoint,
    }
}

/// A removal (FLUSHALL) of an input while the compaction merges makes it moot: its commit is refused `Stale`, and
/// abandoning frees every output extent.
#[test]
fn a_removal_makes_a_running_compaction_stale() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, ..Opts::tiny() });
    let mut m = Model::default();
    for v in 0..2u64 {
        for k in 0..30 {
            m.write(&mut db, &key(k), Some(&value(k, v, 500))).unwrap();
        }
        db.flush().unwrap();
    }
    let free = db.engine.extents().free_pages();
    let mut c = db.engine.begin_compaction(false).unwrap().unwrap();
    let ids: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
    db.remove(&ids).unwrap();
    let r = loop {
        match c.step(&mut db.engine, 64, &KeepAll) {
            Ok(CompactStep::Read { lba, blocks }) => {
                let mut buf = vec![0; blocks as usize * BLOCK];
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            Ok(CompactStep::Io) => do_io(&mut db, &mut c),
            Ok(CompactStep::Yield) => {}
            other => break other,
        }
    };
    assert_eq!(r, Err(CompactError::Stale));
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    assert!(!db.engine.is_compacting());
    assert_eq!(db.engine.extents().free_pages(), db.engine.extents().total(), "outputs and inputs freed");
    assert!(db.engine.extents().free_pages() > free);
    db.check_extents();
}

/// Flushes of tables with long keys until the manifest cannot take another (its snapshot no longer fits a half):
/// the flush's commit is refused `Full` (nothing changed), a forced compaction removes tables, and the retried
/// commit goes in.
#[test]
fn a_full_manifest_is_relieved_by_compaction() {
    let cfg = config(layout(4, 64, 1024));
    let levels = LevelConfig { l0_trigger: 1000, ..*Opts::tiny().levels.as_ref().unwrap() };
    let mut db = Db::format_with(cfg, Opts { levels: Some(levels), ..Opts::tiny() });
    let mut m = Model::default();
    let long = |k: u64| {
        let mut v = vec![b'L'; 300];
        v.extend_from_slice(format!("{k:06}").as_bytes());
        v
    };
    for k in 0..400u64 {
        m.write(&mut db, &long(k), Some(&value(k, 0, 20))).unwrap();
        db.flush().unwrap();
        if db.counts.manifest_full > 0 {
            break;
        }
    }
    assert!(db.counts.manifest_full > 0, "the manifest never filled: {:?}", db.engine.manifest());
    assert!(db.counts.compactions > 0);
    db.check_extents();
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover(cfg, image).unwrap();
    db.check_extents();
    assert!(db.scan() == m.acked);
}

/// Reads through the block cache: a repeated read needs no disk read, a removed (compacted) table's blocks are
/// dropped, and the budget holds.
#[test]
fn reads_through_the_block_cache() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, cache: 32 << 10, ..Opts::tiny() });
    let mut m = Model::default();
    for v in 0..2u64 {
        for k in 0..40 {
            m.write(&mut db, &key(k), Some(&value(k, v, 300))).unwrap();
        }
        db.flush().unwrap();
    }
    // The writes above read through the cache too: start from an empty one.
    db.engine.cache_mut().clear();
    let (reads, hits) = (db.disk.reads, db.engine.cache().stats().hits);
    assert_eq!(db.get(&key(5)), m.acked.get(&key(5)).cloned());
    assert_eq!(db.disk.reads, reads + 1, "a miss reads one block");
    assert_eq!(db.get(&key(5)), m.acked.get(&key(5)).cloned());
    assert_eq!(db.disk.reads, reads + 1, "a hit reads nothing");
    assert_eq!(db.engine.cache().stats().hits, hits + 1);
    // Every key: the cache never passes its budget.
    for k in 0..40 {
        assert_eq!(db.get(&key(k)), m.acked.get(&key(k)).cloned());
        assert!(db.engine.cache().used() <= db.engine.cache().budget());
    }
    let old: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
    let v = db.engine.version();
    let pages: Vec<u32> = (0..v.blocks(0))
        .map(|b| {
            let (lba, _) = v.block_read(0, b).unwrap();
            ((lba - cfg.layout.tables.start) / 8 - v.tables()[0].extent().page) as u32
        })
        .collect();
    drop(v);
    assert!(pages.iter().any(|&p| db.engine.cache().contains(old[0], p)), "the newest table's blocks are cached");
    db.compact(true).unwrap().unwrap();
    for &id in &old {
        for p in 0..64 {
            assert!(!db.engine.cache().contains(id, p), "a compacted table's block stayed cached");
        }
    }
    // The answer through a cached block borrows the cache.
    assert_eq!(db.get(&key(7)), m.acked.get(&key(7)).cloned());
    let k7 = key(7);
    let mut g = db.engine.get(&k7);
    match g.step_cached(db.engine.cache()).unwrap() {
        CachedStep::Found(Found::Value { data: v, .. }) => {
            assert_eq!(Some(v), m.acked.get(&key(7)).map(|v| v.as_slice()))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(g.stats().cached, 1);
    let e: &Engine = &db.engine;
    assert!(!e.cache().is_empty());
    drop(g);
    // A read asked for a block, then a compaction installed: `pending_table` names the removed table, so the caller
    // feeds without caching it (the kernel's check), and its blocks stay out of the cache.
    let k9 = key(9);
    let mut g = db.engine.get(&k9);
    let (lba, blocks) = loop {
        match g.step_cached(db.engine.cache()).unwrap() {
            CachedStep::Read { lba, blocks } => break (lba, blocks),
            CachedStep::Found(_) => {
                // Cached already: drop it and ask again.
                db.engine.set_cache(lsm::BlockCache::new(1 << 20, None).unwrap());
                g = db.engine.get(&k9);
            }
            CachedStep::Absent => panic!("key 9 is in a table"),
        }
    };
    assert_eq!(g.stats().reads, 1);
    let id = g.pending_table().expect("a block is pending");
    assert!(db.engine.version().tables().iter().any(|t| t.id() == id));
    m.write(&mut db, &key(9), Some(&value(9, 9, 100))).unwrap();
    db.flush().unwrap();
    db.compact(true).unwrap().unwrap();
    assert!(!db.engine.version().tables().iter().any(|t| t.id() == id), "the table was not compacted away");
    let mut bytes = vec![0u8; blocks as usize * BLOCK];
    lsm::ReadDisk::read(&mut db.disk, lba, &mut bytes).unwrap();
    let found = g.feed(&bytes).unwrap();
    assert!(found.is_some(), "the old table answers the read that began before the compaction");
    assert!((0..64).all(|p| !db.engine.cache().contains(id, p)), "a removed table's block was cached");
    assert_eq!(g.pending_table(), None);
}

/// A table of a level overlapping far more than `ratio + 1` tables below it (built with a huge target table, so no
/// grandparent split) with the live data at 40 % of the area: its compaction does not fit, and the cheaper picks
/// (L0's oldest table into it) keep compactions and flushes going: a flush refused for room always finds a
/// compaction that fits (`Db` panics otherwise).
#[test]
fn a_wide_table_does_not_stall_compaction_near_the_stated_fill() {
    let cfg = area_cfg();
    let area_pages = cfg.layout.table_pages();
    // Everything in the bottom level at first (the base level is the bottom while it is under the area).
    let small =
        LevelConfig { target_table_pages: 8, base_level_pages: area_pages, ..LevelConfig::for_area(area_pages) };
    let mut db = Db::format_with(cfg, Opts { levels: Some(small), ..Opts::compacting() });
    let area = db.engine.extents().total();
    let mut m = Model::default();
    // Small tables below, keys inside 0..12000, up to 40 % of the area.
    let mut rng = Rng(0x01DE);
    while live_pages(&m.acked) < area * 2 / 5 {
        for _ in 0..200 {
            let k = rng.below(12_000);
            m.write(&mut db, &key(k), Some(&value(k, 0, 1000))).unwrap();
        }
    }
    db.flush().unwrap();
    // One wide table above them (the base level moves up): keys spread over the whole range, a target no output
    // reaches.
    db.engine.set_level_config(LevelConfig {
        target_table_pages: 200,
        base_level_pages: 1000,
        l0_trigger: 100,
        ..small
    });
    db.opts.compact = false;
    for k in 0..40u64 {
        m.write(&mut db, &key(k * 300), Some(&value(k, 1, 1000))).unwrap();
    }
    db.flush().unwrap();
    let d = db.compact(true).unwrap().unwrap();
    assert_eq!(d.outputs.len(), 1, "{d:?}");
    let lc = LevelConfig { headroom: true, ..LevelConfig::for_area(area_pages) };
    db.engine.set_level_config(lc);
    db.opts.compact = true;
    let v = db.engine.version();
    let wide = v.tables().iter().find(|t| t.id() == d.outputs[0]).unwrap().meta().clone();
    let level = usize::from(wide.level);
    let overlapped = v
        .level(level + 1)
        .iter()
        .filter(|t| {
            let b = t.meta();
            !(wide.largest.as_bound().is_below(&b.smallest.key) || b.largest.as_bound().is_below(&wide.smallest.key))
        })
        .count() as u64;
    drop(v);
    assert!(overlapped > lc.ratio + 1, "the wide table overlaps {overlapped} tables");
    let wide_pick = lsm::Pick {
        level,
        out_level: level + 1,
        score: 0,
        inputs: Vec::new(),
        pages: wide.extent.pages + db.engine.version().level(level + 1).iter().map(|t| t.extent().pages).sum::<u64>(),
    };
    assert!(
        lc.room_for(wide_pick.pages) > db.engine.extents().free_pages(),
        "the wide table's compaction fits: {} pages, {} free",
        wide_pick.pages,
        db.engine.extents().free_pages()
    );
    // Overwrites: never "disk full", never stuck.
    let keys: Vec<Vec<u8>> = m.acked.keys().cloned().collect();
    for i in 0..10_000u64 {
        let k = &keys[rng.below(keys.len() as u64) as usize];
        m.write(&mut db, k, Some(&value(i, 3, 1000))).unwrap();
    }
    eprintln!(
        "{} live pages of {area}, wide table over {overlapped} tables: {} compactions (into {:?}), {} forced, {} \
         cheaper picks, {} waited for room, {:?}",
        live_pages(&m.acked),
        db.counts.compactions,
        db.counts.into,
        db.counts.forced,
        db.counts.fallbacks,
        db.counts.no_room,
        db.engine.level_sizes()
    );
    assert!(db.counts.fallbacks > 0, "no cheaper pick was needed");
    db.check_extents();
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// `begin_compaction` gives the pages of tables reads let go back before it counts the free pages: right after an
/// install whose inputs a read still held, a compaction that fits only with those pages starts.
#[test]
fn a_compaction_counts_the_pages_reads_let_go() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts::default());
    let mut m = Model::default();
    for v in 0..2u64 {
        for k in 0..60 {
            m.write(&mut db, &key(k), Some(&value(k, v, 900))).unwrap();
        }
        db.flush().unwrap();
    }
    // A read holds the version with both L0 tables while they are compacted.
    let k0 = key(0);
    let held = db.engine.get(&k0);
    db.compact(true).unwrap().unwrap();
    let pending: u64 = db.engine.reclaiming().map(|e| e.pages).sum();
    assert!(pending > 0, "the read holds the inputs");
    // One more L0 table: the only pick (forced) is it and what it overlaps below.
    for k in 0..60 {
        m.write(&mut db, &key(k), Some(&value(k, 2, 900))).unwrap();
    }
    db.flush().unwrap();
    let pick = db.engine.pick_compaction(true).unwrap();
    let needed = db.engine.level_config().room_for(pick.pages);
    // A flush's extent takes the free pages down to just under what the compaction needs.
    let free = db.engine.extents().free_pages();
    assert!(free >= needed, "{free} free, {needed} needed");
    let target = free - needed + 1;
    let cp = db.engine.checkpoint();
    let mut value_bytes = 0u64;
    let f = loop {
        let plan = lsm::FlushPlan {
            entries: 1,
            key_bytes: 8,
            value_bytes,
            expiring: 0,
            min_lsn: cp.lsn,
            max_lsn: cp.lsn,
            checkpoint: cp,
        };
        let f = db.engine.begin_flush(plan).unwrap();
        if f.extent().pages >= target {
            break f;
        }
        f.abandon(&mut db.engine);
        value_bytes += PAGE as u64;
    };
    assert!(f.extent().pages < target + pending, "overshot: {} pages for {target}", f.extent().pages);
    assert!(db.engine.extents().free_pages() < needed);
    drop(held);
    // The read let go: the compaction reclaims its pages and fits.
    let c = db.engine.begin_compaction(true).unwrap().expect("fits once the held pages are back");
    assert_eq!(db.engine.reclaiming().count(), 0);
    assert!(c.inputs().eq(pick.inputs.iter().copied()));
    c.abandon(&mut db.engine);
    f.abandon(&mut db.engine);
    db.check_extents();
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
}

/// A read that began before a compaction keeps its version across the install: it finds the old answer from the
/// old tables, whose extents no later flush takes until the read is dropped.
#[test]
fn a_read_keeps_its_tables_across_a_compaction() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts::default());
    let mut m = Model::default();
    for v in 0..3u64 {
        for k in 0..40 {
            m.write(&mut db, &key(k), Some(&value(k, v, 700))).unwrap();
        }
        db.flush().unwrap();
    }
    let k = key(17);
    let want = m.acked[&k].clone();
    let mut g = db.engine.get(&k);
    let lsm::GetStep::Read { lba, blocks } = g.step() else { panic!("the key is in a table") };
    let old: Vec<lsm::Extent> = db.engine.version().tables().iter().map(|t| t.extent()).collect();
    db.compact(true).unwrap().unwrap();
    assert!(db.engine.version().level(0).is_empty());
    let held: Vec<lsm::Extent> = db.engine.reclaiming().collect();
    assert_eq!(held.len(), old.len(), "every input is held");
    // New tables take pages: none of the held ones.
    for v in 3..8u64 {
        for k in 100..140 {
            m.write(&mut db, &key(k), Some(&value(k, v, 700))).unwrap();
        }
        db.flush().unwrap();
        db.check_extents();
        for t in db.engine.version().tables() {
            assert!(held.iter().all(|h| !h.overlaps(&t.extent())), "a held extent was reused");
        }
    }
    // The read goes on in the old tables.
    let mut buf = vec![0; blocks as usize * BLOCK];
    lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
    match g.feed(&buf).unwrap() {
        Some(Found::Value { data: v, .. }) => assert_eq!(v, want.as_slice()),
        other => panic!("{other:?}"),
    }
    assert_eq!(db.engine.reclaim(), 0, "still held");
    drop(g);
    let freed = db.engine.reclaim();
    assert_eq!(freed, old.iter().map(|e| e.pages).sum::<u64>());
    assert_eq!(db.engine.reclaiming().count(), 0);
    db.check_extents();
    assert!(db.scan() == m.acked);
}

/// A tombstone compacted into a level above the bottom stays while a deeper table's cut bound may hold its key, even
/// if that table's keys end before it; one past every deeper bound is dropped.
#[test]
fn a_tombstone_stays_while_a_deeper_cut_bound_may_hold_its_key() {
    let cfg = config(layout(8, 64, 1024));
    let lc = LevelConfig {
        target_table_pages: 64,
        base_level_pages: 12,
        ratio: 2,
        l0_trigger: 100,
        headroom: false,
        ..LevelConfig::for_area(cfg.layout.table_pages())
    };
    let mut db = Db::format_with(cfg, Opts { levels: Some(lc), ..Opts::default() });
    let mut m = Model::default();
    let long = |s: &str| {
        let mut k = vec![b'p'; lsm::MAX_BOUND];
        k.extend_from_slice(s.as_bytes());
        k
    };
    for i in 0..60u64 {
        m.write(&mut db, &long(&format!("a{i:03}")), Some(&value(i, 0, 1000))).unwrap();
    }
    db.flush().unwrap();
    assert_eq!(db.compact(true).unwrap().unwrap().out_level, MAX_LEVEL as usize);
    let bottom = db.engine.version().level(MAX_LEVEL as usize).last().unwrap().meta().clone();
    assert!(bottom.largest.truncated, "the bottom's last bound is cut");
    // Above the bottom now: L0 compacts into a level higher up.
    let s = db.engine.level_sizes();
    assert!(s.l0_output() < MAX_LEVEL as usize, "{s:?}");
    let inside = long("zz");
    m.write(&mut db, &inside, None).unwrap();
    m.write(&mut db, b"zzz", None).unwrap();
    m.write(&mut db, b"aaa", Some(b"x")).unwrap();
    db.flush().unwrap();
    let d = db.compact(true).unwrap().unwrap();
    assert!(d.out_level < MAX_LEVEL as usize);
    assert_eq!(d.stats.tombstones_dropped, 1, "only the tombstone past every deeper bound goes: {d:?}");
    let kept: Vec<Vec<u8>> = db
        .table_entries()
        .into_iter()
        .filter(|e| usize::from(e.1) == d.out_level && e.3.is_none())
        .map(|e| e.2)
        .collect();
    assert_eq!(kept, vec![inside.clone()]);
    assert_eq!(db.get(&inside), None);
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// Outputs end where they would overlap more than `ratio` target tables' pages of the level below their own (the
/// grandparents): sparse keys over many bottom tables become several tables above them, each overlapping at most
/// about that much below, though one table would hold all the keys.
#[test]
fn outputs_split_at_the_grandparent_limit() {
    let cfg = config(layout(8, 64, 1024));
    let area = cfg.layout.table_pages();
    let bottom = LevelConfig {
        target_table_pages: 4,
        base_level_pages: area,
        l0_trigger: 100,
        headroom: false,
        ..LevelConfig::for_area(area)
    };
    let mut db = Db::format_with(cfg, Opts { levels: Some(bottom), ..Opts::default() });
    let mut m = Model::default();
    for k in 0..400u64 {
        m.write(&mut db, &key(k * 10), Some(&value(k, 0, 1000))).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().unwrap();
    let below: Vec<lsm::TableMeta> =
        db.engine.version().level(MAX_LEVEL as usize).iter().map(|t| t.meta().clone()).collect();
    assert!(below.len() > 20, "{} bottom tables", below.len());
    // Sparse keys over the whole range into the level above (the base level moves up to it).
    let bottom_pages: u64 = below.iter().map(|t| t.extent.pages).sum();
    let lc = LevelConfig { target_table_pages: 20, base_level_pages: bottom_pages / 2 + 1, ratio: 2, ..bottom };
    db.engine.set_level_config(lc);
    for k in 0..40u64 {
        m.write(&mut db, &key(k * 100 + 5), Some(&value(k, 1, 1000))).unwrap();
    }
    db.flush().unwrap();
    let d = db.compact(true).unwrap().unwrap();
    assert_eq!(d.out_level, MAX_LEVEL as usize - 1);
    let limit = lc.ratio * lc.target_table_pages;
    let biggest = below.iter().map(|t| t.extent.pages).max().unwrap();
    let v = db.engine.version();
    let tables: Vec<_> = d.outputs.iter().map(|id| v.tables().iter().find(|t| t.id() == *id).unwrap()).collect();
    let outs: Vec<&lsm::TableMeta> = tables.iter().map(|t| t.meta()).collect();
    let data: u64 = tables.iter().map(|t| u64::from(t.footer().data_pages)).sum();
    assert!(outs.len() >= 3 && data < lc.target_table_pages, "{} outputs of {data} data pages", outs.len());
    for o in &outs {
        let overlapped: u64 = below
            .iter()
            .filter(|b| {
                !(o.largest.as_bound().is_below(&b.smallest.key) || b.largest.as_bound().is_below(&o.smallest.key))
            })
            .map(|b| b.extent.pages)
            .sum();
        assert!(overlapped <= limit + 2 * biggest, "an output overlaps {overlapped} pages below (limit {limit})");
    }
    drop(v);
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// `Engine::headroom` is what a flush may not take: 0 with the headroom off; with it on at least the room of a deep
/// compaction and at most half the area.
#[test]
fn the_headroom_a_flush_may_not_take() {
    let cfg = area_cfg();
    let db = Db::format_with(cfg, Opts::default());
    assert_eq!(db.engine.headroom(10), 0, "off by default");
    let db = Db::format_with(cfg, Opts::compacting());
    let area = db.engine.extents().total();
    let lc = *db.engine.level_config();
    let h = db.engine.headroom(10);
    assert!(lc.headroom && h >= lc.room_for(lc.target_table_pages * (lc.ratio + 2)) && h <= area / 2, "{h} of {area}");
    assert!(db.engine.headroom(area) == area / 2, "capped at half the area");
}
