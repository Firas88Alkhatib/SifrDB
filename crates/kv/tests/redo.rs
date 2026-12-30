//! Logged writes and their redo records (roadmap 6.2): any sequence of writes through a log that sometimes refuses
//! (full) and a store whose cap sometimes refuses gives a store equal to a `BTreeMap` model; a refused write changes
//! nothing and logs nothing; a write that changes nothing logs nothing; and replaying the log on an empty store (with
//! the same key hash) gives exactly the store's contents. The decoder never panics and rejects malformed records.
//!
//! Under miri (`cargo xtask ci`; the logged writes use `Value`'s raw allocations: in-place appends, copies of lent
//! values) the proptest runners are left out (too slow interpreted); the same model check runs over a fixed
//! pseudo-random sequence instead (`logged_writes_fixed_sequence`), with the example tests.

use std::collections::BTreeMap;

use kv::{
    Cond, KvError, Log, LoggedError, Store,
    redo::{self, DecodeError, Redo},
};
use proptest::prelude::*;

/// A log in memory: refuses the appends whose number is in `refuse` (counting every attempt).
#[derive(Default)]
struct MemLog {
    records: Vec<Vec<u8>>,
    attempts: usize,
    refuse: Vec<usize>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Full;

impl Log for MemLog {
    type Error = Full;
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, Full> {
        let n = self.attempts;
        self.attempts += 1;
        if self.refuse.contains(&n) {
            return Err(Full);
        }
        self.records.push(parts.concat());
        // LSNs from 1, one per record.
        Ok(self.records.len() as u64)
    }
}

fn h(key: &[u8]) -> u64 {
    // A weak hash: many collisions, so equality decides.
    key.iter().fold(key.len() as u64, |a, &b| a.wrapping_mul(31).wrapping_add(u64::from(b))) % 7
}

fn contents(s: &Store) -> BTreeMap<Vec<u8>, Vec<u8>> {
    s.iter().map(|(k, v)| (k.to_vec(), v.as_slice().to_vec())).collect()
}

fn replayed(records: &[Vec<u8>]) -> Store {
    let mut s = Store::new(usize::MAX);
    for r in records {
        s.replay(r, h).expect("replay");
    }
    s
}

#[derive(Clone, Debug)]
enum Op {
    Set(u8, Vec<u8>, Cond),
    GetSet(u8, Vec<u8>),
    Incr(u8, i64),
    Append(u8, Vec<u8>),
    Del(u8),
    DelMany(Vec<u8>),
    Flush,
    /// Lend a key's value (so later writes copy instead of mutating in place) and keep the loan to the end.
    Lend(u8),
}

fn key(k: u8) -> Vec<u8> {
    match k % 3 {
        0 => vec![b'k', k],
        1 => format!("key-{k}").into_bytes(),
        _ => vec![k; 30],
    }
}

#[cfg(not(miri))]
fn value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..24),
        (-5i64..5).prop_map(|v| v.to_string().into_bytes()),
        Just(b"9223372036854775807".to_vec()),
        (0usize..200).prop_map(|n| vec![b'v'; n]),
    ]
}

#[cfg(not(miri))]
fn op() -> impl Strategy<Value = Op> {
    let k = 0u8..8;
    prop_oneof![
        3 => (k.clone(), value(), prop_oneof![Just(Cond::Always), Just(Cond::Nx), Just(Cond::Xx)])
            .prop_map(|(k, v, c)| Op::Set(k, v, c)),
        1 => (k.clone(), value()).prop_map(|(k, v)| Op::GetSet(k, v)),
        2 => (k.clone(), prop_oneof![Just(1i64), Just(-1), Just(i64::MAX), any::<i64>()])
            .prop_map(|(k, d)| Op::Incr(k, d)),
        3 => (k.clone(), value()).prop_map(|(k, v)| Op::Append(k, v)),
        1 => k.clone().prop_map(Op::Del),
        1 => proptest::collection::vec(k.clone(), 1..5).prop_map(Op::DelMany),
        1 => Just(Op::Flush),
        1 => k.prop_map(Op::Lend),
    ]
}

fn model_incr(m: &BTreeMap<Vec<u8>, Vec<u8>>, k: &[u8], d: i64) -> Result<i64, KvError> {
    let cur = match m.get(k) {
        None => 0,
        Some(v) => resp::parse_i64(v).ok_or(KvError::NotInteger)?,
    };
    cur.checked_add(d).ok_or(KvError::Overflow)
}

/// Runs `ops`; the store must match the model after each, and the log must grow only by writes that changed it.
fn run(ops: &[Op], refuse: Vec<usize>, cap: usize) -> Result<(), TestCaseError> {
    let mut s = Store::new(cap);
    let mut log = MemLog { refuse, ..MemLog::default() };
    let mut m: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut loans = Vec::new();
    for op in ops {
        let before = log.records.len();
        let attempts = log.attempts;
        let snapshot = contents(&s);
        // Whether the op changed the store (then it must have logged exactly one record).
        let mut changed = false;
        match op {
            Op::Set(k, v, c) => {
                let k = key(*k);
                match s.set_logged(&mut log, h(&k), &k, v, *c) {
                    Ok(true) => {
                        m.insert(k, v.clone());
                        changed = true;
                    }
                    Ok(false) => prop_assert!(matches!((c, m.contains_key(&k)), (Cond::Nx, true) | (Cond::Xx, false))),
                    Err(_) => {}
                }
            }
            Op::GetSet(k, v) => {
                let k = key(*k);
                if let Ok(old) = s.getset_logged(&mut log, h(&k), &k, v) {
                    prop_assert_eq!(old.map(|o| o.as_slice().to_vec()), m.insert(k, v.clone()));
                    changed = true;
                }
            }
            Op::Incr(k, d) => {
                let k = key(*k);
                let want = model_incr(&m, &k, *d);
                match s.incr_by_logged(&mut log, h(&k), &k, *d) {
                    Ok(n) => {
                        prop_assert_eq!(Ok(n), want);
                        m.insert(k, n.to_string().into_bytes());
                        changed = true;
                    }
                    Err(LoggedError::Kv(e @ (KvError::NotInteger | KvError::Overflow))) => {
                        prop_assert_eq!(Err(e), want)
                    }
                    Err(_) => {}
                }
            }
            Op::Append(k, v) => {
                let k = key(*k);
                if let Ok(len) = s.append_logged(&mut log, h(&k), &k, v) {
                    let e = m.entry(k).or_default();
                    e.extend_from_slice(v);
                    prop_assert_eq!(len, e.len());
                    changed = true;
                }
            }
            Op::Del(k) => {
                let k = key(*k);
                if let Ok(hit) = s.del_logged(&mut log, h(&k), &k) {
                    prop_assert_eq!(hit, m.remove(&k).is_some());
                    changed = hit;
                }
            }
            Op::DelMany(ks) => {
                let keys: Vec<Vec<u8>> = ks.iter().map(|&k| key(k)).collect();
                let mut scratch = Vec::new();
                let it = keys.iter().map(|k| (h(k), k.as_slice()));
                if let Ok(n) = s.del_many_logged(&mut log, it, &mut scratch) {
                    let mut want = 0;
                    for k in &keys {
                        want += usize::from(m.remove(k).is_some());
                    }
                    prop_assert_eq!(n, want);
                    changed = n > 0;
                }
            }
            Op::Flush => {
                if s.flush_logged(&mut log).is_ok() {
                    changed = !m.is_empty();
                    m.clear();
                }
            }
            Op::Lend(k) => {
                let k = key(*k);
                if let Some(v) = s.get(h(&k), &k) {
                    loans.push(v.lend());
                }
            }
        }
        prop_assert_eq!(&contents(&s), &m, "after {:?}", op);
        prop_assert_eq!(s.used(), s.charged());
        if changed {
            prop_assert_eq!(
                log.records.len(),
                before + 1,
                "{:?} changed the store but logged {} records",
                op,
                log.records.len() - before
            );
        } else {
            prop_assert_eq!(log.records.len(), before, "{:?} logged without a change", op);
            // A refused write changed nothing.
            if log.attempts > attempts {
                prop_assert_eq!(&contents(&s), &snapshot);
            }
        }
        prop_assert_eq!(&contents(&replayed(&log.records)), &m, "replay after {:?}", op);
    }
    for l in loans {
        l.release();
    }
    Ok(())
}

/// The pairs `redo::decode` gives for a `SetMany` record (`None`: refused).
#[cfg(not(miri))]
fn set_many_pairs(rec: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    match redo::decode(rec) {
        Ok(Redo::SetMany(pairs)) => Some(pairs.collect()),
        Err(DecodeError::Malformed) => None,
        other => panic!("{other:?}"),
    }
}

/// The same from the record table in `redo`'s docs: after the tag, one or more (key length u32, value length u32, key,
/// value), nothing after. In `u64`, so no length wraps.
#[cfg(not(miri))]
fn reference_pairs(rec: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    let (mut at, end) = (1u64, rec.len() as u64);
    let mut out = Vec::new();
    while at < end {
        if end - at < 8 {
            return None;
        }
        let len = |i: u64| (0..4).map(|b| u64::from(rec[(i + b) as usize]) << (8 * b)).sum::<u64>();
        let (key, value) = (at + 8, at + 8 + len(at));
        let next = value + len(at + 4);
        if next > end {
            return None;
        }
        out.push((&rec[key as usize..value as usize], &rec[value as usize..next as usize]));
        at = next;
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn logged_writes_match_the_model_and_replay_to_the_same_store(
        ops in proptest::collection::vec(op(), 0..60),
        refuse in proptest::collection::vec(0usize..80, 0..10),
    ) {
        run(&ops, refuse, usize::MAX)?;
    }

    /// A tight cap: some writes are refused by the store before anything is logged.
    #[test]
    fn refused_by_the_cap_logs_nothing(ops in proptest::collection::vec(op(), 0..60), cap in 0usize..2000) {
        run(&ops, Vec::new(), cap)?;
    }

    /// `decode` of a `SetMany` against a parser written from the format's table alone, over whole records, cut ones,
    /// ones with a byte changed and noise: the same pairs or the same refusal.
    #[test]
    fn decode_agrees_with_a_reference(
        pairs in proptest::collection::vec(
            (proptest::collection::vec(any::<u8>(), 0..6), proptest::collection::vec(any::<u8>(), 0..12)), 0..6),
        cut in any::<proptest::sample::Index>(),
        change in proptest::option::of((any::<proptest::sample::Index>(), prop_oneof![0u8..16, any::<u8>()])),
    ) {
        let mut rec = vec![redo::SET_MANY];
        for (k, v) in &pairs {
            rec.extend((k.len() as u32).to_le_bytes());
            rec.extend((v.len() as u32).to_le_bytes());
            rec.extend(k.iter().chain(v));
        }
        let want: Vec<(&[u8], &[u8])> = pairs.iter().map(|(k, v)| (&k[..], &v[..])).collect();
        prop_assert_eq!(set_many_pairs(&rec), (!want.is_empty()).then_some(want));
        if let Some((at, to)) = change {
            let at = 1 + at.index(rec.len());
            if let Some(b) = rec.get_mut(at) {
                *b = to;
            }
        }
        for rec in [&rec[..], &rec[..1 + cut.index(rec.len())]] {
            prop_assert_eq!(set_many_pairs(rec), reference_pairs(rec), "{:?}", rec);
        }
    }

    #[test]
    fn decode_never_panics(
        mut bytes in proptest::collection::vec(prop_oneof![any::<u8>(), 0u8..4], 0..64),
        tag in proptest::option::of(1u8..=7),
    ) {
        if let (Some(tag), Some(first)) = (tag, bytes.first_mut()) {
            *first = tag;
        }
        if let Ok(r) = redo::decode(&bytes) {
            // What decodes also replays (keys of a `Del` iterate to the end).
            if let Redo::Del(keys) = r {
                prop_assert!(keys.count() >= 1);
            }
            if let Redo::SetMany(pairs) = r {
                prop_assert!(pairs.count() >= 1);
            }
            let mut s = Store::new(usize::MAX);
            prop_assert!(s.replay(&bytes, h).is_ok());
        }
    }
}

#[test]
fn decode_rejects_malformed_records() {
    assert_eq!(redo::decode(&[]), Err(DecodeError::Empty));
    assert_eq!(redo::decode(&[9]), Err(DecodeError::UnknownTag(9)));
    assert_eq!(redo::decode(&[redo::SET, 1, 0, 0]), Err(DecodeError::Malformed), "short length");
    assert_eq!(redo::decode(&[redo::SET, 2, 0, 0, 0, b'k']), Err(DecodeError::Malformed), "key past the end");
    assert_eq!(redo::decode(&[redo::SET, 0xFF, 0xFF, 0xFF, 0xFF, b'k']), Err(DecodeError::Malformed), "huge length");
    assert_eq!(redo::decode(&[redo::DEL]), Err(DecodeError::Malformed), "no key");
    assert_eq!(redo::decode(&[redo::DEL, 1, 0, 0, 0, b'a', 1]), Err(DecodeError::Malformed), "trailing bytes");
    assert_eq!(redo::decode(&[redo::FLUSH_ALL, 0]), Err(DecodeError::Malformed));
    assert_eq!(redo::decode(&[redo::FLUSH_ALL]), Ok(Redo::FlushAll));
    assert_eq!(redo::decode(&[redo::SET, 1, 0, 0, 0, b'k', b'v', b'w']), Ok(Redo::Set { key: b"k", value: b"vw" }));
    assert_eq!(redo::decode(&[redo::APPEND, 0, 0, 0, 0]), Ok(Redo::Append { key: b"", data: b"" }));
    let Ok(Redo::Del(keys)) = redo::decode(&[redo::DEL, 1, 0, 0, 0, b'a', 0, 0, 0, 0, 2, 0, 0, 0, b'b', b'c']) else {
        panic!("del")
    };
    assert_eq!(keys.collect::<Vec<_>>(), [&b"a"[..], b"", b"bc"]);
    // SetMany: lengths of the key and the value, then both.
    let bad: [(&[u8], &str); 6] = [
        (&[redo::SET_MANY], "no pair"),
        (&[redo::SET_MANY, 1, 0, 0, 0, 1, 0, 0], "short lengths"),
        (&[redo::SET_MANY, 1, 0, 0, 0, 1, 0, 0, 0, b'k'], "value past the end"),
        (&[redo::SET_MANY, 2, 0, 0, 0, 0, 0, 0, 0, b'k'], "key past the end"),
        (&[redo::SET_MANY, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, b'k'], "huge lengths"),
        (&[redo::SET_MANY, 1, 0, 0, 0, 1, 0, 0, 0, b'k', b'v', 0], "trailing bytes"),
    ];
    for (rec, what) in bad {
        assert_eq!(redo::decode(rec), Err(DecodeError::Malformed), "{what}");
    }
    // SetEx and Expire: an expiry, the key's length, the key (and the value).
    let e = [7u8, 0, 0, 0, 0, 0, 0, 1];
    let bad: [(u8, &[u8], &[u8], &str); 9] = [
        (redo::SET_EX, &[0; 8], &[1, 0, 0, 0, b'k', b'v'], "an expiry of 0"),
        (redo::SET_EX, &e[..7], &[], "short expiry"),
        (redo::SET_EX, &e, &[1, 0, 0], "short length"),
        (redo::SET_EX, &e, &[2, 0, 0, 0, b'k'], "key past the end"),
        (redo::EXPIRE, &e[..7], &[], "short expiry"),
        (redo::EXPIRE, &e, &[], "no key length"),
        (redo::EXPIRE, &e, &[2, 0, 0, 0, b'k'], "key past the end"),
        (redo::EXPIRE, &e, &[1, 0, 0, 0, b'k', 0], "trailing bytes"),
        (redo::EXPIRE, &[0; 8], &[0xFF, 0xFF, 0xFF, 0xFF, b'k'], "huge length"),
    ];
    for (tag, expiry, rest, what) in bad {
        let rec = [&[tag][..], expiry, rest].concat();
        assert_eq!(redo::decode(&rec), Err(DecodeError::Malformed), "{tag}: {what}");
    }
    let expiry = 7 | 1 << 56;
    let rec = [&[redo::SET_EX][..], &e, &[1, 0, 0, 0], b"kvw"].concat();
    assert_eq!(redo::decode(&rec), Ok(Redo::SetEx { key: b"k", value: b"vw", expiry }));
    let rec = [&[redo::EXPIRE][..], &e, &[1, 0, 0, 0], b"k"].concat();
    assert_eq!(redo::decode(&rec), Ok(Redo::Expire { key: b"k", expiry }));
    let rec = [&[redo::EXPIRE][..], &[0; 8], &[0; 4]].concat();
    assert_eq!(redo::decode(&rec), Ok(Redo::Expire { key: b"", expiry: 0 }));
    assert_eq!((redo::SET_EX, redo::EXPIRE, redo::EXPIRY_BYTES), (6, 7, 8), "the format's tags");
    let rec = [&[redo::SET_MANY][..], &[1, 0, 0, 0, 2, 0, 0, 0], b"kvw", &[0; 8]].concat();
    let Ok(Redo::SetMany(pairs)) = redo::decode(&rec) else { panic!("set many") };
    assert_eq!(pairs.collect::<Vec<_>>(), [(&b"k"[..], &b"vw"[..]), (b"", b"")]);
}

/// The record layout of each write, and that a write that changes nothing logs nothing.
#[test]
fn records_of_each_write() {
    let mut s = Store::new(usize::MAX);
    let mut log = MemLog::default();
    assert_eq!(s.set_logged(&mut log, 1, b"k", b"v", Cond::Xx), Ok(false));
    assert_eq!(s.del_logged(&mut log, 1, b"k"), Ok(false));
    assert_eq!(s.flush_logged(&mut log), Ok(()));
    assert_eq!(s.del_many_logged(&mut log, [(1, &b"k"[..]), (2, b"j")].into_iter(), &mut Vec::new()), Ok(0));
    assert!(log.records.is_empty(), "no-ops logged {:?}", log.records);
    assert_eq!(s.set_logged(&mut log, 1, b"k", b"v", Cond::Nx), Ok(true));
    assert_eq!(s.incr_by_logged(&mut log, 2, b"n", -7), Ok(-7));
    assert_eq!(s.append_logged(&mut log, 1, b"k", b"w"), Ok(2));
    assert_eq!(
        s.getset_logged(&mut log, 1, b"k", b"x").map(|o| o.map(|v| v.as_slice().to_vec())),
        Ok(Some(b"vw".to_vec()))
    );
    assert_eq!(
        s.del_many_logged(&mut log, [(1, &b"k"[..]), (3, b"zz"), (1, b"k")].into_iter(), &mut Vec::new()),
        Ok(1)
    );
    assert_eq!(s.flush_logged(&mut log), Ok(()));
    let want: [&[u8]; 6] = [
        &[redo::SET, 1, 0, 0, 0, b'k', b'v'],
        &[redo::SET, 1, 0, 0, 0, b'n', b'-', b'7'],
        &[redo::APPEND, 1, 0, 0, 0, b'k', b'w'],
        &[redo::SET, 1, 0, 0, 0, b'k', b'x'],
        // The repeated key twice (replay deletes it once), the missing one not at all.
        &[redo::DEL, 1, 0, 0, 0, b'k', 1, 0, 0, 0, b'k'],
        &[redo::FLUSH_ALL],
    ];
    assert_eq!(log.records, want.map(<[u8]>::to_vec));
}

/// Refused by the log: the store is unchanged, also for an in-place APPEND and a GETSET.
#[test]
fn a_full_log_changes_nothing() {
    let mut s = Store::new(usize::MAX);
    let mut ok = MemLog::default();
    s.set_logged(&mut ok, 1, b"k", b"abc", Cond::Always).unwrap();
    s.append_logged(&mut ok, 1, b"k", b"d").unwrap();
    let mut full = MemLog { refuse: (0..10).collect(), ..MemLog::default() };
    let before = contents(&s);
    let used = s.used();
    assert_eq!(s.append_logged(&mut full, 1, b"k", b"e"), Err(LoggedError::Log(Full)));
    assert_eq!(s.getset_logged(&mut full, 1, b"k", b"z").map(|_| ()), Err(LoggedError::Log(Full)));
    assert_eq!(s.set_logged(&mut full, 2, b"new", b"z", Cond::Always), Err(LoggedError::Log(Full)));
    assert_eq!(s.incr_by_logged(&mut full, 3, b"n", 1), Err(LoggedError::Log(Full)));
    assert_eq!(s.del_logged(&mut full, 1, b"k"), Err(Full));
    assert_eq!(
        s.del_many_logged(&mut full, [(1, &b"k"[..])].into_iter(), &mut Vec::new()),
        Err(LoggedError::Log(Full))
    );
    assert_eq!(s.flush_logged(&mut full), Err(Full));
    assert_eq!(contents(&s), before);
    assert_eq!((s.used(), s.charged()), (used, used));
    assert!(full.records.is_empty());
    // A store refusal comes before the log: nothing appended.
    s.set_cap(s.used());
    assert_eq!(s.set_logged(&mut ok, 4, b"big", &[0; 100], Cond::Always), Err(LoggedError::Kv(KvError::Oom)));
    assert_eq!(ok.records.len(), 2);
    assert_eq!(contents(&replayed(&ok.records)), contents(&s));
}

/// xorshift64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn value(&mut self) -> Vec<u8> {
        match self.below(4) {
            0 => (0..self.below(24)).map(|_| self.next() as u8).collect(),
            1 => (self.below(10) as i64 - 5).to_string().into_bytes(),
            2 => b"9223372036854775807".to_vec(),
            _ => vec![b'v'; self.below(200) as usize],
        }
    }

    fn op(&mut self) -> Op {
        let k = self.below(8) as u8;
        match self.below(13) {
            0..=2 => {
                let c = [Cond::Always, Cond::Nx, Cond::Xx][self.below(3) as usize];
                Op::Set(k, self.value(), c)
            }
            3 => Op::GetSet(k, self.value()),
            4 | 5 => Op::Incr(k, [1, -1, i64::MAX, self.next() as i64][self.below(4) as usize]),
            6..=8 => Op::Append(k, self.value()),
            9 => Op::Del(k),
            10 => Op::DelMany((0..1 + self.below(4)).map(|_| self.below(8) as u8).collect()),
            11 => Op::Flush,
            _ => Op::Lend(k),
        }
    }
}

/// The model check of the proptests over fixed pseudo-random sequences (every op kind, loans held across in-place
/// appends and copies, refusals by the log and by a tight cap): the one that runs under miri.
#[test]
fn logged_writes_fixed_sequence() {
    let (runs, len) = if cfg!(miri) { (2, 40) } else { (64, 120) };
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut kinds = [0usize; 8];
    for run_no in 0..runs {
        let ops: Vec<Op> = (0..len).map(|_| rng.op()).collect();
        for op in &ops {
            kinds[match op {
                Op::Set(..) => 0,
                Op::GetSet(..) => 1,
                Op::Incr(..) => 2,
                Op::Append(..) => 3,
                Op::Del(..) => 4,
                Op::DelMany(..) => 5,
                Op::Flush => 6,
                Op::Lend(..) => 7,
            }] += 1;
        }
        let refuse: Vec<usize> = (0..rng.below(6)).map(|_| rng.below(len as u64) as usize).collect();
        let cap = if run_no % 2 == 1 { 300 + rng.below(1500) as usize } else { usize::MAX };
        if let Err(e) = run(&ops, refuse, cap) {
            panic!("run {run_no}: {e}");
        }
    }
    assert!(kinds.iter().all(|&n| n > 0), "an op kind never ran: {kinds:?}");
}

/// APPEND to a lent value (copied, not appended in place) with the cap anywhere around what it needs: whatever the
/// live store did (appended or refused with OOM, logging nothing then), replaying its log on an empty store with the
/// same cap succeeds and charges exactly the same `used`, with the same contents. Short values (appended in place on
/// replay, since nothing is lent there) and long ones (grown) both.
#[test]
fn replayed_append_to_a_lent_value_near_the_cap_charges_the_same() {
    for (len, add) in [(100usize, 20usize), (100, 400), (3000, 7)] {
        let k = key(1);
        let base = {
            let mut s = Store::new(usize::MAX);
            s.set(h(&k), &k, &vec![b'v'; len], Cond::Always).unwrap();
            s.used()
        };
        let (mut appended, mut refused) = (0, 0);
        for extra in (0..=8192).step_by(16) {
            let cap = base + extra;
            let mut s = Store::new(cap);
            let mut log = MemLog::default();
            s.set_logged(&mut log, h(&k), &k, &vec![b'v'; len], Cond::Always).unwrap();
            let loan = s.get(h(&k), &k).unwrap().lend();
            let r = s.append_logged(&mut log, h(&k), &k, &vec![b'a'; add]);
            match r {
                Ok(n) => {
                    assert_eq!(n, len + add);
                    appended += 1;
                }
                Err(LoggedError::Kv(KvError::Oom)) => {
                    assert_eq!(log.records.len(), 1, "a refused APPEND was logged");
                    refused += 1;
                }
                Err(e) => panic!("cap {cap}: {e:?}"),
            }
            assert_eq!(loan.as_slice(), &vec![b'v'; len][..], "the loan changed");
            loan.release();
            let mut t = Store::new(cap);
            for rec in &log.records {
                t.replay(rec, h).unwrap_or_else(|e| panic!("cap {cap}: replay refused a logged write: {e:?}"));
            }
            assert_eq!(contents(&t), contents(&s), "cap {cap}");
            assert_eq!((t.used(), t.charged()), (s.used(), s.used()), "cap {cap} ({len} + {add}, {r:?})");
        }
        assert!(appended > 0 && refused > 0, "{len} + {add}: the caps did not straddle the need");
    }
}

/// `SetEx` and `Expire` cut at every length, with every key length around the right one, and expiry 0: decoded exactly
/// when the format says so (computed here from its table, not by the decoder), and one that is not leaves the
/// memtables as they were, its LSN not noted.
#[test]
fn expiry_records_at_every_length() {
    let mut accepted = 0;
    for tag in [redo::SET_EX, redo::EXPIRE] {
        // Miri is slow: two of them.
        for &expiry in &[0u64, u64::MAX, 1, 0x0102_0304_0506_0708][..if cfg!(miri) { 2 } else { 4 }] {
            let body = b"keyvalue";
            for klen in (0..=body.len() as u32 + 1).chain([0x100, 1 << 24, 1 << 31, u32::MAX - 12, u32::MAX]) {
                let full = [&[tag][..], &expiry.to_le_bytes(), &klen.to_le_bytes(), body].concat();
                for len in 1..=full.len() {
                    let rec = &full[..len];
                    // After the tag: 8 bytes of expiry, 4 of length, the key, and for a SetEx the value.
                    let rest = len.checked_sub(13).map(|n| n as u64);
                    let fits = rest.is_some_and(|n| match tag {
                        redo::SET_EX => u64::from(klen) <= n && expiry != 0,
                        _ => u64::from(klen) == n,
                    });
                    let got = redo::decode(rec);
                    if fits {
                        let (key, value) = body[..len - 13].split_at(klen as usize);
                        let want = match tag {
                            redo::SET_EX => Redo::SetEx { key, value, expiry },
                            _ => Redo::Expire { key, expiry },
                        };
                        assert_eq!(got, Ok(want), "{rec:?}");
                        accepted += 1;
                        continue;
                    }
                    assert_eq!(got, Err(DecodeError::Malformed), "{rec:?}");
                    let mut mem = kv::Memtables::new(1 << 20);
                    mem.active_mut().set(h(b"key"), b"key", b"v", kv::Cond::Always).unwrap();
                    let used = mem.active().used();
                    let r = mem.replay(9, rec, h, &mut kv::exec::NoTables);
                    assert_eq!(r, Err(redo::ReplayError::Decode(DecodeError::Malformed)));
                    assert_eq!(
                        (mem.active().lsn_range(), mem.active().entries(), mem.active().used()),
                        (None, 1, used)
                    );
                    let v = mem.active().get(h(b"key"), b"key").unwrap();
                    assert_eq!((v.as_slice(), v.expiry()), (&b"v"[..], 0));
                }
            }
        }
    }
    // SetEx: a key of 0 to n bytes in each of the 9 cuts with n of the body, not with expiry 0; Expire: 1 per cut.
    assert_eq!(accepted, if cfg!(miri) { 45 + 9 * 2 } else { 45 * 3 + 9 * 4 });
}
