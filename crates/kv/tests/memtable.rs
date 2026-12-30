//! The store as a memtable (roadmap 7.3b-i): command execution with older data below (tombstones, reads asked for
//! and nothing changed until they are answered), freeze (the frozen store answers reads, its values stay lendable after
//! it is dropped), the sorted flush order and plan, LSN ranges, and recovery's replay of a relative APPEND whose base
//! lives only in a table (through `lsm::recover` and `lsm::replay`'s resolver).
//!
//! Under miri (`cargo xtask ci`) only the tests without tables run (the engine's table I/O is slow interpreted).

mod common;

use std::collections::BTreeMap;
use std::convert::Infallible;

use common::*;
use kv::{
    KvError, Log, Memtables, Value, entry_cost,
    exec::{self, Args, Exec, Known, NoTables, Op, Outcome, TableState},
    logged::NoLog,
    mem::{FreezeError, MAX_FROZEN},
};

/// A log in memory: LSNs from 1.
#[derive(Default)]
struct MemLog(Vec<Vec<u8>>);

impl Log for MemLog {
    type Error = Infallible;
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, Infallible> {
        self.0.push(parts.concat());
        Ok(self.0.len() as u64)
    }
}

/// A command's reply, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
enum R {
    Ok,
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    Err(KvError),
}

fn owned<E: std::fmt::Debug>(o: Outcome<'_, E>) -> R {
    match o {
        Outcome::Ok => R::Ok,
        Outcome::Nil => R::Nil,
        Outcome::Int(v) => R::Int(v),
        Outcome::Value(v) => R::Bytes(v.as_slice().to_vec()),
        Outcome::Old(v) => R::Bytes(v.as_slice().to_vec()),
        Outcome::Bytes(b) => R::Bytes(b.to_vec()),
        Outcome::Err(exec::Error::Kv(e)) => R::Err(e),
        Outcome::Err(exec::Error::Log(e)) => panic!("log error {e:?}"),
    }
}

/// One-key args.
fn key_args<'a>(key: &'a [u8], value: &'a [u8], n: i64) -> Args<'a> {
    Args::Key { hash: h(key), key, value, n, expiry: 0 }
}

/// Runs `op` once with `known`; `Err(i)` if it asks for key `i`.
fn once(mem: &mut Memtables, log: Option<&mut MemLog>, op: Op, args: Args<'_>, known: &dyn Known) -> Result<R, usize> {
    let mut scratch = Vec::new();
    match exec::execute(mem, log, op, args, known, 0, &mut scratch) {
        Exec::Done(o) => Ok(owned(o)),
        Exec::Read(i) => Err(i),
        Exec::Scan | Exec::Gather => panic!("a scan"),
    }
}

/// Runs `op`, answering every read from `lsm`'s tables; the reads it asked for.
fn run(mem: &mut Memtables, log: &mut MemLog, op: Op, args: Args<'_>, lsm: &Lsm, keys: &[&[u8]]) -> (R, Vec<usize>) {
    let mut states: Vec<Option<Owned>> = vec![None; keys.len().max(1)];
    let mut reads = Vec::new();
    loop {
        let borrowed: Vec<Option<TableState<'_>>> = states.iter().map(|s| s.as_ref().map(Owned::state)).collect();
        match once(mem, Some(log), op, args, &borrowed) {
            Ok(r) => return (r, reads),
            Err(i) => {
                assert!(states[i].is_none(), "key {i} asked for twice");
                reads.push(i);
                let key = if keys.is_empty() { panic!("no key list") } else { keys[i] };
                states[i] = Some(lsm.get(key));
            }
        }
    }
}

/// With nothing below, the store is the plain hash store: every command answers at once, deletes leave no tombstone.
#[test]
fn without_older_data_everything_answers_at_once() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    let mut go =
        |mem: &mut Memtables, op, k: &[u8], v: &[u8], n| once(mem, Some(&mut log), op, key_args(k, v, n), &NoTables);
    assert_eq!(go(&mut mem, Op::Get, b"a", b"", 0), Ok(R::Nil));
    assert_eq!(go(&mut mem, Op::Set, b"a", b"1", 0), Ok(R::Ok));
    assert_eq!(go(&mut mem, Op::IncrBy, b"a", b"", 4), Ok(R::Int(5)));
    assert_eq!(go(&mut mem, Op::Append, b"a", b"x", 0), Ok(R::Int(2)));
    assert_eq!(go(&mut mem, Op::GetSet, b"a", b"y", 0), Ok(R::Bytes(b"5x".to_vec())));
    assert_eq!(go(&mut mem, Op::SetNx, b"a", b"z", 0), Ok(R::Nil));
    assert_eq!(go(&mut mem, Op::SetXx, b"b", b"z", 0), Ok(R::Nil));
    assert_eq!(go(&mut mem, Op::Strlen, b"a", b"", 0), Ok(R::Int(1)));
    assert_eq!(go(&mut mem, Op::Exists, b"a", b"", 0), Ok(R::Int(1)));
    assert_eq!(go(&mut mem, Op::Del, b"a", b"", 0), Ok(R::Int(1)));
    assert_eq!(go(&mut mem, Op::Del, b"a", b"", 0), Ok(R::Int(0)));
    assert_eq!(mem.active().entries(), 0, "no tombstone without older data");
    assert_eq!(once(&mut mem, None::<&mut MemLog>, Op::DbSize, Args::None, &NoTables), Ok(R::Int(0)));
    let keys: Vec<(u64, &[u8])> = vec![(h(b"p"), b"p"), (h(b"q"), b"q")];
    let mut scratch = Vec::new();
    exec::execute::<NoLog>(&mut mem, None, Op::Set, key_args(b"p", b"1", 0), &NoTables, 0, &mut scratch);
    let r = exec::execute::<NoLog>(&mut mem, None, Op::DelMany, Args::Keys(&keys), &NoTables, 0, &mut scratch);
    assert!(matches!(r, Exec::Done(Outcome::Int(1))));
    assert_eq!(mem.active().used(), mem.active().charged());
}

/// Every command that needs a key's old value asks for a read when the key is in no memtable, and changes nothing
/// (store, charge, log) until it gets it; then it answers from the table's state. Plain SET never asks.
#[test]
#[cfg_attr(miri, ignore)]
fn misses_ask_for_a_read_and_change_nothing_until_answered() {
    let mut lsm = Lsm::new();
    let mut base = BTreeMap::new();
    base.insert(b"num".to_vec(), Some(b"41".to_vec()));
    base.insert(b"str".to_vec(), Some(b"abc".to_vec()));
    base.insert(b"gone".to_vec(), None);
    lsm.flush_map(&base);
    // (op, key, value, n, the reply)
    type Case<'a> = (Op, &'a [u8], &'a [u8], i64, R);
    let cases: Vec<Case> = vec![
        (Op::Get, b"str", b"", 0, R::Bytes(b"abc".to_vec())),
        (Op::Get, b"gone", b"", 0, R::Nil),
        (Op::Get, b"none", b"", 0, R::Nil),
        (Op::Exists, b"str", b"", 0, R::Int(1)),
        (Op::Exists, b"gone", b"", 0, R::Int(0)),
        (Op::Strlen, b"str", b"", 0, R::Int(3)),
        (Op::Strlen, b"none", b"", 0, R::Int(0)),
        (Op::GetSet, b"str", b"new", 0, R::Bytes(b"abc".to_vec())),
        (Op::GetSet, b"gone", b"new", 0, R::Nil),
        (Op::Del, b"str", b"", 0, R::Int(1)),
        (Op::Del, b"gone", b"", 0, R::Int(0)),
        (Op::Del, b"none", b"", 0, R::Int(0)),
        (Op::IncrBy, b"num", b"", 1, R::Int(42)),
        (Op::IncrBy, b"gone", b"", 5, R::Int(5)),
        (Op::IncrBy, b"str", b"", 1, R::Err(KvError::NotInteger)),
        (Op::Append, b"str", b"de", 0, R::Int(5)),
        (Op::Append, b"none", b"de", 0, R::Int(2)),
        (Op::SetNx, b"str", b"v", 0, R::Nil),
        (Op::SetNx, b"gone", b"v", 0, R::Ok),
        (Op::SetXx, b"str", b"v", 0, R::Ok),
        (Op::SetXx, b"none", b"v", 0, R::Nil),
    ];
    for (op, key, value, n, want) in cases {
        let mut mem = Memtables::new(1 << 30);
        mem.set_tables(true);
        let mut log = MemLog::default();
        let before = (mem.active().entries(), mem.active().used());
        assert_eq!(once(&mut mem, Some(&mut log), op, key_args(key, value, n), &NoTables), Err(0), "{op:?} {key:?}");
        assert_eq!((mem.active().entries(), mem.active().used()), before, "{op:?}: a read was asked, yet it changed");
        assert!(log.0.is_empty(), "{op:?}: logged before its read");
        let (got, reads) = run(&mut mem, &mut log, op, key_args(key, value, n), &lsm, &[key]);
        assert_eq!((got, reads), (want, vec![0]), "{op:?} {key:?}");
        assert_eq!(mem.active().used(), mem.active().charged());
        // Once in the memtable (a value or a tombstone), the key needs no read.
        if mem.active().entries() > 0 {
            assert!(once(&mut mem, Some(&mut log), Op::Get, key_args(key, b"", 0), &NoTables).is_ok(), "{op:?}");
        }
    }
    // Plain SET is blind.
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    assert_eq!(once(&mut mem, None, Op::Set, key_args(b"str", b"v", 0), &NoTables), Ok(R::Ok));
}

/// A multi-key DEL or EXISTS asks for each unknown key (once, however often named) before it applies anything; DEL
/// counts repeats once and
/// leaves a tombstone for a key that existed only in a table; DBSIZE asks for a scan.
#[test]
#[cfg_attr(miri, ignore)]
fn multi_key_commands_ask_per_key_and_apply_at_once() {
    let mut lsm = Lsm::new();
    let mut base = BTreeMap::new();
    base.insert(b"a".to_vec(), Some(b"1".to_vec()));
    base.insert(b"b".to_vec(), None);
    base.insert(b"c".to_vec(), Some(b"3".to_vec()));
    lsm.flush_map(&base);
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let mut log = MemLog::default();
    once(&mut mem, Some(&mut log), Op::Set, key_args(b"m", b"mem", 0), &NoTables).unwrap();
    let names: [&[u8]; 6] = [b"a", b"b", b"c", b"d", b"m", b"a"];
    let keys: Vec<(u64, &[u8])> = names.iter().map(|k| (h(k), *k)).collect();
    let (r, reads) = run(&mut mem, &mut log, Op::ExistsMany, Args::Keys(&keys), &lsm, &names);
    assert_eq!(r, R::Int(4), "a twice, c, m");
    assert_eq!(reads, vec![0, 1, 2, 3], "the second a is not read again");
    let entries = mem.active().entries();
    let (r, reads) = run(&mut mem, &mut log, Op::DelMany, Args::Keys(&keys), &lsm, &names);
    assert_eq!(r, R::Int(3), "a (once), c, m");
    assert_eq!(reads, vec![0, 1, 2, 3], "the second a is not read again");
    assert_eq!(mem.active().entries(), entries + 2, "tombstones for a and c");
    assert_eq!(mem.active().tombstones(), 3);
    assert_eq!(mem.active().used(), mem.active().charged());
    assert_eq!(log.0.len(), 2, "one SET, one DEL record");
    let rec = kv::redo::decode(&log.0[1]).unwrap();
    let kv::redo::Redo::Del(dk) = rec else { panic!("{rec:?}") };
    assert_eq!(dk.collect::<Vec<_>>(), vec![&b"a"[..], b"c", b"m", b"a"]);
    let mut scratch = Vec::new();
    assert!(matches!(
        exec::execute::<NoLog>(&mut mem, None, Op::DbSize, Args::None, &NoTables, 0, &mut scratch),
        Exec::Scan
    ));
    // KEYS is always a scan (the caller lists memory alone when nothing is older), writes nothing, and has its code.
    let before = (mem.active().entries(), log.0.len());
    assert!(matches!(
        exec::execute(&mut mem, Some(&mut log), Op::Keys, key_args(b"*", b"", 0), &NoTables, 0, &mut scratch),
        Exec::Scan
    ));
    assert_eq!((mem.active().entries(), log.0.len()), before);
    assert!(!Op::Keys.writes());
    assert_eq!(Op::from_code(Op::Keys.code()), Some(Op::Keys));
}

/// With older data, a delete of a key in memory leaves a tombstone, charged as an entry with an empty value; the
/// tombstone answers without a read, and a later write replaces it.
#[test]
fn tombstones_are_charged_and_shadow_older_data() {
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    once(&mut mem, None, Op::Set, key_args(b"key", b"value", 0), &NoTables).unwrap();
    assert_eq!(once(&mut mem, None, Op::Del, key_args(b"key", b"", 0), &NoTables), Ok(R::Int(1)));
    assert_eq!((mem.active().entries(), mem.active().len(), mem.active().tombstones()), (1, 0, 1));
    assert_eq!(mem.active().used(), entry_cost(3, 0));
    for (op, want) in [(Op::Get, R::Nil), (Op::Exists, R::Int(0)), (Op::Del, R::Int(0)), (Op::IncrBy, R::Int(1))] {
        assert_eq!(once(&mut mem, None, op, key_args(b"key", b"", 1), &NoTables), Ok(want), "{op:?}");
    }
    assert_eq!(mem.active().tombstones(), 0, "INCR replaced the tombstone");
    once(&mut mem, None, Op::Del, key_args(b"key", b"", 0), &NoTables).unwrap();
    assert_eq!(once(&mut mem, None, Op::Append, key_args(b"key", b"ab", 0), &NoTables), Ok(R::Int(2)));
    once(&mut mem, None, Op::Del, key_args(b"key", b"", 0), &NoTables).unwrap();
    assert_eq!(once(&mut mem, None, Op::GetSet, key_args(b"key", b"g", 0), &NoTables), Ok(R::Nil));
    once(&mut mem, None, Op::Del, key_args(b"key", b"", 0), &NoTables).unwrap();
    assert_eq!(once(&mut mem, None, Op::SetXx, key_args(b"key", b"x", 0), &NoTables), Ok(R::Nil));
    assert_eq!(once(&mut mem, None, Op::SetNx, key_args(b"key", b"n", 0), &NoTables), Ok(R::Ok));
    assert_eq!(mem.active().used(), mem.active().charged());
    // A tombstone over the cap is refused like any growth (DEL of a key only older data has).
    let mut tight = Memtables::new(0);
    tight.set_tables(true);
    let known = TableState::plain(b"old");
    assert_eq!(once(&mut tight, None, Op::Del, key_args(b"k", b"", 0), &known), Ok(R::Err(KvError::Oom)));
    assert_eq!(tight.active().entries(), 0);
}

/// The frozen store answers reads (its values lent directly) while the new active store takes the writes; a loan
/// of a frozen value outlives the frozen store.
#[test]
fn a_frozen_store_answers_reads_and_its_loans_outlive_it() {
    let mut mem = Memtables::new(1 << 30);
    let big = vec![7u8; 100];
    once(&mut mem, None, Op::Set, key_args(b"big", &big, 0), &NoTables).unwrap();
    once(&mut mem, None, Op::Set, key_args(b"n", b"1", 0), &NoTables).unwrap();
    let frozen = mem.freeze().unwrap();
    assert!(mem.has_older() && mem.active().keeps_tombstones() && mem.active().is_empty());
    let loan = {
        let mut scratch = Vec::new();
        let r = exec::execute::<NoLog>(&mut mem, None, Op::Get, key_args(b"big", b"", 0), &NoTables, 0, &mut scratch);
        let Exec::Done(Outcome::Value(v)) = r else { panic!("{r:?}") };
        assert!(std::ptr::eq(v, frozen.get(h(b"big"), b"big").unwrap()), "lent from the frozen store");
        v.lend()
    };
    // Writes go to the active store; reads of other keys still see the frozen one.
    assert_eq!(once(&mut mem, None, Op::IncrBy, key_args(b"n", b"", 1), &NoTables), Ok(R::Int(2)));
    assert_eq!(frozen.get(h(b"n"), b"n").unwrap().as_slice(), b"1", "the frozen store is unchanged");
    assert_eq!(once(&mut mem, None, Op::Del, key_args(b"big", b"", 0), &NoTables), Ok(R::Int(1)));
    assert_eq!(
        once(&mut mem, None, Op::Get, key_args(b"big", b"", 0), &NoTables),
        Ok(R::Nil),
        "the tombstone shadows it"
    );
    assert_eq!(once(&mut mem, None, Op::Append, key_args(b"absent", b"x", 0), &NoTables), Err(0), "below: the tables");
    drop(frozen);
    mem.flushed();
    assert!(mem.frozen().is_empty());
    assert_eq!(loan.as_slice(), &big[..], "the loan outlived the frozen store");
    let raw = loan.into_raw();
    // SAFETY: from `into_raw` just above, used once, on this (the owner) thread.
    unsafe { kv::Loan::from_raw(raw) }.release();
}

/// Logged writes record their LSNs in the store's range; a freeze starts a new range.
#[test]
fn lsn_ranges_follow_the_log() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    assert_eq!(mem.active().lsn_range(), None);
    for (i, op) in [Op::Set, Op::Append, Op::IncrBy, Op::GetSet].into_iter().enumerate() {
        let v = if op == Op::IncrBy { &b""[..] } else { b"7" };
        once(&mut mem, Some(&mut log), op, key_args(format!("k{i}").as_bytes(), v, 1), &NoTables).unwrap();
    }
    assert_eq!(mem.active().lsn_range(), Some((1, 4)));
    once(&mut mem, Some(&mut log), Op::Del, key_args(b"none", b"", 0), &NoTables).unwrap();
    assert_eq!(mem.active().lsn_range(), Some((1, 4)), "a DEL of nothing logs nothing");
    let frozen = mem.freeze().unwrap();
    assert_eq!(frozen.lsn_range(), Some((1, 4)));
    once(&mut mem, Some(&mut log), Op::Del, key_args(b"k0", b"", 0), &NoTables).unwrap();
    assert_eq!(mem.active().lsn_range(), Some((5, 5)), "a tombstone for the frozen key");
}

/// The flush order sorts a frozen store's entries (tombstones included) in bounded steps, at any budget, and its
/// plan counts them.
#[test]
fn flush_order_sorts_in_steps_and_plans() {
    let n = if cfg!(miri) { 40 } else { 600 };
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let mut log = MemLog::default();
    let mut rng = Rng(5);
    let mut model = BTreeMap::new();
    for i in 0..n {
        let k = format!("key{:05}", rng.below(n * 2)).into_bytes();
        if i % 5 == 4 {
            let known = TableState::plain(b"older");
            once(&mut mem, Some(&mut log), Op::Del, key_args(&k, b"", 0), &known).unwrap();
            model.insert(k, None);
        } else {
            let v = vec![b'v'; (i % 13) as usize];
            once(&mut mem, Some(&mut log), Op::Set, key_args(&k, &v, 0), &NoTables).unwrap();
            model.insert(k, Some(v));
        }
    }
    let frozen = mem.freeze().unwrap();
    for budget in [1usize, 7, 64, 100_000] {
        let mut order = frozen.flush_order().unwrap();
        assert!(order.entries().is_none() && order.plan(lsm::Checkpoint::GENESIS).is_none(), "not sorted yet");
        let mut steps = 0;
        while !order.step(budget).unwrap() {
            steps += 1;
        }
        if budget == 1 {
            assert!(steps > n, "{steps} steps at budget 1");
        }
        let got: Vec<(Vec<u8>, Option<Vec<u8>>)> = order
            .entries()
            .unwrap()
            .map(|e| {
                (
                    e.key.to_vec(),
                    match e.value {
                        lsm::Lookup::Value { data, .. } => Some(data.to_vec()),
                        lsm::Lookup::Deleted => None,
                    },
                )
            })
            .collect();
        let want: Vec<(Vec<u8>, Option<Vec<u8>>)> = model.clone().into_iter().collect();
        assert_eq!(got, want, "budget {budget}");
        let cp = lsm::Checkpoint { position: wal::Position { seq: 3, next_lsn: n + 1, chain: 0 }, lsn: n };
        let plan = order.plan(cp).unwrap();
        assert_eq!(plan.entries as usize, model.len());
        assert_eq!(plan.key_bytes, model.keys().map(|k| k.len() as u64).sum::<u64>());
        assert_eq!(plan.value_bytes, model.values().map(|v| v.as_ref().map_or(0, |v| v.len() as u64)).sum::<u64>());
        assert_eq!((plan.min_lsn, plan.max_lsn, plan.checkpoint), (1, log.0.len() as u64, cp));
    }
    let empty = kv::Store::new(10);
    let mut order = empty.flush_order().unwrap();
    assert!(order.step(1).unwrap());
    assert_eq!(order.entries().unwrap().len(), 0);
}

/// A frozen store flushed into a table: reads that miss the memtables find it there.
#[test]
#[cfg_attr(miri, ignore)]
fn a_flushed_store_is_read_from_its_table() {
    let mut lsm = Lsm::new();
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    for i in 0..200 {
        once(&mut mem, Some(&mut log), Op::Set, key_args(format!("k{i}").as_bytes(), &[i as u8; 9], 0), &NoTables)
            .unwrap();
    }
    let frozen = mem.freeze().unwrap();
    lsm.flush_store(&frozen, 16);
    drop(frozen);
    mem.flushed();
    for i in [0, 77, 199] {
        let k = format!("k{i}").into_bytes();
        let (r, reads) = run(&mut mem, &mut log, Op::Get, key_args(&k, b"", 0), &lsm, &[&k]);
        assert_eq!((r, reads), (R::Bytes(vec![i as u8; 9]), vec![0]));
    }
}

/// FLUSHALL with older data empties the memtables and asks for the tables to be dropped; afterwards nothing older
/// exists (no reads, no tombstones).
#[test]
fn flushall_over_older_data_drops_the_tables() {
    let mut mem = Memtables::new(1 << 30);
    let mut log = MemLog::default();
    assert_eq!(once(&mut mem, Some(&mut log), Op::FlushAll, Args::None, &NoTables), Ok(R::Ok));
    assert!(log.0.is_empty(), "nothing to flush: nothing logged");
    assert!(!mem.take_tables_dropped());
    mem.set_tables(true);
    assert_eq!(once(&mut mem, Some(&mut log), Op::FlushAll, Args::None, &NoTables), Ok(R::Ok));
    assert_eq!(log.0, vec![vec![kv::redo::FLUSH_ALL]], "older data: logged though memory is empty");
    assert!(mem.take_tables_dropped() && !mem.take_tables_dropped());
    assert!(!mem.has_older() && !mem.active().keeps_tombstones());
    assert_eq!(once(&mut mem, None, Op::Get, key_args(b"x", b"", 0), &NoTables), Ok(R::Nil));
}

/// Recovery: an APPEND logged after a flush, whose base lives only in the table, is replayed through
/// `lsm::replay`'s resolver (`TableRead`); a `Del` replays as a tombstone over the table's copy; INCR's record is
/// absolute.
#[test]
#[cfg_attr(miri, ignore)]
fn replayed_append_finds_its_base_in_a_table() {
    let mut lsm = Lsm::new();
    let mut mem = Memtables::new(1 << 30);
    // The log writer behind kv's `Log`.
    struct WalLog<'a>(&'a mut wal::Writer<Vec<u8>>);
    impl Log for WalLog<'_> {
        type Error = wal::AppendError;
        fn append(&mut self, parts: &[&[u8]]) -> Result<u64, wal::AppendError> {
            self.0.append_parts(parts)
        }
    }
    let exec_logged = |lsm: &mut Lsm, mem: &mut Memtables, op: Op, key: &[u8], value: &[u8], n: i64| -> R {
        let mut state: Option<Owned> = None;
        loop {
            let known: Vec<Option<TableState<'_>>> = vec![state.as_ref().map(Owned::state)];
            let mut scratch = Vec::new();
            let mut log = WalLog(&mut lsm.wal);
            match exec::execute(mem, Some(&mut log), op, key_args(key, value, n), &known, 0, &mut scratch) {
                Exec::Done(o) => return owned(o),
                Exec::Read(0) => {}
                other => panic!("{other:?}"),
            }
            drop(known);
            state = Some(lsm.get(key));
        }
    };
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Set, b"base", b"in-table", 0), R::Ok);
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Set, b"doomed", b"x", 0), R::Ok);
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Set, b"count", b"10", 0), R::Ok);
    lsm.commit_log();
    // Flush: the checkpoint is the log's durable end.
    let frozen = mem.freeze().unwrap();
    {
        let mut order = frozen.flush_order().unwrap();
        while !order.step(4).unwrap() {}
        let checkpoint = lsm::Checkpoint { position: lsm.wal.durable_position(), lsn: lsm.wal.durable_lsn() };
        let plan = order.plan(checkpoint).unwrap();
        let entries: Vec<_> = order.entries().unwrap().map(|e| (e.key, e.value)).collect();
        lsm.write_table(plan, entries.into_iter());
        lsm.wal.release(checkpoint.position).unwrap();
    }
    drop(frozen);
    mem.flushed();
    // After the checkpoint: relative and absolute records whose keys live only in the table.
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Append, b"base", b"+tail", 0), R::Int(13));
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Del, b"doomed", b"", 0), R::Int(1));
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::IncrBy, b"count", b"", 5), R::Int(15));
    assert_eq!(exec_logged(&mut lsm, &mut mem, Op::Append, b"fresh", b"new", 0), R::Int(3));
    lsm.commit_log();
    // Recovery into empty memtables.
    let cfg = config();
    let rec = lsm::recover(cfg, WAL_BATCH, &mut lsm.disk).expect("recover");
    let mut back = Memtables::new(1 << 30);
    back.set_tables(!rec.engine.version().tables().is_empty());
    assert!(back.has_older());
    let mut buf = Vec::new();
    let replayed = lsm::replay(&rec, &mut lsm.disk, |resolver, r| {
        buf.resize(r.len(), 0);
        r.copy_to(&mut buf);
        back.replay(r.lsn(), &buf, h, resolver).map_err(|e| match e {
            kv::redo::ReplayError::Tables(e) => e,
            other => panic!("replay: {other:?}"),
        })
    })
    .expect("replay");
    assert_eq!((replayed.replayed, replayed.skipped), (4, 0));
    fn get<'m>(m: &'m Memtables, k: &[u8]) -> kv::Found<'m> {
        m.active().lookup(h(k), k)
    }
    assert!(matches!(get(&back, b"base"), kv::Found::Value(v) if v.as_slice() == b"in-table+tail"));
    assert!(matches!(get(&back, b"doomed"), kv::Found::Tombstone));
    assert!(matches!(get(&back, b"count"), kv::Found::Value(v) if v.as_slice() == b"15"));
    assert!(matches!(get(&back, b"fresh"), kv::Found::Value(v) if v.as_slice() == b"new"));
    assert_eq!(back.active().lsn_range(), Some((4, 7)));
    // The same state as the memtable before the crash.
    let live: BTreeMap<Vec<u8>, Option<Vec<u8>>> =
        mem.active().iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| v.as_slice().to_vec()))).collect();
    let again: BTreeMap<Vec<u8>, Option<Vec<u8>>> =
        back.active().iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| v.as_slice().to_vec()))).collect();
    assert_eq!(live, again);
}

/// Replay without tables (`NoTables`) is the plain store's replay; a value outlives the store as before.
#[test]
fn replay_without_tables_matches_the_store() {
    let mut log = MemLog::default();
    let mut mem = Memtables::new(1 << 30);
    for (op, k, v, n) in [
        (Op::Set, &b"a"[..], &b"1"[..], 0),
        (Op::Append, b"a", b"2", 0),
        (Op::IncrBy, b"a", b"", 3),
        (Op::Set, b"b", b"x", 0),
        (Op::Del, b"b", b"", 0),
    ] {
        once(&mut mem, Some(&mut log), op, key_args(k, v, n), &NoTables).unwrap();
    }
    let mut back = Memtables::new(1 << 30);
    for (i, r) in log.0.iter().enumerate() {
        back.replay(i as u64 + 1, r, h, &mut NoTables).unwrap();
    }
    assert_eq!(back.active().get(h(b"a"), b"a").map(Value::as_slice), Some(&b"15"[..]));
    assert_eq!(back.active().entries(), 1);
    assert_eq!(back.active().lsn_range(), Some((1, 5)));
}

/// Up to `MAX_FROZEN` frozen stores: reads look in the newest first; a freeze beyond is `Busy` and changes nothing;
/// `flushed` drops the oldest, after which its keys are the tables' to tell.
#[test]
fn frozen_stores_stack_newest_first() {
    let mut mem = Memtables::new(1 << 30);
    for i in 0..MAX_FROZEN {
        let v = i.to_string();
        once(&mut mem, None, Op::Set, key_args(b"k", v.as_bytes(), 0), &NoTables).unwrap();
        let only = format!("only{i}");
        once(&mut mem, None, Op::Set, key_args(only.as_bytes(), b"o", 0), &NoTables).unwrap();
        mem.freeze().unwrap();
    }
    once(&mut mem, None, Op::Set, key_args(b"active", b"a", 0), &NoTables).unwrap();
    assert_eq!(mem.freeze().err(), Some(FreezeError::Busy));
    assert_eq!((mem.frozen().len(), mem.active().len()), (MAX_FROZEN, 1), "a refused freeze changed nothing");
    let newest = (MAX_FROZEN - 1).to_string();
    assert_eq!(once(&mut mem, None, Op::Get, key_args(b"k", b"", 0), &NoTables), Ok(R::Bytes(newest.into_bytes())));
    assert_eq!(once(&mut mem, None, Op::Get, key_args(b"only0", b"", 0), &NoTables), Ok(R::Bytes(b"o".to_vec())));
    assert_eq!(once(&mut mem, None, Op::Del, key_args(b"k", b"", 0), &NoTables), Ok(R::Int(1)), "found frozen");
    assert_eq!(once(&mut mem, None, Op::Get, key_args(b"k", b"", 0), &NoTables), Ok(R::Nil), "the tombstone");
    mem.flushed();
    assert_eq!(mem.frozen().len(), MAX_FROZEN - 1);
    assert!(mem.to_flush().unwrap().get(h(b"only1"), b"only1").is_some(), "the oldest left is next");
    assert_eq!(once(&mut mem, None, Op::Get, key_args(b"only0", b"", 0), &NoTables), Err(0), "now in a table");
    mem.freeze().unwrap();
}

/// A tombstone in a frozen store answers for the key (absent) without a read: GETSET, INCR, SET NX, APPEND, GET,
/// EXISTS and DEL all see it.
#[test]
fn writes_over_a_frozen_tombstone_see_an_absent_key() {
    let cases: [(Op, &[u8], i64, R); 7] = [
        (Op::GetSet, b"g", 0, R::Nil),
        (Op::IncrBy, b"", 1, R::Int(1)),
        (Op::SetNx, b"n", 0, R::Ok),
        (Op::SetXx, b"x", 0, R::Nil),
        (Op::Append, b"ab", 0, R::Int(2)),
        (Op::Exists, b"", 0, R::Int(0)),
        (Op::Del, b"", 0, R::Int(0)),
    ];
    for (op, value, n, want) in cases {
        let mut mem = Memtables::new(1 << 30);
        mem.set_tables(true);
        once(&mut mem, None, Op::Set, key_args(b"k", b"5", 0), &NoTables).unwrap();
        once(&mut mem, None, Op::Del, key_args(b"k", b"", 0), &NoTables).unwrap();
        mem.freeze().unwrap();
        assert_eq!(mem.frozen()[0].tombstones(), 1);
        assert_eq!(once(&mut mem, None, op, key_args(b"k", value, n), &NoTables), Ok(want), "{op:?}");
        assert!(once(&mut mem, None, Op::Get, key_args(b"k", b"", 0), &NoTables).is_ok(), "{op:?}: no read");
    }
}

/// A log that refuses every record.
struct Refuse;

impl Log for Refuse {
    type Error = ();
    fn append(&mut self, _: &[&[u8]]) -> Result<u64, ()> {
        Err(())
    }
}

/// FLUSHALL is logged before it is applied and applying it cannot fail: a refused record leaves everything as it
/// was (stores, older data, the tables); an applied one puts its LSN in the emptied active store's range.
#[test]
fn flushall_is_logged_then_applied() {
    let mut mem = Memtables::new(1 << 30);
    once(&mut mem, None, Op::Set, key_args(b"a", b"1", 0), &NoTables).unwrap();
    mem.freeze().unwrap();
    once(&mut mem, None, Op::Set, key_args(b"b", b"2", 0), &NoTables).unwrap();
    let mut scratch = Vec::new();
    let r = exec::execute(&mut mem, Some(&mut Refuse), Op::FlushAll, Args::None, &NoTables, 0, &mut scratch);
    assert!(matches!(r, Exec::Done(Outcome::Err(exec::Error::Log(())))), "{r:?}");
    assert_eq!((mem.active().len(), mem.frozen().len(), mem.has_older()), (1, 1, true));
    assert!(!mem.take_tables_dropped());
    let mut log = MemLog::default();
    log.0.push(Vec::new());
    once(&mut mem, Some(&mut log), Op::FlushAll, Args::None, &NoTables).unwrap();
    assert_eq!((mem.active().len(), mem.frozen().len(), mem.has_older()), (0, 0, false));
    assert_eq!(mem.active().lsn_range(), Some((2, 2)), "the FLUSHALL record's LSN");
    assert!(mem.take_tables_dropped());
}

/// Replay holds as many caps as `set_replay_stores` allows: by default one (a log of two stores' records refuses),
/// with room for every store the log may hold it replays them all into the active store, over its cap; the cap is
/// back afterwards (growth refused until a flush); with less room it refuses rather than replay a prefix.
#[test]
fn replay_holds_as_many_caps_as_allowed() {
    let value = [b'v'; 200];
    let cap = 8 * entry_cost(4, Value::footprint_of(value.len()));
    let mut log = MemLog::default();
    let mut mem = Memtables::new(cap);
    let mut i = 0u32;
    for _ in 0..2 {
        loop {
            let k = format!("{i:04}");
            match once(&mut mem, Some(&mut log), Op::Set, key_args(k.as_bytes(), &value, 0), &NoTables) {
                Ok(R::Ok) => i += 1,
                Ok(R::Err(KvError::Oom)) => break,
                r => panic!("{r:?}"),
            }
        }
        mem.freeze().unwrap();
    }
    assert!(i >= 14, "two stores' worth: {i}");
    let replay = |stores: usize| {
        let mut back = Memtables::new(cap);
        back.set_replay_stores(stores);
        let r = log.0.iter().enumerate().try_for_each(|(n, r)| back.replay(n as u64 + 1, r, h, &mut NoTables));
        (back, r)
    };
    assert!(matches!(replay(1).1, Err(kv::redo::ReplayError::Kv(KvError::Oom))), "one cap by default");
    let (mut back, r) = replay(1 + MAX_FROZEN);
    r.unwrap();
    assert_eq!(back.active().len(), i as usize);
    assert!(back.active().used() > cap && back.active().cap() == cap);
    let r = once(&mut back, None, Op::Set, key_args(b"more", &value, 0), &NoTables);
    assert_eq!(r, Ok(R::Err(KvError::Oom)), "over the cap until flushed");
}
