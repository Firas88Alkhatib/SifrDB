//! Crash at every write and flush of a table flush, a manifest compaction, a log wrap, a table removal and table
//! compactions (L0 into the bottom level, a level into the next, one whose commit is a manifest snapshot) and cleanups
//! (every step and the final drop of the merge mode, every step of the shadow mode), with and without expired values,
//! under every crash mode of the simulated disk: recovery gives exactly the acknowledged state (the write in flight all
//! or nothing), the extents agree with the tables (nothing leaks or overlaps), levels hold tables apart, and the
//! recovered database keeps working.

mod common;

use common::*;
use lsm::{Config, LevelConfig};

/// Runs `setup` (no faults), then `phase` with the power cut at its `n`th write or flush, for every `n` until the
/// phase completes; after each cut, recovers under every crash mode and checks the state, then writes, flushes,
/// crashes cleanly and checks again. Returns the number of cut points.
fn sweep(
    cfg: Config,
    setup: impl Fn(&mut Db, &mut Model),
    phase: impl Fn(&mut Db, &mut Model) -> Result<(), Dead>,
) -> u64 {
    sweep_with(cfg, Opts::default(), setup, phase)
}

/// [`sweep`] with the database run as `opts` says (recovered ones too).
fn sweep_with(
    cfg: Config,
    opts: Opts,
    setup: impl Fn(&mut Db, &mut Model),
    phase: impl Fn(&mut Db, &mut Model) -> Result<(), Dead>,
) -> u64 {
    for n in 1.. {
        let mut db = Db::format_with(cfg, opts);
        let mut model = Model::default();
        setup(&mut db, &mut model);
        db.check_extents();
        db.disk.fail_in(n);
        let r = phase(&mut db, &mut model);
        if r.is_ok() {
            assert!(!db.disk.is_dead(), "the phase hid a failure");
            assert!(n > 1, "the phase did no I/O");
            // The phase without a fault ends in the right state too.
            let mut m = model.clone();
            m.verify(&mut db);
            eprintln!("{} cut points, each recovered under {} crash modes", n - 1, CrashMode::all(0).len());
            return n - 1;
        }
        assert!(db.disk.is_dead());
        for mode in CrashMode::all(n * 7919) {
            let mut db2 = match Db::recover_with(cfg, db.disk.crash(mode), opts) {
                Ok(d) => d,
                Err(e) => panic!("cut {n}, {mode:?}: recovery failed: {e:?}"),
            };
            db2.inherit(&db);
            db2.check_extents();
            db2.check_levels();
            let mut m = model.clone();
            m.verify(&mut db2);
            // The recovered disk takes writes and flushes on top of whatever the cut left.
            for i in 0..12u64 {
                m.write(&mut db2, &key(9000 + i), Some(&value(i, n, 300 + i as usize * 10))).unwrap();
            }
            db2.flush().unwrap();
            if opts.compact {
                db2.compact(true).unwrap();
            }
            m.write(&mut db2, &key(1), None).unwrap();
            db2.check_extents();
            let mut db3 = Db::recover_with(cfg, db2.disk.crash(CrashMode::LoseAll), opts).unwrap();
            db3.inherit(&db2);
            db3.check_extents();
            db3.check_levels();
            m.verify(&mut db3);
            assert!(db3.scan() == m.acked, "cut {n}, {mode:?}: the merge scan differs");
        }
    }
    unreachable!()
}

fn fill(db: &mut Db, m: &mut Model, from: u64, n: u64, ver: u64) {
    for k in from..from + n {
        let len = ((k * 37 + ver * 11) % 1900) as usize;
        if k % 7 == 3 {
            m.write(db, &key(k), None).unwrap();
        } else {
            m.write(db, &key(k), Some(&value(k, ver, len))).unwrap();
        }
    }
}

#[test]
fn crash_at_every_write_of_a_flush() {
    let cfg = config(layout(8, 64, 512));
    let setup = |db: &mut Db, m: &mut Model| {
        fill(db, m, 0, 40, 1);
        db.flush().unwrap();
        fill(db, m, 20, 30, 2);
        // A large value: a block of its own.
        m.write(db, &key(25), Some(&value(25, 3, 9000))).unwrap();
    };
    let cuts = sweep(cfg, setup, |db, _| db.flush().map(|_| ()));
    // Data pages as blocks fill, the last pages, the table flush, the commit's write and flush.
    assert!(cuts >= 5, "{cuts} cut points");
}

#[test]
fn crash_at_every_write_of_an_empty_flush() {
    // A flush of an empty memtable commits only the checkpoint.
    let cfg = config(layout(8, 64, 512));
    let setup = |db: &mut Db, m: &mut Model| {
        fill(db, m, 0, 10, 1);
        db.flush().unwrap();
    };
    let cuts = sweep(cfg, setup, |db, _| db.flush().map(|_| ()));
    assert_eq!(cuts, 2, "the commit's write and flush");
}

/// Manifest halves of 2 pages: every third commit is a snapshot into the other half. Sweeps the snapshot into a blank
/// half (generation 2), then into a half holding an older generation (3 over 1, 4 over 2).
#[test]
fn crash_at_every_write_of_a_manifest_compaction() {
    let cfg = config(layout(4, 64, 1024));
    for snapshots_before in 1..=3u64 {
        let setup = move |db: &mut Db, m: &mut Model| {
            let mut v = 0;
            while db.engine.manifest().commits().1 < snapshots_before || db.engine.manifest().free_pages() > 0 {
                v += 1;
                fill(db, m, v * 3, 4, v);
                db.flush().unwrap();
            }
            fill(db, m, 0, 5, 99);
        };
        let phase = move |db: &mut Db, _: &mut Model| {
            let before = db.engine.manifest().commits();
            db.flush()?;
            let after = db.engine.manifest().commits();
            assert_eq!(after.1, before.1 + 1, "the phase's commit is a snapshot");
            Ok(())
        };
        let cuts = sweep(cfg, setup, phase);
        assert!(cuts >= 4, "{cuts}");
        // The snapshot went to the other half, and generations count up.
        let mut db = Db::format(cfg);
        let mut m = Model::default();
        setup(&mut db, &mut m);
        let half = db.engine.manifest().half();
        phase(&mut db, &mut m).unwrap();
        assert_eq!(db.engine.manifest().half(), 1 - half);
        let r = lsm::recover(cfg, WAL_BATCH, &mut db.disk).unwrap();
        assert_eq!((r.manifest_half, r.generation), (1 - half, snapshots_before + 1));
    }
}

/// A log of 15 sectors and records of two sectors: the sweep covers writes up to and including one whose batch wraps
/// around the region's end, with the flushes the log's back-pressure starts on the way.
#[test]
fn crash_at_every_write_of_a_log_wrap() {
    let cfg = config(layout(8, 15, 1024));
    let big = |k: u64, v: u64| value(k, v, 5000);
    let setup = |db: &mut Db, m: &mut Model| {
        for i in 0..20 {
            m.write(db, &key(i % 5), Some(&big(i, 1))).unwrap();
        }
        assert!(db.counts.needs_flush > 0);
    };
    let phase = |db: &mut Db, m: &mut Model| {
        let wraps = db.counts.wraps;
        let mut i = 0;
        while db.counts.wraps == wraps {
            m.write(db, &key(i % 5), Some(&big(i, 2)))?;
            i += 1;
            assert!(i < 100, "no wrap");
        }
        Ok(())
    };
    let cuts = sweep(cfg, setup, phase);
    assert!(cuts >= 6, "{cuts}");
}

/// A removal commit: after recovery the table is there with its data, or gone, never in between.
#[test]
fn crash_at_every_write_of_a_removal() {
    let cfg = config(layout(4, 64, 1024));
    let setup = |db: &mut Db, m: &mut Model| {
        fill(db, m, 0, 10, 1);
        db.flush().unwrap();
        fill(db, m, 100, 10, 2);
        db.flush().unwrap();
        fill(db, m, 200, 3, 3);
    };
    for n in 1.. {
        let mut db = Db::format(cfg);
        let mut m = Model::default();
        setup(&mut db, &mut m);
        let oldest = db.engine.version().tables().last().unwrap().id();
        let pages = db.engine.version().tables().last().unwrap().extent().pages;
        let free = db.engine.extents().free_pages();
        db.disk.fail_in(n);
        if db.remove(&[oldest]).is_ok() {
            assert!(n > 2);
            assert!(db.engine.extents().free_pages() > free, "the extent is free once the removal is durable");
            break;
        }
        assert_eq!(db.engine.extents().free_pages(), free, "not freed before the removal is durable");
        for mode in CrashMode::all(n) {
            let mut db2 = Db::recover(cfg, db.disk.crash(mode)).unwrap();
            db2.check_extents();
            let present = db2.engine.version().tables().iter().any(|t| t.id() == oldest);
            let mut m2 = m.clone();
            if !present {
                // Keys only that table held are gone with it.
                for k in 0..10 {
                    m2.acked.remove(&key(k));
                }
                assert_eq!(db2.engine.extents().free_pages(), free + pages, "the removed table's extent is free");
            } else {
                assert_eq!(db2.engine.extents().free_pages(), free);
            }
            m2.verify(&mut db2);
        }
    }
}

/// Keys of 300 bytes (cut to 256 in the manifest's bounds) and many tables: the snapshot spans several pages, so a
/// cut tears it across pages, not only inside one.
#[test]
fn crash_during_a_multi_page_snapshot() {
    let cfg = config(layout(16, 64, 2048));
    let long = |k: u64| {
        let mut v = vec![b'p'; 300];
        v.extend_from_slice(&key(k));
        v
    };
    let setup = move |db: &mut Db, m: &mut Model| {
        let mut v = 0;
        while db.engine.manifest().commits().1 < 2 || db.engine.manifest().free_pages() > 0 {
            v += 1;
            for k in 0..2 {
                m.write(db, &long(v * 2 + k), Some(&value(k, v, 40))).unwrap();
            }
            db.flush().unwrap();
        }
        let state = db.engine.manifest().state();
        let bytes: usize = state.snapshot(9).map(|e| 16 + lsm::encoded_len(&e)).sum();
        assert!(bytes > 2 * 4064, "the next snapshot takes {bytes} bytes: not 3 pages");
        m.write(db, &long(0), Some(b"last")).unwrap();
    };
    let phase = |db: &mut Db, _: &mut Model| {
        let before = db.engine.manifest().commits().1;
        db.flush()?;
        assert_eq!(db.engine.manifest().commits().1, before + 1);
        Ok(())
    };
    let cuts = sweep(cfg, setup, phase);
    assert!(cuts >= 4, "{cuts}");
    // The bounds were cut, and reads still find every key.
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    setup(&mut db, &mut m);
    let t = db.engine.version().tables()[0].clone();
    assert!(t.meta().smallest.truncated && t.meta().largest.truncated);
    assert_eq!(t.meta().smallest.key.len(), lsm::MAX_BOUND);
    m.verify(&mut db);
}

/// A multi-page snapshot torn on its way into the other half, then the next snapshot after recovery: it takes a
/// generation above any the torn one's first page claims, so it never shares a log id with the torn leftovers.
#[test]
fn a_snapshot_after_a_torn_one_takes_a_new_generation() {
    let cfg = config(layout(16, 64, 2048));
    let long = |k: u64| {
        let mut v = vec![b'p'; 300];
        v.extend_from_slice(&key(k));
        v
    };
    // Up to the commit that is the third snapshot (generation 3, at least 3 pages).
    let to_snapshot = |db: &mut Db, m: &mut Model, v: &mut u64| {
        while db.engine.manifest().commits().1 < 2 || db.engine.manifest().free_pages() > 0 {
            *v += 1;
            m.write(db, &long(*v), Some(b"x")).unwrap();
            db.flush().unwrap();
        }
        *v += 1;
        m.write(db, &long(*v), Some(b"y")).unwrap();
    };
    let (mut torn_claims, mut kept_old) = (0, 0);
    for seed in 0..24u64 {
        // Cut at the snapshot's own write: the first cut that leaves the engine poisoned (the commit was staged).
        let mut n = 1;
        let (disk, model) = loop {
            let mut d = Db::format(cfg);
            let mut m = Model::default();
            let mut v = 0;
            to_snapshot(&mut d, &mut m, &mut v);
            d.disk.fail_in(n);
            assert!(d.flush().is_err(), "the flush ended before its commit was cut");
            if d.engine.is_poisoned() {
                break (d.disk.crash(CrashMode::TornLast(seed)), m);
            }
            n += 1;
        };
        let mut m = model;
        let r = lsm::recover(cfg, WAL_BATCH, &mut disk.crash(CrashMode::LoseAll)).unwrap();
        let claimed = r.claimed_generation;
        assert!(r.generation == 2 || r.generation == 3, "{}", r.generation);
        if r.generation == 3 {
            continue;
        }
        kept_old += 1;
        torn_claims += u32::from(claimed == 3);
        let mut db = Db::recover(cfg, disk).unwrap();
        m.verify(&mut db);
        let mut v = 1000;
        while db.engine.manifest().commits().1 == 0 {
            v += 1;
            m.write(&mut db, &long(v), Some(b"z")).unwrap();
            db.flush().unwrap();
        }
        let r = lsm::recover(cfg, WAL_BATCH, &mut db.disk.crash(CrashMode::LoseAll)).unwrap();
        assert_eq!(r.generation, claimed.max(2) + 1, "seed {seed}");
        let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
        m.verify(&mut db);
    }
    eprintln!(
        "{kept_old} of 24 torn snapshots left the older half in charge, {torn_claims} with a first page claiming 3"
    );
    assert!(torn_claims > 0 && kept_old > torn_claims);
}

/// Layout with manifest halves of 2 pages: the first commit is generation 1's snapshot (half 0, page 0), the second a
/// commit (page 1), the third generation 2's snapshot into half 1, alone there until the next commit.
fn three_commits(cfg: Config) -> (Db, Model, wal::Position) {
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    let mut older = wal::Position::GENESIS;
    for f in 0..3u64 {
        for i in 0..4 {
            m.write(&mut db, &key(f * 10 + i), Some(&value(i, f, 100))).unwrap();
        }
        if f == 2 {
            older = db.engine.checkpoint().position;
        }
        db.flush().unwrap();
    }
    assert_eq!((db.engine.manifest().commits(), db.engine.manifest().half()), ((3, 2), 1));
    (db, m, older)
}

/// Byte offset of page `page` of manifest half `half`.
fn manifest_byte(cfg: &Config, half: u64, page: u64) -> usize {
    let l = cfg.layout;
    ((l.manifest.start + (half * l.manifest_pages() / 2 + page) * l.blocks_per_page()) as usize) * BLOCK
}

/// The newest half holds only its snapshot and its first page is damaged, so it reads as empty (or claims nothing):
/// the older half's checkpoint is behind the log, which has reused its slot (a later lap). Recovery must refuse,
/// not replay from the older checkpoint and drop acknowledged writes.
#[test]
fn a_lost_newest_half_is_refused_once_the_log_ran_past_the_older_checkpoint() {
    let region = 32;
    let cfg = config(layout(4, region, 1024));
    let (mut db, mut m, older) = three_commits(cfg);
    // Write (no flush, no commit) until the log has written the older checkpoint's slot in the next lap.
    let mut i = 0;
    while db.wal.durable_position().seq <= older.seq + region {
        m.write(&mut db, &key(100 + i % 7), Some(&value(i, 9, 50))).unwrap();
        i += 1;
    }
    assert_eq!((db.counts.needs_flush, db.engine.manifest().commits()), (0, (3, 2)), "no commit since");
    // Undamaged, recovery is exact.
    let mut good = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    m.verify(&mut good);
    // A flipped payload byte (the claim intact: the half reads as an empty one claiming generation 2), then a flip
    // in the claim itself (no claim at all).
    for at in [200, 50] {
        let mut disk = db.disk.crash(CrashMode::LoseAll);
        disk.view_mut()[manifest_byte(&cfg, 1, 0) + at] ^= 0x10;
        let r = lsm::recover(cfg, WAL_BATCH, &mut disk).map(|_| ());
        assert!(
            matches!(r, Err(lsm::RecoverError::Stale { seq, found }) if seq == older.seq && found == seq + region),
            "byte {at}: {r:?}"
        );
    }
    // Before the log reached that slot, the same damage leaves the older half in charge, and nothing acknowledged
    // is lost: the log still holds everything after its checkpoint.
    let (db, mut m, _) = three_commits(cfg);
    let mut disk = db.disk.crash(CrashMode::LoseAll);
    disk.view_mut()[manifest_byte(&cfg, 1, 0) + 200] ^= 0x10;
    let mut db = Db::recover(cfg, disk).unwrap();
    assert_eq!(db.engine.manifest().half(), 0);
    m.verify(&mut db);
}

/// A damaged half claiming the valid half's own generation is damage, never a torn snapshot (a snapshot takes a new
/// generation): refused, whether it reads as damaged (a later batch after a bad first page) or as empty.
#[test]
fn a_damaged_half_claiming_the_valid_generation_is_refused() {
    let cfg = config(layout(4, 32, 1024));
    let (mut db, mut m, _) = three_commits(cfg);
    m.write(&mut db, &key(99), Some(b"v")).unwrap();
    db.flush().unwrap();
    assert_eq!(db.engine.manifest().commits(), (4, 2), "half 1: generation 2's snapshot and a commit");
    let page = PAGE;
    for copy_pages in [2, 1] {
        let mut disk = db.disk.crash(CrashMode::LoseAll);
        let (from, to) = (manifest_byte(&cfg, 1, 0), manifest_byte(&cfg, 0, 0));
        let v = disk.view_mut();
        let src = v[from..from + copy_pages * page].to_vec();
        v[to..to + copy_pages * page].copy_from_slice(&src);
        v[to + page - 1] ^= 1;
        let r = lsm::recover(cfg, WAL_BATCH, &mut disk).map(|_| ());
        assert!(matches!(r, Err(lsm::RecoverError::Manifest(_))), "{copy_pages} pages: {r:?}");
    }
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    m.verify(&mut db);
}

/// A first page claiming a generation past `MAX_GENERATION` is no manifest half: the claim is ignored (no
/// overflow, the next snapshot takes the next generation). One claiming exactly `MAX_GENERATION` is honoured: the
/// next snapshot would pass it, so the commit is refused (`Full`) and nothing changes.
#[test]
fn generation_claims_cannot_overflow() {
    let cfg = config(layout(4, 32, 1024));
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    m.write(&mut db, &key(1), Some(b"a")).unwrap();
    db.flush().unwrap();
    let claim = |disk: &mut SimDisk, g: u64| {
        let at = manifest_byte(&cfg, 1, 0) + 48;
        disk.view_mut()[at] = 1;
        disk.view_mut()[at + 1..at + 9].copy_from_slice(&g.to_le_bytes());
    };
    let mut disk = db.disk.crash(CrashMode::LoseAll);
    claim(&mut disk, u64::MAX);
    let r = lsm::recover(cfg, WAL_BATCH, &mut disk).unwrap();
    assert_eq!((r.generation, r.claimed_generation), (1, 1));
    let mut db = Db::recover(cfg, disk).unwrap();
    m.verify(&mut db);
    for v in 0..3 {
        m.write(&mut db, &key(2 + v), Some(b"b")).unwrap();
        db.flush().unwrap();
    }
    assert_eq!(db.engine.manifest().commits().1, 1, "a snapshot since the recovery");
    let r = lsm::recover(cfg, WAL_BATCH, &mut db.disk.crash(CrashMode::LoseAll)).unwrap();
    assert_eq!((r.manifest_half, r.generation), (1, 2));
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    m.verify(&mut db);

    // The highest claim allowed, in the other half (half 0, generation 1 there now stale).
    let mut disk = db.disk.crash(CrashMode::LoseAll);
    let at = manifest_byte(&cfg, 0, 0) + 48;
    disk.view_mut()[at] = 1;
    disk.view_mut()[at + 1..at + 9].copy_from_slice(&lsm::MAX_GENERATION.to_le_bytes());
    assert_eq!(lsm::recover(cfg, WAL_BATCH, &mut disk).unwrap().claimed_generation, lsm::MAX_GENERATION);
    let mut db = Db::recover(cfg, disk).unwrap();
    m.verify(&mut db);
    while db.engine.manifest().free_pages() > 0 {
        m.write(&mut db, &key(9), Some(b"c")).unwrap();
        db.flush().unwrap();
    }
    let cp = db.engine.checkpoint();
    let plan = lsm::FlushPlan {
        entries: 0,
        key_bytes: 0,
        value_bytes: 0,
        expiring: 0,
        min_lsn: cp.lsn,
        max_lsn: cp.lsn,
        checkpoint: cp,
    };
    let mut f = db.engine.begin_flush(plan).unwrap();
    assert_eq!(f.finish(&mut db.engine), Err(lsm::FlushError::Commit(lsm::CommitError::Full)));
    f.abandon(&mut db.engine);
    assert!(!db.engine.is_poisoned() && !db.engine.is_busy());
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    m.verify(&mut db);
}

/// Records relative to a base value (appends) after the checkpoint: replay finds the base in the memtable when an
/// earlier replayed record wrote it, else in the tables (a value, or a tombstone: empty), else nothing.
#[test]
fn replayed_appends_find_their_base_in_the_tables() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    m.write(&mut db, b"k", Some(b"base")).unwrap();
    m.write(&mut db, b"gone", Some(b"x")).unwrap();
    m.write(&mut db, b"gone", None).unwrap();
    db.flush().unwrap();
    m.write_batch(&mut db, &[(b"k", Op::Append(b"+1"))]).unwrap();
    m.write_batch(&mut db, &[(b"k", Op::Append(b"+2")), (b"new", Op::Append(b"n")), (b"gone", Op::Append(b"g"))])
        .unwrap();
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    assert_eq!((db.skipped, db.replayed), (0, 4));
    assert_eq!(db.get(b"k").as_deref(), Some(&b"base+1+2"[..]));
    assert_eq!(db.get(b"gone").as_deref(), Some(&b"g"[..]));
    assert_eq!(db.get(b"new").as_deref(), Some(&b"n"[..]));
    m.verify(&mut db);
}

/// A flush whose frozen memtable ends inside a group-commit batch (writes kept coming while it froze): the
/// checkpoint is the batch's start and its LSN the frozen memtable's last, so recovery skips the batch's first
/// records (in the table) and replays the rest.
#[test]
fn a_checkpoint_inside_a_batch_skips_and_replays() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    for i in 0..3 {
        m.write(&mut db, &key(i), Some(&value(i, 0, 100))).unwrap();
    }
    db.flush().unwrap();
    let start = db.wal.durable_position();
    let (vals, keys): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (10..15).map(|i| (value(i, 1, 200), key(i))).unzip();
    let ops: Vec<(&[u8], Op<'_>)> = keys.iter().zip(&vals).map(|(k, v)| (k.as_slice(), Op::Put(v))).collect();
    m.write_batch(&mut db, &ops).unwrap();
    assert_eq!(db.sealed, vec![5], "one batch");
    let last = db.wal.durable_lsn();
    let frozen: Vec<(Vec<u8>, Option<Val>)> =
        keys[..3].iter().map(|k| (k.clone(), db.mem.remove(k).unwrap())).collect();
    let entries: Vec<(&Vec<u8>, &Option<Val>)> = frozen.iter().map(|(k, v)| (k, v)).collect();
    let checkpoint = lsm::Checkpoint { position: start, lsn: last - 2 };
    let plan = lsm::FlushPlan {
        entries: 3,
        key_bytes: entries.iter().map(|e| e.0.len() as u64).sum(),
        value_bytes: 600,
        expiring: 0,
        min_lsn: last - 4,
        max_lsn: last - 2,
        checkpoint,
    };
    db.flush_entries(plan, &entries).unwrap();
    db.mem_min = last - 1;
    let mut db = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    assert_eq!((db.skipped, db.replayed), (3, 2));
    assert_eq!(db.engine.version().tables().len(), 2);
    m.verify(&mut db);
}

/// Two L0 tables (overwrites, deletes, a large value) compacted into the bottom level in several outputs: shadowed
/// versions and tombstones dropped. Cut at every write: the outputs' pages, the device flush, the commit's write and
/// flush.
#[test]
fn crash_at_every_write_of_an_l0_compaction() {
    let cfg = config(layout(8, 64, 1024));
    let setup = |db: &mut Db, m: &mut Model| {
        db.opts.compact = false;
        fill(db, m, 0, 40, 1);
        db.flush().unwrap();
        fill(db, m, 20, 40, 2);
        m.write(db, &key(30), Some(&value(30, 3, 9000))).unwrap();
        db.flush().unwrap();
        fill(db, m, 50, 5, 4);
        db.opts.compact = true;
        assert_eq!(db.engine.pick_compaction(false).map(|p| p.level), Some(0));
    };
    let phase = |db: &mut Db, _: &mut Model| {
        let d = db.compact(false)?.expect("a compaction");
        assert_eq!((d.level, d.out_level, d.inputs), (0, lsm::MAX_LEVEL as usize, 2));
        assert!(d.outputs.len() >= 3 && d.stats.shadowed > 0 && d.stats.tombstones_dropped > 0, "{d:?}");
        assert!(db.engine.version().level(0).is_empty());
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), setup, phase);
    assert!(cuts >= 6, "{cuts}");
}

/// A level over its target compacted into the next one (round-robin pick of one table and the overlapping ones
/// below), its tombstones kept while a deeper level may hold their keys.
#[test]
fn crash_at_every_write_of_a_level_compaction() {
    let cfg = config(layout(8, 64, 1024));
    let setup = |db: &mut Db, m: &mut Model| {
        for v in 0..12 {
            fill(db, m, v * 7, 30, v);
            db.flush().unwrap();
        }
        let s = db.engine.level_sizes();
        assert!(s.tables[lsm::MAX_LEVEL as usize - 1] > 0, "{s:?}");
        // A larger ratio shrinks the targets above the bottom: the level above it is over its target now.
        let levels = LevelConfig { ratio: 8, l0_trigger: 100, ..*db.engine.level_config() };
        db.engine.set_level_config(levels);
        let p = db.engine.pick_compaction(false).expect("a level over its target");
        assert!(p.level >= 1, "{p:?}");
        fill(db, m, 3, 4, 99);
    };
    let phase = |db: &mut Db, _: &mut Model| {
        let d = db.compact(false)?.expect("a compaction");
        assert!(d.level >= 1 && d.out_level == d.level + 1, "{d:?}");
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), setup, phase);
    assert!(cuts >= 4, "{cuts}");
}

/// A compaction whose combined commit does not fit the current manifest half: it goes out as a snapshot of the new
/// state into the other half.
#[test]
fn crash_at_every_write_of_a_compaction_committed_as_a_snapshot() {
    let cfg = config(layout(4, 64, 1024));
    let setup = |db: &mut Db, m: &mut Model| {
        db.opts.compact = false;
        let mut v = 0;
        while db.engine.manifest().free_pages() > 0 || db.engine.version().level(0).len() < 3 {
            v += 1;
            fill(db, m, v * 3, 6, v);
            db.flush().unwrap();
            assert!(v < 200);
        }
        db.opts.compact = true;
    };
    let phase = |db: &mut Db, _: &mut Model| {
        let before = db.engine.manifest().commits();
        let d = db.compact(true)?.expect("a compaction");
        assert_eq!(d.level, 0);
        assert_eq!(db.engine.manifest().commits().1, before.1 + 1, "the commit is a snapshot");
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), setup, phase);
    assert!(cuts >= 4, "{cuts}");
}

/// Tables of about 10 pages fill the area, every other one is removed: the free pages are holes of one table each,
/// none holding a larger flush.
fn fragment(db: &mut Db, m: &mut Model) {
    let mut k = 0;
    while db.engine.extents().free_pages() > 24 {
        for _ in 0..12 {
            m.write(db, &key(k), Some(&value(k, 0, 3000))).unwrap();
            k += 1;
        }
        db.flush().unwrap();
    }
    let ids: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).step_by(2).collect();
    db.remove(&ids).unwrap();
    for id in &ids {
        // Their keys are gone with them.
        for k in (id - 1) * 12..*id * 12 {
            m.acked.remove(&key(k));
        }
    }
}

/// A flush larger than any free run, with the free pages enough (a fragmented area, no headroom): the flush splits
/// into L0 tables of disjoint ranges, committed at once; a power cut at any write leaves all of them or none.
#[test]
fn crash_at_every_write_of_a_split_flush() {
    let cfg = config(layout(8, 256, 256));
    let opts = Opts::l0_only(&cfg);
    let setup = |db: &mut Db, m: &mut Model| {
        fragment(db, m);
        let largest = db.engine.extents().largest_free();
        assert!(largest < 36 && db.engine.extents().free_pages() > 100, "not fragmented: {largest}");
    };
    let phase = |db: &mut Db, m: &mut Model| {
        for k in 0..40 {
            m.write(db, &key(5000 + k), Some(&value(k, 1, 4000)))?;
        }
        let tables = db.engine.version().tables().len();
        let done = db.flush()?;
        assert!(done.tables > 1 && db.counts.cuts > 0, "not split: {done:?}");
        assert_eq!(db.engine.version().tables().len(), tables + done.tables as usize);
        Ok(())
    };
    assert!(sweep_with(cfg, opts, setup, phase) > 4);
}

/// A bottom level of several tables, and deletes, overwrites and new keys (in the gaps and beyond) above it in L0.
fn cleanup_setup(db: &mut Db, m: &mut Model) {
    db.opts.compact = false;
    for k in 0..60u64 {
        m.write(db, &key(100 + k * 10), Some(&value(k, 1, 900))).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().expect("into the bottom level");
    assert!(db.engine.version().level(lsm::MAX_LEVEL as usize).len() >= 3);
    for k in (0..60u64).step_by(2) {
        m.write(db, &key(100 + k * 10), None).unwrap();
    }
    for k in (1..60u64).step_by(5) {
        m.write(db, &key(100 + k * 10 + 5), Some(&value(k, 2, 400))).unwrap();
        m.write(db, &key(100 + k * 10), Some(&value(k, 3, 300))).unwrap();
    }
    m.write(db, &key(1), Some(&value(1, 4, 200))).unwrap();
    m.write(db, &key(99_999), Some(&value(2, 4, 200))).unwrap();
    db.flush().unwrap();
    // The memtable keeps a write of its own across the phase.
    m.write(db, &key(7), Some(&value(7, 5, 100))).unwrap();
}

/// Every step of a merge-mode cleanup and its final drop: after any cut recovery gives exactly the acknowledged
/// state (some ranges rewritten, the tables above still there; or all of it with them dropped).
#[test]
fn crash_at_every_write_of_a_cleanup() {
    let cfg = config(layout(8, 64, 1024));
    let phase = |db: &mut Db, _: &mut Model| {
        db.cleanup_keep = Some(0);
        let d = db.cleanup()?.expect("a cleanup");
        let p = d.cleanup.unwrap();
        assert!(p.merge && p.dropped && p.steps >= 3, "{p:?}");
        assert!(db.engine.version().level(0).is_empty());
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), cleanup_setup, phase);
    // Per step: output pages, the table flush, the commit's write and flush; then the drop's write and flush.
    assert!(cuts >= 14, "{cuts}");
}

/// Every step of a shadow-mode cleanup: the bottom tables lose what the tables above shadow, one commit each.
#[test]
fn crash_at_every_write_of_a_shadow_cleanup() {
    let cfg = config(layout(8, 64, 1024));
    let phase = |db: &mut Db, _: &mut Model| {
        db.cleanup_keep = Some(db.shadow_keep().expect("room for the shadow mode"));
        let d = db.cleanup()?.expect("a cleanup");
        let p = d.cleanup.unwrap();
        assert!(!p.merge && !p.dropped && p.steps >= 3, "{p:?}");
        assert!(!db.engine.version().level(0).is_empty());
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), cleanup_setup, phase);
    assert!(cuts >= 12, "{cuts}");
}

/// Keys with expiries in every state a merge meets, under `cleanup_setup`'s tables or fresh ones (`from`: the first
/// key; ten keys each): expired in the tables with an older live copy below, expired but persisted, given a new
/// expiry or appended to in time (the log record is relative to the table's copy, which the merge must keep), written
/// anew after it expired, and not expired yet. The memtable holds the later writes; the clock ends on the expiry
/// exactly.
fn expiring_setup(db: &mut Db, m: &mut Model, from: u64) {
    let compact = std::mem::replace(&mut db.opts.compact, false);
    db.now = 1000;
    let k = |i: u64| key(from + i);
    for i in 0..60 {
        m.write(db, &k(i), Some(&value(i, 1, 200 + i as usize * 7))).unwrap();
    }
    db.flush().unwrap();
    for i in 0..50 {
        let v = value(i, 2, (i * 97 % 900) as usize);
        let e = if i < 40 { 1010 } else { 5000 };
        m.write_batch(db, &[(&k(i), Op::PutEx(&v, e))]).unwrap();
    }
    db.flush().unwrap();
    // In time: relative records, whose base is only in the tables.
    for i in 10..15 {
        m.write_batch(db, &[(&k(i), Op::Expire(0))]).unwrap();
    }
    for i in 15..20 {
        m.write_batch(db, &[(&k(i), Op::Expire(1500))]).unwrap();
    }
    for i in 20..25 {
        m.write_batch(db, &[(&k(i), Op::Append(b"+")), (&k(i), Op::Expire(0))]).unwrap();
    }
    m.advance(db, 1010);
    // Too late: these start anew (and an expiry changes nothing).
    for i in 25..30 {
        m.write_batch(db, &[(&k(i), Op::Append(b"new")), (&k(i + 5), Op::Expire(0))]).unwrap();
    }
    assert!(m.dead.len() >= 15 && m.acked[&k(12)] == value(12, 2, 12 * 97 % 900), "{} expired", m.dead.len());
    db.opts.compact = compact;
}

/// A compaction that drops expired values, cut at every write: an acknowledged PERSIST, EXPIRE or APPEND whose base
/// is only in a merged table survives, older copies of the expired keys stay hidden.
#[test]
fn crash_at_every_write_of_a_compaction_with_expired_entries() {
    let cfg = config(layout(8, 64, 1024));
    let phase = |db: &mut Db, _: &mut Model| {
        let d = db.compact(true)?.expect("a compaction");
        assert!(d.stats.expired >= 15 && d.stats.shadowed >= 50, "{d:?}");
        assert!(db.dropped.borrow().len() as u64 >= d.stats.expired);
        Ok(())
    };
    let cuts = sweep_with(cfg, Opts::tiny(), |db, m| expiring_setup(db, m, 0), phase);
    assert!(cuts >= 6, "{cuts}");
}

/// Both modes of a cleanup over expired values, at the bottom and above it, cut at every write.
#[test]
fn crash_at_every_write_of_a_cleanup_with_expired_entries() {
    let cfg = config(layout(8, 64, 1024));
    for merge in [true, false] {
        // The keys between the bottom's, some at the bottom with an expiry, then the tables above.
        let setup = |db: &mut Db, m: &mut Model| {
            db.opts.compact = false;
            db.now = 1000;
            for i in 0..80u64 {
                let v = value(i, 0, 700);
                let e = if i % 5 == 4 { 1010 } else { 0 };
                m.write_batch(db, &[(&key(i), Op::PutEx(&v, e))]).unwrap();
            }
            db.flush().unwrap();
            db.compact(true).unwrap().expect("into the bottom level");
            assert!(db.engine.version().level(lsm::MAX_LEVEL as usize).len() >= 3);
            expiring_setup(db, m, 20);
        };
        let phase = |db: &mut Db, _: &mut Model| {
            db.cleanup_keep = Some(if merge { 0 } else { db.shadow_keep().expect("room for the shadow mode") });
            let p = db.cleanup()?.expect("a cleanup").cleanup.unwrap();
            assert_eq!((p.merge, p.dropped), (merge, merge), "{p:?}");
            assert!(p.steps >= 2 && db.counts.expired > 0, "{p:?}, {} expired", db.counts.expired);
            Ok(())
        };
        let cuts = sweep_with(cfg, Opts::tiny(), setup, phase);
        assert!(cuts >= 8, "{cuts}");
    }
}
