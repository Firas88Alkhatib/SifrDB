//! What a cleanup counts as new (roadmap 8.2b-iv, `compact` module docs "Baseline"): the tables a shadow-mode
//! cleanup ran to its end against are flagged and count nothing, whenever their entries expire; the flags follow the
//! tables through compactions above the bottom level, stay when a compaction moves entries under them (counted as
//! the bound of what they hide), and are forgotten by everything else that changes the bottom level. First each rule alone, on small shapes of
//! three levels (L0, the level above the bottom one, the bottom); then random flushes, compactions and cleanups in
//! both modes, cut at any step and resumed as the kernel resumes them, under a moving clock, with the two properties
//! checked after every op ([`Db::check_baseline`]): nothing a cleanup ran against is counted again, and the flagged
//! tables hold no more keys of the bottom level than entries were moved under them.

mod common;

use common::*;
use lsm::{CompactError, CompactStep, Io, KeepAll, MAX_LEVEL};

const BOTTOM: usize = MAX_LEVEL as usize;
/// The level L0 compacts into once the bottom level is larger than the base size ([`opts`]).
const MID: usize = BOTTOM - 1;

/// Tiny tables and levels, no compaction but the tests' own, and a base size the tests' bottom level (about 26
/// pages) is larger than, by less than the ratio: three levels (L0, [`MID`], the bottom).
fn opts() -> Opts {
    let tiny = Opts::tiny();
    let levels = lsm::LevelConfig { base_level_pages: 20, ..tiny.levels.unwrap() };
    Opts { levels: Some(levels), compact: false, ..tiny }
}

/// Keys `100, 110, ..` (60 of them, 1000-byte values) in a few tables of the bottom level, nothing above it. The
/// bottom level is larger than the base size, so L0 compacts into the level above it from here on.
fn bottom_only() -> Db {
    bottom_of(60, 1000)
}

/// [`bottom_only`] with `n` keys and values of `len` bytes.
fn bottom_of(n: u64, len: usize) -> Db {
    let mut db = Db::format_with(config(layout(8, 64, 1024)), opts());
    for k in 0..n {
        db.write(&key(100 + k * 10), Some(&value(k, 0, len))).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().expect("L0 into the bottom level");
    let v = db.engine.version();
    assert!(v.level(BOTTOM).len() >= 3 && v.tables().len() == v.level(BOTTOM).len(), "{:?}", db.engine.level_sizes());
    assert_eq!(db.engine.level_sizes().l0_output(), MID, "L0 would compact into the bottom level");
    drop(v);
    db
}

/// One L0 table: tombstones for the bottom keys `100 + 10 i` of `dels`, and `(key, expiry)` values of 40 bytes.
fn table(db: &mut Db, dels: &[u64], timed: &[(u64, u64)]) -> u64 {
    let keys: Vec<u64> = dels.iter().map(|i| 100 + i * 10).collect();
    table_of(db, &keys, timed)
}

/// One L0 table: tombstones for the keys `dels`, and `(key, expiry)` values of 40 bytes.
fn table_of(db: &mut Db, dels: &[u64], timed: &[(u64, u64)]) -> u64 {
    for &k in dels {
        db.write(&key(k), None).unwrap();
    }
    for &(k, e) in timed {
        db.write_batch(&[(&key(k), Op::PutEx(&value(k, e, 40), e))]).unwrap();
    }
    db.flush().unwrap();
    let id = db.engine.version().level(0)[0].id();
    assert_eq!(meta(db, id), (0, dels.len() as u64, timed.len() as u64), "the new table");
    id
}

/// Table `id`'s level, tombstones and entries with an expiry.
fn meta(db: &Db, id: u64) -> (usize, u64, u64) {
    let v = db.engine.version();
    let t = v.tables().iter().find(|t| t.id() == id).unwrap_or_else(|| panic!("no table {id}"));
    (usize::from(t.meta().level), t.meta().tombstones, t.meta().expiring)
}

fn flagged(db: &Db, id: u64) -> bool {
    db.engine.version().tables().iter().any(|t| t.id() == id && t.is_cleaned())
}

/// The ids of level `level`'s tables.
fn ids(db: &Db, level: usize) -> Vec<u64> {
    db.engine.version().level(level).iter().map(|t| t.id()).collect()
}

/// A shadow-mode cleanup to its end.
fn shadow(db: &mut Db) -> lsm::CleanupProgress {
    db.cleanup_keep = Some(db.shadow_keep().expect("room for the shadow mode only"));
    let d = db.cleanup().unwrap().expect("a cleanup applies");
    db.cleanup_keep = None;
    let p = d.cleanup.unwrap();
    assert!(!p.merge && !p.dropped, "{p:?}");
    db.engine.reclaim();
    db.check_baseline();
    p
}

/// The forced compaction of `level` into `out_level` (the picker's choice: the test's shape must make it so), to its
/// commit; the new tables' ids.
fn pick(db: &mut Db, level: usize, out_level: usize) -> Vec<u64> {
    let p = db.engine.pick_compaction(true).expect("something to compact");
    assert_eq!(
        (p.level, p.out_level),
        (level, out_level),
        "not the pick the test is about: {:?}",
        db.engine.level_sizes()
    );
    let d = db.compact(true).unwrap().unwrap();
    assert_eq!((d.level, d.out_level), (level, out_level));
    db.engine.reclaim();
    db.check_baseline();
    d.outputs
}

/// Steps `c` until `commits` of its steps committed (`None`) or it is done.
fn step(db: &mut Db, c: &mut lsm::Compaction, commits: usize) -> Result<Option<lsm::CompactDone>, CompactError> {
    let mut buf = Vec::new();
    let mut seen = 0;
    loop {
        match c.step(&mut db.engine, 16, &KeepAll)? {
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
            CompactStep::Committed(_) => {
                seen += 1;
                if seen == commits {
                    return Ok(None);
                }
            }
            CompactStep::Done(d) => return Ok(Some(d)),
        }
    }
}

/// The new deletes at `now`.
fn new(db: &Db, now: u64) -> u64 {
    db.engine.cleanup_new(now).0
}

/// A table a shadow-mode cleanup ran against counts nothing, before and after its entries expire; the raw totals
/// still have it. A table that came in after the pass counts: its tombstones at once, its entries with an expiry
/// once the last of them passed.
#[test]
fn flagged_tables_never_count_and_unflagged_ones_do() {
    let mut db = bottom_only();
    let a = table(&mut db, &[5, 6, 7, 25], &[(155, 50), (255, 90), (355, 90)]);
    for now in [0, 49, 50, 89] {
        assert_eq!(new(&db, now), 4, "at {now}");
    }
    assert_eq!((new(&db, 90), new(&db, u64::MAX)), (7, 7));
    assert_eq!(db.engine.cleanup_baseline(), (None, 0));
    let entries = db.engine.cleanup_new(0).1;
    assert!(db.engine.cleanup_worth(0) && entries <= 60, "4 new deletes for {entries} entries");

    let p = shadow(&mut db);
    assert!(p.steps >= 2, "{p:?}");
    assert!(flagged(&db, a));
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0));
    let entries = db.engine.cleanup_new(0).1;
    assert_eq!(entries, 56, "the bottom level lost the four deleted keys");
    for now in [0, 50, 89, 90, 1 << 40, u64::MAX] {
        assert_eq!(db.engine.cleanup_new(now), (0, entries), "a table the pass ran against counts at {now}");
        assert!(!db.engine.cleanup_worth(now), "at {now}");
    }
    assert_eq!(db.engine.cleanup_counts(u64::MAX), (7, entries), "the raw totals know no flags");

    // After the pass: two tombstones and three entries that expire by 70.
    let b = table(&mut db, &[30, 31], &[(455, 60), (555, 70), (655, 70)]);
    assert!(!flagged(&db, b) && flagged(&db, a));
    for (now, want) in [(0, 2), (60, 2), (69, 2), (70, 5), (89, 5), (90, 5), (u64::MAX, 5)] {
        assert_eq!(db.engine.cleanup_new(now), (want, entries), "at {now}");
        // One in 16 of 56 entries: 4.
        assert_eq!(db.engine.cleanup_worth(now), want >= 4, "at {now}");
    }
    db.check_baseline();
    // A restart forgets: everything counts as new.
    let image = db.disk.crash(CrashMode::LoseAll);
    let back = Db::recover_with(*db.engine.config(), image, db.opts).unwrap();
    assert_eq!(back.engine.cleanup_baseline(), (None, 0));
    assert_eq!((new(&back, 0), new(&back, u64::MAX)), (6, 12));
}

/// The property of [`lsm::Engine::cleanup_next_expiry`], exactly: from `after` the count of new deletes stays as it
/// is until the time returned and differs there (`None`: it never differs again). Checked at every time in a window
/// after `after` and at every table's last expiry and its neighbours (the count changes nowhere else). Returns the
/// answer.
fn check_next_expiry(db: &Db, after: u64) -> Option<u64> {
    let e = &db.engine;
    let (next, at_after) = (e.cleanup_next_expiry(after), e.cleanup_new(after));
    let v = e.version();
    let mut times: Vec<u64> = (after..after.saturating_add(160)).collect();
    for t in v.tables() {
        let x = t.meta().max_expiry;
        times.extend([x.saturating_sub(1), x, x.saturating_add(1)]);
    }
    times.push(u64::MAX);
    drop(v);
    match next {
        Some(next) => {
            assert!(next > after, "the next expiry {next} is not after {after}");
            assert_ne!(e.cleanup_new(next), at_after, "nothing changes at {next} (after {after})");
            assert_eq!(e.cleanup_new(next - 1), at_after, "the count changed before {next} (after {after})");
            for &t in times.iter().filter(|&&t| t > after && t < next) {
                assert_eq!(e.cleanup_new(t), at_after, "the count changed at {t}, before {next} (after {after})");
            }
        }
        None => {
            for &t in times.iter().filter(|&&t| t > after) {
                assert_eq!(e.cleanup_new(t), at_after, "the count changes at {t} with no next expiry after {after}");
            }
        }
    }
    next
}

/// The next expiry that changes what a cleanup counts: the smallest last expiry strictly after the time asked
/// about, of the tables above the bottom level that are not flagged and hold entries with an expiry. Not a table's
/// earlier expiries (its entries count only once all of them passed), not a table without expiries, not one the
/// bottom level holds, not one a shadow-mode cleanup ran against.
#[test]
fn the_next_expiry_is_the_smallest_last_expiry_a_cleanup_would_count() {
    let mut db = bottom_only();
    assert_eq!(db.engine.cleanup_next_expiry(0), None, "no table above the bottom level");
    // Entries with an expiry in the bottom level only: they are no deletes above it.
    db.write_batch(&[(&key(155), Op::PutEx(&value(155, 40, 40), 40))]).unwrap();
    db.flush().unwrap();
    db.compact(true).unwrap().expect("L0 goes down");
    while db.engine.version().bottom() != Some(BOTTOM) || !ids(&db, MID).is_empty() || !ids(&db, 0).is_empty() {
        db.compact(true).unwrap().expect("down to the bottom level");
    }
    let v = db.engine.version();
    assert!(v.level(BOTTOM).iter().any(|t| t.meta().expiring == 1 && t.meta().max_expiry == 40), "the timed entry");
    drop(v);
    for after in [0, 39, 40, u64::MAX] {
        assert_eq!(check_next_expiry(&db, after), None, "a bottom table's expiry after {after}");
    }
    // A table of tombstones only: nothing changes by time.
    table(&mut db, &[1, 2], &[]);
    assert_eq!(check_next_expiry(&db, 0), None, "a table without expiries");
    // Expiries 50 and 90 in one table: its last one counts, and only strictly after the time asked about.
    let a = table(&mut db, &[3], &[(165, 50), (255, 90), (355, 90)]);
    for (after, want) in [(0, Some(90)), (49, Some(90)), (50, Some(90)), (89, Some(90)), (90, None), (u64::MAX, None)] {
        assert_eq!(check_next_expiry(&db, after), want, "after {after}");
    }
    // A second one that ends earlier: the smaller of the two, then the other.
    let b = table(&mut db, &[], &[(455, 60), (555, 70)]);
    for (after, want) in [(0, Some(70)), (59, Some(70)), (69, Some(70)), (70, Some(90)), (89, Some(90)), (90, None)] {
        assert_eq!(check_next_expiry(&db, after), want, "after {after}");
    }
    // A shadow-mode cleanup ran against all of them: flagged, they count nothing at any time, so no time is next.
    shadow(&mut db);
    assert!(flagged(&db, a) && flagged(&db, b));
    for after in [0, 69, 70, 89, 90] {
        assert_eq!(check_next_expiry(&db, after), None, "flagged tables, after {after}");
    }
    // One that came in after the pass counts again, beside the flagged ones with later expiries.
    let c = table(&mut db, &[], &[(655, 65)]);
    assert!(!flagged(&db, c));
    for (after, want) in [(0, Some(65)), (64, Some(65)), (65, None), (70, None)] {
        assert_eq!(check_next_expiry(&db, after), want, "after {after}");
    }
    // The largest time: an expiry of `u64::MAX` is next for every earlier time, and for none after it.
    table(&mut db, &[], &[(755, u64::MAX)]);
    assert_eq!(check_next_expiry(&db, 65), Some(u64::MAX));
    assert_eq!(check_next_expiry(&db, u64::MAX - 1), Some(u64::MAX));
    assert_eq!(check_next_expiry(&db, u64::MAX), None);
}

/// A compaction above the bottom level whose inputs are all flagged flags its outputs: they still count nothing.
#[test]
fn a_pick_of_flagged_tables_above_the_bottom_flags_its_outputs() {
    let mut db = bottom_only();
    table(&mut db, &[5, 6], &[(155, 50)]);
    let mid = pick(&mut db, 0, MID);
    assert_eq!(mid.len(), 1);
    let l0 = table(&mut db, &[7, 25], &[(156, 60), (255, 90)]);
    assert_eq!(new(&db, u64::MAX), 7);
    shadow(&mut db);
    assert!(flagged(&db, l0) && flagged(&db, mid[0]));
    // Both go into the level above the bottom one.
    let out = pick(&mut db, 0, MID);
    assert_eq!(ids(&db, MID), out, "the outputs replaced both inputs");
    assert!(ids(&db, 0).is_empty() && !out.is_empty());
    assert!(out.iter().all(|&id| flagged(&db, id)), "an output of flagged inputs is not flagged");
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0));
    let raw = db.engine.cleanup_counts(u64::MAX).0;
    assert!(raw >= 4, "the outputs kept {raw} deletes");
    for now in [0, 60, 90, u64::MAX] {
        assert_eq!(new(&db, now), 0, "at {now}");
    }
}

/// A compaction above the bottom level of a flagged table with one that is not: its outputs are not flagged, and
/// only the tombstones that are new count (the flagged input's are remembered as a credit). The flagged input's
/// entries with an expiry count once the output's last expiry passed (a wasted pass at most).
#[test]
fn a_mixed_pick_counts_only_the_new_tombstones() {
    let mut db = bottom_only();
    table(&mut db, &[5, 6, 7, 35, 36, 37], &[(155, 50), (255, 50)]);
    let mid = pick(&mut db, 0, MID);
    shadow(&mut db);
    assert!(flagged(&db, mid[0]));
    assert_eq!(meta(&db, mid[0]), (MID, 6, 2));
    // New: two tombstones, one entry that expires at 80.
    let l0 = table(&mut db, &[8, 38], &[(355, 80)]);
    assert_eq!((new(&db, 0), new(&db, u64::MAX)), (2, 3));
    let out = pick(&mut db, 0, MID);
    assert!(!ids(&db, MID).contains(&mid[0]) && !ids(&db, 0).contains(&l0), "the pick took both tables");
    assert!(out.iter().all(|&id| !flagged(&db, id)), "an output of a mixed pick is flagged");
    let tombstones: u64 = out.iter().map(|&id| meta(&db, id).1).sum();
    let expiring: u64 = out.iter().map(|&id| meta(&db, id).2).sum();
    assert_eq!((tombstones, expiring), (8, 3), "the outputs hold both inputs' entries");
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 6), "the flagged input's tombstones as the credit");
    for now in [0, 50, 79] {
        assert_eq!(new(&db, now), 2, "only the new tombstones at {now}");
    }
    // The output's last expiry passed: all its entries with one count, the two the pass ran against too.
    assert_eq!((new(&db, 80), new(&db, u64::MAX)), (5, 5));
    db.check_baseline();
}

/// The keys the bottom level holds although a table above deletes them (copies a cleanup would drop).
fn hidden(db: &mut Db) -> usize {
    let stored = db.table_entries();
    stored.iter().filter(|e| usize::from(e.1) == BOTTOM && db.get(&e.2).is_none()).count()
}

/// A bottom level of 120 keys, then above it (all flagged by a shadow-mode cleanup): values for 24 new keys in the
/// level above the bottom one, in a few tables, and an L0 table that deletes `dels` of them (by their index).
/// Returns the L0 table's id.
fn flagged_over_values(dels: &[u64]) -> (Db, u64) {
    let mut db = bottom_of(120, 500);
    // Older, to go down: about a page each, so their level is well over its target.
    for i in 0..24u64 {
        db.write(&key(105 + i * 50), Some(&value(i, 1, 3500))).unwrap();
    }
    db.flush().unwrap();
    let mid = pick(&mut db, 0, MID);
    assert!(mid.len() >= 3, "{mid:?}");
    // Newer, to stay: it deletes some of those keys.
    let keys: Vec<u64> = dels.iter().map(|i| 105 + i * 50).collect();
    let l0 = table_of(&mut db, &keys, &[]);
    shadow(&mut db);
    assert!(flagged(&db, l0) && mid.iter().all(|&id| flagged(&db, id)));
    assert_eq!((new(&db, u64::MAX), db.engine.cleanup_moved(), hidden(&mut db)), (0, 0, 0));
    (db, l0)
}

/// A compaction into the bottom level puts data under the newer flagged tables above, whose deletes never ran
/// against it. The flags stay and those deletes still count nothing (a pass for them would rewrite the bottom
/// tables for little); the entries that moved are counted, and bound the bottom copies the baseline hides. The next
/// shadow-mode end drops those copies and starts the count at 0 again.
#[test]
fn a_pick_into_the_bottom_level_keeps_the_flags_and_counts_what_moved() {
    let dels = [0u64, 1, 2, 3, 4, 5, 6, 7, 8, 9];
    let (mut db, l0) = flagged_over_values(&dels);
    let (mut picks, mut moved) = (0, 0);
    // The level above the bottom one goes down a table at a time, under the L0 table.
    while db.engine.pick_compaction(true).is_some_and(|p| (p.level, p.out_level) == (MID, BOTTOM)) {
        let before = ids(&db, MID);
        let entries = |db: &Db, gone: &[u64]| {
            let v = db.engine.version();
            v.tables().iter().filter(|t| gone.contains(&t.id())).map(|t| t.meta().entries).sum::<u64>()
        };
        let all = entries(&db, &before);
        pick(&mut db, MID, BOTTOM);
        moved += all - entries(&db, &before);
        assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0), "the pick forgot the baseline");
        assert!(flagged(&db, l0) && ids(&db, 0) == [l0], "the L0 table stays above, flagged");
        assert!(ids(&db, MID).iter().all(|&id| flagged(&db, id)), "a table that stayed lost its flag");
        assert_eq!(db.engine.cleanup_moved(), moved, "the entries that went under the flagged tables");
        // The L0 table's deletes still count nothing, whatever moved under them.
        for now in [0, u64::MAX] {
            assert_eq!(new(&db, now), 0, "at {now}, {moved} moved");
            assert!(!db.engine.cleanup_worth(now), "at {now}, {moved} moved");
        }
        assert!(hidden(&mut db) as u64 <= moved.min(dels.len() as u64), "more copies hidden than moved");
        picks += 1;
    }
    assert!(picks >= 2, "{picks} picks into the bottom level");
    assert!(hidden(&mut db) >= 4, "no deleted key went under the L0 table: the test shows nothing");
    // The next cleanup (one that new deletes are worth; here asked for): the copies go, nothing counts as moved.
    shadow(&mut db);
    assert_eq!((db.engine.cleanup_moved(), new(&db, u64::MAX), hidden(&mut db)), (0, 0, 0));
    assert!(flagged(&db, l0));
}

/// What moved is forgotten with the flags: a removal leaves no count, and the deletes count in full.
#[test]
fn the_entries_moved_are_forgotten_with_the_baseline() {
    let (mut db, l0) = flagged_over_values(&[0, 1]);
    pick(&mut db, MID, BOTTOM);
    assert!(db.engine.cleanup_moved() > 0 && flagged(&db, l0));
    let one = *ids(&db, BOTTOM).last().unwrap();
    db.remove(&[one]).unwrap();
    assert_eq!((db.engine.cleanup_baseline(), db.engine.cleanup_moved()), ((None, 0), 0));
    assert!(!flagged(&db, l0));
    assert_eq!(new(&db, 0), 2);
    db.check_baseline();
}

/// A shadow-mode cleanup that drops every entry of its bottom level leaves another level (or none) as the deepest
/// one: no baseline, no flag.
#[test]
fn a_pass_that_empties_its_bottom_level_sets_no_baseline() {
    let mut db = Db::format_with(config(layout(8, 64, 1024)), opts());
    for k in 0..30u64 {
        db.write(&key(100 + k * 10), Some(&value(k, 0, 1000))).unwrap();
    }
    db.flush().unwrap();
    db.compact(true).unwrap().unwrap();
    assert!(ids(&db, BOTTOM).len() >= 2);
    let all: Vec<u64> = (0..30).collect();
    let l0 = table(&mut db, &all, &[]);
    let p = shadow(&mut db);
    assert!(p.steps >= 2 && ids(&db, BOTTOM).is_empty(), "{p:?}");
    assert_eq!(db.engine.version().bottom(), None);
    assert_eq!(db.engine.cleanup_baseline(), (None, 0), "a baseline over a level that holds nothing");
    assert!(!flagged(&db, l0));
    assert_eq!(db.counts.shadow_ends, 1, "the pass did not run to its end");
}

/// A level below the baseline's one comes to hold tables: the flags referred to the old bottom level and go.
#[test]
fn a_deeper_level_appearing_clears_the_baseline() {
    let mut db = bottom_only();
    for i in 0..24u64 {
        db.write(&key(105 + i * 10), Some(&value(i, 1, 1000))).unwrap();
    }
    db.flush().unwrap();
    pick(&mut db, 0, MID);
    // The bottom level's tables removed: the level above it is the deepest one now.
    let gone = ids(&db, BOTTOM);
    db.remove(&gone).unwrap();
    db.engine.reclaim();
    assert_eq!(db.engine.version().bottom(), Some(MID));
    let l0 = table_of(&mut db, &[125, 135, 225, 235], &[]);
    shadow(&mut db);
    assert!(flagged(&db, l0));
    assert_eq!(db.engine.cleanup_baseline(), (Some(MID), 0));
    assert_eq!(new(&db, u64::MAX), 0);
    // A table of that level goes one down.
    pick(&mut db, MID, BOTTOM);
    assert!(!ids(&db, BOTTOM).is_empty() && ids(&db, 0) == [l0]);
    assert_eq!(db.engine.cleanup_baseline(), (None, 0));
    assert!(!flagged(&db, l0));
    assert_eq!(new(&db, 0), 4);
}

/// A removal (FLUSHALL) forgets everything, whatever it removed.
#[test]
fn a_removal_clears_the_baseline() {
    let mut db = bottom_only();
    let a = table(&mut db, &[5, 6, 7, 25], &[(155, 50)]);
    shadow(&mut db);
    assert!(flagged(&db, a) && new(&db, u64::MAX) == 0);
    let one = ids(&db, BOTTOM)[0];
    db.remove(&[one]).unwrap();
    assert_eq!(db.engine.cleanup_baseline(), (None, 0));
    assert!(!flagged(&db, a), "the table is still there, and counts again");
    assert_eq!((new(&db, 0), new(&db, u64::MAX)), (4, 5));
    db.check_baseline();
}

/// A merge-mode cleanup forgets the flags at its first committed step (it writes copies of the tables above into
/// the bottom level) and leaves none at its end; abandoned after a step it leaves no resume point, and the next
/// cleanup, started over in the shadow mode, drops those copies.
#[test]
fn a_merge_mode_cleanup_leaves_nothing_flagged_and_no_resume_point() {
    let mut db = bottom_only();
    // Values over bottom keys, so that a merge-mode step leaves copies of them in the bottom level.
    for i in (0..60u64).step_by(4) {
        db.write(&key(100 + i * 10), Some(&value(i, 1, 300))).unwrap();
    }
    db.flush().unwrap();
    let a = ids(&db, 0)[0];
    let b = table(&mut db, &[1, 21, 41], &[]);
    shadow(&mut db);
    assert!(flagged(&db, a) && flagged(&db, b));
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0));

    let mut c = db.engine.begin_cleanup(0, None).unwrap().expect("a cleanup applies");
    assert!(c.cleanup().unwrap().merge, "no room for the merge mode");
    assert!(flagged(&db, a), "the begin changes nothing");
    assert!(step(&mut db, &mut c, 1).unwrap().is_none());
    assert_eq!(db.engine.cleanup_baseline(), (None, 0), "a merge-mode step left the baseline");
    assert!(!flagged(&db, a) && !flagged(&db, b));
    assert_eq!(new(&db, 0), 3, "the tables above count again");
    assert_eq!(c.cleanup_resume(), None, "a resume point after a merge-mode step");
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    // The step's range holds copies of the values above it.
    let copies = |db: &mut Db| {
        let stored = db.table_entries();
        let above: Vec<&Vec<u8>> = stored.iter().filter(|e| usize::from(e.1) < BOTTOM).map(|e| &e.2).collect();
        stored.iter().filter(|e| usize::from(e.1) == BOTTOM && above.contains(&&e.2)).count()
    };
    assert!(copies(&mut db) >= 2, "the merge-mode step wrote no copy: the test shows nothing");
    // Started over in the shadow mode: every range again, the copies go, and the pass may set the baseline.
    let p = shadow(&mut db);
    assert_eq!(p.resumed, 0, "{p:?}");
    assert_eq!(copies(&mut db), 0, "a copy of a table above stayed in the bottom level");
    assert!(flagged(&db, a) && flagged(&db, b));

    // To its end in the merge mode: the tables above are gone, and nothing is flagged.
    table(&mut db, &[2, 22], &[]);
    db.cleanup_keep = Some(0);
    let d = db.cleanup().unwrap().expect("a cleanup applies");
    db.cleanup_keep = None;
    assert!(d.cleanup.unwrap().merge && d.cleanup.unwrap().dropped, "{d:?}");
    assert_eq!(db.engine.cleanup_baseline(), (None, 0));
    let v = db.engine.version();
    assert!(v.level(0).is_empty() && v.tables().iter().all(|t| !t.is_cleaned()));
}

/// A shadow-mode cleanup abandoned after its last range that needed work leaves a resume point; resumed, it finds
/// nothing left to do, and that is its end: the tables above are flagged (else every later attempt would begin the
/// same empty pass again).
#[test]
fn a_resumed_pass_with_nothing_left_sets_the_baseline() {
    let mut db = bottom_only();
    // Deletes in the first bottom table's range only.
    let first: Vec<u64> = {
        let v = db.engine.version();
        let last = v.level(BOTTOM)[0].meta().largest.key.clone();
        (0..60).filter(|i| key(100 + i * 10) <= last).take(4).collect()
    };
    assert_eq!(first.len(), 4);
    let a = table(&mut db, &first, &[]);
    let keep = db.shadow_keep().unwrap();
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().expect("a cleanup applies");
    assert!(!c.cleanup().unwrap().merge);
    assert!(step(&mut db, &mut c, 1).unwrap().is_none(), "the first range's commit");
    let after = c.cleanup_resume().expect("a shadow-mode pass leaves a resume point");
    let p = c.cleanup().unwrap();
    assert_eq!((p.steps, p.skipped, p.range), (1, p.ranges - 1, p.ranges), "{p:?}");
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    // Abandoned, not ended: nothing is flagged yet.
    assert_eq!(db.engine.cleanup_baseline(), (None, 0));
    assert!(!flagged(&db, a) && new(&db, 0) == 4);
    assert!(db.engine.cleanup_worth(0), "the next attempt would not begin a cleanup");

    let keep = db.shadow_keep().unwrap();
    assert!(db.engine.begin_cleanup(keep, Some(&after)).unwrap().is_none(), "something was left to do");
    assert!(!db.engine.is_compacting());
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0), "the pass that found nothing left set no baseline");
    assert!(flagged(&db, a));
    assert!(new(&db, u64::MAX) == 0 && !db.engine.cleanup_worth(u64::MAX));
    db.check_baseline();
    db.check_extents();
}

/// The credit never exceeds the tombstones the unflagged tables above the bottom level still hold: when a
/// compaction writes values over them, the credit goes down with them, and tombstones that come in later all count.
#[test]
fn the_credit_is_lowered_when_the_tombstones_it_stands_for_go() {
    let mut db = bottom_only();
    let dels = [5u64, 6, 7, 35, 36, 37];
    table(&mut db, &dels, &[]);
    let mid = pick(&mut db, 0, MID);
    shadow(&mut db);
    assert!(flagged(&db, mid[0]));
    table(&mut db, &[8, 38], &[]);
    pick(&mut db, 0, MID);
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 6));
    assert_eq!(new(&db, 0), 2);
    // Values over every key those tombstones are for: the next compaction's outputs hold none of them.
    for &i in dels.iter().chain(&[8, 38]) {
        db.write(&key(100 + i * 10), Some(&value(i, 2, 40))).unwrap();
    }
    db.flush().unwrap();
    let out = pick(&mut db, 0, MID);
    assert_eq!(out.iter().map(|&id| meta(&db, id).1).sum::<u64>(), 0, "a tombstone under a newer value was kept");
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0), "a credit for tombstones that are gone");
    assert_eq!(new(&db, 0), 0);
    // Three new tombstones: all three count.
    table(&mut db, &[40, 41, 42], &[]);
    assert_eq!(new(&db, 0), 3);
    db.check_baseline();
}

/// The indexes (of `100 + 10 i`) of the first `n` keys in the first bottom table's range.
fn in_first_range(db: &Db, n: usize) -> Vec<u64> {
    let v = db.engine.version();
    let last = v.level(BOTTOM)[0].meta().largest.key.clone();
    let first: Vec<u64> = (0..60).filter(|i| key(100 + i * 10) <= last).take(n).collect();
    assert_eq!(first.len(), n);
    first
}

/// A table flushed while a shadow-mode cleanup runs is in the snapshot of the pass that resumes it, but the ranges
/// done before never ran against it: the resumed pass's end must not flag it, whether it had ranges left or found
/// nothing left to do. Its id says nothing: here its flush began (and took its id) before the compaction that wrote
/// the table the pass runs against, and committed after the pass began.
#[test]
fn a_table_flushed_during_an_abandoned_pass_is_not_flagged_at_the_resumed_end() {
    for more_ranges in [true, false] {
        let mut db = bottom_only();
        let first = in_first_range(&db, 6);
        // The table the pass runs against: deletes in the first range, and in a later one or not.
        let later: &[u64] = if more_ranges { &[55, 56] } else { &[] };
        let dels: Vec<u64> = first[2..].iter().chain(later).copied().collect();
        table(&mut db, &dels, &[]);
        // The flush that lands during the pass begins: two more deletes in the first range.
        for &i in &first[..2] {
            db.write(&key(100 + i * 10), None).unwrap();
        }
        let held = db.flush_begin();
        let mid = pick(&mut db, 0, MID);
        let keep = db.shadow_keep().unwrap();
        let mut c = db.engine.begin_cleanup(keep, None).unwrap().expect("a cleanup applies");
        assert!(!c.cleanup().unwrap().merge);
        assert!(step(&mut db, &mut c, 1).unwrap().is_none(), "the first range's commit");
        // The flush commits: a table above the bottom level with a lower id than the one the pass runs against.
        let f = db.flush_end(held).unwrap().table.expect("a table");
        assert!(mid.iter().all(|&id| f < id), "the flushed table's id {f} is not below {mid:?}");
        assert_eq!(meta(&db, f), (0, 2, 0));
        let after = c.cleanup_resume().expect("a shadow-mode pass leaves a resume point");
        c.abandon(&mut db.engine);
        db.engine.reclaim();
        assert_eq!(db.engine.cleanup_baseline(), (None, 0));

        // Resumed over the same tables above (the flushed one included), as the kernel does.
        match db.engine.begin_cleanup(0, Some(&after)).unwrap() {
            Some(mut c) => {
                assert!(more_ranges, "nothing was to be left");
                let p = c.cleanup().unwrap();
                assert!(!p.merge && p.resumed >= 1, "{p:?}");
                let d = step(&mut db, &mut c, usize::MAX).unwrap().expect("the pass's end");
                assert!(d.cleanup.unwrap().steps >= 1, "{d:?}");
                c.abandon(&mut db.engine);
            }
            None => assert!(!more_ranges, "ranges were left"),
        }
        db.engine.reclaim();
        assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0), "ranges left: {more_ranges}");
        assert!(mid.iter().all(|&id| flagged(&db, id)), "the tables the whole pass ran against");
        assert!(!flagged(&db, f), "a table that came in after the first range was done is flagged");
        // Its deletes are new, and they are: the first range still holds the keys it deletes.
        assert_eq!((new(&db, 0), new(&db, u64::MAX)), (2, 2));
        assert_eq!(hidden(&mut db), 2, "ranges left: {more_ranges}");
        db.check_baseline();
        db.check_extents();
        // The next pass runs against it too, from its first range.
        shadow(&mut db);
        assert!(flagged(&db, f) && mid.iter().all(|&id| flagged(&db, id)));
        assert_eq!((new(&db, u64::MAX), hidden(&mut db)), (0, 0));
    }
}

/// An abandoned shadow-mode pass changes nothing about what counts: the flags and the credit are as before, until
/// the pass (resumed) runs to its end, which flags every table it began with and leaves no credit.
#[test]
fn an_abandoned_shadow_pass_keeps_the_flags_and_the_credit_until_its_end() {
    let mut db = bottom_only();
    // Two tables in the level above the bottom one, apart in the key space, both flagged.
    table(&mut db, &[5, 6, 7], &[]);
    let low = pick(&mut db, 0, MID);
    table(&mut db, &[35, 36, 37], &[]);
    let high: Vec<u64> = pick(&mut db, 0, MID).into_iter().filter(|id| !low.contains(id)).collect();
    assert_eq!((low.len(), high.len(), ids(&db, MID).len()), (1, 1, 2), "two tables side by side");
    shadow(&mut db);
    assert!(flagged(&db, low[0]) && flagged(&db, high[0]));
    // A mixed pick over the low one: a credit for its three tombstones; the high one stays flagged.
    table(&mut db, &[4, 8], &[]);
    table(&mut db, &[3], &[]);
    let out = pick(&mut db, 0, MID);
    assert!(ids(&db, MID).contains(&high[0]) && !ids(&db, MID).contains(&low[0]), "the pick took the low table only");
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 3));
    // New deletes, in the first range and in a later one.
    let first = in_first_range(&db, 2);
    let t = table(&mut db, &[first[0], first[1], 50, 51], &[]);
    assert_eq!(new(&db, 0), 3 + 4);

    let keep = db.shadow_keep().unwrap();
    let mut c = db.engine.begin_cleanup(keep, None).unwrap().expect("a cleanup applies");
    assert!(!c.cleanup().unwrap().merge);
    assert!(step(&mut db, &mut c, 1).unwrap().is_none(), "the first range's commit");
    let after = c.cleanup_resume().expect("a resume point");
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    // Abandoned: as before the pass.
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 3), "an abandoned pass changed the baseline");
    assert!(flagged(&db, high[0]) && !flagged(&db, t) && out.iter().all(|&id| !flagged(&db, id)));
    assert_eq!(new(&db, 0), 3 + 4);
    db.check_baseline();

    let mut c = db.engine.begin_cleanup(0, Some(&after)).unwrap().expect("ranges are left");
    assert!(c.cleanup().unwrap().resumed >= 1);
    step(&mut db, &mut c, usize::MAX).unwrap().expect("the pass's end");
    c.abandon(&mut db.engine);
    db.engine.reclaim();
    assert_eq!(db.engine.cleanup_baseline(), (Some(BOTTOM), 0), "a credit after a pass over every table");
    assert!(db.engine.version().tables().iter().all(|t| usize::from(t.meta().level) == BOTTOM || t.is_cleaned()));
    assert_eq!((new(&db, u64::MAX), hidden(&mut db)), (0, 0));
    db.check_baseline();
}

/// What the random run did.
#[derive(Debug, Default)]
struct Seen {
    ops: u64,
    flushes: u64,
    picks: [u64; 2],
    cleanups: [u64; 2],
    cut: u64,
    /// Tables flushed while a cleanup ran.
    during: u64,
    removals: u64,
    resumes: u64,
    resumes_with_later: u64,
    resumed_ends: u64,
    resumed_ends_with_later: u64,
    moved_checks: u64,
    moved_hits: u64,
    shadow_ends: u64,
    baselines: u64,
    flag_checks: u64,
    quiet_checks: u64,
    /// Checks with a credit, and with flagged tables in two levels at once.
    credits: u64,
    two_levels: u64,
    /// Checks with the tables as a shadow-mode cleanup left them (nothing may count): with deletes in the flagged
    /// tables, with entries among them that had not expired yet, and right after a clock step that passed a flagged
    /// table's last expiry.
    quiet_deletes: u64,
    quiet_unexpired: u64,
    expired_after: u64,
    /// Checks of the next expiry ([`check_next_expiry`]) that found one, that found none, that found one while a
    /// flagged table held a smaller expiry still ahead (the flags are what skipped it), and that found one later
    /// than the smallest expiry still ahead among the entries above the bottom level (a table's earlier expiries
    /// are not it).
    next_some: u64,
    next_none: u64,
    next_past_flagged: u64,
    next_past_earlier: u64,
    levels: [u64; lsm::LEVELS],
}

/// [`check_next_expiry`] after one operation of the random run: from the run's clock, from the start of time and
/// from a time a little ahead.
fn check_next_expiries(db: &Db, rng: &mut Rng, seen: &mut Seen) {
    for after in [db.now, 0, db.now + rng.below(90), db.now.saturating_sub(rng.below(90))] {
        let next = check_next_expiry(db, after);
        seen.next_some += u64::from(next.is_some());
        seen.next_none += u64::from(next.is_none());
        let Some(next) = next else { continue };
        let v = db.engine.version();
        let Some(bottom) = v.bottom() else { continue };
        let above = || v.tables().iter().filter(|t| usize::from(t.meta().level) < bottom && t.meta().expiring > 0);
        let ahead = |x: u64| x > after && x < next;
        seen.next_past_flagged += u64::from(above().any(|t| t.is_cleaned() && ahead(t.meta().max_expiry)));
        seen.next_past_earlier += u64::from(above().any(|t| !t.is_cleaned() && ahead(t.meta().min_expiry)));
    }
}

/// Random tables with tombstones and expiries over three levels, compactions of picks, cleanups in both modes to
/// their end or abandoned after any number of steps (with a table flushed meanwhile or not) and resumed under the
/// kernel's rule, removals, a clock that moves: after every op, nothing a shadow-mode cleanup ran against counts as
/// new (at any time), and the flagged tables hold no more keys of the bottom level than entries were moved under
/// them ([`Db::check_baseline`]); a pass's end flags the tables it first began with and no others; every read
/// matches the model.
#[test]
fn random_runs_neither_count_again_nor_miss_what_a_cleanup_ran_against() {
    let mut seen = Seen::default();
    for seed in 1..=60u64 {
        // A stream of its own per seed (the generator's states of neighbouring seeds would be one step apart).
        let mut rng = Rng(Rng(seed << 32).next());
        let mut db = Db::format_with(config(layout(16, 512, 2048)), Opts { compact: false, ..Opts::tiny() });
        let mut m = Model::default();
        db.now = 1000;
        for op in 0..150 {
            let what = rng.below(16);
            match what {
                // A table: values, some with an expiry a little ahead, tombstones.
                0..=5 => {
                    for _ in 0..rng.below(24) + 1 {
                        let k = rng.below(120);
                        let v = value(k, op, 100 + rng.below(1200) as usize);
                        let o = match rng.below(8) {
                            0..=2 => Op::Delete,
                            3 | 4 => Op::PutEx(&v, db.now + 1 + rng.below(80)),
                            _ => Op::Put(&v),
                        };
                        m.write_batch(&mut db, &[(&key(k), o)]).unwrap();
                    }
                    db.flush().unwrap();
                    seen.flushes += 1;
                }
                6..=8 => {
                    let forced = rng.below(2) == 0;
                    if let Some(d) = db.compact(forced).unwrap() {
                        seen.picks[usize::from(d.out_level == BOTTOM)] += 1;
                    }
                }
                // A cleanup to its end, or abandoned after some steps of the engine.
                9..=12 => {
                    let shadow = rng.below(3) != 0;
                    db.cleanup_keep = if shadow { db.shadow_keep() } else { Some(0) };
                    if rng.below(3) == 0 {
                        // Cut after some steps, up to three times: each begin after a cut resumes where the last
                        // one stopped (a shadow-mode one, while the tables above are those of the cut).
                        for _ in 0..1 + rng.below(3) {
                            if !db.begin_cleanup().unwrap() {
                                break;
                            }
                            let merge = db.running.as_ref().unwrap().cleanup().unwrap().merge;
                            db.step_running(1 + rng.below(16) as usize).unwrap();
                            // A table lands while the pass runs: deletes and values over keys of any range.
                            if db.running.is_some() && rng.below(2) == 0 {
                                for _ in 0..1 + rng.below(6) {
                                    let k = rng.below(120);
                                    let v = value(k, op, 100);
                                    let o = if rng.below(3) == 0 { Op::Put(&v) } else { Op::Delete };
                                    m.write_batch(&mut db, &[(&key(k), o)]).unwrap();
                                }
                                db.flush().unwrap();
                                seen.during += 1;
                                db.step_running(1 + rng.below(8) as usize).unwrap();
                            }
                            seen.cut += u64::from(db.abandon_running().unwrap());
                            seen.cleanups[usize::from(merge)] += 1;
                            db.engine.reclaim();
                            db.check_baseline();
                            check_next_expiries(&db, &mut rng, &mut seen);
                        }
                    } else if let Some(d) = db.cleanup().unwrap() {
                        seen.cleanups[usize::from(d.cleanup.unwrap().merge)] += 1;
                    }
                    db.cleanup_keep = None;
                }
                13 | 14 => {
                    let before: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
                    let v = db.engine.version();
                    let above =
                        v.bottom().map_or(0, |b| v.tables().iter().filter(|t| usize::from(t.meta().level) < b).count());
                    let by = 1 + rng.below(25);
                    let passing = v.tables()[..above].iter().any(|t| {
                        t.meta().expiring > 0 && t.meta().max_expiry > db.now && t.meta().max_expiry <= db.now + by
                    });
                    drop(v);
                    let now = db.now + by;
                    m.advance(&mut db, now);
                    let quiet_before = db.counts.quiet_checks;
                    db.check_baseline();
                    let same: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
                    if passing && same == before && db.counts.quiet_checks > quiet_before {
                        seen.expired_after += 1;
                    }
                }
                _ => {
                    if rng.below(6) == 0 {
                        db.flush().unwrap();
                        let all: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
                        if !all.is_empty() {
                            db.remove(&all).unwrap();
                            seen.removals += 1;
                        }
                        m.clear();
                    }
                }
            }
            db.engine.reclaim();
            let quiet = db.counts.quiet_checks;
            db.check_baseline();
            check_next_expiries(&db, &mut rng, &mut seen);
            db.check_extents();
            if db.counts.quiet_checks > quiet {
                let (at_end, by_now) = (db.engine.cleanup_counts(u64::MAX).0, db.engine.cleanup_counts(db.now).0);
                seen.quiet_deletes += u64::from(at_end > 0);
                seen.quiet_unexpired += u64::from(by_now < at_end);
            }
            let (baseline, credit) = db.engine.cleanup_baseline();
            if baseline.is_some() {
                seen.credits += u64::from(credit > 0);
                let v = db.engine.version();
                let levels: std::collections::BTreeSet<u8> =
                    v.tables().iter().filter(|t| t.is_cleaned()).map(|t| t.meta().level).collect();
                seen.two_levels += u64::from(levels.len() >= 2);
            }
            if op % 16 == 0 {
                assert!(db.scan() == m.acked, "seed {seed}, op {op}: the scan differs from the model");
                m.check_raw(&mut db);
                db.check_levels();
            }
            seen.ops += 1;
        }
        assert!(db.scan() == m.acked, "seed {seed}: the final scan differs from the model");
        for (l, n) in seen.levels.iter_mut().enumerate() {
            *n += db.engine.version().level(l).len() as u64;
        }
        seen.shadow_ends += db.counts.shadow_ends;
        seen.baselines += db.counts.baselines;
        seen.flag_checks += db.counts.flag_checks;
        seen.quiet_checks += db.counts.quiet_checks;
        seen.resumes += db.counts.resumes;
        seen.resumes_with_later += db.counts.resumes_with_later;
        seen.resumed_ends += db.counts.resumed_ends;
        seen.resumed_ends_with_later += db.counts.resumed_ends_with_later;
        seen.moved_checks += db.counts.moved_checks;
        seen.moved_hits += db.counts.moved_hits;
    }
    eprintln!("{seen:?}");
    assert!(seen.picks[0] > 50 && seen.picks[1] > 50, "{seen:?}");
    assert!(seen.cleanups[0] > 50 && seen.cleanups[1] > 20 && seen.cut > 20 && seen.removals > 5, "{seen:?}");
    assert!(seen.shadow_ends > 50 && seen.baselines > 50, "{seen:?}");
    assert!(seen.flag_checks > 200 && seen.quiet_checks > 100, "{seen:?}");
    assert!(seen.credits > 10 && seen.two_levels > 10, "{seen:?}");
    assert!(seen.quiet_deletes > 100 && seen.quiet_unexpired > 20 && seen.expired_after > 5, "{seen:?}");
    assert!(seen.next_some > 1000 && seen.next_none > 1000, "{seen:?}");
    assert!(seen.next_past_flagged > 20 && seen.next_past_earlier > 100, "{seen:?}");
    assert!(seen.levels.iter().filter(|&&n| n > 0).count() >= 3, "{seen:?}");
    assert!(seen.during > 20 && seen.resumes > 20 && seen.resumes_with_later > 10, "{seen:?}");
    assert!(seen.resumed_ends > 10 && seen.resumed_ends_with_later > 5, "{seen:?}");
    assert!(seen.moved_checks > 50 && seen.moved_hits > 10, "{seen:?}");
}
