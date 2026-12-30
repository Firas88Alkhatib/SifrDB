//! The merge scan (roadmap 7.3b-i) and the glob matcher behind KEYS.
//!
//! The scan is checked against a model over several overlapping tables, a frozen store and the active store (values
//! and tombstones at every level), with writes, freezes, flushes and FLUSHALL between its steps: DBSIZE and KEYS must
//! give the keyspace as it was when the scan began. The matcher is checked against a direct port of Redis's
//! recursive `stringmatchlen`.
//!
//! Under miri only the matcher's fixed cases run (the tables' I/O is slow interpreted).

mod common;

use std::collections::BTreeMap;

use common::*;
use kv::{
    Memtables,
    exec::Outcome,
    exec::{self, Args, Exec, Known, NoTables, Op, TableState},
    glob,
    logged::NoLog,
    mem::MAX_FROZEN,
    scan::{Scan, ScanError, ScanResult, ScanStep},
};
use proptest::prelude::*;
use std::rc::Rc;

const NKEYS: u64 = 16;

fn key(i: u64) -> Vec<u8> {
    format!("k{i:02}").into_bytes()
}

/// A write to the memtables (a read, if asked for, is answered with `known`).
fn write(mem: &mut Memtables, op: Op, k: &[u8], v: &[u8], known: &dyn Known) {
    let mut scratch = Vec::new();
    let args = Args::Key { hash: h(k), key: k, value: v, n: 1, expiry: 0 };
    match exec::execute::<NoLog>(mem, None, op, args, known, 0, &mut scratch) {
        Exec::Done(_) => {}
        Exec::Read(_) => {
            exec::execute::<NoLog>(mem, None, op, args, &TableState::Absent, 0, &mut scratch);
        }
        Exec::Scan | Exec::Gather => unreachable!(),
    }
}

/// One level of the keyspace: key -> value, or `None` for a tombstone.
type Level = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// The live keys of levels, newest first.
fn model(levels: &[&Level]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut seen = BTreeMap::new();
    for l in levels {
        for (k, v) in l.iter() {
            seen.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    seen.into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

/// Loads `level` into the memtables' active store (tombstones through DEL over an older copy).
fn load(mem: &mut Memtables, level: &Level) {
    for (k, v) in level {
        match v {
            Some(v) => write(mem, Op::Set, k, v, &NoTables),
            None => write(mem, Op::Del, k, b"", &TableState::plain(b"older")),
        }
    }
}

/// Builds tables (oldest first), a frozen store and an active store; runs DBSIZE and KEYS `pattern` with writes
/// between steps (`noise`), and checks both against the model of the keyspace when each began.
fn check(tables: &[Level], frozen: &Level, active: &Level, pattern: &[u8], budget: usize, noise: u64) {
    let mut levels: Vec<&Level> = vec![active];
    if !frozen.is_empty() {
        levels.push(frozen);
    }
    levels.extend(tables.iter().rev());
    let want = model(&levels);
    let want_keys: Vec<Vec<u8>> = want.keys().filter(|k| glob::keys_match(pattern, k)).cloned().collect();
    for keys in [false, true] {
        let mut lsm = Lsm::new();
        for t in tables {
            lsm.flush_map(t);
        }
        let mut mem = Memtables::new(1 << 30);
        mem.set_tables(!tables.is_empty());
        if !frozen.is_empty() {
            load(&mut mem, frozen);
            mem.freeze().unwrap();
        }
        load(&mut mem, active);
        let mut rng = Rng(noise ^ u64::from(keys));
        let scan = mem.begin_scan(lsm.version(), keys.then_some(pattern), 0).unwrap();
        let mut steps = 0u64;
        let r = lsm.run_scan(&mut mem, scan, budget, |mem| {
            steps += 1;
            if noise == 0 {
                return;
            }
            // Writes meanwhile: new keys, overwrites, deletes, a freeze and its flush, FLUSHALL.
            let k = key(rng.below(NKEYS + 4));
            match rng.below(12) {
                0..=3 => write(mem, Op::Set, &k, b"new", &NoTables),
                4..=5 => write(mem, Op::Del, &k, b"", &TableState::plain(b"older")),
                6 => write(mem, Op::Append, &k, b"+", &TableState::Absent),
                7 => {
                    let _ = mem.freeze();
                }
                8 if !mem.frozen().is_empty() => mem.flushed(),
                9 if rng.below(4) == 0 => mem.flush_all(),
                _ => write(mem, Op::IncrBy, &k, b"", &TableState::Absent),
            }
        });
        if keys {
            let mut got: Vec<Vec<u8>> = r.keys().map(<[u8]>::to_vec).collect();
            got.sort();
            assert_eq!(got, want_keys, "KEYS {:?}", String::from_utf8_lossy(pattern));
            assert_eq!(r.count as usize, want_keys.len());
        } else {
            assert_eq!(r.count as usize, want.len(), "DBSIZE");
            assert!(r.ends.is_empty(), "DBSIZE keeps no keys");
        }
        assert!(steps > 0 || lsm.version().tables().is_empty(), "tables but no step");
    }
}

fn level() -> impl Strategy<Value = Level> {
    proptest::collection::btree_map(
        (0..NKEYS).prop_map(key),
        proptest::option::weighted(0.75, proptest::collection::vec(any::<u8>(), 0..6)),
        0..12,
    )
}

fn pattern() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        Just(b"*".to_vec()),
        Just(b"k0*".to_vec()),
        Just(b"k?1".to_vec()),
        Just(b"k[1-0]*".to_vec()),
        Just(b"*5".to_vec()),
        Just(b"k1[^0-4]".to_vec()),
        Just(b"none".to_vec()),
    ]
}

// Proptest's file persistence is not available under miri.
#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// DBSIZE and KEYS over overlapping tables, a frozen and an active store equal the model, at every step budget.
    #[test]
    fn scans_equal_the_model(
        tables in proptest::collection::vec(level(), 0..5),
        frozen in level(),
        active in level(),
        pat in pattern(),
        budget in 1usize..40,
    ) {
        check(&tables, &frozen, &active, &pat, budget, 0);
    }

    /// The same with writes, freezes, flushes and FLUSHALL between the scan's steps: the result is the keyspace when
    /// the scan began.
    #[test]
    fn scans_see_the_keyspace_at_their_start(
        tables in proptest::collection::vec(level(), 1..4),
        frozen in level(),
        active in level(),
        pat in pattern(),
        budget in 1usize..6,
        noise in 1u64..u64::MAX,
    ) {
        check(&tables, &frozen, &active, &pat, budget, noise);
    }
}

/// Many tables with many blocks (keys spread over several data blocks each), every key in several tables.
#[test]
#[cfg_attr(miri, ignore)]
fn scans_many_blocks_and_tables() {
    let mut rng = Rng(9);
    let tables: Vec<Level> = (0..6)
        .map(|_| {
            (0..400)
                .map(|_| {
                    let k = format!("key{:04}", rng.below(900)).into_bytes();
                    let v = (rng.below(5) != 0).then(|| vec![b'v'; rng.below(300) as usize]);
                    (k, v)
                })
                .collect()
        })
        .collect();
    let lsm = {
        let mut l = Lsm::new();
        for t in &tables {
            l.flush_map(t);
        }
        l
    };
    assert!((0..6).all(|t| lsm.version().blocks(t) > 3), "several blocks per table");
    let levels: Vec<&Level> = tables.iter().rev().collect();
    let want = model(&levels);
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let scan = mem.begin_scan(lsm.version(), None, 0).unwrap();
    let r = lsm.run_scan(&mut mem, scan, 64, |_| {});
    assert_eq!(r.count as usize, want.len());
    let scan = mem.begin_scan(lsm.version(), Some(b"key00*"), 0).unwrap();
    let r = lsm.run_scan(&mut mem, scan, 1000, |_| {});
    assert_eq!(r.count as usize, want.keys().filter(|k| k.starts_with(b"key00")).count());
}

/// A damaged block fails the scan; feed without a read is refused.
#[test]
#[cfg_attr(miri, ignore)]
fn a_damaged_block_fails_the_scan() {
    let mut lsm = Lsm::new();
    let t: Level = (0..50).map(|i| (key(i), Some(vec![1; 10]))).collect();
    lsm.flush_map(&t);
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let mut scan = mem.begin_scan(lsm.version(), None, 0).unwrap();
    assert!(matches!(scan.feed(&[0; 4096]), Err(ScanError::Get(lsm::GetError::State))));
    let kv::scan::ScanStep::Read { lba, blocks } = scan.step(h, 10).unwrap() else { panic!("a read first") };
    let mut bytes = lsm.disk.read_vec(lba, blocks);
    bytes[10] ^= 1;
    assert!(matches!(scan.feed(&bytes), Err(ScanError::Get(lsm::GetError::Corrupt { .. }))));
    drop(scan);
}

/// One step of `scan` (a read is fed from `lsm`'s disk); `true` once done.
fn step(lsm: &Lsm, scan: &mut Scan) -> bool {
    match scan.step(h, 3).unwrap() {
        ScanStep::Read { lba, blocks } => scan.feed(&lsm.disk.read_vec(lba, blocks)).unwrap(),
        ScanStep::Yield => {}
        ScanStep::Done => return true,
    }
    false
}

/// Runs two scans to their ends, a step of each in turn.
fn both(lsm: &Lsm, mut a: Scan, mut b: Scan) -> (ScanResult, ScanResult) {
    let (mut da, mut db) = (false, false);
    while !(da && db) {
        da = da || step(lsm, &mut a);
        db = db || step(lsm, &mut b);
    }
    (a.finish(), b.finish())
}

fn set_keys(mem: &mut Memtables, prefix: &str, n: u64) {
    for i in 0..n {
        write(mem, Op::Set, format!("{prefix}{i}").as_bytes(), b"v", &NoTables);
    }
}

/// Two overlapping scans with a flush between their begins: the first holds the store it froze, whose table is in
/// the second's `Version`; each counts exactly its own start's keyspace (the second neither skips the flushed keys
/// nor counts the first's store twice). The stores are let go when the scans end.
#[test]
#[cfg_attr(miri, ignore)]
fn overlapping_scans_with_a_flush_between_count_exactly() {
    let mut lsm = Lsm::new();
    let t: Level = (0..10).map(|i| (format!("a{i}").into_bytes(), Some(b"t".to_vec()))).collect();
    lsm.flush_map(&t);
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    set_keys(&mut mem, "b", 10);
    let a = mem.begin_scan(lsm.version(), None, 0).unwrap();
    assert_eq!(mem.frozen().len(), 1, "the scan froze the active store");
    let frozen = mem.to_flush().unwrap().clone();
    lsm.flush_store(&frozen, 4);
    mem.flushed();
    assert_eq!(Rc::strong_count(&frozen), 2, "the test's clone and the first scan's");
    set_keys(&mut mem, "c", 5);
    // Both live in tables now (b0 in the flushed store's): the tables' answer is a value.
    write(&mut mem, Op::Del, b"a0", b"", &TableState::plain(b"t"));
    write(&mut mem, Op::Del, b"b0", b"", &TableState::plain(b"v"));
    assert_eq!(mem.active().tombstones(), 2);
    let b = mem.begin_scan(lsm.version(), None, 0).unwrap();
    assert_eq!(lsm.version().tables().len(), 2, "the second scan's Version holds the flushed store's table");
    let (ra, rb) = both(&lsm, a, b);
    assert_eq!(ra.count, 20, "a0..a9, b0..b9");
    assert_eq!(rb.count, 23, "less a0 and b0, plus c0..c4");
    assert_eq!(Rc::strong_count(&frozen), 1, "the first scan let go");
    // KEYS the same way, begun in the other order of ends.
    let a = mem.begin_scan(lsm.version(), Some(b"[ab]*"), 0).unwrap();
    let b = mem.begin_scan(lsm.version(), Some(b"*"), 0).unwrap();
    let (rb, ra) = both(&lsm, b, a);
    assert_eq!((ra.count, rb.count), (18, 23));
}

/// Two overlapping scans with a FLUSHALL between their begins: the first still counts what it began with, the
/// second only what was written after (the caller drops the tables: its `Version` has none). The FLUSHALL's record
/// is in the active store's LSN range.
#[test]
#[cfg_attr(miri, ignore)]
fn overlapping_scans_with_a_flushall_between_count_exactly() {
    let mut lsm = Lsm::new();
    let t: Level = (0..10).map(|i| (format!("a{i}").into_bytes(), Some(b"t".to_vec()))).collect();
    lsm.flush_map(&t);
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    set_keys(&mut mem, "b", 4);
    let mut a = mem.begin_scan(lsm.version(), None, 0).unwrap();
    let mut log = Lsns(0);
    let mut scratch = Vec::new();
    let r = exec::execute(&mut mem, Some(&mut log), Op::FlushAll, Args::None, &NoTables, 0, &mut scratch);
    assert!(matches!(r, Exec::Done(Outcome::Ok)), "{r:?}");
    assert!(mem.take_tables_dropped() && !mem.has_older() && mem.frozen().is_empty());
    assert_eq!(mem.active().lsn_range(), Some((1, 1)), "the FLUSHALL's LSN, during an open scan");
    set_keys(&mut mem, "c", 3);
    let empty = Lsm::new();
    assert!(empty.version().tables().is_empty());
    let mut b = mem.begin_scan(empty.version(), None, 0).unwrap();
    assert!(step(&empty, &mut b), "no tables: done at once");
    while !step(&lsm, &mut a) {}
    assert_eq!((a.finish().count, b.finish().count), (14, 3));
}

/// LSNs from 1, records dropped.
struct Lsns(u64);

impl kv::Log for Lsns {
    type Error = std::convert::Infallible;
    fn append(&mut self, _: &[&[u8]]) -> Result<u64, Self::Error> {
        self.0 += 1;
        Ok(self.0)
    }
}

/// A scan over a non-empty active store is refused while every frozen slot waits for a flush; nothing changed.
#[test]
#[cfg_attr(miri, ignore)]
fn a_scan_waits_for_a_frozen_slot() {
    let lsm = Lsm::new();
    let mut mem = Memtables::new(1 << 30);
    for i in 0..MAX_FROZEN as u64 {
        set_keys(&mut mem, &format!("f{i}_"), 1);
        mem.freeze().unwrap();
    }
    let idle = mem.begin_scan(lsm.version(), None, 0).unwrap();
    assert_eq!(idle.finish().count, MAX_FROZEN as u64, "an empty active store needs no freeze");
    set_keys(&mut mem, "x", 1);
    assert!(matches!(mem.begin_scan(lsm.version(), None, 0), Err(ScanError::Busy)));
    assert_eq!((mem.frozen().len(), mem.active().len()), (MAX_FROZEN, 1));
    mem.flushed();
    let mut s = mem.begin_scan(lsm.version(), None, 0).unwrap();
    assert!(step(&lsm, &mut s));
    assert_eq!(s.finish().count, MAX_FROZEN as u64, "f1..f3 and x (f0's table is not in this Version)");
}

// ---------------------------------------------------------------------------------------------------------------------
// The glob matcher

/// Redis's `stringmatchlen` (case-sensitive), ported as is: recursion, `skipLongerMatches`, the nesting limit, and
/// reads of the C string's terminating NUL past the pattern's end (`at`).
fn redis(pat: &[u8], mut pi: usize, s: &[u8], mut si: usize, skip: &mut bool, nesting: usize) -> bool {
    if nesting > 1000 {
        return false;
    }
    let at = |i: usize| pat.get(i).copied().unwrap_or(0);
    while pi < pat.len() && si < s.len() {
        match pat[pi] {
            b'*' => {
                while pi + 1 < pat.len() && pat[pi + 1] == b'*' {
                    pi += 1;
                }
                if pat.len() - pi == 1 {
                    return true;
                }
                while si < s.len() {
                    if redis(pat, pi + 1, s, si, skip, nesting + 1) {
                        return true;
                    }
                    if *skip {
                        return false;
                    }
                    si += 1;
                }
                *skip = true;
                return false;
            }
            b'?' => si += 1,
            b'[' => {
                pi += 1;
                let not = at(pi) == b'^';
                if not {
                    pi += 1;
                }
                let mut hit = false;
                loop {
                    let len = pat.len() as isize - pi as isize;
                    if at(pi) == b'\\' && len >= 2 {
                        pi += 1;
                        hit |= pat[pi] == s[si];
                    } else if at(pi) == b']' {
                        break;
                    } else if len == 0 {
                        pi -= 1;
                        break;
                    } else if len >= 3 && pat[pi + 1] == b'-' {
                        let (mut a, mut b) = (pat[pi], pat[pi + 2]);
                        if a > b {
                            std::mem::swap(&mut a, &mut b);
                        }
                        pi += 2;
                        hit |= s[si] >= a && s[si] <= b;
                    } else {
                        hit |= pat[pi] == s[si];
                    }
                    pi += 1;
                }
                if not {
                    hit = !hit;
                }
                if !hit {
                    return false;
                }
                si += 1;
            }
            b'\\' => {
                if pat.len() - pi >= 2 {
                    pi += 1;
                }
                if pat[pi] != s[si] {
                    return false;
                }
                si += 1;
            }
            c => {
                if c != s[si] {
                    return false;
                }
                si += 1;
            }
        }
        pi += 1;
        if si == s.len() {
            while at(pi) == b'*' {
                pi += 1;
            }
            break;
        }
    }
    pi == pat.len() && si == s.len()
}

fn oracle(pat: &[u8], s: &[u8]) -> bool {
    redis(pat, 0, s, 0, &mut false, 0)
}

#[test]
fn glob_follows_redis() {
    let cases: &[(&[u8], &[u8], bool)] = &[
        (b"*", b"", false),
        (b"", b"", true),
        (b"*", b"abc", true),
        (b"a*c", b"abbbc", true),
        (b"a*c", b"abbb", false),
        (b"a?c", b"abc", true),
        (b"a?c", b"ac", false),
        (b"[abc]", b"b", true),
        (b"[^abc]", b"b", false),
        (b"[^abc]", b"d", true),
        (b"[a-c]x", b"bx", true),
        (b"[c-a]x", b"bx", true),
        (b"[a-]", b"-", false), // a range `a-]`: the class is unterminated
        (b"[]a]", b"]", false),
        (b"[abc", b"c", true),
        (b"[", b"[", false),
        (b"[^", b"x", true),
        (b"\\*", b"*", true),
        (b"\\*", b"a", false),
        (b"a\\", b"a\\", true),
        (b"[\\]]", b"]", true),
        (b"*a*b*c", b"xaybzc", true),
        (b"*a*b*c", b"xaybz", false),
        (b"user:*:name", b"user:42:name", true),
        (b"h?llo", b"hello", true),
        (b"h*llo", b"heeeello", true),
        (b"h[ae]llo", b"hillo", false),
    ];
    for &(p, s, want) in cases {
        assert_eq!(oracle(p, s), want, "oracle {:?} {:?}", String::from_utf8_lossy(p), String::from_utf8_lossy(s));
        assert_eq!(glob::matches(p, s), want, "{:?} {:?}", String::from_utf8_lossy(p), String::from_utf8_lossy(s));
    }
    // KEYS `*` lists the empty key; `**` does not (Redis).
    assert!(glob::keys_match(b"*", b"") && !glob::keys_match(b"**", b""));
    // The nesting limit: 1001 groups of `*` before a byte fail; 1000 match.
    let deep = |n: usize| [b"*a".repeat(n), b"*b".to_vec()].concat();
    let subject = [b"a".repeat(1001), b"xb".to_vec()].concat();
    if !cfg!(miri) {
        assert_eq!(glob::matches(&deep(999), &subject), oracle(&deep(999), &subject));
        assert!(glob::matches(&deep(999), &subject));
        assert!(!glob::matches(&deep(1000), &subject) && !oracle(&deep(1000), &subject));
        let (p, s) = (b"*a".repeat(1001), b"a".repeat(1001));
        assert!(!glob::matches(&p, &s) && !oracle(&p, &s), "the 1001st group before a byte");
        let (p, s) = ([b"*a".repeat(1000), b"*".to_vec()].concat(), [b"a".repeat(1000), b"xy".to_vec()].concat());
        assert!(glob::matches(&p, &s) && oracle(&p, &s), "a last `*` matches without nesting further");
    }
}

fn glob_bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![
            Just(b'a'),
            Just(b'b'),
            Just(b'*'),
            Just(b'?'),
            Just(b'['),
            Just(b']'),
            Just(b'^'),
            Just(b'-'),
            Just(b'\\')
        ],
        0..10,
    )
}

fn subject() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![Just(b'a'), Just(b'b'), Just(b'-'), Just(b']'), Just(b'['), Just(b'\\'), Just(b'^')],
        0..10,
    )
}

// Proptest's file persistence is not available under miri.
#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    #[test]
    fn glob_equals_redis(p in glob_bytes(), s in subject()) {
        prop_assert_eq!(glob::matches(&p, &s), oracle(&p, &s));
    }
}
