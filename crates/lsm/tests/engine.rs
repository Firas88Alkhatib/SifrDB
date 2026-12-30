//! The engine's API: flush errors and abandonment, reads and their counters, memory accounting, removal and
//! reclaim, recovery's table checks, and the layout of a real superblock.

mod common;

use common::*;
use lsm::{
    Checkpoint, Config, ConfigError, Engine, FlushError, FlushPlan, GetError, GetStep, Io, Lookup, OpenError,
    RecoverError,
};
use wal::Position;

fn plan(entries: u64, lsn: u64) -> FlushPlan {
    let checkpoint = Checkpoint { position: Position { seq: 0, next_lsn: lsn + 1, chain: 0 }, lsn };
    FlushPlan {
        entries,
        key_bytes: entries * 8,
        value_bytes: entries * 8,
        expiring: 0,
        min_lsn: 1,
        max_lsn: lsn,
        checkpoint,
    }
}

/// Drives a flush's I/O to the end on `disk`.
fn finish(f: &mut lsm::Flush, e: &mut Engine, disk: &mut SimDisk) -> lsm::FlushDone {
    f.finish(e).unwrap();
    loop {
        match f.io(e).unwrap() {
            Io::Write { lba, bytes } => disk.write(lba, bytes).unwrap(),
            Io::Flush => disk.flush().unwrap(),
        }
        if let Some(d) = f.io_done(e).unwrap() {
            return d;
        }
    }
}

fn drain(f: &mut lsm::Flush, e: &mut Engine, disk: &mut SimDisk) {
    while let Some(Io::Write { lba, bytes }) = f.io(e) {
        disk.write(lba, bytes).unwrap();
        f.io_done(e).unwrap();
    }
}

#[test]
fn flush_refusals_change_nothing() {
    let cfg = config(layout(8, 64, 64));
    let mut e = Engine::format(cfg).unwrap();
    let mut disk = SimDisk::new(disk_bytes(&cfg.layout));
    // Plans that contradict themselves or the checkpoint.
    let mut p = plan(2, 5);
    p.max_lsn = 6;
    assert_eq!(e.begin_flush(p).err(), Some(FlushError::Plan), "entries above the checkpoint");
    let mut p = plan(2, 5);
    p.min_lsn = 6;
    assert_eq!(e.begin_flush(p).err(), Some(FlushError::Plan));
    let mut p = plan(2, 5);
    p.checkpoint.position.next_lsn = 9;
    assert_eq!(e.begin_flush(p).err(), Some(FlushError::Plan), "inconsistent checkpoint");
    assert_eq!(e.extents().free_pages(), 64);

    let mut f = e.begin_flush(plan(3, 5)).unwrap();
    assert_eq!(e.begin_flush(plan(1, 5)).err(), Some(FlushError::Busy));
    assert!(e.begin_remove(&[1]).is_err());
    f.add(b"b", Lookup::plain(b"1")).unwrap();
    assert_eq!(f.add(b"a", Lookup::plain(b"0")), Err(FlushError::OutOfOrder));
    assert_eq!(f.add(b"b", Lookup::Deleted), Err(FlushError::OutOfOrder));
    f.add(b"c", Lookup::Deleted).unwrap();
    // A large value fills a block: its predecessor's block is staged and must go out before the next add.
    f.add(b"d", Lookup::plain(&[7; 6000])).unwrap();
    assert!(f.io(&e).is_some());
    assert_eq!(f.add(b"e", Lookup::plain(b"x")), Err(FlushError::Pending));
    assert_eq!(f.finish(&mut e), Err(FlushError::Pending));
    drain(&mut f, &mut e, &mut disk);
    let d = finish(&mut f, &mut e, &mut disk);
    assert_eq!(d.table, Some(1));
    assert_eq!(f.add(b"z", Lookup::Deleted), Err(FlushError::State), "after the end");
    assert!(f.io(&e).is_none());
    let t = e.version().tables()[0].clone();
    assert_eq!((t.meta().entries, t.meta().tombstones), (3, 1));
    assert_eq!(e.extents().used_pages(), t.extent().pages, "the extent's tail went back");
}

#[test]
fn abandoned_flushes_free_their_extent_until_the_commit_is_staged() {
    let cfg = config(layout(8, 64, 256));
    let mut e = Engine::format(cfg).unwrap();
    let mut disk = SimDisk::new(disk_bytes(&cfg.layout));
    let total = e.extents().total();
    // Abandoned while building, after finish (pages staged), and after the table flush: all free again.
    for stop in 0..3 {
        let mut f = e.begin_flush(plan(50, 60)).unwrap();
        assert!(e.extents().free_pages() < total);
        for i in 0..50u32 {
            f.add(format!("k{i:04}").as_bytes(), Lookup::plain(&[1; 100])).unwrap();
            drain(&mut f, &mut e, &mut disk);
        }
        if stop >= 1 {
            f.finish(&mut e).unwrap();
        }
        if stop >= 2 {
            while let Some(Io::Write { .. }) = f.io(&e) {
                f.io_done(&mut e).unwrap();
            }
            assert_eq!(f.io(&e), Some(Io::Flush));
        }
        f.abandon(&mut e);
        assert_eq!(e.extents().free_pages(), total, "stop {stop}");
        assert!(!e.is_busy() && !e.is_poisoned());
    }
    // Abandoned with its commit staged: poisoned, the extent stays in use (the commit may be on disk).
    let mut f = e.begin_flush(plan(1, 60)).unwrap();
    f.add(b"k", Lookup::plain(b"v")).unwrap();
    f.finish(&mut e).unwrap();
    loop {
        match f.io(&e).unwrap() {
            Io::Flush => {
                f.io_done(&mut e).unwrap();
                break;
            }
            Io::Write { .. } => {
                f.io_done(&mut e).unwrap();
            }
        }
    }
    assert!(matches!(f.io(&e), Some(Io::Write { .. })), "the commit's write");
    f.abandon(&mut e);
    assert!(e.is_poisoned());
    assert!(e.extents().free_pages() < total);
    assert!(matches!(e.begin_flush(plan(1, 61)), Err(FlushError::Commit(lsm::CommitError::Poisoned))));
}

#[test]
fn no_space_is_an_error_only_when_no_run_holds_the_table() {
    let cfg = config(layout(8, 64, 40));
    let mut e = Engine::format(cfg).unwrap();
    // No compaction headroom here: the area is the flush's alone.
    e.set_level_config(lsm::LevelConfig { headroom: false, ..*e.level_config() });
    let mut disk = SimDisk::new(disk_bytes(&cfg.layout));
    // The upper bound (about 3x) does not fit, the largest run holds the lower bound: the flush uses it.
    let mut p = plan(200, 300);
    p.key_bytes = 200 * 8;
    p.value_bytes = 200 * 300;
    let (min, max) = p.page_bounds(10);
    assert!(max > 40 && min <= 40, "{min} {max}");
    let mut f = e.begin_flush(p).unwrap();
    assert_eq!(f.extent().pages, 40);
    for i in 0..200u32 {
        f.add(format!("k{i:05}").as_bytes(), Lookup::plain(&[3; 300])).unwrap();
        drain(&mut f, &mut e, &mut disk);
    }
    finish(&mut f, &mut e, &mut disk);
    let free = e.extents().free_pages();
    p.checkpoint.lsn += 1;
    p.checkpoint.position.next_lsn += 1;
    p.value_bytes = 200 * 400;
    let (min, _) = p.page_bounds(10);
    assert!(min > free, "{min} {free}");
    assert_eq!(e.begin_flush(p).err(), Some(FlushError::NoSpace { needed: min, largest: free }));
    assert_eq!(e.extents().free_pages(), free);
    // A table that outgrows its extent: `Outgrown`, and restarts into larger extents until no run holds one
    // (`NoSpace`); abandoning gives the extent back.
    let mut small = plan(1, 400);
    small.key_bytes = 1;
    small.value_bytes = 1;
    let mut f = e.begin_flush(small).unwrap();
    let mut restarts = 0;
    'outer: loop {
        for i in 0..10_000u32 {
            match f.add(format!("z{i:05}").as_bytes(), Lookup::plain(&[3; 300])) {
                Ok(()) => drain(&mut f, &mut e, &mut disk),
                Err(FlushError::Outgrown) => {
                    assert_eq!(f.add(b"zz", Lookup::plain(b"v")), Err(FlushError::State), "only restart or abandon");
                    match f.restart(&mut e) {
                        Ok(()) => {
                            restarts += 1;
                            continue 'outer;
                        }
                        Err(FlushError::NoSpace { .. }) => break 'outer,
                        Err(e) => panic!("{e:?}"),
                    }
                }
                Err(e) => panic!("{e:?}"),
            }
        }
        panic!("10000 entries fit");
    }
    assert!(restarts >= 1 && f.restarts() == restarts);
    f.abandon(&mut e);
    assert_eq!(e.extents().free_pages(), free);
}

/// A plan that underestimates its entries gets an extent too small for them: the flush restarts in a larger one
/// (the first is given back), the entries go in again, and the table reads back whole after a restart.
#[test]
fn a_table_that_outgrows_its_extent_restarts_in_a_larger_one() {
    let cfg = config(layout(8, 64, 2000));
    let mut db = Db::format(cfg);
    // The log's own durable position: the database releases the log up to the checkpoint.
    let checkpoint = lsm::Checkpoint { position: db.wal.durable_position(), lsn: db.wal.durable_lsn() };
    let p = FlushPlan { entries: 1, key_bytes: 1, value_bytes: 1, expiring: 0, min_lsn: 0, max_lsn: 0, checkpoint };
    let keys: Vec<Vec<u8>> = (0..400u32).map(|i| format!("r{i:05}").into_bytes()).collect();
    let vals: Vec<Option<Val>> = (0..400u64).map(|i| Some(Val { data: value(i, 1, 300), expiry: 0 })).collect();
    let entries: Vec<(&Vec<u8>, &Option<Val>)> = keys.iter().zip(vals.iter()).collect();
    let (_, max) = p.page_bounds(10);
    let done = db.flush_entries(p, &entries).unwrap();
    assert!(db.counts.restarts >= 1, "the flush never restarted");
    let t = done.table.unwrap();
    let pages = db.engine.version().tables()[0].extent().pages;
    assert!(pages > max, "the table ({pages} pages) fits the first extent ({max})");
    db.check_extents();
    assert_eq!(db.engine.version().tables()[0].id(), t);
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    db.check_extents();
    for (k, v) in &entries {
        assert_eq!(db.raw(k).as_ref(), v.as_ref());
    }
}

#[test]
fn reads_count_tables_filters_and_memory() {
    let cfg = config(layout(8, 1024, 1024));
    let mut db = Db::format(cfg);
    for t in 0..5u64 {
        for k in 0..100 {
            // Interleaved keys: every table's range covers the others'.
            db.write(&key(k * 5 + t), Some(&value(k, t, 50))).unwrap();
        }
        db.flush().unwrap();
    }
    let v = db.engine.version();
    assert_eq!(v.tables().len(), 5);
    let ids: Vec<u64> = v.tables().iter().map(|t| t.id()).collect();
    assert_eq!(ids, [5, 4, 3, 2, 1], "newest first");
    let mem = db.engine.table_memory();
    let sum: usize = v.tables().iter().map(|t| t.memory()).sum();
    assert!(mem >= sum && sum > 5 * 600, "{mem} {sum}");
    // A key of the oldest table (key00495 is table 1's): the newer tables' filters rule it out on the way.
    {
        let mut g = db.engine.get(b"key00495");
        let GetStep::Read { .. } = g.step() else { panic!("a read") };
        assert_eq!(g.stats().in_range, 5);
        assert!(g.stats().filtered >= 3, "{:?}", g.stats());
    }
    // Keys inside every table's range but in none: the filters rule out nearly all.
    let mut filtered = 0;
    for k in 0..200u64 {
        let k = format!("key{k:05}x");
        let mut g = db.engine.get(k.as_bytes());
        loop {
            match g.step() {
                GetStep::Absent => break,
                GetStep::Read { lba, blocks } => {
                    let mut buf = vec![0; blocks as usize * BLOCK];
                    use lsm::ReadDisk;
                    db.disk.read(lba, &mut buf).unwrap();
                    assert_eq!(g.feed(&buf), Ok(None));
                }
            }
        }
        filtered += g.stats().filtered;
    }
    assert!(filtered > 950, "{filtered} of 1000");
    // `feed` without a read, and a block that does not check out.
    let mut g = db.engine.get(b"key00495");
    assert_eq!(g.feed(&[0; 4096]), Err(GetError::State));
    let GetStep::Read { blocks, .. } = g.step() else { panic!() };
    let junk = vec![0xA5; blocks as usize * BLOCK];
    let r = g.feed(&junk);
    assert!(matches!(r, Err(GetError::Corrupt { table: 1..=5, .. })), "{r:?}");
    drop(g);
    // A version held by a read keeps a removed table's extent in use until the read drops it.
    let held = db.engine.get(b"key00495");
    let used = db.engine.extents().used_pages();
    db.remove(&[1]).unwrap();
    assert_eq!(db.engine.extents().used_pages(), used, "still read");
    assert_eq!(db.engine.version().tables().len(), 4);
    drop(held);
    drop(v);
    assert!(db.engine.reclaim() > 0);
    assert!(db.engine.extents().used_pages() < used);
    db.check_extents();
}

#[test]
fn recovery_checks_every_table_against_the_manifest() {
    let cfg = config(layout(8, 64, 512));
    let mut db = Db::format(cfg);
    for t in 0..3u64 {
        for k in 0..20 {
            db.write(&key(t * 100 + k), Some(&value(k, t, 200))).unwrap();
        }
        db.flush().unwrap();
    }
    let tables: Vec<_> = db.engine.version().tables().iter().map(|t| (t.id(), t.extent())).collect();
    let area = cfg.layout.tables.start as usize * BLOCK;
    let page = |x: lsm::Extent, p: u64| area + (x.page + p) as usize * PAGE;
    let image = db.disk.view().to_vec();
    assert!(Db::recover(cfg, SimDisk::from_image(image.clone())).is_ok());
    for &(id, x) in &tables {
        // A damaged footer, index or filter page; a footer of another table in its place.
        for p in [x.pages - 1, x.pages - 2, x.pages - 3] {
            let mut img = image.clone();
            img[page(x, p) + 100] ^= 1;
            let r = Db::recover(cfg, SimDisk::from_image(img));
            assert!(matches!(r, Err(RecoverError::Table { id: i, .. }) if i == id), "table {id} page {p}");
        }
        let (other, ox) = tables.iter().copied().find(|t| t.0 != id).unwrap();
        let mut img = image.clone();
        let footer = image[page(ox, ox.pages - 1)..][..PAGE].to_vec();
        img[page(x, x.pages - 1)..][..PAGE].copy_from_slice(&footer);
        let r = Db::recover(cfg, SimDisk::from_image(img)).err();
        assert!(
            matches!(r, Some(RecoverError::Table { id: i, err: OpenError::Mismatch | OpenError::Table(_) }) if i == id),
            "table {id} with table {other}'s footer: {r:?}"
        );
    }
}

#[test]
fn config_checks() {
    let ok = config(layout(8, 64, 512));
    assert_eq!(ok.check(), Ok(()));
    let mut c = ok;
    c.layout.block_size = 1000;
    assert_eq!(c.check(), Err(ConfigError::BlockSize));
    let mut c = ok;
    c.layout.manifest.blocks = 7 * 8;
    assert!(matches!(c.check(), Err(ConfigError::Region(_))), "odd manifest pages");
    let mut c = ok;
    c.layout.wal.start += 1;
    assert!(matches!(c.check(), Err(ConfigError::Region(_))), "not on a page");
    let mut c = ok;
    c.layout.tables.start = c.layout.wal.start;
    assert!(matches!(c.check(), Err(ConfigError::Region(_))), "overlap");
    let mut c = ok;
    c.layout.tables.blocks = 3 * 8;
    assert!(matches!(c.check(), Err(ConfigError::Region(_))), "tiny table area");
    let mut c = ok;
    c.bits_per_key = 0;
    assert_eq!(c.check(), Err(ConfigError::TableOptions));
    assert!(Engine::format(c).is_err());
}

/// The test image's 256 MiB per core, as the superblock lays it out: format, write, flush, recover.
#[test]
fn a_real_superblock_layout() {
    use wal::superblock::{Geometry, Superblock};
    let g = Geometry { core: 0, cores: 4, block_size: 512, range_blocks: 256 << 11 };
    let sb = Superblock::new(g, 0xFEED, 0x1234).unwrap();
    let cfg = Config::from_superblock(&sb, wal::Crc32c::SOFTWARE);
    assert_eq!(cfg.check(), Ok(()));
    assert_eq!(cfg.layout.table_pages(), 190 * 256);
    let mut db = Db::format(cfg);
    for k in 0..300 {
        db.write(&key(k), Some(&value(k, 1, 700))).unwrap();
    }
    db.flush().unwrap();
    db.write(&key(5), None).unwrap();
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover(cfg, image).unwrap();
    assert_eq!(db.get(&key(5)), None);
    assert_eq!(db.get(&key(6)), Some(value(6, 1, 700)));
    assert_eq!(db.engine.version().tables().len(), 1);
}

/// The log written for 30 times its region through flushes and checkpoints: it never refuses a write, its space
/// accounting stays exact (a flush frees all of it: the checkpoint is the durable end), and recovery replays only
/// what came after the last checkpoint.
#[test]
fn the_log_wraps_many_times_through_checkpoints() {
    let region = 24;
    let cfg = config(layout(8, region, 4096));
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    let mut i = 0u64;
    while db.wal.durable_position().seq < 30 * region {
        let len = (i * 997 % 9000) as usize;
        m.write(&mut db, &key(i % 64), Some(&value(i, 0, len))).unwrap();
        assert_eq!(db.wal.used_sectors() + db.wal.free_sectors(), region);
        // Each write is one batch of `ceil((16 + record) / 4064)` sectors since the last checkpoint.
        let cp = db.engine.checkpoint().position.seq;
        assert_eq!(db.wal.oldest_seq(), cp);
        assert_eq!(db.wal.used_sectors(), db.wal.durable_position().seq - cp);
        i += 1;
    }
    assert!(db.counts.needs_flush >= 25 && db.counts.wraps > 0, "{:?}", db.counts);
    let since = db.wal.durable_lsn() - db.engine.checkpoint().lsn;
    let mut disk = db.disk.crash(CrashMode::LoseAll);
    let r = lsm::recover(cfg, WAL_BATCH, &mut disk).unwrap();
    let rep = lsm::replay(&r, &mut disk, |_, _| Ok(())).unwrap();
    assert_eq!((rep.replayed, rep.wal.records), (since, since + rep.skipped));
    let mut db = Db::recover(cfg, disk).unwrap();
    m.verify(&mut db);
    assert_eq!(db.wal.used_sectors() + db.wal.free_sectors(), region);
    db.check_extents();
}

/// Builds a table of `entries` (keys ascending) in a fresh engine, the writes discarded; returns its pages and the
/// plan's bounds.
fn table_pages(entries: &[(Vec<u8>, Option<Val>)]) -> (u64, (u64, u64)) {
    let cfg = config(layout(8, 64, 4096));
    let mut e = Engine::format(cfg).unwrap();
    let lsn = 10;
    let checkpoint = Checkpoint { position: Position { seq: 0, next_lsn: lsn + 1, chain: 0 }, lsn };
    let plan = FlushPlan {
        entries: entries.len() as u64,
        key_bytes: entries.iter().map(|x| x.0.len() as u64).sum(),
        value_bytes: entries.iter().map(|x| x.1.as_ref().map_or(0, |v| v.data.len() as u64)).sum(),
        expiring: entries.iter().filter(|x| x.1.as_ref().is_some_and(|v| v.expiry != 0)).count() as u64,
        min_lsn: 1,
        max_lsn: lsn,
        checkpoint,
    };
    let bounds = plan.page_bounds(cfg.bits_per_key);
    let mut f = e.begin_flush(plan).unwrap();
    assert_eq!(f.extent().pages, bounds.1, "the extent asked for is the upper bound");
    for (k, v) in entries {
        let r = f.add(k, lookup(v));
        assert_eq!(r, Ok(()), "the table outgrew its upper bound {bounds:?}");
        while f.io(&e).is_some() {
            f.io_done(&mut e).unwrap();
        }
    }
    assert_eq!(f.finish(&mut e), Ok(()), "the table outgrew its upper bound {bounds:?}");
    let done = loop {
        assert!(f.io(&e).is_some());
        if let Some(d) = f.io_done(&mut e).unwrap() {
            break d;
        }
    };
    assert!(done.table.is_some());
    (e.version().tables()[0].extent().pages, bounds)
}

/// A key of `len` bytes, number `i` (ascending in `i` at a fixed length).
fn sized_key(i: usize, len: usize) -> Vec<u8> {
    let b = (i as u64).to_be_bytes();
    let mut k = vec![b'k'; len.saturating_sub(8)];
    k.extend_from_slice(&b[8 - len.min(8)..]);
    k
}

mod bounds {
    use super::*;
    use proptest::prelude::*;

    /// Entry shapes around the builder's edges: with and without expiries: values just over half a page (one per page),
    /// of a page plus a byte (two pages each), 1-byte keys, many tiny entries and tombstones, and a mix.
    fn entries() -> impl Strategy<Value = Vec<(Vec<u8>, Option<Val>)>> {
        let vals = |n: std::ops::Range<usize>, len: std::ops::RangeInclusive<usize>, klen: usize, dels: bool| {
            // All without an expiry, all with one, or mixed.
            let expiry = prop::sample::select(vec![(0u64, 0u64), (1, u64::MAX), (0, u64::MAX)]);
            (prop::collection::vec((len, any::<bool>(), any::<bool>()), n), expiry).prop_map(move |(v, (even, odd))| {
                v.into_iter()
                    .enumerate()
                    .map(|(i, (l, del, e))| {
                        let v = Val { data: vec![0xA5; l], expiry: if e { odd } else { even } };
                        (sized_key(i, klen), (!(dels && del)).then_some(v))
                    })
                    .collect()
            })
        };
        prop_oneof![
            vals(1..200, 2020..=2100, 16, false),
            vals(1..120, 4097..=4097, 16, false),
            vals(1..256, 0..=64, 1, true),
            vals(1..6000, 0..=2, 4, true),
            vals(1..400, 0..=5000, 24, true),
            vals(1..60, 2041..=2060, 300, false),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

        #[test]
        fn a_finished_table_fits_its_upper_bound(entries in entries()) {
            let (pages, (min, max)) = table_pages(&entries);
            prop_assert!(pages <= max, "{pages} pages, bounds {min}..={max}, {} entries", entries.len());
        }
    }
}
