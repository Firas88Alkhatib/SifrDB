//! Cleanup (roadmap 7.4b-i, `compact` module docs "Cleanup"): the bottom level rewritten one table at a time with
//! the newer tables' entries of its key range, then those tables dropped. The partition by bottom tables covers keys
//! in the gaps between them, before the first and after the last; tombstones go; reads between steps answer as
//! before; a removal makes it stale; and the scenario that needs it: a full area, three quarters of the keys
//! deleted, room again without a FLUSHALL.

mod common;

use std::collections::BTreeMap;

use common::*;
use lsm::{CompactError, CompactStep, ExpiryRule, Io, KeepAll, MAX_LEVEL};

const BOTTOM: usize = MAX_LEVEL as usize;

/// A database whose bottom level holds tables of keys `100, 110, ..` (1000-byte values, a few tables), nothing
/// above it.
fn bottom_only(m: &mut Model) -> Db {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, ..Opts::tiny() });
    for k in 0..60u64 {
        m.write(&mut db, &key(100 + k * 10), Some(&value(k, 0, 1000))).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().expect("L0 into the bottom level");
    let v = db.engine.version();
    assert!(v.level(BOTTOM).len() >= 3, "{} bottom tables", v.level(BOTTOM).len());
    assert_eq!(v.tables().len(), v.level(BOTTOM).len(), "only the bottom level holds tables");
    drop(v);
    db
}

/// The keys of every table entry, by level.
fn entries_by_level(db: &mut Db) -> BTreeMap<u8, Vec<(Vec<u8>, bool)>> {
    let mut out: BTreeMap<u8, Vec<(Vec<u8>, bool)>> = BTreeMap::new();
    for (_, level, k, v) in db.table_entries() {
        out.entry(level).or_default().push((k, v.is_none()));
    }
    out
}

/// Keys before the first bottom table, in the gap between two, after the last; overwrites and deletes of bottom
/// keys: after a cleanup only the bottom level holds tables, every key reads as the model says, and no tombstone is
/// left.
#[test]
fn a_cleanup_keeps_keys_in_gaps_and_beyond_and_drops_tombstones() {
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    // A gap: between the first bottom table's largest key and the second's smallest.
    let v = db.engine.version();
    let bottom = v.level(BOTTOM);
    let (last0, first1) = (bottom[0].meta().largest.key.clone(), bottom[1].meta().smallest.key.clone());
    drop(v);
    let gap = {
        let mut k = last0.clone();
        k.push(b'!');
        k
    };
    assert!(gap > last0 && gap < first1, "a key in the gap");
    let before = key(5);
    let after = key(99_999);
    m.write(&mut db, &before, Some(&value(5, 1, 300))).unwrap();
    m.write(&mut db, &gap, Some(&value(6, 1, 300))).unwrap();
    m.write(&mut db, &after, Some(&value(7, 1, 300))).unwrap();
    for k in (0..60u64).step_by(3) {
        m.write(&mut db, &key(100 + k * 10), None).unwrap();
    }
    for k in (1..60u64).step_by(7) {
        m.write(&mut db, &key(100 + k * 10), Some(&value(k, 2, 700))).unwrap();
    }
    db.flush().unwrap();
    // A second table above, in another level: a deeper L0 table compacted one level down would do, but an L0 pair
    // (newest first) covers the newest-wins rule too.
    m.write(&mut db, &gap, Some(&value(6, 3, 200))).unwrap();
    m.write(&mut db, &key(110), Some(&value(1, 3, 200))).unwrap();
    db.flush().unwrap();
    assert_eq!(db.engine.version().level(0).len(), 2);
    let tombstones_before = db.table_entries().iter().filter(|e| e.3.is_none()).count();
    assert!(tombstones_before >= 15, "{tombstones_before} tombstones");
    let d = db.cleanup().unwrap().expect("a cleanup applies");
    let p = d.cleanup.unwrap();
    assert!(p.merge && p.dropped && p.range == p.ranges, "{p:?}");
    assert!(db.counts.cleanup_steps >= 2, "{:?}", db.counts);
    let by_level = entries_by_level(&mut db);
    assert_eq!(by_level.keys().copied().collect::<Vec<_>>(), vec![BOTTOM as u8], "only the bottom level is left");
    assert!(by_level[&(BOTTOM as u8)].iter().all(|e| !e.1), "a tombstone was left at the bottom");
    for k in [&before, &gap, &after] {
        assert!(by_level[&(BOTTOM as u8)].iter().any(|e| &e.0 == k), "{:?} was lost", String::from_utf8_lossy(k));
    }
    assert!(db.scan() == m.acked);
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
    db.check_levels();
    db.check_extents();
    // A restart reads the same.
    let cfg = *db.engine.config();
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover_with(cfg, image, Opts { compact: false, ..Opts::tiny() }).unwrap();
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// With too little room to merge everything above the bottom level into it, the shadow mode: each bottom table loses
/// the keys a table above holds (newer values and tombstones alike), the tables above stay, every key reads as
/// before, the bottom level shrinks.
#[test]
fn the_shadow_mode_drops_what_the_tables_above_shadow() {
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    for k in (0..60u64).step_by(2) {
        m.write(&mut db, &key(100 + k * 10), None).unwrap();
    }
    for k in (1..60u64).step_by(6) {
        m.write(&mut db, &key(100 + k * 10), Some(&value(k, 1, 300))).unwrap();
    }
    m.write(&mut db, &key(5), Some(&value(5, 1, 300))).unwrap();
    db.flush().unwrap();
    let bottom_before = db.engine.version().level_pages(BOTTOM);
    // Leave just less than the merge mode wants, but room for the shadow mode's outputs.
    let v = db.engine.version();
    let upper: u64 = v.tables().iter().filter(|t| usize::from(t.meta().level) < BOTTOM).map(|t| t.extent().pages).sum();
    let largest = v.level(BOTTOM).iter().map(|t| t.extent().pages).max().unwrap();
    drop(v);
    let lc = *db.engine.level_config();
    let keep = db.engine.extents().free_pages() - lc.room_for(upper + largest) + 1;
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().expect("a cleanup applies");
    assert!(!c.cleanup().unwrap().merge, "{:?}", c.cleanup());
    let mut buf = Vec::new();
    let mut committed = 0;
    let done = loop {
        match c.step(&mut db.engine, 16, &KeepAll).unwrap() {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            CompactStep::Io => {
                match c.io(&db.engine).unwrap() {
                    Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
                    Io::Flush => db.disk.flush().unwrap(),
                }
                c.io_done(&mut db.engine).unwrap();
            }
            CompactStep::Yield => {}
            CompactStep::Committed(_) => {
                committed += 1;
                assert!(db.scan() == m.acked);
            }
            CompactStep::Done(d) => break d,
        }
    };
    c.abandon(&mut db.engine);
    let p = done.cleanup.unwrap();
    assert!(!p.merge && !p.dropped && p.steps == committed && p.steps >= 2, "{p:?}");
    assert!(!db.engine.is_compacting());
    db.engine.reclaim();
    let by_level = entries_by_level(&mut db);
    assert!(by_level.contains_key(&0), "the table above stays");
    let upper_keys: Vec<Vec<u8>> = by_level[&0].iter().map(|e| e.0.clone()).collect();
    for (k, tomb) in &by_level[&(BOTTOM as u8)] {
        assert!(!tomb, "a tombstone at the bottom");
        assert!(!upper_keys.contains(k), "{:?} is shadowed but kept", String::from_utf8_lossy(k));
    }
    assert!(db.engine.version().level_pages(BOTTOM) < bottom_before);
    assert!(db.scan() == m.acked);
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
    db.check_levels();
    db.check_extents();
}

/// Not applicable: nothing below L0, or nothing above the bottom level.
#[test]
fn a_cleanup_needs_tables_above_the_bottom_level() {
    let cfg = config(layout(8, 64, 1024));
    let mut db = Db::format_with(cfg, Opts { compact: false, ..Opts::tiny() });
    assert!(db.engine.begin_cleanup(0, None).unwrap().is_none(), "empty");
    for k in 0..20 {
        db.write(&key(k), Some(&value(k, 0, 500))).unwrap();
    }
    db.flush().unwrap();
    assert!(db.engine.begin_cleanup(0, None).unwrap().is_none(), "only L0");
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    assert!(db.engine.begin_cleanup(0, None).unwrap().is_none(), "only the bottom level");
    // A range no table above may hold a key of is skipped, not rewritten.
    for k in [100, 110, 120, 130] {
        m.write(&mut db, &key(k), None).unwrap();
    }
    db.flush().unwrap();
    let d = db.cleanup().unwrap().unwrap();
    let p = d.cleanup.unwrap();
    assert_eq!(p.steps, 1, "{p:?}");
    assert_eq!(p.skipped, p.ranges - 1, "{p:?}");
    assert!(db.scan() == m.acked);
}

/// Every read between the steps answers as the model says (with a read left open across the steps too), and
/// begin_compaction / begin_cleanup are refused while the cleanup runs.
#[test]
fn reads_between_cleanup_steps_match_and_one_compaction_runs() {
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    let mut rng = Rng(0xC1EA);
    for _ in 0..80 {
        let k = 100 + rng.below(600);
        if rng.below(2) == 0 {
            m.write(&mut db, &key(k), None).unwrap();
        } else {
            m.write(&mut db, &key(k), Some(&value(k, 1, 200 + rng.below(800) as usize))).unwrap();
        }
    }
    db.flush().unwrap();
    db.open_get(&key(150));
    let l0 = db.engine.version().level(0).len();
    assert!(l0 >= 1);
    assert!(db.begin_cleanup().unwrap());
    let mut c = db.running.take().unwrap();
    assert_eq!(db.engine.begin_compaction(true).err(), Some(CompactError::Busy));
    assert_eq!(db.engine.begin_cleanup(0, None).err(), Some(CompactError::Busy));
    let mut buf = Vec::new();
    let mut steps = 0;
    let done = loop {
        match c.step(&mut db.engine, 7, &KeepAll).unwrap() {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            CompactStep::Io => {
                match c.io(&db.engine).unwrap() {
                    Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
                    Io::Flush => db.disk.flush().unwrap(),
                }
                c.io_done(&mut db.engine).unwrap();
            }
            CompactStep::Yield => {}
            CompactStep::Committed(d) => {
                steps += 1;
                assert!(db.engine.is_compacting(), "the engine is let go between steps");
                assert_eq!(d.cleanup.unwrap().steps, steps);
                // Between steps: tables above the bottom level still there, every key as the model says.
                assert_eq!(db.engine.version().level(0).len(), l0);
                for (k, v) in m.acked.clone() {
                    assert_eq!(db.get(&k).as_ref(), Some(&v));
                }
                assert!(db.scan() == m.acked);
                db.check_levels();
            }
            CompactStep::Done(d) => break d,
        }
    };
    c.abandon(&mut db.engine);
    assert!(steps >= 2 && done.cleanup.unwrap().dropped);
    assert!(!db.engine.is_compacting());
    db.finish_gets();
    assert!(db.engine.version().level(0).is_empty());
    db.engine.reclaim();
    db.check_extents();
    assert!(db.scan() == m.acked);
}

/// A removal (FLUSHALL) of a table above the bottom level between steps makes the cleanup stale; abandoned, the
/// engine takes compactions again and the data is the removal's.
#[test]
fn a_removal_makes_a_cleanup_stale() {
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    for k in (0..60u64).step_by(2) {
        m.write(&mut db, &key(100 + k * 10), None).unwrap();
    }
    db.flush().unwrap();
    assert!(db.begin_cleanup().unwrap());
    let mut c = db.running.take().unwrap();
    let mut buf = Vec::new();
    // Up to the first step's commit.
    loop {
        match c.step(&mut db.engine, 64, &KeepAll).unwrap() {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            CompactStep::Io => {
                match c.io(&db.engine).unwrap() {
                    Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
                    Io::Flush => db.disk.flush().unwrap(),
                }
                c.io_done(&mut db.engine).unwrap();
            }
            CompactStep::Yield => {}
            CompactStep::Committed(_) => break,
            CompactStep::Done(d) => panic!("done after one step: {d:?}"),
        }
    }
    let l0: Vec<u64> = db.engine.version().level(0).iter().map(|t| t.id()).collect();
    db.remove(&l0).unwrap();
    let r = loop {
        match c.step(&mut db.engine, 64, &KeepAll) {
            Ok(CompactStep::Read { lba, blocks }) => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf).unwrap();
            }
            Ok(CompactStep::Io) => {
                match c.io(&db.engine).unwrap() {
                    Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
                    Io::Flush => db.disk.flush().unwrap(),
                }
                c.io_done(&mut db.engine).unwrap();
            }
            Ok(CompactStep::Yield | CompactStep::Committed(_)) => {}
            Ok(CompactStep::Done(d)) => panic!("a stale cleanup finished: {d:?}"),
            Err(e) => break e,
        }
    };
    assert_eq!(r, CompactError::Stale);
    c.abandon(&mut db.engine);
    assert!(!db.engine.is_compacting());
    db.engine.reclaim();
    db.check_extents();
    db.check_levels();
    // The removed L0 table's deletes are gone; the first range's output already applied its share of them (a
    // FLUSHALL removes everything in the kernel, so no reader sees this mix there): what is left are the bottom
    // tables' entries.
    let left = db.scan();
    assert!(left.keys().all(|k| m.acked.contains_key(k) || k.starts_with(b"key")));
    let c = db.engine.begin_compaction(true).unwrap();
    if let Some(c) = c {
        c.abandon(&mut db.engine);
    }
}

/// The scenario cleanup exists for, under the kernel's policy (`kernel/src/kv/lsm.rs`, "Disk full"): new random keys
/// until the free pages fall under the floor kept for the stores that wait (the core is full then), three quarters
/// of them deleted (while full only the deletes' flushes land, into the headroom, and no compaction of a pick runs:
/// the deletes' tables overlap every bottom table), then a cleanup frees the space and new keys worth a quarter of
/// the area fit again, with no removal.
#[test]
fn deletes_after_disk_full_free_the_area_through_cleanups() {
    let cfg = config(layout(64, 256, 4096));
    let opts = Opts { allow_full: true, headroom_flush: true, ..Opts::compacting() };
    let mut db = Db::format_with(cfg, opts);
    let area = db.engine.extents().total();
    let lc = *db.engine.level_config();
    let mut m = Model::default();
    let mut rng = Rng(0xF0_11);
    let mut order: Vec<u64> = (0..100_000).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let floor = |db: &Db| {
        let deep = lc.room_for(lc.target_table_pages * (lc.ratio + 2));
        (6 * db.flush_pages + deep / 2).min(area / 5)
    };
    let mut keys = 0usize;
    while db.flush_pages == 0 || db.engine.extents().free_pages() >= floor(&db) {
        let k = order[keys];
        m.write(&mut db, &key(k), Some(&value(k, 0, 1000))).unwrap();
        assert!(!db.full, "a flush was refused before the floor");
        keys += 1;
    }
    let used_full = db.engine.extents().used_pages();
    eprintln!("full at {used_full} of {area} pages used, {keys} keys, {:?}", db.engine.level_sizes());
    assert!(used_full * 10 >= area * 7, "full early: {used_full} of {area}");
    db.opts.compact = false;
    let mut deleted = 0;
    for &k in &order[..keys] {
        if rng.below(4) != 0 {
            m.write(&mut db, &key(k), None).unwrap();
            deleted += 1;
        }
    }
    db.flush().unwrap();
    let used_deleted = db.engine.extents().used_pages();
    let d = db.cleanup().unwrap().expect("a cleanup applies");
    let p = d.cleanup.unwrap();
    assert_eq!(p.dropped, p.merge, "{d:?}");
    db.engine.reclaim();
    let used_after = db.engine.extents().used_pages();
    eprintln!(
        "{deleted} deletes: {used_deleted} pages used; cleanup ({} mode): {} steps, {} ranges skipped; {used_after} \
         pages used, {:?}",
        if p.merge { "merge" } else { "shadow" },
        p.steps,
        p.skipped,
        db.engine.level_sizes()
    );
    assert_eq!(db.counts.no_room, 0, "a cleanup found no room");
    assert!(p.steps > 10, "{p:?}");
    assert_eq!(db.engine.version().level(0).is_empty(), p.merge, "the merge mode drops the tables above");
    assert!(used_after * 2 < used_full, "the cleanup freed too little: {used_after} of {used_full}");
    assert!(db.scan() == m.acked);
    // New keys worth a quarter of the area fit.
    db.opts.compact = true;
    for i in 0..(area / 4) {
        let k = 200_000 + i;
        m.write(&mut db, &key(k), Some(&value(k, 1, 1000))).unwrap();
        assert!(!db.full, "full again after {i} new keys");
    }
    db.check_extents();
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// Steps `c` until it is done (`Ok(Some)`), `commits` step commits passed (`Ok(None)`; their new tables' ids go to
/// `outputs`), or a step fails.
fn step_cleanup(
    db: &mut Db,
    c: &mut lsm::Compaction,
    commits: usize,
    outputs: &mut Vec<u64>,
) -> Result<Option<lsm::CompactDone>, CompactError> {
    step_cleanup_under(db, c, commits, outputs, &KeepAll)
}

/// [`step_cleanup`] with an expiry rule.
fn step_cleanup_under(
    db: &mut Db,
    c: &mut lsm::Compaction,
    commits: usize,
    outputs: &mut Vec<u64>,
    rule: &dyn ExpiryRule,
) -> Result<Option<lsm::CompactDone>, CompactError> {
    let mut buf = Vec::new();
    let mut seen = 0;
    loop {
        match c.step(&mut db.engine, 16, rule)? {
            CompactStep::Read { lba, blocks } => {
                buf.resize(blocks as usize * BLOCK, 0);
                lsm::ReadDisk::read(&mut db.disk, lba, &mut buf).unwrap();
                c.feed(&buf)?;
            }
            CompactStep::Io => {
                match c.io(&db.engine).unwrap() {
                    Io::Write { lba, bytes } => db.disk.write(lba, bytes).unwrap(),
                    Io::Flush => db.disk.flush().unwrap(),
                }
                c.io_done(&mut db.engine)?;
            }
            CompactStep::Yield => {}
            CompactStep::Committed(d) => {
                outputs.extend(d.outputs.iter().copied());
                seen += 1;
                if seen == commits {
                    return Ok(None);
                }
            }
            CompactStep::Done(d) => return Ok(Some(d)),
        }
    }
}

/// A flush's extent over the largest free run (the headroom off while it is taken): what a flush took meanwhile.
/// Only one flush runs at a time, so the smaller free runs stay free.
fn take_free(db: &mut Db) -> lsm::Flush {
    let lc = *db.engine.level_config();
    db.engine.set_level_config(lsm::LevelConfig { headroom: false, ..lc });
    let cp = db.engine.checkpoint();
    // The largest value that fits: a table takes a few pages more than its values.
    let mut pages = db.engine.extents().largest_free();
    let f = loop {
        let value_bytes = pages * PAGE as u64;
        let plan = lsm::FlushPlan {
            entries: 1,
            key_bytes: 8,
            value_bytes,
            expiring: 0,
            min_lsn: cp.lsn,
            max_lsn: cp.lsn,
            checkpoint: cp,
        };
        match db.engine.begin_flush(plan) {
            Ok(f) => break f,
            Err(lsm::FlushError::NoSpace { .. }) if pages > 1 => pages -= 1,
            Err(e) => panic!("{e:?}"),
        }
    };
    db.engine.set_level_config(lc);
    eprintln!(
        "taken {pages} value pages: {} pages free, the largest run {}",
        db.engine.extents().free_pages(),
        db.engine.extents().largest_free()
    );
    f
}

/// A cleanup with deletes of every other bottom key above (a model, the database).
fn with_deletes() -> (Model, Db) {
    let mut m = Model::default();
    let mut db = bottom_only(&mut m);
    for k in (0..60u64).step_by(2) {
        m.write(&mut db, &key(100 + k * 10), None).unwrap();
    }
    m.write(&mut db, &key(357), Some(&value(357, 1, 300))).unwrap();
    db.flush().unwrap();
    (m, db)
}

/// A shadow-mode cleanup out of room after two steps, then resumed over the same tables: the ranges done stay as
/// they are (their tables are not rewritten), the rest are done, reads stay exact.
#[test]
fn a_shadow_cleanup_out_of_room_resumes_without_redoing_ranges() {
    let (m, mut db) = with_deletes();
    let keep = db.shadow_keep().unwrap();
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
    assert!(!c.cleanup().unwrap().merge);
    let ranges = c.cleanup().unwrap().ranges;
    assert!(ranges >= 3);
    let mut done_outputs = Vec::new();
    assert!(step_cleanup(&mut db, &mut c, 1, &mut done_outputs).unwrap().is_none());
    let f = take_free(&mut db);
    let mut more = Vec::new();
    let e = step_cleanup(&mut db, &mut c, usize::MAX, &mut more).unwrap_err();
    assert!(matches!(e, CompactError::NoSpace { .. }), "{e:?}");
    let after = c.cleanup_resume().expect("a range was done");
    c.abandon(&mut db.engine);
    f.abandon(&mut db.engine);
    db.check_extents();
    assert!(db.scan() == m.acked);
    // With room for the merge mode, a resumed cleanup still takes the shadow one (the ranges done lack the keys
    // above, which a merge mode's final drop would lose).
    let mut c = db.engine.begin_cleanup(0, Some(&after)).unwrap().unwrap();
    let p = c.cleanup().unwrap();
    assert!(!p.merge && p.resumed >= 1, "{p:?}");
    let d = step_cleanup(&mut db, &mut c, usize::MAX, &mut more).unwrap().unwrap();
    c.abandon(&mut db.engine);
    let p = d.cleanup.unwrap();
    assert_eq!(p.resumed + p.steps + p.skipped, ranges, "{p:?}");
    let v = db.engine.version();
    assert!(done_outputs.iter().all(|id| v.tables().iter().any(|t| t.id() == *id)), "a done range was redone");
    drop(v);
    db.engine.reclaim();
    db.check_extents();
    db.check_levels();
    assert!(db.scan() == m.acked);
}

/// The bottom level's entries whose key a table above it holds too.
fn copies_under_the_tables_above(db: &mut Db) -> usize {
    let stored = db.table_entries();
    let above: Vec<&Vec<u8>> = stored.iter().filter(|e| usize::from(e.1) < BOTTOM).map(|e| &e.2).collect();
    stored.iter().filter(|e| usize::from(e.1) == BOTTOM && above.contains(&&e.2)).count()
}

/// A merge-mode cleanup out of room after a step leaves no resume point (its done range holds copies of the tables
/// above, which a resumed pass would skip): the retry over the same tables starts over, in the shadow mode (less
/// free), does every range again, ends with the tables above still there and no copy of theirs under them, and
/// reads stay exact throughout.
#[test]
fn a_merge_cleanup_out_of_room_starts_over_in_the_shadow_mode() {
    let (m, mut db) = with_deletes();
    // The most kept free that still takes the merge mode: taking the largest free run leaves none for outputs.
    let keep = db.shadow_keep().unwrap() - 1;
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
    assert!(c.cleanup().unwrap().merge);
    let ranges = c.cleanup().unwrap().ranges;
    let mut outs = Vec::new();
    assert!(step_cleanup(&mut db, &mut c, 1, &mut outs).unwrap().is_none());
    assert!(db.scan() == m.acked);
    let f = take_free(&mut db);
    let e = step_cleanup(&mut db, &mut c, usize::MAX, &mut outs).unwrap_err();
    assert!(matches!(e, CompactError::NoSpace { .. }), "{e:?}");
    assert_eq!(c.cleanup_resume(), None, "a merge-mode cleanup left a resume point");
    c.abandon(&mut db.engine);
    f.abandon(&mut db.engine);
    assert!(db.scan() == m.acked);
    // The done range took the newest version of its keys: the value written above the bottom level is there twice.
    assert!(copies_under_the_tables_above(&mut db) >= 1, "the merge-mode step left no copy: the test shows nothing");
    let keep = db.shadow_keep().unwrap();
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
    let p = c.cleanup().unwrap();
    assert!(!p.merge && p.resumed == 0, "{p:?}");
    let d = step_cleanup(&mut db, &mut c, usize::MAX, &mut outs).unwrap().unwrap();
    c.abandon(&mut db.engine);
    let p = d.cleanup.unwrap();
    assert!(!p.dropped);
    assert_eq!(p.steps + p.skipped, ranges, "the pass that started over left a range out: {p:?}");
    assert!(!db.engine.version().level(0).is_empty(), "the shadow mode keeps the tables above");
    assert_eq!(copies_under_the_tables_above(&mut db), 0, "a copy of a table above stayed in the bottom level");
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0));
    db.engine.reclaim();
    db.check_baseline();
    db.check_extents();
    db.check_levels();
    assert!(db.scan() == m.acked);
    for (k, v) in m.acked.clone() {
        assert_eq!(db.get(&k).as_ref(), Some(&v));
    }
}

/// Everything expired by this time may go.
struct At(u64);

impl ExpiryRule for At {
    fn now(&self) -> u64 {
        self.0
    }

    fn may_drop(&self, _: &[u8]) -> bool {
        true
    }
}

/// Every key stored for a read, expired or not.
fn stored(db: &mut Db) -> BTreeMap<Vec<u8>, Val> {
    (0..80).filter_map(|i| db.raw(&key(i)).map(|v| (key(i), v))).collect()
}

/// A bottom level of live values, every other one under a copy above: expiring at 50 (1 modulo 4) or 90 (3 modulo 4).
fn expiring_above() -> Db {
    let mut db = Db::format_with(config(layout(8, 64, 1024)), Opts { compact: false, ..Opts::tiny() });
    for i in 0..80 {
        // Of the bottom's own, some expire at 90 too.
        let e = if i % 8 == 6 { 90 } else { 0 };
        db.write_batch(&[(&key(i), Op::PutEx(&value(i, 0, 900), e))]).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().unwrap();
    assert!(db.engine.version().level(BOTTOM).len() >= 3);
    for i in (1..80).step_by(2) {
        let e = if i % 4 == 1 { 50 } else { 90 };
        db.write_batch(&[(&key(i), Op::PutEx(&value(i, 1, 300), e))]).unwrap();
    }
    db.flush().unwrap();
    db
}

/// A merge-mode cleanup that dropped expired winners (and the live copies under them) in its first range is abandoned;
/// the clock moves past more expiries, and the next one starts over in the shadow mode (a merge-mode pass leaves no
/// resume point): no copy under an expired value comes back, then or when a later merge drops the expired values
/// above.
#[test]
fn a_merge_cleanup_that_dropped_expired_values_starts_over_in_the_shadow_mode() {
    let mut db = expiring_above();
    let before = stored(&mut db);
    let mut c = db.engine.begin_cleanup(0, None).unwrap().unwrap();
    assert!(c.cleanup().unwrap().merge);
    let ranges = c.cleanup().unwrap().ranges;
    let mut outs = Vec::new();
    assert!(step_cleanup_under(&mut db, &mut c, 1, &mut outs, &At(60)).unwrap().is_none());
    assert_eq!(c.cleanup_resume(), None, "a merge-mode cleanup left a resume point");
    c.abandon(&mut db.engine);
    // The done range lost its expired keys at the bottom: only the expired copies above are left of them. Those that
    // expire later it took as they are: copies of the tables above.
    let bottom: Vec<Vec<u8>> =
        db.table_entries().into_iter().filter(|e| usize::from(e.1) == BOTTOM).map(|e| e.2).collect();
    let gone: Vec<u64> = (0..80).filter(|&i| !bottom.contains(&key(i))).collect();
    assert!(gone.len() >= 2 && gone.iter().all(|i| i % 4 == 1), "{gone:?}");
    assert!((0..80).any(|i| i % 4 == 1 && bottom.contains(&key(i))), "the step did every range");
    assert!(stored(&mut db) == before, "the tables above answer as before");

    let keep = db.shadow_keep().unwrap();
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
    let p = c.cleanup().unwrap();
    assert!(!p.merge && p.resumed == 0, "{p:?}");
    let d = step_cleanup_under(&mut db, &mut c, usize::MAX, &mut outs, &At(100)).unwrap().unwrap();
    c.abandon(&mut db.engine);
    let p = d.cleanup.unwrap();
    assert!(!p.dropped && !db.engine.version().level(0).is_empty());
    assert_eq!(p.steps + p.skipped, ranges, "{p:?}");
    db.engine.reclaim();
    db.check_extents();
    db.check_baseline();
    // The pass did every range again: no key of the tables above is left at the bottom, the copies the merge-mode
    // step wrote included.
    assert_eq!(copies_under_the_tables_above(&mut db), 0, "a copy of a table above stayed in the bottom level");
    let now = stored(&mut db);
    for i in 0..80u64 {
        let (k, was) = (key(i), &before[&key(i)]);
        // Only the bottom's own expired values are gone, in every range.
        match now.get(&k) {
            Some(v) => assert!(v == was && i % 8 != 6, "key {i}"),
            None => assert!(i % 8 == 6, "key {i} is lost"),
        }
    }
    // The tables above go down: their expired values with them, and nothing under them shows.
    let mut c = db.engine.begin_compaction(true).unwrap().unwrap();
    step_cleanup_under(&mut db, &mut c, usize::MAX, &mut outs, &At(100)).unwrap().unwrap();
    c.abandon(&mut db.engine);
    assert!(db.engine.version().level(0).is_empty());
    let now = stored(&mut db);
    for i in 0..80u64 {
        let got = now.get(&key(i));
        match i {
            // All of these had expired above: neither they nor the live copies under them.
            _ if i % 2 == 1 => assert!(got.is_none(), "a copy of key {i} came back"),
            // The bottom's own expired ones went with the shadow-mode pass.
            _ if i % 8 == 6 => assert!(got.is_none(), "key {i}"),
            _ => assert!(got == before.get(&key(i)), "key {i} is lost"),
        }
    }
    db.check_levels();
}

/// A shadow pass to its end, then the clock passes every expiry above: a second pass over the same tables reads the
/// same and loses nothing (whether one is worth it is not checked here).
#[test]
fn a_second_shadow_pass_after_the_tables_above_expired_changes_no_read() {
    let mut db = expiring_above();
    let mut outs = Vec::new();
    let mut last = None;
    for now in [40, 100] {
        let before = stored(&mut db);
        assert_eq!(before.len(), 80);
        let above = db.engine.version().level(0).iter().map(|t| t.meta().max_expiry).max().unwrap();
        assert_eq!(above <= now, now == 100, "the clock passes the tables' last expiry");
        let keep = db.shadow_keep().unwrap();
        let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
        assert!(!c.cleanup().unwrap().merge);
        let d = step_cleanup_under(&mut db, &mut c, usize::MAX, &mut outs, &At(now)).unwrap().unwrap();
        c.abandon(&mut db.engine);
        assert!(!d.cleanup.unwrap().dropped);
        db.engine.reclaim();
        db.check_extents();
        db.check_levels();
        let after = stored(&mut db);
        for (k, v) in &before {
            // Only the bottom's own expired values may go.
            let own = v.expiry == 90 && v.data.len() == 900;
            assert!(after.get(k) == Some(v) || (now == 100 && own && !after.contains_key(k)), "at {now}");
        }
        assert_eq!(after.len(), if now == 100 { 70 } else { 80 });
        last = Some(after);
    }
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut back = Db::recover_with(*db.engine.config(), image, db.opts).unwrap();
    assert!(Some(stored(&mut back)) == last, "a restart differs");
}
