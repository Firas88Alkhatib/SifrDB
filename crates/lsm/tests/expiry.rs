//! Expiry in the tables (ADR 0013, `compact` module docs "Expiry"): when a merge turns an expired value into a
//! tombstone and what it asks the caller's rule, a decision taken again when an output ends in between, both modes of
//! a cleanup and what makes one worth it, entries with an expiry at the edges of blocks and extents, the plan's bounds,
//! and the counts from the footer to the manifest and back.

mod common;

use std::cell::{Cell, RefCell};

use common::*;
use lsm::{
    CleanupProgress, CompactDone, CompactStats, CompactStep, Compaction, ExpiryRule, FlushPlan, Io, KeepAll,
    LevelConfig, MAX_LEVEL, OpenError, OpenTable,
};

const BOTTOM: usize = MAX_LEVEL as usize;

/// A rule from closures that notes what it was asked.
struct Ask<N, F> {
    now: N,
    may: F,
    asked: RefCell<Vec<Vec<u8>>>,
    clock_reads: Cell<u64>,
}

fn ask<N: Fn() -> u64, F: Fn(&[u8]) -> bool>(now: N, may: F) -> Ask<N, F> {
    Ask { now, may, asked: RefCell::default(), clock_reads: Cell::new(0) }
}

impl<N: Fn() -> u64, F: Fn(&[u8]) -> bool> ExpiryRule for Ask<N, F> {
    fn now(&self) -> u64 {
        self.clock_reads.set(self.clock_reads.get() + 1);
        (self.now)()
    }

    fn may_drop(&self, key: &[u8]) -> bool {
        self.asked.borrow_mut().push(key.to_vec());
        (self.may)(key)
    }
}

/// Runs `c` to its end under `rule`; the stats of every commit added up, the end, the steps taken.
fn drive(db: &mut Db, c: &mut Compaction, budget: usize, rule: &dyn ExpiryRule) -> (CompactStats, CompactDone, u64) {
    let mut sum = CompactStats::default();
    let mut buf = Vec::new();
    let mut steps = 0;
    let mut add = |s: CompactStats| {
        sum.entries_read += s.entries_read;
        sum.entries_written += s.entries_written;
        sum.shadowed += s.shadowed;
        sum.tombstones_dropped += s.tombstones_dropped;
        sum.expired += s.expired;
    };
    loop {
        steps += 1;
        match c.step(&mut db.engine, budget, rule).unwrap() {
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
            CompactStep::Committed(d) => add(d.stats),
            CompactStep::Done(d) => {
                add(d.stats);
                return (sum, d, steps);
            }
        }
    }
}

/// A forced compaction under `rule`.
fn compact(db: &mut Db, budget: usize, rule: &dyn ExpiryRule) -> (CompactStats, CompactDone, u64) {
    let mut c = db.engine.begin_compaction(true).unwrap().expect("something to compact");
    let r = drive(db, &mut c, budget, rule);
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    db.check_extents();
    db.check_levels();
    r
}

fn put(db: &mut Db, k: &[u8], v: &[u8], expiry: u64) {
    db.write_batch(&[(k, Op::PutEx(v, expiry))]).unwrap();
}

fn val(data: &[u8], expiry: u64) -> Option<Val> {
    Some(Val { data: data.to_vec(), expiry })
}

fn small_db() -> Db {
    Db::format_with(config(layout(8, 64, 1024)), Opts { compact: false, ..Opts::tiny() })
}

/// The entries of the tables without their places.
fn stored(db: &mut Db) -> Vec<(Vec<u8>, Option<Val>)> {
    db.table_entries().into_iter().map(|e| (e.2, e.3)).collect()
}

/// A value goes at its expiry exactly, not one millisecond before; the rule may refuse it; a value without an expiry
/// and a tombstone are never asked about, and neither is a value whose time has not come.
#[test]
fn a_value_goes_when_the_clock_reaches_its_expiry_and_the_rule_agrees() {
    let load = || {
        let mut db = small_db();
        put(&mut db, b"a", b"1", 100);
        put(&mut db, b"b", b"2", 101);
        put(&mut db, b"c", b"3", 0);
        put(&mut db, b"d", b"4", u64::MAX);
        db.write(b"e", None).unwrap();
        db.flush().unwrap();
        db
    };
    // (clock, does the rule agree) -> the keys asked about, the values that went.
    for (now, agree, asked, gone) in [
        (0, true, &[][..], &[][..]),
        (99, true, &[], &[]),
        (100, true, &[b"a"], &[b"a"]),
        (100, false, &[b"a"], &[]),
        (101, true, &[b"a", b"b"], &[b"a", b"b"]),
        (u64::MAX, true, &[b"a", b"b", b"d"], &[b"a", b"b", b"d"]),
    ] {
        let mut db = load();
        let rule = ask(|| now, |_| agree);
        let (s, _, steps) = compact(&mut db, 64, &rule);
        assert_eq!(*rule.asked.borrow(), asked, "at {now}");
        assert_eq!((s.expired, s.tombstones_dropped), (gone.len() as u64, gone.len() as u64 + 1), "at {now}");
        assert_eq!(s.entries_read, s.entries_written + s.tombstones_dropped);
        assert!(rule.clock_reads.get() <= steps, "the clock is read once per step");
        let all =
            [(&b"a"[..], val(b"1", 100)), (b"b", val(b"2", 101)), (b"c", val(b"3", 0)), (b"d", val(b"4", u64::MAX))];
        let want: Vec<_> =
            all.into_iter().filter(|e| !gone.iter().any(|g| &g[..] == e.0)).map(|(k, v)| (k.to_vec(), v)).collect();
        assert_eq!(stored(&mut db), want, "at {now}");
    }
    // `KeepAll` keeps the lot.
    let mut db = load();
    let (s, ..) = compact(&mut db, 64, &KeepAll);
    assert_eq!((s.expired, s.tombstones_dropped, s.entries_written), (0, 1, 4));
}

/// The newest copy decides. Expired over a live older one: both go in one merge. Live over an expired older one: the
/// older is dropped as shadowed, never judged. Refused: the newest stays, the older does not come back.
#[test]
fn only_the_newest_copy_is_judged() {
    let load = || {
        let mut db = small_db();
        put(&mut db, b"dead-over-live", b"old", 0);
        put(&mut db, b"kept-over-live", b"old", 0);
        put(&mut db, b"live-over-dead", b"old", 50);
        put(&mut db, b"tomb-over-dead", b"old", 50);
        db.flush().unwrap();
        put(&mut db, b"dead-over-live", b"new", 50);
        put(&mut db, b"kept-over-live", b"new", 50);
        put(&mut db, b"live-over-dead", b"new", 0);
        db.write(b"tomb-over-dead", None).unwrap();
        db.flush().unwrap();
        db
    };
    for budget in [1, 64] {
        let mut db = load();
        let rule = ask(|| 60, |k| k != b"kept-over-live");
        let (s, ..) = compact(&mut db, budget, &rule);
        assert_eq!(*rule.asked.borrow(), [&b"dead-over-live"[..], b"kept-over-live"]);
        assert_eq!((s.shadowed, s.expired, s.tombstones_dropped, s.entries_written), (4, 1, 2, 2));
        let want = [(b"kept-over-live".to_vec(), val(b"new", 50)), (b"live-over-dead".to_vec(), val(b"new", 0))];
        assert_eq!(stored(&mut db), want);
    }
}

/// While a deeper level may hold the key an expired value becomes a tombstone there, and the older copy below stays
/// hidden; once that tombstone reaches the bottom both are gone.
#[test]
fn an_expired_value_over_a_deeper_copy_leaves_a_tombstone() {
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
    for i in 0..60 {
        db.write(&key(i), Some(&value(i, 0, 1000))).unwrap();
    }
    db.flush().unwrap();
    assert_eq!(compact(&mut db, 64, &KeepAll).1.out_level, BOTTOM);
    put(&mut db, &key(7), &value(7, 1, 3000), 50);
    put(&mut db, &key(8), &value(8, 1, 10), 70);
    put(&mut db, b"zzz", b"below nothing", 50);
    db.flush().unwrap();
    let rule = ask(|| 60, |_| true);
    let (s, d, _) = compact(&mut db, 64, &rule);
    assert!(d.out_level < BOTTOM, "{d:?}");
    assert_eq!((s.expired, s.tombstones_dropped, s.entries_written), (2, 1, 2));
    let above: Vec<_> =
        db.table_entries().into_iter().filter(|e| usize::from(e.1) < BOTTOM).map(|e| (e.2, e.3)).collect();
    assert_eq!(above, [(key(7), None), (key(8), val(&value(8, 1, 10), 70))]);
    let meta = db.engine.version().tables()[0].meta().clone();
    assert_eq!((meta.tombstones, meta.expiring, meta.min_expiry, meta.max_expiry), (1, 1, 70, 70));
    assert_eq!(db.raw(&key(7)), None, "the copy below came back");
    // A cleanup takes the level above into the bottom.
    let mut c = db.engine.begin_cleanup(0, None).unwrap().unwrap();
    drive(&mut db, &mut c, 64, &rule);
    c.abandon(&mut db.engine);
    assert!(db.table_entries().iter().all(|e| usize::from(e.1) == BOTTOM && e.2 != key(7)));
    assert_eq!(db.raw(&key(8)), val(&value(8, 1, 10), 70));
    assert_eq!(db.raw(&key(9)), val(&value(9, 0, 1000), 0));
}

/// An output that ends before the entry just judged: the entry is judged again after the output's pages are written,
/// and only the second answer counts, whichever way it changed; the last entries all going right after an output
/// ended leaves no empty output.
#[test]
fn an_entry_judged_before_an_output_ended_is_judged_again() {
    let load = || {
        let mut db = small_db();
        for i in 0..60 {
            put(&mut db, &key(i), &value(i, 0, 1500), 50);
        }
        db.flush().unwrap();
        db
    };
    // Refused at first: an output ends when the entry is about to go into it, and the entry is asked about again.
    let mut db = load();
    let rule = ask(|| 60, |_| false);
    let (s, d, _) = compact(&mut db, 64, &rule);
    let asked = rule.asked.take();
    let twice: Vec<Vec<u8>> = asked.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0].clone()).collect();
    assert!(d.outputs.len() >= 3 && twice.len() == d.outputs.len() - 1, "{} outputs, {twice:?}", d.outputs.len());
    assert_eq!((s.expired, s.entries_written, asked.len()), (0, 60, 60 + twice.len()));
    // The answer changes between the two: a refused one goes. (The first output is as before: the same key splits.)
    let first = twice[0].clone();
    let mut db = load();
    let seen = Cell::new(0);
    let rule = ask(
        || 60,
        |k| {
            seen.set(seen.get() + u32::from(k == first));
            k == first && seen.get() == 2
        },
    );
    let (s, ..) = compact(&mut db, 64, &rule);
    assert_eq!((seen.get(), s.expired, s.tombstones_dropped, s.entries_written), (2, 1, 1, 59));
    assert!(stored(&mut db).iter().all(|e| e.0 != first) && stored(&mut db).len() == 59);
    // From that second question on everything goes: one output, the first.
    let mut db = load();
    let seen = Cell::new(0);
    let rule = ask(
        || 60,
        |k| {
            seen.set(seen.get() + u32::from(k == first));
            seen.get() >= 2
        },
    );
    let (s, d, _) = compact(&mut db, 64, &rule);
    assert_eq!(d.outputs.len(), 1, "{d:?}");
    assert_eq!(s.expired + s.entries_written, 60);
    assert!(stored(&mut db).iter().all(|e| e.0 < first));
    // The clock may pass the expiry between the two as well.
    let mut db = load();
    let steps = Cell::new(0u64);
    let writes = db.disk.writes;
    let rule = ask(
        || {
            steps.set(steps.get() + 1);
            if steps.get() > 12 { 60 } else { 49 }
        },
        |_| true,
    );
    let (s, ..) = compact(&mut db, 3, &rule);
    assert!(s.expired > 0 && s.entries_written > 0 && db.disk.writes > writes, "{s:?}");
    assert_eq!(stored(&mut db).len() as u64, s.entries_written);
}

/// An agreed entry over a deeper copy at an output's end: a tombstone was to be written, the output ended first, and
/// now the rule refuses. The whole value is written.
#[test]
fn a_tombstone_decided_before_an_output_ended_may_become_the_value_again() {
    let cfg = config(layout(8, 64, 1024));
    let lc =
        LevelConfig { base_level_pages: 12, target_table_pages: 6, l0_trigger: 100, ..Opts::tiny().levels.unwrap() };
    let load = || {
        let mut db = Db::format_with(cfg, Opts { levels: Some(lc), ..Opts::default() });
        for i in 0..80 {
            db.write(&key(i), Some(&value(i, 0, 500))).unwrap();
        }
        db.flush().unwrap();
        assert_eq!(compact(&mut db, 64, &KeepAll).1.out_level, BOTTOM);
        for i in 0..80 {
            put(&mut db, &key(i), &value(i, 1, if i % 2 == 0 { 900 } else { 2500 }), if i % 2 == 0 { 0 } else { 50 });
        }
        db.flush().unwrap();
        db
    };
    let mut db = load();
    // Agrees the first time it is asked about a key, refuses the second.
    let last = RefCell::new(Vec::new());
    let rule = ask(|| 60, |k| std::mem::replace(&mut *last.borrow_mut(), k.to_vec()) != k);
    let (s, d, _) = compact(&mut db, 64, &rule);
    assert!(d.out_level < BOTTOM, "{d:?}");
    let asked = rule.asked.take();
    let twice: Vec<Vec<u8>> = asked.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0].clone()).collect();
    assert!(!twice.is_empty() && twice.len() < 40, "{} of 40 asked twice", twice.len());
    assert_eq!(s.expired, 40 - twice.len() as u64);
    for i in 0..80u64 {
        let k = key(i);
        let want = match i % 2 {
            0 => val(&value(i, 1, 900), 0),
            _ if twice.contains(&k) => val(&value(i, 1, 2500), 50),
            _ => None,
        };
        assert!(db.raw(&k) == want, "key {i}");
    }
}

/// Both modes of a cleanup: expired values at the bottom go, above it they go with the tables (merge) or stay and
/// hide the older copies, which go (shadow); refused and later ones stay.
#[test]
fn a_cleanup_drops_expired_values_in_both_modes() {
    for merge in [true, false] {
        let mut db = small_db();
        // The bottom: every fourth key expires at 50, the others never.
        for i in 0..80 {
            put(&mut db, &key(i), &value(i, 0, 900), if i % 4 == 0 { 50 } else { 0 });
        }
        db.flush().unwrap();
        db.compact(true).unwrap().unwrap();
        // Above: 1 of 8 expires at 50, over a live copy; 3 of 8 at 90; new keys that expired between them.
        for i in 0..80 {
            match i % 8 {
                1 => put(&mut db, &key(i), &value(i, 1, 300), 50),
                3 => put(&mut db, &key(i), &value(i, 1, 300), 90),
                5 => put(&mut db, &[&key(i)[..], b"+"].concat(), b"new", 50),
                _ => {}
            }
        }
        db.flush().unwrap();
        let refused = [key(8), key(9)];
        let rule = ask(|| 60, |k| !refused.iter().any(|r| r == k));
        let keep = if merge { 0 } else { db.shadow_keep().unwrap() };
        let mut c = db.engine.begin_cleanup(keep, None).unwrap().unwrap();
        let (s, d, _) = drive(&mut db, &mut c, 5, &rule);
        c.abandon(&mut db.engine);
        db.engine.reclaim();
        let p: CleanupProgress = d.cleanup.unwrap();
        assert_eq!((p.merge, p.dropped), (merge, merge));
        assert!(p.steps >= 3);
        // The bottom's 20 less the refused one; with the merge the 10 and the 10 above, less the refused one.
        assert_eq!(s.expired, if merge { 19 + 19 } else { 19 }, "{s:?}");
        assert_eq!(s.tombstones_dropped, s.expired);
        for (_, level, k, v) in db.table_entries() {
            let v = v.expect("a tombstone was written");
            let above = usize::from(level) < BOTTOM;
            assert!(!merge || !above, "the tables above went");
            assert!(above || !v.expired(60) || refused.contains(&k), "an expired value stayed at the bottom");
        }
        for i in 0..80 {
            let raw = db.raw(&key(i));
            let want = match i % 8 {
                _ if i == 8 => val(&value(i, 0, 900), 50),
                0 | 4 => None,
                1 if merge && i != 9 => None,
                1 => val(&value(i, 1, 300), 50),
                3 => val(&value(i, 1, 300), 90),
                _ => val(&value(i, 0, 900), 0),
            };
            assert!(raw == want, "key {i}, merge {merge}: {:?}", raw.map(|v| (v.data.len(), v.expiry)));
        }
        db.check_extents();
        db.check_levels();
    }
}

/// What makes a cleanup worth it counts a table's expiring entries once its *last* expiry has come, above the bottom
/// level only, next to its tombstones.
#[test]
fn cleanup_counts_expired_tables_like_tombstones() {
    let mut db = small_db();
    assert_eq!(db.engine.cleanup_counts(u64::MAX), (0, 0), "no tables");
    for i in 0..64 {
        put(&mut db, &key(i), &value(i, 0, 200), 10);
    }
    db.flush().unwrap();
    db.compact(true).unwrap().unwrap();
    assert_eq!(db.engine.cleanup_counts(u64::MAX), (0, 64), "the bottom level's own do not count");
    // One table: a tombstone, a plain value, two that expire at 50 and 80. Another: one at 60.
    db.write(&key(1), None).unwrap();
    db.write(&key(2), Some(b"v")).unwrap();
    put(&mut db, &key(3), b"v", 80);
    put(&mut db, &key(4), b"v", 50);
    db.flush().unwrap();
    put(&mut db, &key(5), b"v", 60);
    db.flush().unwrap();
    for (now, deletes) in [(0, 1), (50, 1), (59, 1), (60, 2), (79, 2), (80, 4), (u64::MAX, 4)] {
        assert_eq!(db.engine.cleanup_counts(now), (deletes, 64), "at {now}");
        // No cleanup ran against any of them: all are new.
        assert_eq!(db.engine.cleanup_new(now), (deletes, 64), "at {now}");
        // One in 16 of 64 entries: 4.
        assert_eq!(db.engine.cleanup_worth(now), deletes >= 4, "at {now}");
    }
}

/// Entries whose block is just full, or just not, with their expiry, each alone in an output and in pairs, written by
/// a flush and by a compaction into extents of every size down to one that just holds them: never a `State` error (an
/// extent too small for its table), and everything reads back.
#[test]
fn entries_with_an_expiry_at_page_and_extent_edges() {
    for pages in 1..=3usize {
        for off in 0..48usize {
            let len = pages * PAGE - off;
            let cfg = config(layout(8, 256, 192));
            let lc = LevelConfig { target_table_pages: 1, ..Opts::tiny().levels.unwrap() };
            let lc = LevelConfig { headroom: false, ..lc };
            let mut db = Db::format_with(cfg, Opts { levels: Some(lc), compact: false, budget: 3, ..Opts::default() });
            let vals: Vec<Vec<u8>> = (0..4).map(|i| value(i, 0, if i == 2 { 10 } else { len })).collect();
            for (i, v) in vals.iter().enumerate() {
                put(&mut db, &key(i as u64), v, if i == 3 { 0 } else { u64::MAX - i as u64 });
            }
            db.flush().unwrap();
            // From too few free pages for the outputs on, one more each time (taken by a flush that never commits,
            // begun after the compaction: its begin asks for more room than it needs).
            let free = db.engine.extents().free_pages();
            let mut done_at = None;
            for run in 1..=free {
                let mut c = db.engine.begin_compaction(true).unwrap().expect("something to compact");
                let cp = db.engine.checkpoint();
                let taken = (0..=free - run).rev().find_map(|pages| {
                    let plan = FlushPlan {
                        entries: 1,
                        key_bytes: 1,
                        value_bytes: pages * PAGE as u64,
                        expiring: 0,
                        min_lsn: cp.lsn,
                        max_lsn: cp.lsn,
                        checkpoint: cp,
                    };
                    let f = db.engine.begin_flush(plan).ok()?;
                    if f.extent().pages <= free - run {
                        return Some(f);
                    }
                    f.abandon(&mut db.engine);
                    None
                });
                let done = step_all(&mut db, &mut c);
                c.abandon(&mut db.engine);
                if let Some(f) = taken {
                    f.abandon(&mut db.engine);
                }
                db.engine.reclaim();
                db.check_extents();
                if done {
                    done_at = Some(run);
                    break;
                }
            }
            // The three large values take `pages` or one more each, next to an index, a filter and a footer.
            let done_at = done_at.expect("compacted");
            assert!((pages as u64 + 3..free / 2).contains(&done_at), "{len} bytes: {done_at} of {free} pages");
            assert!(db.engine.version().level(0).is_empty(), "never compacted: {len} bytes");
            for (i, v) in vals.iter().enumerate() {
                assert!(
                    db.raw(&key(i as u64)) == val(v, if i == 3 { 0 } else { u64::MAX - i as u64 }),
                    "{len}: key {i}"
                );
            }
        }
    }
}

/// Runs `c` to its end (true) or until it is out of room (false).
fn step_all(db: &mut Db, c: &mut Compaction) -> bool {
    let mut buf = Vec::new();
    loop {
        match c.step(&mut db.engine, 3, &KeepAll) {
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
            Ok(CompactStep::Yield) => {}
            Ok(CompactStep::Committed(_)) => unreachable!(),
            Ok(CompactStep::Done(_)) => return true,
            Err(lsm::CompactError::NoSpace { .. }) => return false,
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The plan's bounds count 8 bytes per entry with an expiry.
#[test]
fn a_plan_counts_the_expiries() {
    let db = small_db();
    let plan = FlushPlan {
        entries: 1 << 20,
        key_bytes: 8 << 20,
        value_bytes: 0,
        expiring: 0,
        min_lsn: 0,
        max_lsn: 0,
        checkpoint: db.engine.checkpoint(),
    };
    let (min, max) = plan.page_bounds(10);
    let (min8, max8) = FlushPlan { expiring: 1 << 20, ..plan }.page_bounds(10);
    let pages = (8 << 20) / PAGE as u64;
    assert_eq!(min8 - min, pages);
    assert!(max8 - max >= 3 * pages, "{max8} after {max}");
    let same = FlushPlan { value_bytes: 8 << 20, ..plan }.page_bounds(10);
    assert_eq!((min8, max8), same, "as much as 8 more value bytes each");
}

/// The counts a flush gives go through the manifest and a restart; a manifest entry that differs from the footer in
/// any of them is refused when the table opens.
#[test]
fn the_expiry_counts_survive_a_restart_and_must_match_the_footer() {
    let mut db = small_db();
    put(&mut db, b"a", b"1", 30);
    put(&mut db, b"b", b"2", 20);
    put(&mut db, b"c", b"3", 0);
    db.write(b"d", None).unwrap();
    db.flush().unwrap();
    let cfg = *db.engine.config();
    let mut back = Db::recover(cfg, db.disk.crash(CrashMode::LoseAll)).unwrap();
    let v = back.engine.version();
    let t = &v.tables()[0];
    let (m, f) = (t.meta().clone(), *t.footer());
    assert_eq!((m.entries, m.tombstones, m.expiring, m.min_expiry, m.max_expiry), (4, 1, 2, 20, 30));
    assert_eq!((f.expiring, f.min_expiry, f.max_expiry), (2, 20, 30));
    assert_eq!(back.raw(b"a"), val(b"1", 30));
    assert_eq!(back.raw(b"c"), val(b"3", 0));
    let mut table = vec![0u8; m.extent.pages as usize * PAGE];
    let at = cfg.layout.tables.start + m.extent.page * cfg.layout.blocks_per_page();
    lsm::ReadDisk::read(&mut back.disk, at, &mut table).unwrap();
    let open = |m: &lsm::TableMeta| {
        let part = |h: sstable::BlockHandle| &table[h.range()];
        OpenTable::open(cfg.crc, m.clone(), part(f.handle()), part(f.index), part(f.filter)).map(|_| ())
    };
    assert_eq!(open(&m), Ok(()));
    for bad in [
        lsm::TableMeta { expiring: 1, ..m.clone() },
        lsm::TableMeta { min_expiry: 21, ..m.clone() },
        lsm::TableMeta { max_expiry: 31, ..m.clone() },
    ] {
        assert_eq!(open(&bad), Err(OpenError::Mismatch));
    }
}
