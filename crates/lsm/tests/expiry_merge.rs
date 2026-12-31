//! Merges of expired values against an oracle that knows only the rule's answers (ADR 0013): the clock and the answers
//! change between any two questions, and what is stored must follow the *last* answer about each key. Also: tight
//! extents with long keys, expiries and answers that change (compactions and split flushes), merges that leave
//! nothing, tables of the old format.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use common::*;
use lsm::{
    CompactDone, CompactError, CompactStep, Compaction, ExpiryRule, FlushError, FlushPlan, Io, KeepAll, LevelConfig,
    MAX_LEVEL, OpenError, RecoverError,
};

const BOTTOM: usize = MAX_LEVEL as usize;

type Stored = BTreeMap<Vec<u8>, Option<Val>>;

/// A rule whose clock may move at every step and whose answers are random; it notes the last one per key.
struct Fickle {
    now: Cell<u64>,
    rng: RefCell<Rng>,
    /// How many in 4 of the questions it agrees to.
    agree: u64,
    last: RefCell<BTreeMap<Vec<u8>, bool>>,
    asked: Cell<u64>,
    /// The key asked about before this one, and its answer.
    before: RefCell<Option<(Vec<u8>, bool)>>,
    /// Answers taken back when the same key was judged again: agreed then refused, refused then agreed.
    to_no: Cell<u64>,
    to_yes: Cell<u64>,
}

impl Fickle {
    fn new(now: u64, seed: u64, agree: u64) -> Self {
        Fickle {
            now: Cell::new(now),
            rng: RefCell::new(Rng(seed)),
            agree,
            last: RefCell::default(),
            asked: Cell::new(0),
            before: RefCell::default(),
            to_no: Cell::new(0),
            to_yes: Cell::new(0),
        }
    }

    fn agreed(&self, k: &[u8]) -> bool {
        self.last.borrow().get(k) == Some(&true)
    }
}

impl ExpiryRule for Fickle {
    fn now(&self) -> u64 {
        self.now.set(self.now.get() + self.rng.borrow_mut().below(5) / 4);
        self.now.get()
    }

    fn may_drop(&self, key: &[u8]) -> bool {
        let yes = self.rng.borrow_mut().below(4) < self.agree;
        self.asked.set(self.asked.get() + 1);
        if let Some((k, was)) = self.before.replace(Some((key.to_vec(), yes)))
            && k == key
        {
            self.to_no.set(self.to_no.get() + u64::from(was && !yes));
            self.to_yes.set(self.to_yes.get() + u64::from(!was && yes));
        }
        self.last.borrow_mut().insert(key.to_vec(), yes);
        yes
    }
}

enum Stop {
    /// A cleanup committed a range.
    Committed(CompactDone),
    Done(CompactDone),
}

/// Steps `c` to its next commit or its end.
fn advance(db: &mut Db, c: &mut Compaction, budget: usize, rule: &dyn ExpiryRule) -> Result<Stop, CompactError> {
    let mut buf = Vec::new();
    loop {
        match c.step(&mut db.engine, budget, rule)? {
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
            CompactStep::Committed(d) => return Ok(Stop::Committed(d)),
            CompactStep::Done(d) => return Ok(Stop::Done(d)),
        }
    }
}

/// The newest copy of every key among the tables `take` accepts (by id and level).
fn newest(db: &mut Db, take: impl Fn(u64, usize) -> bool) -> Stored {
    let v = db.engine.version();
    let mut out = Stored::new();
    for (t, level, k, val) in db.table_entries() {
        if take(v.tables()[t].id(), level.into()) {
            out.entry(k).or_insert(val);
        }
    }
    out
}

/// Sizes and expiries around the edges, keys that share prefixes, some longer than a table bound.
fn put_some(db: &mut Db, rng: &mut Rng, round: u64, clock: u64) {
    for _ in 0..rng.below(40) + 1 {
        let i = rng.below(60);
        let mut k = key(i);
        if i % 9 == 0 {
            k.resize(lsm::MAX_BOUND + i as usize * 5, b'x');
        }
        let len = match rng.below(8) {
            0..=3 => rng.below(140),
            4 | 5 => rng.below(3000),
            6 => PAGE as u64 - 80 + rng.below(80),
            _ => 4000 + rng.below(9000),
        } as usize;
        let v = value(i, round, len);
        let op = match rng.below(8) {
            0 => Op::Delete,
            1 | 2 => Op::Put(&v),
            3 => Op::PutEx(&v, u64::MAX),
            _ => Op::PutEx(&v, clock + 1 + rng.below(12)),
        };
        db.write_batch(&[(&k, op)]).unwrap();
    }
    db.flush().unwrap();
}

/// What a read finds in the tables, expired values included.
fn raw(db: &mut Db) -> BTreeMap<Vec<u8>, Val> {
    newest(db, |_, _| true).into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect()
}

/// The reads after a merge against those before: the same, but for expired values the rule let go last.
fn check_reads(db: &mut Db, before: &BTreeMap<Vec<u8>, Val>, rule: &Fickle, what: &str) {
    let after = raw(db);
    for (k, v) in &after {
        assert!(before.get(k) == Some(v), "{what}: a copy came back or changed");
    }
    for (k, v) in before.iter().filter(|e| !after.contains_key(e.0)) {
        assert!(v.expired(rule.now.get()) && rule.agreed(k), "{what}: a value the rule did not let go is lost");
    }
}

#[derive(Debug, Default)]
struct Seen {
    asked: u64,
    to_no: u64,
    to_yes: u64,
    /// Expired values written as tombstones over a deeper copy, and dropped.
    written: u64,
    dropped: u64,
    merges: u64,
    shadows: u64,
    /// Cleanups abandoned after a range and taken up again, by the mode of the first pass: a shadow-mode one resumed,
    /// a merge-mode one started over (it leaves no resume point).
    resumed: [u64; 2],
    /// Of the resumed ones, those that took ranges as done; of those started over, those that took the shadow mode.
    skipped_done: u64,
    over_in_shadow: u64,
}

/// A compaction of a pick: the output level's new tables hold exactly the inputs' newest copies, as the last answers
/// say, and the stats count them.
fn pick(db: &mut Db, rule: &Fickle, budget: usize, seen: &mut Seen) {
    let start = rule.now.get();
    let mut c = db.engine.begin_compaction(true).unwrap().expect("something to compact");
    let ids: BTreeSet<u64> = c.inputs().collect();
    let out_level = c.levels().1;
    let v = db.engine.version();
    let deeper = |k: &[u8]| v.tables().iter().any(|t| usize::from(t.meta().level) > out_level && t.meta().may_hold(k));
    let inputs = newest(db, |id, _| ids.contains(&id));
    let below = newest(db, |_, l| l > out_level);
    let Stop::Done(d) = advance(db, &mut c, budget, rule).unwrap() else { panic!("a commit of a cleanup") };
    c.abandon(&mut db.engine);
    let mut want = Stored::new();
    let (mut expired, mut dropped) = (0, 0);
    for (k, val) in inputs {
        let went = rule.agreed(&k) && val.as_ref().is_some_and(|v| v.expired(rule.now.get()));
        if val.as_ref().is_some_and(|v| v.expired(start)) {
            assert!(rule.last.borrow().contains_key(&k), "an expired value was not judged");
        }
        expired += u64::from(went);
        if went || val.is_none() {
            assert!(deeper(&k) || !below.contains_key(&k), "the oracle's bounds are wrong");
            if !deeper(&k) {
                dropped += 1;
                seen.dropped += u64::from(went);
                continue;
            }
            seen.written += u64::from(went);
            want.insert(k, None);
        } else {
            want.insert(k, val);
        }
    }
    let outs: BTreeSet<u64> = d.outputs.iter().copied().collect();
    assert!(newest(db, |id, _| outs.contains(&id)) == want, "the outputs differ from the last answers");
    let s = d.stats;
    assert_eq!((s.expired, s.tombstones_dropped), (expired, dropped));
    assert_eq!(s.entries_written, want.len() as u64);
    assert_eq!(s.entries_read, s.entries_written + s.tombstones_dropped + s.shadowed);
}

/// A cleanup to its end, or abandoned after a range and taken up again: a shadow-mode one resumed where it stopped,
/// a merge-mode one started over (in either mode).
fn cleanup(db: &mut Db, rule: &Fickle, budget: usize, stop: bool, shadow: bool, seen: &mut Seen) {
    let before = raw(db);
    let keep = if shadow { db.shadow_keep().unwrap_or(0) } else { 0 };
    let Some(mut c) = db.engine.begin_cleanup(keep, None).unwrap() else { return };
    let bottom = c.levels().1;
    let above = newest(db, |_, l| l < bottom);
    let first_merge = c.cleanup().unwrap().merge;
    // The mode of the pass that runs now.
    let mut merge = first_merge;
    let mut again = false;
    loop {
        let r = advance(db, &mut c, budget, rule).unwrap();
        // The tables above are as they were, whatever expired in them, until the merge mode's final drop.
        let after = newest(db, |_, l| l < bottom);
        match r {
            Stop::Committed(_) => {
                assert!(after == above, "a step changed the tables above");
                check_reads(db, &before, rule, "between steps");
                if stop && !again {
                    let at = c.cleanup_resume();
                    // A merge-mode pass leaves no resume point: its done ranges hold copies of the tables above.
                    assert_eq!(at.is_none(), first_merge, "a resume point after a step, merge {first_merge}");
                    c.abandon(&mut db.engine);
                    db.engine.reclaim();
                    db.check_extents();
                    db.check_baseline();
                    // Started over, every other time with room for the shadow mode only.
                    let over_in_shadow = first_merge && seen.resumed[1] % 2 == 0;
                    let keep = if over_in_shadow { db.shadow_keep().unwrap_or(0) } else { 0 };
                    let Some(next) = db.engine.begin_cleanup(keep, at.as_deref()).unwrap() else { return };
                    let p = next.cleanup().unwrap();
                    // (0 resumed: the done range left no table, or the one range is done again.)
                    assert!(first_merge || !p.merge, "{p:?}");
                    assert!(!first_merge || p.resumed == 0, "{p:?}");
                    seen.skipped_done += u64::from(p.resumed > 0);
                    seen.over_in_shadow += u64::from(first_merge && !p.merge);
                    c = next;
                    merge = p.merge;
                    again = true;
                    seen.resumed[usize::from(first_merge)] += 1;
                }
            }
            Stop::Done(d) => {
                c.abandon(&mut db.engine);
                assert_eq!(d.cleanup.unwrap().dropped, merge);
                assert!(if merge { after.is_empty() } else { after == above }, "merge {merge}");
                if !merge {
                    // What the tables above hold is at the bottom no more (skipped ranges hold none of it), also
                    // after a merge-mode pass wrote copies of it there and a shadow-mode one started over.
                    let left = newest(db, |_, l| l == bottom);
                    assert!(above.keys().all(|k| !left.contains_key(k)), "a shadowed copy stayed");
                }
                break;
            }
        }
    }
    check_reads(db, &before, rule, "after a cleanup");
    let left = newest(db, |_, l| l == bottom);
    assert!(left.values().all(Option::is_some), "a tombstone at the bottom");
    *(if first_merge { &mut seen.merges } else { &mut seen.shadows }) += 1;
}

/// Random tables with expiries merged under a rule that changes its mind and a clock that moves, in steps of every
/// size: compactions of picks into every level, cleanups in both modes, abandoned ones resumed. Each round merges
/// what the last one left, so an older copy a wrong decision uncovered shows then.
#[test]
fn merges_follow_the_last_answer_about_each_key() {
    let mut seen = Seen::default();
    for seed in 1..=80u64 {
        let mut rng = Rng(seed * 0x9E37_79B9);
        let mut db = Db::format_with(config(layout(16, 512, 2048)), Opts { compact: false, ..Opts::tiny() });
        let mut clock = 100;
        for round in 0..12 {
            put_some(&mut db, &mut rng, round, clock);
            clock += rng.below(8);
            let rule = Fickle::new(clock, rng.next() | 1, 1 + rng.below(4));
            let budget = [1, 2, 7, 1000][rng.below(4) as usize];
            let before = raw(&mut db);
            match rng.below(6) {
                0 => continue,
                1 | 2 => cleanup(&mut db, &rule, budget, rng.below(2) == 0, rng.below(2) == 0, &mut seen),
                _ => pick(&mut db, &rule, budget, &mut seen),
            }
            db.engine.reclaim();
            check_reads(&mut db, &before, &rule, "a merge");
            db.check_extents();
            db.check_levels();
            db.check_baseline();
            clock = rule.now.get();
            seen.asked += rule.asked.get();
            seen.to_no += rule.to_no.get();
            seen.to_yes += rule.to_yes.get();
        }
    }
    eprintln!("{seen:?}");
    assert!(seen.asked > 1000 && seen.to_no > 5 && seen.to_yes > 20, "{seen:?}");
    assert!(seen.written > 20 && seen.dropped > 200 && seen.merges > 20 && seen.shadows > 20, "{seen:?}");
    assert!(seen.resumed[0] > 5 && seen.resumed[1] > 5 && seen.skipped_done > 5, "{seen:?}");
    assert!(seen.over_in_shadow > 2 && seen.resumed[1] > seen.over_in_shadow, "{seen:?}");
}

/// Every value expired: a compaction and both modes of a cleanup write nothing where nothing is left, and the tables
/// and their pages go.
#[test]
fn merges_that_let_everything_go_write_no_table() {
    struct All;
    impl ExpiryRule for All {
        fn now(&self) -> u64 {
            50
        }
        fn may_drop(&self, _: &[u8]) -> bool {
            true
        }
    }
    // A compaction, the merge mode, the shadow mode.
    for how in 0..3 {
        let mut db = Db::format_with(config(layout(8, 64, 1024)), Opts { compact: false, ..Opts::tiny() });
        let total = db.engine.extents().total();
        for i in 0..60 {
            db.write_batch(&[(&key(i), Op::PutEx(&value(i, 0, 1500), 50))]).unwrap();
        }
        db.flush().unwrap();
        if how > 0 {
            db.compact(true).unwrap().unwrap();
            assert!(db.engine.version().level(BOTTOM).len() >= 3);
            // Keys above in every range, expired as well.
            for i in 0..60 {
                db.write_batch(&[(&[&key(i)[..], b"+"].concat(), Op::PutEx(b"new", 49))]).unwrap();
            }
            db.flush().unwrap();
        }
        let mut c = match how {
            0 => db.engine.begin_compaction(true).unwrap().unwrap(),
            1 => db.engine.begin_cleanup(0, None).unwrap().unwrap(),
            _ => {
                let keep = db.shadow_keep().unwrap();
                db.engine.begin_cleanup(keep, None).unwrap().unwrap()
            }
        };
        let d = loop {
            match advance(&mut db, &mut c, 3, &All).unwrap() {
                Stop::Committed(d) => {
                    assert!(d.outputs.is_empty() && d.stats.pages_written == 0 && d.stats.expired > 0, "{d:?}");
                }
                Stop::Done(d) => break d,
            }
        };
        c.abandon(&mut db.engine);
        assert!(d.outputs.is_empty());
        db.engine.reclaim();
        db.check_extents();
        let v = db.engine.version();
        assert!(v.level(BOTTOM).is_empty(), "how {how}");
        assert_eq!(v.tables().len(), usize::from(how == 2), "the shadow mode keeps the table above");
        assert_eq!(db.engine.extents().free_pages() == total, how != 2);
        assert!((0..60).all(|i| db.raw(&key(i)).is_none()));
    }
}

/// Takes free pages until about `free` are left (a flush that never commits).
fn leave(db: &mut Db, free: u64) -> Option<lsm::Flush> {
    let cp = db.engine.checkpoint();
    let now = db.engine.extents().free_pages();
    // A plan's upper bound is at least three times its data.
    (0..=now.checked_sub(free)? / 3).rev().find_map(|pages| {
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
        if f.extent().pages <= now - free {
            return Some(f);
        }
        f.abandon(&mut db.engine);
        None
    })
}

/// Compacts with 1 free page, 2, and so on until it fits, a fresh `rule` each time; how often there was no room, the
/// last rule and the result. Any other error (`State`: an extent too small for its table) panics.
fn compact_in_least_room<R: ExpiryRule>(db: &mut Db, rule: impl Fn() -> R, what: &str) -> (u64, R, CompactDone) {
    let free = db.engine.extents().free_pages();
    for room in 1..=free {
        let mut c = db.engine.begin_compaction(true).unwrap().expect("something to compact");
        let taken = leave(db, room);
        let rule = rule();
        let r = advance(db, &mut c, 2, &rule);
        c.abandon(&mut db.engine);
        if let Some(f) = taken {
            f.abandon(&mut db.engine);
        }
        db.engine.reclaim();
        db.check_extents();
        match r {
            Ok(Stop::Done(d)) => return (room - 1, rule, d),
            Ok(Stop::Committed(_)) => unreachable!(),
            Err(CompactError::NoSpace { .. }) => {}
            Err(e) => panic!("{what}, room {room}: {e:?}"),
        }
    }
    panic!("{what}: never fits");
}

/// Keys that nearly fill their blocks (longer than any bound in the manifest) with an expiry and an empty or tiny
/// value, merged in every amount of room from too little on: `NoSpace` or a table that holds them.
#[test]
fn long_keys_with_an_expiry_at_page_and_extent_edges() {
    let mut refused = 0;
    for pages in 1..=3usize {
        // Entry overhead: 3 varints (3 to 7 bytes), the expiry (8), a restart and the trailer (16).
        for off in 24..36usize {
            let lc = LevelConfig { target_table_pages: 1, headroom: false, ..Opts::tiny().levels.unwrap() };
            let opts = Opts { levels: Some(lc), compact: false, ..Opts::default() };
            let mut db = Db::format_with(config(layout(8, 256, 512)), opts);
            for i in 0..5u64 {
                let mut k = key(i);
                k.resize(pages * PAGE - off - usize::from(i == 3), b'k');
                let v = &b"v"[..usize::from(i == 3)];
                db.write_batch(&[(&k, Op::PutEx(v, u64::MAX - i))]).unwrap();
            }
            db.flush().unwrap();
            let want = raw(&mut db);
            assert_eq!(want.len(), 5);
            let what = format!("{pages} pages less {off}");
            refused += compact_in_least_room(&mut db, || KeepAll, &what).0;
            assert!(db.engine.version().level(0).is_empty());
            assert!(raw(&mut db) == want, "{what}");
        }
    }
    assert!(refused > 36, "{refused}");
}

/// An expired value over a deeper copy, agreed to go (a tombstone) until the output must end before it, then refused:
/// the whole value, with its expiry, goes into the next output, in every amount of room from too little on.
#[test]
fn an_answer_that_flips_at_an_output_split_in_the_least_room() {
    /// Agrees the first time it is asked about a key, refuses when asked again.
    struct Flip(RefCell<Vec<Vec<u8>>>);
    impl ExpiryRule for Flip {
        fn now(&self) -> u64 {
            60
        }
        fn may_drop(&self, key: &[u8]) -> bool {
            let again = self.0.borrow().last().is_some_and(|k| k == key);
            self.0.borrow_mut().push(key.to_vec());
            !again
        }
    }
    let (mut refused, mut flips) = (0, 0);
    for pages in 1..=3usize {
        for off in 24..44usize {
            let lc = LevelConfig {
                target_table_pages: 2,
                base_level_pages: 4,
                l0_trigger: 100,
                headroom: false,
                ..Opts::tiny().levels.unwrap()
            };
            let opts = Opts { levels: Some(lc), compact: false, ..Opts::default() };
            let mut db = Db::format_with(config(layout(8, 256, 512)), opts);
            let n = 9u64;
            for i in 0..n {
                db.write(&key(i), Some(&value(i, 0, 1500))).unwrap();
            }
            db.flush().unwrap();
            db.compact(true).unwrap().unwrap();
            assert_eq!(db.engine.version().level(BOTTOM).len(), db.engine.version().tables().len());
            // Live values fill the outputs, expired ones of a size at the edge follow them.
            for i in 0..n {
                let v = value(i, 1, pages * PAGE - off);
                db.write_batch(&[(&key(i), Op::PutEx(&v, if i % 3 == 0 { u64::MAX } else { 50 }))]).unwrap();
            }
            db.flush().unwrap();
            let before = raw(&mut db);
            let what = format!("{pages} pages less {off}");
            let (no, rule, d) = compact_in_least_room(&mut db, || Flip(RefCell::default()), &what);
            assert!(d.out_level < BOTTOM, "{d:?}");
            let asked = rule.0.take();
            let kept: Vec<&Vec<u8>> = asked.windows(2).filter(|w| w[0] == w[1]).map(|w| &w[0]).collect();
            refused += no;
            flips += kept.len();
            assert_eq!(d.stats.expired + kept.len() as u64, n / 3 * 2, "{what}");
            let after = raw(&mut db);
            for i in 0..n {
                let k = key(i);
                let want = if i % 3 == 0 || kept.contains(&&k) { before.get(&k) } else { None };
                assert!(after.get(&k) == want, "{what}: key {i}");
            }
        }
    }
    eprintln!("{refused} refused, {flips} flips");
    assert!(refused > 60 && flips >= 60, "{refused} refused, {flips} flips");
}

/// A flush split over holes, its entries (all with an expiry) at every size around page edges and up to nearly a hole:
/// a part never outgrows its hole. (The bound's slack for varints would hide 8 uncounted bytes at these sizes; that they
/// count is `compact`'s `size_estimates_cover_sstable`.)
#[test]
fn a_split_flush_with_expiries_never_outgrows_its_holes() {
    let cfg = config(layout(8, 256, 256));
    let (mut fit, mut refused, mut cuts) = (0, 0, 0);
    for pages in 1..=8usize {
        for off in 16..48usize {
            let mut db = Db::format_with(cfg, Opts::l0_only(&cfg));
            // Tables of about 10 pages, every other one removed.
            let mut k = 0;
            while db.engine.extents().free_pages() > 24 {
                for _ in 0..12 {
                    db.write(&key(k), Some(&value(k, 0, 3000))).unwrap();
                    k += 1;
                }
                db.flush().unwrap();
            }
            let ids: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).step_by(2).collect();
            db.remove(&ids).unwrap();
            db.engine.reclaim();
            let val = Some(Val { data: value(1, 1, pages * PAGE - off), expiry: u64::MAX });
            let n = 48 / pages as u64;
            let cp = db.engine.checkpoint();
            let plan = FlushPlan {
                entries: n,
                key_bytes: 8 * n,
                value_bytes: (pages * PAGE - off) as u64 * n,
                expiring: n,
                min_lsn: cp.lsn,
                max_lsn: cp.lsn,
                checkpoint: cp,
            };
            let mut f = db.engine.begin_flush(plan).unwrap();
            let mut full = false;
            'add: for i in 0..n {
                loop {
                    let r = f.add(&key(5000 + i), lookup(&val));
                    if matches!(r, Err(FlushError::NoSpace { .. })) {
                        full = true;
                        break 'add;
                    }
                    assert!(matches!(r, Ok(()) | Err(FlushError::Pending)), "{pages} pages less {off}: {r:?}");
                    cuts += u64::from(r.is_err());
                    while let Some(Io::Write { lba, bytes }) = f.io(&db.engine) {
                        db.disk.write(lba, bytes).unwrap();
                        match f.io_done(&mut db.engine) {
                            Ok(_) => {}
                            Err(FlushError::NoSpace { .. }) => {
                                full = true;
                                break 'add;
                            }
                            Err(e) => panic!("{pages} pages less {off}: {e:?}"),
                        }
                    }
                    if r.is_ok() {
                        break;
                    }
                }
            }
            if full {
                refused += 1;
            } else {
                assert_eq!(f.finish(&mut db.engine), Ok(()), "{pages} pages less {off}");
                fit += 1;
            }
            f.abandon(&mut db.engine);
            db.check_extents();
        }
    }
    eprintln!("{fit} fit, {refused} refused, {cuts} cuts");
    assert!(fit > 100 && cuts > 200, "{fit} fit, {refused} refused, {cuts} cuts");
}

/// A table of format version 1, and one whose expiry fields differ from the manifest's under a good CRC, are refused
/// at recovery by name.
#[test]
fn recovery_refuses_old_tables_and_other_expiry_ranges() {
    let cfg = config(layout(8, 64, 256));
    let mut db = Db::format_with(cfg, Opts::l0_only(&cfg));
    for (i, e) in [0, 20, 30].into_iter().enumerate() {
        db.write_batch(&[(&key(i as u64), Op::PutEx(b"v", e))]).unwrap();
    }
    db.flush().unwrap();
    let (id, x) = {
        let v = db.engine.version();
        (v.tables()[0].id(), v.tables()[0].extent())
    };
    let at = cfg.layout.tables.start as usize * BLOCK + (x.page + x.pages - 1) as usize * PAGE;
    let image = db.disk.crash(CrashMode::LoseAll).view().to_vec();
    let recover = |edit: &dyn Fn(&mut [u8])| {
        let mut img = image.clone();
        let page = &mut img[at..at + PAGE];
        edit(page);
        let crc = cfg.crc.checksum(&page[..PAGE - 4]);
        page[PAGE - 4..].copy_from_slice(&crc.to_le_bytes());
        Db::recover(cfg, SimDisk::from_image(img)).err()
    };
    assert!(recover(&|_| {}).is_none());
    let old = recover(&|p| {
        p[8] = 1;
        p[104..128].fill(0);
    });
    let version = OpenError::Table(sstable::Error::Version(1));
    assert!(matches!(&old, Some(RecoverError::Table { id: i, err }) if *i == id && *err == version), "{old:?}");
    // `expiring`, `min_expiry`, `max_expiry`: each still consistent within the footer.
    for (field, to) in [(104, 1u8), (112, 19), (120, 31)] {
        let r = recover(&|p| p[field] = to);
        assert!(
            matches!(&r, Some(RecoverError::Table { id: i, err: OpenError::Mismatch }) if *i == id),
            "{field}: {r:?}"
        );
    }
}
