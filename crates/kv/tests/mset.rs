//! MSET, MSETNX and its check (`Op::MSet`, `Op::MSetNx`, `Op::NoneExist`; roadmap 8.1b): all of a store's pairs or
//! none (refused by the cap or the log: nothing changed), a key named twice, NX over every place a key can be, the
//! `SetMany` record (layout, size, replay with other records and with tables below), and any sequence of commands,
//! freezes and refusals against a map, replayed after every step.

mod common;

use std::collections::BTreeMap;

use common::h;
use kv::{
    KvError, Log, Memtables, Value, entry_cost,
    exec::{self, Args, Error, Exec, Known, NoTables, Op, Outcome, TableState},
    logged::{FEW_PAIRS, NoLog},
    redo::{self, Redo, ReplayError, TableRead},
};
use proptest::prelude::*;

/// A log in memory (LSNs from 1); refuses while `full`.
#[derive(Default)]
struct MemLog {
    records: Vec<Vec<u8>>,
    full: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Full;

impl Log for MemLog {
    type Error = Full;
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, Full> {
        if self.full {
            return Err(Full);
        }
        self.records.push(parts.concat());
        Ok(self.records.len() as u64)
    }
}

type Map = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// The tables below, as a map (`None`: a tombstone).
struct Tables<'a>(&'a Map);

impl TableRead for Tables<'_> {
    type Error = ();
    fn get(&mut self, key: &[u8]) -> Result<TableState<'_>, ()> {
        Ok(state(self.0, key))
    }
}

fn state<'a>(tables: &'a Map, key: &[u8]) -> TableState<'a> {
    match tables.get(key) {
        Some(Some(v)) => TableState::plain(v),
        Some(None) => TableState::Deleted,
        None => TableState::Absent,
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum R {
    Ok,
    Int(i64),
    Oom,
    Full,
    Read(usize),
}

fn exec_known<L: Log<Error: Into<R>>>(
    mem: &mut Memtables,
    log: Option<&mut L>,
    op: Op,
    args: Args<'_>,
    known: &dyn Known,
) -> R {
    match exec::execute(mem, log, op, args, known, 0, &mut Vec::new()) {
        Exec::Read(i) => R::Read(i),
        Exec::Done(Outcome::Ok) => R::Ok,
        Exec::Done(Outcome::Int(n)) => R::Int(n),
        Exec::Done(Outcome::Err(Error::Kv(KvError::Oom))) => R::Oom,
        Exec::Done(Outcome::Err(Error::Log(e))) => e.into(),
        _ => panic!("{op:?}: another outcome"),
    }
}

impl From<Full> for R {
    fn from(_: Full) -> R {
        R::Full
    }
}

impl From<std::convert::Infallible> for R {
    fn from(i: std::convert::Infallible) -> R {
        match i {}
    }
}

/// Runs `op` over `pairs`, reading `tables` for every key it asks for.
fn run(mem: &mut Memtables, log: Option<&mut MemLog>, op: Op, pairs: &[(&[u8], &[u8])], tables: &Map) -> R {
    let list: Vec<(u64, &[u8], &[u8])> = pairs.iter().map(|&(k, v)| (h(k), k, v)).collect();
    let keys: Vec<(u64, &[u8])> = pairs.iter().map(|&(k, _)| (h(k), k)).collect();
    let args = if op == Op::NoneExist { Args::Keys(&keys) } else { Args::Pairs(&list) };
    let mut known: Vec<Option<TableState<'_>>> = vec![None; pairs.len()];
    let mut log = log;
    loop {
        let r = match log.as_deref_mut() {
            Some(l) => exec_known(mem, Some(l), op, args, &known),
            None => exec_known::<NoLog>(mem, None, op, args, &known),
        };
        let R::Read(i) = r else { return r };
        assert!(known[i].is_none(), "{op:?} asked for key {i} twice");
        known[i] = Some(state(tables, pairs[i].0));
    }
}

fn set(mem: &mut Memtables, log: &mut MemLog, key: &[u8], value: &[u8]) {
    assert_eq!(run(mem, Some(log), Op::MSet, &[(key, value)], &Map::new()), R::Ok);
}

fn one(mem: &mut Memtables, log: &mut MemLog, op: Op, key: &[u8], value: &[u8], known: &dyn Known) {
    let args = Args::Key { hash: h(key), key, value, n: 0, expiry: 0 };
    assert!(matches!(exec::execute(mem, Some(log), op, args, known, 0, &mut Vec::new()), Exec::Done(_)), "{op:?}");
}

/// The active store's entries (`None`: a tombstone).
fn active(mem: &Memtables) -> Map {
    mem.active().iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| v.as_slice().to_vec()))).collect()
}

fn cost(key: &[u8], value: &[u8]) -> usize {
    entry_cost(key.len(), Value::footprint_of(value.len()))
}

#[test]
fn op_codes_and_kinds() {
    for op in [Op::MSet, Op::MSetNx, Op::NoneExist, Op::GetMany, Op::Expire] {
        assert_eq!(Op::from_code(op.code()), Some(op));
        assert!(!op.has_value());
        assert_eq!(op.writes(), !matches!(op, Op::NoneExist | Op::GetMany));
    }
    assert_eq!(Op::from_code(Op::Expire.code() + 1), None);
}

/// One record per MSET with the pairs as given, the last value of a key named twice (new or not), and the charge
/// exact; for few pairs and for many (each side of `FEW_PAIRS`).
#[test]
fn mset_sets_every_pair_with_one_record() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    let none = Map::new();
    set(&mut mem, &mut log, b"old", b"before");
    let pairs: [(&[u8], &[u8]); 5] = [(b"new", b"1"), (b"old", b"a"), (b"new", b"22"), (b"", b""), (b"old", b"bb")];
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &pairs, &none), R::Ok);
    let want: [(&[u8], &[u8]); 3] = [(b"", b""), (b"new", b"22"), (b"old", b"bb")];
    assert_eq!(active(&mem), want.iter().map(|(k, v)| (k.to_vec(), Some(v.to_vec()))).collect());
    assert_eq!(mem.active().used(), mem.active().charged());
    assert_eq!(log.records.len(), 2);
    let Ok(Redo::SetMany(got)) = redo::decode(&log.records[1]) else { panic!("{:?}", log.records[1]) };
    assert_eq!(got.collect::<Vec<_>>(), pairs);
    let bytes: usize = pairs.iter().map(|(k, v)| redo::PAIR_OVERHEAD + k.len() + v.len()).sum();
    assert_eq!(log.records[1].len(), 1 + bytes);
    assert_eq!(mem.active().lsn_range(), Some((1, 2)));
    for n in [1, FEW_PAIRS - 1, FEW_PAIRS, FEW_PAIRS + 1, if cfg!(miri) { 20 } else { 511 }] {
        let mut mem = Memtables::new(1 << 30);
        let mut log = MemLog::default();
        let kv: Vec<(Vec<u8>, Vec<u8>)> =
            (0..n).map(|i| (format!("key{i}").into_bytes(), vec![i as u8; i % 40])).collect();
        let pairs: Vec<(&[u8], &[u8])> = kv.iter().map(|(k, v)| (&k[..], &v[..])).collect();
        assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &pairs, &none), R::Ok);
        assert_eq!(active(&mem), kv.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect(), "{n} pairs");
        assert_eq!((mem.active().used(), log.records.len()), (mem.active().charged(), 1), "{n} pairs");
        let mut back = Memtables::new(1 << 30);
        back.replay(1, &log.records[0], h, &mut NoTables).unwrap();
        assert_eq!(active(&back), active(&mem), "{n} pairs");
    }
}

/// Refused by the cap or the log: nothing changed and nothing logged. The cap judges the end state: replaced values
/// are credited and a repeated key counts once, so an overwrite on a full store is no false OOM.
#[test]
fn a_refused_mset_changes_nothing_and_the_cap_judges_the_end_state() {
    let none = Map::new();
    let (small, big) = ([1u8; 10], [2u8; 200]);
    // Room for a and b, one of them big.
    let cap = cost(b"a", &big) + cost(b"b", &small);
    let mut mem = Memtables::new(cap);
    let mut log = MemLog::default();
    let start: [(&[u8], &[u8]); 2] = [(b"a", &big), (b"b", &small)];
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &start, &none), R::Ok);
    assert_eq!(mem.active().used(), cap);
    let before = active(&mem);
    for (what, pairs) in [
        ("a new key", vec![(&b"c"[..], &b"x"[..])]),
        ("a new key after a fitting one", vec![(b"a", &small), (b"c", &big)]),
        ("growth", vec![(b"b", &big), (b"a", &big)]),
        ("the last value of a repeated key", vec![(b"b", &small), (b"b", &big)]),
    ] {
        for log in [Some(&mut log), None] {
            assert_eq!(run(&mut mem, log, Op::MSet, &pairs, &none), R::Oom, "{what}");
        }
        assert_eq!((active(&mem), log.records.len(), mem.active().used()), (before.clone(), 1, cap), "{what}");
    }
    log.full = true;
    let swap: [(&[u8], &[u8]); 2] = [(b"b", &big), (b"a", &small)];
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &swap, &none), R::Full);
    assert_eq!((active(&mem), mem.active().lsn_range()), (before, Some((1, 1))));
    log.full = false;
    // The same end size, though the first pair alone would not fit; and a key repeated with a big value first.
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &swap, &none), R::Ok);
    let back: [(&[u8], &[u8]); 4] = [(b"a", &big), (b"b", &big), (b"a", &big), (b"b", &small)];
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &back, &none), R::Ok);
    assert_eq!((mem.active().used(), mem.active().charged()), (cap, cap));
    // Replay judges the end state too: the same cap takes the same records.
    let mut again = Memtables::new(cap);
    for (i, r) in log.records.iter().enumerate() {
        again.replay(i as u64 + 1, r, h, &mut NoTables).unwrap();
    }
    assert_eq!((active(&again), again.active().cap()), (active(&mem), cap));
    let mut tight = Memtables::new(cap - 1);
    assert_eq!(tight.replay(1, &log.records[0], h, &mut NoTables), Err(ReplayError::Kv(KvError::Oom)));
    assert_eq!(tight.active().cap(), cap - 1);
}

/// MSETNX and its check over a key in the active store, frozen, in the tables, deleted in each: they ask for the
/// tables only when no memtable shows an existing key, and set nothing unless no key exists. Plain MSET never asks.
#[test]
fn msetnx_sees_keys_everywhere() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    let mut tables = Map::new();
    tables.insert(b"table".to_vec(), Some(b"t".to_vec()));
    tables.insert(b"table-gone".to_vec(), None);
    tables.insert(b"shadowed".to_vec(), Some(b"t".to_vec()));
    mem.set_tables(true);
    set(&mut mem, &mut log, b"frozen", b"f");
    one(&mut mem, &mut log, Op::Del, b"shadowed", b"", &TableState::plain(b"t"));
    mem.freeze().unwrap();
    set(&mut mem, &mut log, b"active", b"a");
    one(&mut mem, &mut log, Op::Del, b"frozen-gone", b"", &TableState::plain(b"t"));
    let (before, logged) = (active(&mem), log.records.len());
    let absent: [&[u8]; 4] = [b"none", b"table-gone", b"shadowed", b"frozen-gone"];
    for exists in [&b"active"[..], b"frozen", b"table"] {
        for at in 0..=absent.len() {
            let mut keys = absent.to_vec();
            keys.insert(at, exists);
            let pairs: Vec<(&[u8], &[u8])> = keys.iter().map(|k| (*k, &b"new"[..])).collect();
            for op in [Op::NoneExist, Op::MSetNx] {
                assert_eq!(run(&mut mem, Some(&mut log), op, &pairs, &tables), R::Int(0), "{op:?} {exists:?} at {at}");
            }
            // A key found in memory answers without a read.
            let list: Vec<(u64, &[u8], &[u8])> = pairs.iter().map(|&(k, v)| (h(k), k, v)).collect();
            let r = exec_known(&mut mem, Some(&mut log), Op::MSetNx, Args::Pairs(&list), &NoTables);
            assert_eq!(matches!(r, R::Read(_)), exists == b"table", "{exists:?} at {at}: {r:?}");
        }
    }
    assert_eq!((active(&mem), log.records.len()), (before, logged), "a refused MSETNX changed something");
    let pairs: Vec<(&[u8], &[u8])> =
        absent.iter().map(|k| (*k, &b"new"[..])).chain([(absent[0], &b"last"[..])]).collect();
    assert_eq!(run(&mut mem, Some(&mut log), Op::NoneExist, &pairs, &tables), R::Int(1));
    assert_eq!(log.records.len(), logged, "the check wrote");
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSetNx, &pairs, &tables), R::Int(1));
    assert_eq!(log.records.len(), logged + 1);
    assert_eq!(active(&mem)[&b"none"[..]], Some(b"last".to_vec()));
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSetNx, &pairs, &tables), R::Int(0));
    // Blind.
    let list: Vec<(u64, &[u8], &[u8])> = vec![(h(b"table"), b"table", b"v")];
    assert_eq!(exec_known(&mut mem, Some(&mut log), Op::MSet, Args::Pairs(&list), &NoTables), R::Ok);
    assert_eq!(mem.active().used(), mem.active().charged());
}

/// A `SetMany` followed by an APPEND to one of its keys and a DEL of another, with older copies of both in the
/// tables: replay ends with the same store.
#[test]
fn set_many_then_append_and_del_replay_over_tables() {
    let mut tables = Map::new();
    tables.insert(b"a".to_vec(), Some(b"table-a".to_vec()));
    tables.insert(b"b".to_vec(), Some(b"table-b".to_vec()));
    tables.insert(b"c".to_vec(), Some(b"table-c".to_vec()));
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let mut log = MemLog::default();
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &[(b"a", b"1"), (b"b", b"2")], &tables), R::Ok);
    one(&mut mem, &mut log, Op::Append, b"a", b"+", &NoTables);
    one(&mut mem, &mut log, Op::Append, b"c", b"+", &state(&tables, b"c"));
    one(&mut mem, &mut log, Op::Del, b"b", b"", &NoTables);
    let mut back = Memtables::new(1 << 30);
    back.set_tables(true);
    for (i, r) in log.records.iter().enumerate() {
        back.replay(i as u64 + 1, r, h, &mut Tables(&tables)).unwrap();
    }
    assert_eq!(active(&back), active(&mem));
    let want: [(&[u8], Option<&[u8]>); 3] = [(b"a", Some(b"1+")), (b"b", None), (b"c", Some(b"table-c+"))];
    assert_eq!(active(&back), want.iter().map(|(k, v)| (k.to_vec(), v.map(<[u8]>::to_vec))).collect());
}

/// A crash that leaves only some sectors of the log batch holding a `SetMany` record: recovery replays the record whole
/// or not at all, never a prefix of its pairs (which would decode: `decode_agrees_with_a_reference` in `redo.rs`),
/// and keeps the one before it.
#[test]
#[cfg_attr(miri, ignore)]
fn a_torn_set_many_record_is_dropped_whole() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    let first: [(&[u8], &[u8]); 2] = [(b"a", b"before"), (b"b", b"before")];
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &first, &Map::new()), R::Ok);
    let before = active(&mem);
    // Over two sectors of 4 KiB: every pair ends at another place in them.
    let kv: Vec<(Vec<u8>, Vec<u8>)> = (0..60u8).map(|i| (vec![b'a' + i; 3], vec![i; 170])).collect();
    let pairs: Vec<(&[u8], &[u8])> = kv.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    assert_eq!(run(&mut mem, Some(&mut log), Op::MSet, &pairs, &Map::new()), R::Ok);
    let whole = active(&mem);
    let cfg = common::config();
    let mut sectors = 0;
    let (mut dropped, mut kept) = (0, 0);
    let mut mask = 0u32;
    while mask == 0 || mask < 1 << sectors {
        let mut lsm = common::Lsm::new();
        lsm.wal.append(&log.records[0]).unwrap();
        lsm.commit_log();
        lsm.wal.append(&log.records[1]).unwrap();
        let sealed = lsm.wal.seal().unwrap().unwrap();
        sectors = sealed.sectors;
        let (_, buf) = lsm.wal.in_flight().unwrap();
        let per = u64::from(wal::superblock::WAL_SECTOR) / common::BLOCK as u64;
        for r in sealed.runs() {
            for s in (0..r.sectors).filter(|s| mask & 1 << (r.first + s) != 0) {
                let at = (r.first + s) as usize * 4096;
                lsm.disk.write(cfg.layout.wal.start + (r.slot + u64::from(s)) * per, &buf[at..at + 4096]);
            }
        }
        let rec = lsm::recover(cfg, common::WAL_BATCH, &mut lsm.disk).expect("recover");
        let mut back = Memtables::new(1 << 30);
        let mut bytes = Vec::new();
        lsm::replay(&rec, &mut lsm.disk, |resolver, r| {
            bytes.resize(r.len(), 0);
            r.copy_to(&mut bytes);
            back.replay(r.lsn(), &bytes, h, resolver).map_err(|e| match e {
                ReplayError::Tables(e) => e,
                other => panic!("replay: {other:?}"),
            })
        })
        .expect("replay");
        let all = mask == (1 << sectors) - 1;
        assert_eq!(active(&back), *if all { &whole } else { &before }, "sectors {mask:#b} of {sectors} written");
        kept += u32::from(all);
        dropped += u32::from(!all);
        mask += 1;
    }
    assert!(sectors >= 3 && kept == 1 && dropped == (1 << sectors) - 1, "{sectors} sectors");
}

#[derive(Clone, Debug)]
enum Step {
    Many(Op, Vec<(u8, usize)>),
    Set(u8, usize),
    Append(u8, usize),
    Del(u8),
    /// The active store goes to the tables.
    Flush,
    LogFull(bool),
}

fn key(k: u8) -> Vec<u8> {
    vec![b'a' + k; 1 + usize::from(k) * 3]
}

fn value(step: usize, len: usize) -> Vec<u8> {
    vec![step as u8; len]
}

fn step() -> impl Strategy<Value = Step> {
    let pairs = |max: usize| proptest::collection::vec((0u8..10, 0usize..60), 1..max);
    prop_oneof![
        3 => pairs(14).prop_map(|p| Step::Many(Op::MSet, p)),
        2 => pairs(4).prop_map(|p| Step::Many(Op::MSetNx, p)),
        1 => pairs(4).prop_map(|p| Step::Many(Op::NoneExist, p)),
        1 => (0u8..10, 0usize..60).prop_map(|(k, n)| Step::Set(k, n)),
        2 => (0u8..10, 0usize..20).prop_map(|(k, n)| Step::Append(k, n)),
        3 => (0u8..10).prop_map(Step::Del),
        1 => Just(Step::Flush),
        1 => any::<bool>().prop_map(Step::LogFull),
    ]
}

/// Runs `steps`: every outcome and the whole keyspace equal the model's after each, a refused command changes
/// nothing, and the log replayed over the tables gives the same active store.
fn check(steps: &[Step], cap: usize) {
    let mut mem = Memtables::new(cap);
    let mut log = MemLog::default();
    let mut tables = Map::new();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (i, s) in steps.iter().enumerate() {
        let (before, logged) = (active(&mem), log.records.len());
        let mut refused = false;
        match s {
            Step::Many(op, ps) => {
                let kv: Vec<(Vec<u8>, Vec<u8>)> =
                    ps.iter().enumerate().map(|(j, &(k, n))| (key(k), value(i * 16 + j, n))).collect();
                let pairs: Vec<(&[u8], &[u8])> = kv.iter().map(|(k, v)| (&k[..], &v[..])).collect();
                let none = kv.iter().all(|(k, _)| !model.contains_key(k));
                // The end state over the cap: the only reason for an OOM. An entry is charged its real footprint (an
                // APPEND leaves slack in a value).
                let mut end: BTreeMap<Vec<u8>, usize> = mem
                    .active()
                    .iter_all()
                    .map(|(k, v)| (k.to_vec(), entry_cost(k.len(), v.map_or(0, Value::footprint))))
                    .collect();
                assert_eq!(end.values().sum::<usize>(), mem.active().used());
                end.extend(kv.iter().map(|(k, v)| (k.clone(), cost(k, v))));
                let end: usize = end.values().sum();
                let fits = end <= cap || end <= mem.active().used();
                let r = run(&mut mem, Some(&mut log), *op, &pairs, &tables);
                let want = match op {
                    Op::NoneExist => R::Int(i64::from(none)),
                    Op::MSetNx if !none => R::Int(0),
                    _ if !fits => R::Oom,
                    _ if log.full => R::Full,
                    Op::MSetNx => R::Int(1),
                    _ => R::Ok,
                };
                assert_eq!(r, want, "step {i} {s:?}");
                if r == R::Ok || (*op == Op::MSetNx && r == R::Int(1)) {
                    model.extend(kv);
                    assert_eq!(log.records.len(), logged + 1);
                } else {
                    refused = true;
                }
            }
            Step::Set(k, n) | Step::Append(k, n) => {
                let (k, v) = (key(*k), value(i * 16, *n));
                let op = if matches!(s, Step::Set(..)) { Op::Set } else { Op::Append };
                let args = Args::Key { hash: h(&k), key: &k, value: &v, n: 0, expiry: 0 };
                match exec::execute(&mut mem, Some(&mut log), op, args, &state(&tables, &k), 0, &mut Vec::new()) {
                    Exec::Done(Outcome::Err(_)) => refused = true,
                    Exec::Done(_) if op == Op::Set => {
                        model.insert(k, v);
                    }
                    Exec::Done(_) => model.entry(k).or_default().extend(v),
                    e => panic!("{e:?}"),
                }
            }
            Step::Del(k) => {
                let k = key(*k);
                let args = Args::Key { hash: h(&k), key: &k, value: b"", n: 0, expiry: 0 };
                match exec::execute(&mut mem, Some(&mut log), Op::Del, args, &state(&tables, &k), 0, &mut Vec::new()) {
                    Exec::Done(Outcome::Err(_)) => refused = true,
                    Exec::Done(Outcome::Int(n)) => assert_eq!(n, i64::from(model.remove(&k).is_some())),
                    e => panic!("{e:?}"),
                }
            }
            Step::Flush => {
                tables.extend(active(&mem));
                mem = Memtables::new(cap);
                mem.set_tables(true);
                log.records.clear();
            }
            Step::LogFull(full) => log.full = *full,
        }
        if refused {
            assert_eq!((active(&mem), log.records.len()), (before, logged), "step {i} {s:?} changed something");
        }
        let mut all = tables.clone();
        all.extend(active(&mem));
        let all: BTreeMap<_, _> = all.into_iter().filter_map(|(k, v)| Some((k, v?))).collect();
        assert_eq!(all, model, "step {i} {s:?}");
        assert_eq!(mem.active().used(), mem.active().charged());
        let mut back = Memtables::new(1 << 30);
        back.set_tables(mem.has_older());
        for (l, r) in log.records.iter().enumerate() {
            back.replay(l as u64 + 1, r, h, &mut Tables(&tables)).unwrap();
        }
        assert_eq!(active(&back), active(&mem), "replay after step {i} {s:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: if cfg!(miri) { 4 } else { 512 },
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn commands_match_the_model_and_replay(
        steps in proptest::collection::vec(step(), 0..if cfg!(miri) { 8 } else { 40 }),
        cap in prop_oneof![Just(1usize << 30), 200usize..2500],
    ) {
        check(&steps, cap);
    }
}
