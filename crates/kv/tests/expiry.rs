//! Expiry in the store (ADR 0013), case by case: every command on a key that is alive or has expired, in the active
//! store, a frozen one or a table, logged and unlogged, with live older copies below that must stay hidden; what each
//! logs, and that replaying it over the same older data gives the same store; writes that are refused; the flush's
//! rule. `expiry_model.rs` runs random sequences over a real log and tables.
//!
//! Under miri everything here runs (no tables on a disk: their states are given).

mod common;

use std::collections::BTreeMap;

use common::h;
use kv::{
    KvError, Log, Memtables, Store, Value, entry_cost,
    exec::{self, Args, Error, Exec, KeyList, Known, NoTables, Op, Outcome, TableState},
    gather::{GatherError, Reads, gather},
    logged::NoLog,
    mem::FlushEntry,
    redo::{self, TableRead},
};
use lsm::Lookup;

/// The expiry of the key under test, and times before, at and after it.
const E: u64 = 1000;
const LATER: u64 = 5000;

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

#[derive(Clone, Debug, PartialEq, Eq)]
enum R {
    Ok,
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    Oom,
    Full,
    Read,
}

fn reply<T: Into<R>>(e: Exec<'_, T>) -> R {
    match e {
        Exec::Read(_) => R::Read,
        Exec::Scan | Exec::Gather => panic!("a scan or a gather"),
        Exec::Done(o) => match o {
            Outcome::Ok => R::Ok,
            Outcome::Nil => R::Nil,
            Outcome::Int(n) => R::Int(n),
            Outcome::Value(v) => R::Bytes(v.as_slice().to_vec()),
            Outcome::Old(v) => R::Bytes(v.as_slice().to_vec()),
            Outcome::Bytes(b) => R::Bytes(b.to_vec()),
            Outcome::Err(Error::Kv(KvError::Oom)) => R::Oom,
            Outcome::Err(Error::Kv(e)) => panic!("{e:?}"),
            Outcome::Err(Error::Log(e)) => e.into(),
        },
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

/// Runs `op` on `key` (`value`, `expiry`; INCR adds 1), in the form its arguments take.
#[allow(clippy::too_many_arguments)]
fn run(
    mem: &mut Memtables,
    log: Option<&mut MemLog>,
    op: Op,
    key: &[u8],
    value: &[u8],
    expiry: u64,
    now: u64,
    known: &dyn Known,
) -> R {
    let keys: Vec<(u64, &[u8])> = vec![(h(key), key)];
    let pairs: Vec<(u64, &[u8], &[u8])> = vec![(h(key), key, value)];
    let args = match op {
        Op::DelMany | Op::ExistsMany | Op::NoneExist => Args::Keys(&keys),
        Op::MSet | Op::MSetNx => Args::Pairs(&pairs),
        _ => Args::Key { hash: h(key), key, value, n: 1, expiry },
    };
    match log {
        Some(log) => reply(exec::execute(mem, Some(log), op, args, known, now, &mut Vec::new())),
        None => reply(exec::execute::<NoLog>(mem, None, op, args, known, now, &mut Vec::new())),
    }
}

/// An entry: a value and its expiry, or a tombstone.
type Val = Option<(Vec<u8>, u64)>;

fn dump(s: &Store) -> BTreeMap<Vec<u8>, Val> {
    assert_eq!(s.used(), s.charged(), "the charge is off");
    let dead = s.iter_all().filter(|(_, v)| v.is_none()).count();
    assert_eq!((s.tombstones(), s.len() + dead), (dead, s.entries()), "the tombstones are off");
    s.iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| (v.as_slice().to_vec(), v.expiry())))).collect()
}

fn val(v: &[u8], expiry: u64) -> Val {
    Some((v.to_vec(), expiry))
}

/// Where the newest copy of the key is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Active,
    Frozen,
    Table,
}

const PLACES: [Place; 3] = [Place::Active, Place::Frozen, Place::Table];

/// Memtables where `k` = "5" expires at `expiry` in `place`, and every place below has a live copy, "7".
fn setup(place: Place, expiry: u64) -> (Memtables, TableState<'static>) {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    let put = |mem: &mut Memtables, v: &[u8], expiry| {
        assert_eq!(run(mem, None, Op::Set, b"k", v, expiry, 0, &NoTables), R::Ok);
    };
    if place == Place::Active {
        put(&mut mem, b"7", 0);
        mem.freeze().unwrap();
        put(&mut mem, b"5", expiry);
    } else if place == Place::Frozen {
        put(&mut mem, b"7", 0);
        mem.freeze().unwrap();
        put(&mut mem, b"5", expiry);
        mem.freeze().unwrap();
    }
    let table = if place == Place::Table { TableState::Value { data: b"5", expiry } } else { TableState::plain(b"7") };
    (mem, table)
}

struct Tables<'t>(TableState<'t>);

impl TableRead for Tables<'_> {
    type Error = ();
    fn get(&mut self, _: &[u8]) -> Result<TableState<'_>, ()> {
        Ok(self.0)
    }
}

fn record(tag: u8, expiry: Option<u64>, value: &[u8]) -> Vec<u8> {
    let expiry = expiry.map(|e| e.to_le_bytes().to_vec()).unwrap_or_default();
    [&[tag][..], &expiry, &[1, 0, 0, 0, b'k'], value].concat()
}

fn set_many(value: &[u8]) -> Vec<u8> {
    [&[redo::SET_MANY, 1, 0, 0, 0, value.len() as u8, 0, 0, 0, b'k'][..], value].concat()
}

/// A command (its value "x"), its expiry argument, the reply, and what it leaves in the active store with the record
/// it logs (`None`: it changes nothing and logs nothing).
type Case = (Op, u64, R, Option<(Val, Vec<u8>)>);

/// Runs `cases` at `now` on the key in every place, logged and not.
fn check(now: u64, cases: impl Fn() -> Vec<Case>) {
    for place in PLACES {
        for logged in [false, true] {
            for (op, expiry, want, change) in cases() {
                let what = format!("{op:?} with expiry {expiry} at {now}, {place:?}, logged: {logged}");
                let (mut mem, table) = setup(place, E);
                let before = dump(mem.active());
                let frozen: Vec<_> = mem.frozen().iter().map(|f| dump(f)).collect();
                let mut log = MemLog::default();
                // A copy in memory decides alone: no read is asked for (`NoTables` would answer none).
                let known: &dyn Known = if place == Place::Table { &table } else { &NoTables };
                if place == Place::Table && !matches!(op, Op::MSet) {
                    let blind = op == Op::Set && !(expiry != 0 && now >= expiry);
                    if !blind {
                        let r = run(&mut mem, Some(&mut log), op, b"k", b"x", expiry, now, &NoTables);
                        assert_eq!(r, R::Read, "{what}: no read asked for");
                        assert!(log.records.is_empty() && dump(mem.active()) == before, "{what}: changed before it");
                    }
                }
                let got = run(&mut mem, logged.then_some(&mut log), op, b"k", b"x", expiry, now, known);
                assert_eq!(got, want, "{what}");
                let mut after = before;
                let mut records = Vec::new();
                if let Some((v, rec)) = change {
                    after.insert(b"k".to_vec(), v);
                    records.push(rec);
                }
                assert_eq!(dump(mem.active()), after, "{what}");
                assert_eq!(mem.frozen().iter().map(|f| dump(f)).collect::<Vec<_>>(), frozen, "{what}: a frozen store");
                if !logged {
                    continue;
                }
                assert_eq!(log.records, records, "{what}");
                // Replayed over the same older data (which never judges), the record gives the same store.
                let (mut back, _) = setup(place, E);
                for (i, r) in log.records.iter().enumerate() {
                    back.replay(i as u64 + 1, r, h, &mut Tables(table)).unwrap();
                }
                assert_eq!(dump(back.active()), after, "{what}: replayed");
            }
        }
    }
}

/// An expired key is absent to every command, and the older copies stay hidden; a write logs an absolute record.
#[test]
fn every_command_on_an_expired_key() {
    let cases = || -> Vec<Case> {
        let set = |v: &[u8]| Some((val(v, 0), record(redo::SET, None, v)));
        let set_ex = Some((val(b"x", LATER), record(redo::SET_EX, Some(LATER), b"x")));
        let many = Some((val(b"x", 0), set_many(b"x")));
        vec![
            (Op::Get, 0, R::Nil, None),
            (Op::Exists, 0, R::Int(0), None),
            (Op::Strlen, 0, R::Int(0), None),
            (Op::ExistsMany, 0, R::Int(0), None),
            (Op::NoneExist, 0, R::Int(1), None),
            (Op::Del, 0, R::Int(0), None),
            (Op::DelMany, 0, R::Int(0), None),
            (Op::Set, 0, R::Ok, set(b"x")),
            (Op::Set, LATER, R::Ok, set_ex.clone()),
            (Op::SetNx, 0, R::Ok, set(b"x")),
            (Op::SetNx, LATER, R::Ok, set_ex),
            (Op::SetXx, 0, R::Nil, None),
            (Op::SetXx, LATER, R::Nil, None),
            // An expiry already past: nothing to delete.
            (Op::Set, E, R::Ok, None),
            (Op::SetNx, E, R::Ok, None),
            (Op::SetXx, E, R::Nil, None),
            (Op::GetSet, 0, R::Nil, set(b"x")),
            (Op::IncrBy, 0, R::Int(1), set(b"1")),
            (Op::Append, 0, R::Int(1), set(b"x")),
            (Op::MSet, 0, R::Ok, many.clone()),
            (Op::MSetNx, 0, R::Int(1), many),
            (Op::Expire, LATER, R::Int(0), None),
            (Op::Expire, 0, R::Int(0), None),
            (Op::Expire, 1, R::Int(0), None),
        ]
    };
    // Expired from its expiry on.
    check(E, cases);
    check(E + 1, cases);
}

/// The last moment a key is alive: replies as without an expiry; INCR, APPEND keep it, the others leave none.
#[test]
fn every_command_on_a_key_that_will_expire() {
    check(E - 1, || {
        let del = Some((None, record(redo::DEL, None, b"")));
        let many = Some((val(b"x", 0), set_many(b"x")));
        let set_ex = |v: &[u8], e| Some((val(v, e), record(redo::SET_EX, Some(e), v)));
        let expire = |e| Some((val(b"5", e), record(redo::EXPIRE, Some(e), b"")));
        let set = Some((val(b"x", 0), record(redo::SET, None, b"x")));
        vec![
            (Op::Get, 0, R::Bytes(b"5".to_vec()), None),
            (Op::Exists, 0, R::Int(1), None),
            (Op::Strlen, 0, R::Int(1), None),
            (Op::ExistsMany, 0, R::Int(1), None),
            (Op::NoneExist, 0, R::Int(0), None),
            (Op::Del, 0, R::Int(1), del.clone()),
            (Op::DelMany, 0, R::Int(1), del.clone()),
            (Op::Set, 0, R::Ok, set.clone()),
            (Op::Set, LATER, R::Ok, set_ex(b"x", LATER)),
            (Op::Set, E, R::Ok, set_ex(b"x", E)),
            (Op::SetNx, 0, R::Nil, None),
            (Op::SetXx, LATER, R::Ok, set_ex(b"x", LATER)),
            // An expiry already past deletes the key, if the condition holds.
            (Op::Set, E - 1, R::Ok, del.clone()),
            (Op::Set, 1, R::Ok, del.clone()),
            (Op::SetNx, 1, R::Nil, None),
            (Op::SetXx, 1, R::Ok, del.clone()),
            (Op::GetSet, 0, R::Bytes(b"5".to_vec()), set),
            (Op::IncrBy, 0, R::Int(6), set_ex(b"6", E)),
            (Op::Append, 0, R::Int(2), Some((val(b"5x", E), record(redo::APPEND, None, b"x")))),
            (Op::MSet, 0, R::Ok, many),
            (Op::MSetNx, 0, R::Int(0), None),
            (Op::Expire, LATER, R::Int(1), expire(LATER)),
            (Op::Expire, 0, R::Int(1), expire(0)),
            (Op::Expire, E - 1, R::Int(1), del.clone()),
            (Op::Expire, 1, R::Int(1), del),
        ]
    });
}

/// Without an expiry nothing expires, however late; PERSIST of such a key does nothing, wherever it is; an absent key
/// takes no expiry, and an APPEND that creates one logs a `Set`.
#[test]
fn keys_without_expiry_and_absent_keys() {
    for place in PLACES {
        let (mut mem, table) = setup(place, 0);
        let mut log = MemLog::default();
        let before = dump(mem.active());
        let mut go = |mem: &mut Memtables, op, expiry| {
            run(mem, Some(&mut log), op, b"k", b"x", expiry, u64::MAX, &table as &dyn Known)
        };
        assert_eq!(go(&mut mem, Op::Get, 0), R::Bytes(b"5".to_vec()));
        assert_eq!(go(&mut mem, Op::Expire, 0), R::Int(0), "{place:?}");
        assert_eq!(dump(mem.active()), before);
        assert!(log.records.is_empty(), "{place:?}");
    }
    for older in [false, true] {
        let mut mem = Memtables::new(1 << 20);
        mem.set_tables(older);
        let mut log = MemLog::default();
        for known in [TableState::Absent, TableState::Deleted] {
            for expiry in [0, 1, LATER] {
                let r = run(&mut mem, Some(&mut log), Op::Expire, b"k", b"", expiry, 10, &known);
                assert_eq!(r, R::Int(0), "{older} {expiry}");
            }
        }
        assert!(log.records.is_empty() && mem.active().entries() == 0);
        assert_eq!(run(&mut mem, Some(&mut log), Op::Append, b"k", b"x", 0, 10, &TableState::Deleted), R::Int(1));
        assert_eq!(log.records, [record(redo::SET, None, b"x")]);
        run(&mut mem, Some(&mut log), Op::Del, b"k", b"", 0, 10, &NoTables);
        log.records.clear();
        assert_eq!(run(&mut mem, Some(&mut log), Op::Append, b"k", b"y", 0, 10, &TableState::Absent), R::Int(1));
        assert_eq!(log.records, [record(redo::SET, None, b"y")], "over a tombstone or nothing");
    }
}

/// Repeated keys in one DEL, one of them expired: it counts and logs only the live ones.
#[test]
fn a_del_of_live_and_expired_keys() {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    let mut log = MemLog::default();
    for (k, e) in [(&b"a"[..], E), (b"b", 0), (b"c", LATER)] {
        run(&mut mem, Some(&mut log), Op::Set, k, b"v", e, 0, &NoTables);
    }
    log.records.clear();
    let keys: Vec<(u64, &[u8])> = [&b"a"[..], b"b", b"a", b"t", b"c", b"b"].iter().map(|k| (h(k), *k)).collect();
    // "t" has expired in a table.
    let known: Vec<Option<TableState<'_>>> =
        vec![None, None, None, Some(TableState::Value { data: b"t", expiry: E }), None, None];
    for (op, want) in [(Op::ExistsMany, 3), (Op::DelMany, 2)] {
        let r = exec::execute(&mut mem, Some(&mut log), op, Args::Keys(&keys), &known, E, &mut Vec::new());
        assert_eq!(reply(r), R::Int(want), "{op:?}");
    }
    let Ok(redo::Redo::Del(del)) = redo::decode(&log.records[0]) else { panic!("{:?}", log.records) };
    assert_eq!((del.collect::<Vec<_>>(), log.records.len()), (vec![&b"b"[..], b"c", b"b"], 1));
    let want = BTreeMap::from([(b"a".to_vec(), val(b"v", E)), (b"b".to_vec(), None), (b"c".to_vec(), None)]);
    assert_eq!(dump(mem.active()), want);
}

/// A write the log refuses or the cap has no room for changes nothing, over a live and an expired key wherever it is;
/// one that grows nothing needs no room; one that changes nothing needs no log either.
#[test]
fn refused_writes_change_nothing() {
    let ops = [
        (Op::Expire, LATER),
        (Op::Expire, 0),
        (Op::Expire, 1),
        (Op::Set, LATER),
        (Op::Set, 0),
        (Op::Set, 1),
        (Op::IncrBy, 0),
        (Op::Append, 0),
        (Op::GetSet, 0),
        (Op::MSet, 0),
        (Op::MSetNx, 0),
        (Op::Del, 0),
        (Op::DelMany, 0),
    ];
    for place in PLACES {
        for (op, expiry) in ops {
            for (now, alive) in [(10, true), (E, false)] {
                let what = format!("{op:?} {expiry} {place:?} at {now}");
                let (mut mem, table) = setup(place, E);
                let before = dump(mem.active());
                let mut log = MemLog { full: true, ..MemLog::default() };
                let go = |mem: &mut Memtables, log: &mut MemLog, v: &[u8]| {
                    run(mem, Some(log), op, b"k", v, expiry, now, &table as &dyn Known)
                };
                // An EXPIRE, a DEL and a SET into the past need a live key, MSETNX an absent one.
                let past = op == Op::Set && expiry == 1;
                let writes = match op {
                    Op::Expire | Op::Del | Op::DelMany => alive,
                    Op::MSetNx => !alive,
                    _ => alive || !past,
                };
                let r = go(&mut mem, &mut log, b"x");
                assert_eq!(r == R::Full, writes, "{what}: {r:?}");
                assert_eq!(dump(mem.active()), before, "{what}");
                assert_eq!(mem.active().lsn_range(), None, "{what}");
                log.full = false;
                mem.active_mut().set_cap(0);
                let longer = matches!(op, Op::Append | Op::GetSet | Op::MSet | Op::MSetNx) || (op == Op::Set && !past);
                let r = go(&mut mem, &mut log, &[b'x'; 100]);
                if writes && (place != Place::Active || longer) {
                    assert_eq!(r, R::Oom, "{what}");
                    assert!(log.records.is_empty(), "{what}: logged");
                    assert_eq!(dump(mem.active()), before, "{what}");
                } else {
                    assert!(matches!(r, R::Int(_) | R::Ok), "{what}: {r:?}");
                    assert_eq!(log.records.len(), usize::from(writes), "{what}");
                    assert_eq!(dump(mem.active()) != before, writes, "{what}");
                }
            }
        }
    }
}

/// EXPIRE and PERSIST change a lent value in place: the loan reads on, the value is not copied. A value of a frozen
/// store is copied instead: the store is immutable.
#[test]
fn expire_while_lent() {
    let (mut mem, _) = setup(Place::Active, E);
    let v = mem.active().get(h(b"k"), b"k").unwrap();
    let (at, loan) = (v.as_slice().as_ptr(), v.lend());
    for expiry in [LATER, 0, 77] {
        assert_eq!(run(&mut mem, None, Op::Expire, b"k", b"", expiry, 10, &NoTables), R::Int(1));
        let v = mem.active().get(h(b"k"), b"k").unwrap();
        assert_eq!((v.as_slice().as_ptr(), v.expiry(), v.loans()), (at, expiry, 1));
        assert_eq!(loan.as_slice(), b"5");
    }
    // Writes still copy, and carry the expiry.
    assert_eq!(run(&mut mem, None, Op::Append, b"k", b"6", 0, 10, &NoTables), R::Int(2));
    assert_eq!(run(&mut mem, None, Op::IncrBy, b"k", b"", 0, 10, &NoTables), R::Int(57));
    assert_eq!(dump(mem.active())[&b"k"[..]], val(b"57", 77));
    assert_eq!(loan.as_slice(), b"5");
    loan.release();
}

/// MGET judges when it gathers, by the given time: in memory, and the values read from tables before.
#[test]
fn mget_judges_when_it_gathers() {
    let keys: Vec<(u64, &[u8])> = vec![(h(b"k"), b"k")];
    for place in PLACES {
        let (mem, table) = setup(place, E);
        let mut reads = Reads::new();
        if let (Place::Table, TableState::Value { data, expiry }) = (place, table) {
            assert_eq!(gather(&mem, &keys, &reads, 0, E).err(), Some(GatherError::Read(0)));
            let mut v = Value::try_from_slice(data).unwrap();
            v.set_expiry(expiry);
            reads.insert(0, Some(v)).unwrap();
        }
        for (now, alive) in [(E - 1, true), (E, false), (0, true)] {
            let part = gather(&mem, &keys, &reads, 0, now).unwrap();
            assert_eq!(!part.items()[0].is_nil(), alive, "{place:?} at {now}");
        }
    }
}

/// `Expire` and `SetEx` replayed: over a value, a tombstone, a frozen store's or a table's copy, and nothing. The LSN
/// is noted each time; a store alone replays the same; the cap refuses as it refuses an `Append`.
#[test]
fn replay_restores_expiries_without_judging() {
    let expire = |e: u64| record(redo::EXPIRE, Some(e), b"");
    let set_ex = record(redo::SET_EX, Some(1), b"v");
    let v = || TableState::Value { data: b"t", expiry: 3 };
    let run = |records: &[Vec<u8>], frozen: bool, table: Option<TableState<'_>>| {
        let mut mem = Memtables::new(1 << 20);
        mem.set_tables(table.is_some());
        if frozen {
            mem.active_mut().set(h(b"k"), b"k", b"f", kv::Cond::Always).unwrap();
            mem.freeze().unwrap();
        }
        let mut store = Store::new(1 << 20);
        for (i, r) in records.iter().enumerate() {
            mem.replay(i as u64 + 1, r, h, &mut Tables(table.unwrap_or(TableState::Absent))).unwrap();
            store.replay(r, h).unwrap();
        }
        assert_eq!(mem.active().lsn_range(), Some((1, records.len() as u64)));
        let got = dump(mem.active()).remove(&b"k"[..]);
        if table.is_none() && !frozen {
            assert_eq!(dump(&store).remove(&b"k"[..]), got);
        }
        got
    };
    let (set, del) = (record(redo::SET, None, b"v"), record(redo::DEL, None, b""));
    assert_eq!(run(std::slice::from_ref(&set_ex), false, None), Some(val(b"v", 1)), "expiries long past are kept");
    assert_eq!(run(&[set.clone(), expire(7)], false, None), Some(val(b"v", 7)));
    assert_eq!(run(&[set_ex.clone(), expire(0)], false, None), Some(val(b"v", 0)));
    assert_eq!(run(&[set_ex.clone(), set.clone()], false, None), Some(val(b"v", 0)), "`Set` clears it");
    assert_eq!(run(&[set_ex.clone(), set_many(b"m")], false, None), Some(val(b"m", 0)));
    assert_eq!(run(&[set_ex.clone(), record(redo::APPEND, None, b"+")], false, None), Some(val(b"v+", 1)));
    assert_eq!(run(&[expire(7)], false, None), None, "nothing below: no key");
    assert_eq!(run(&[expire(7)], false, Some(TableState::Absent)), None);
    assert_eq!(run(&[expire(7)], false, Some(TableState::Deleted)), None);
    assert_eq!(run(&[expire(7)], false, Some(v())), Some(val(b"t", 7)));
    assert_eq!(run(&[expire(0)], false, Some(v())), Some(val(b"t", 0)));
    assert_eq!(run(&[expire(7)], true, Some(v())), Some(val(b"f", 7)), "the frozen copy is the newer one");
    assert_eq!(run(&[record(redo::APPEND, None, b"+")], false, Some(v())), Some(val(b"t+", 3)));
    assert_eq!(run(&[set.clone(), del, expire(7)], false, Some(v())), Some(None), "a tombstone stays");
    assert_eq!(run(&[vec![redo::FLUSH_ALL], expire(7)], false, Some(v())), None);

    let mut mem = Memtables::new(0);
    mem.set_tables(true);
    let r = mem.replay(1, &expire(7), h, &mut Tables(v()));
    assert_eq!(r, Err(redo::ReplayError::Kv(KvError::Oom)));
    assert_eq!((mem.active().entries(), mem.active().used()), (0, 0));
}

/// What a flush writes for an entry of the oldest frozen store, against every state of the newer memtables; and the
/// compaction's question.
#[test]
fn a_flush_drops_an_expired_value_only_without_newer_entries() {
    for newer in [None, Some(Place::Active), Some(Place::Frozen)] {
        for kind in 0..3 {
            let mut mem = Memtables::new(1 << 20);
            mem.set_tables(true);
            for (k, e) in [(&b"k"[..], E), (b"plain", 0), (b"live", LATER)] {
                run(&mut mem, None, Op::Set, k, b"v", e, 0, &NoTables);
            }
            run(&mut mem, None, Op::Del, b"gone", b"", 0, 0, &TableState::plain(b"t"));
            let frozen = mem.freeze().unwrap();
            if newer.is_some() {
                match kind {
                    0 => run(&mut mem, None, Op::Set, b"k", b"new", 0, 0, &NoTables),
                    1 => run(&mut mem, None, Op::Del, b"k", b"", 0, 0, &NoTables),
                    // An entry that has itself expired is an entry.
                    _ => run(&mut mem, None, Op::Expire, b"k", b"", E - 1, 0, &NoTables),
                };
            }
            if newer == Some(Place::Frozen) {
                mem.freeze().unwrap();
            }
            let mut order = frozen.flush_order().unwrap();
            while !order.step(1).unwrap() {}
            let plan = order.plan(lsm::Checkpoint::GENESIS).unwrap();
            assert_eq!((plan.entries, plan.expiring, plan.value_bytes), (4, 2, 3));
            let entries: Vec<FlushEntry<'_>> = order.entries().unwrap().collect();
            let written = |now| -> BTreeMap<&[u8], Lookup<'_>> {
                entries.iter().map(|e| (e.key, mem.to_table(&frozen, e, now))).collect()
            };
            let v = |expiry| Lookup::Value { data: b"v", expiry };
            for (now, dropped) in [(E - 1, false), (E, newer.is_none())] {
                let want = BTreeMap::from([
                    (&b"k"[..], if dropped { Lookup::Deleted } else { v(E) }),
                    (b"plain", v(0)),
                    (b"live", v(LATER)),
                    (b"gone", Lookup::Deleted),
                ]);
                assert_eq!(written(now), want, "{newer:?} {kind} at {now}");
            }
            assert!(mem.has_entry(h(b"k"), b"k") && mem.has_entry(h(b"gone"), b"gone"));
            assert!(!mem.has_entry(h(b"none"), b"none"));
            drop(entries);
            drop(order);
            mem.flushed();
            assert_eq!(mem.has_entry(h(b"k"), b"k"), newer.is_some());
        }
    }
}

/// A frozen store's sorted entries, as its flush adds them.
fn flush_entries(store: &Store) -> Vec<FlushEntry<'_>> {
    let mut order = store.flush_order().unwrap();
    while !order.step(1).unwrap() {}
    assert!(std::ptr::eq(order.store(), store));
    order.entries().unwrap().collect()
}

/// `to_table` judges the oldest frozen store only, by identity: an entry of any other store is written as it is,
/// whatever the stores that are there now hold. A flush that goes on after a FLUSHALL dropped its store, or after its
/// store was `flushed`, would otherwise be judged against stores that are not the ones newer than it, and drop a value
/// that a record still in the log builds on.
#[test]
fn to_table_judges_only_the_oldest_frozen_store() {
    let v = Lookup::Value { data: b"v", expiry: E };
    let key_of = |entries: &[FlushEntry<'_>]| -> FlushEntry<'static> {
        let e = entries.iter().find(|e| e.key == b"k").unwrap();
        assert_eq!(e.value, v);
        FlushEntry { hash: e.hash, key: b"k", value: v }
    };
    let timed = || {
        let mut mem = Memtables::new(1 << 20);
        mem.set_tables(true);
        run(&mut mem, None, Op::Set, b"k", b"v", E, 0, &NoTables);
        run(&mut mem, None, Op::Set, b"other", b"o", E, 0, &NoTables);
        let a = mem.freeze().unwrap();
        (mem, a)
    };

    // The oldest frozen store, nothing newer: dropped at the expiry, not before.
    let (mem, a) = timed();
    let e = key_of(&flush_entries(&a));
    assert_eq!(mem.to_table(&a, &e, E - 1), v);
    assert_eq!(mem.to_table(&a, &e, E), Lookup::Deleted);
    // The same entry said to be of another store (the active one, a store of other memtables): as it is.
    assert_eq!(mem.to_table(mem.active(), &e, E), v);
    let (other, b) = timed();
    assert_eq!(mem.to_table(&b, &e, E), v);
    assert_eq!(other.to_table(&a, &e, E), v);
    assert_eq!(other.to_table(&b, &e, E), Lookup::Deleted);

    // After a FLUSHALL: the store is gone from the memtables (its flush holds it), and no store that is there now
    // has the key. Not judged, also once new stores were frozen: none of them is the one being flushed.
    let (mut mem, a) = timed();
    mem.flush_all();
    assert!(mem.frozen().is_empty() && !mem.has_entry(h(b"k"), b"k"));
    assert_eq!(mem.to_table(&a, &e, E), v, "judged after a FLUSHALL dropped its store");
    run(&mut mem, None, Op::Set, b"new", b"n", 0, E, &NoTables);
    let fresh = mem.freeze().unwrap();
    assert_eq!(mem.to_table(&a, &e, LATER), v, "judged against the stores frozen after a FLUSHALL");
    // The new oldest store is judged as usual.
    let n = FlushEntry { hash: h(b"new"), key: b"new", value: Lookup::Value { data: b"n", expiry: E } };
    assert_eq!(mem.to_table(&fresh, &n, E), Lookup::Deleted);

    // After `flushed`: the store that held the newer entry (a PERSIST) is now the oldest one, where the rule would
    // not look for it. The older store's flush is over; an entry of it asked about now is written as it is.
    let (mut mem, a) = timed();
    assert_eq!(run(&mut mem, None, Op::Expire, b"k", b"", 0, 0, &NoTables), R::Int(1));
    let b = mem.freeze().unwrap();
    assert_eq!(mem.to_table(&a, &e, E), v, "a newer frozen store has the key");
    let o = FlushEntry { hash: h(b"other"), key: b"other", value: Lookup::Value { data: b"o", expiry: E } };
    assert_eq!(mem.to_table(&a, &o, E), Lookup::Deleted, "no newer entry: dropped while it is the oldest");
    mem.flushed();
    assert!(std::ptr::eq(&**mem.to_flush().unwrap(), &*b) && mem.has_entry(h(b"k"), b"k"));
    assert_eq!(mem.to_table(&a, &e, E), v, "judged after its store was flushed: the newer entry was not seen");
    assert_eq!(mem.to_table(&a, &o, E), o.value, "judged after its store was flushed");
    // A newer frozen store while an older one is still there: not judged either (its turn comes).
    let (mut mem, a) = timed();
    run(&mut mem, None, Op::Set, b"late", b"l", E, 0, &NoTables);
    let b = mem.freeze().unwrap();
    let l = FlushEntry { hash: h(b"late"), key: b"late", value: Lookup::Value { data: b"l", expiry: E } };
    assert_eq!(mem.to_table(&b, &l, E), Lookup::Value { data: b"l", expiry: E }, "not the oldest frozen store");
    mem.flushed();
    assert_eq!(mem.to_table(&b, &l, E), Lookup::Deleted);
    drop(a);
}

/// The charge of an EXPIRE that copies a value up, and that the copy is the size SET would make.
#[test]
fn an_expire_charges_the_copy_it_makes() {
    let big = [b'v'; 300];
    let mut mem = Memtables::new(entry_cost(1, Value::footprint_of(300)));
    mem.set_tables(true);
    let known = TableState::Value { data: &big, expiry: 0 };
    assert_eq!(run(&mut mem, None, Op::Expire, b"k", b"", LATER, 1, &known), R::Int(1));
    assert_eq!((mem.active().used(), mem.active().charged()), (mem.active().cap(), mem.active().cap()));
    assert_eq!(dump(mem.active())[&b"k"[..]], val(&big, LATER));
    let one: &dyn KeyList = &vec![(h(b"k"), &b"k"[..])];
    assert!(!gather(&mem, one, &Reads::new(), 0, 1).unwrap().items()[0].is_nil());
}

/// The owner changes the expiry while another thread reads the lent bytes, as another core does (miri: no data race);
/// and a frozen store goes away, its value copied up by an EXPIRE, while that is lent.
#[test]
fn expiry_changes_under_a_reader_on_another_thread() {
    let (mut mem, _) = setup(Place::Active, E);
    let loan = mem.active().get(h(b"k"), b"k").unwrap().lend();
    /// The lent bytes as another core gets them.
    struct Lent(*const u8, usize);
    // SAFETY: only the bytes are read through it, and nobody writes them while they are lent.
    unsafe impl Sync for Lent {}
    let lent = Lent(loan.as_slice().as_ptr(), loan.as_slice().len());
    let lent = &lent;
    let go = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            go.wait();
            (0..50).all(|_| {
                std::thread::yield_now();
                // SAFETY: lent until the thread is joined, so `len` bytes stay there, unchanged.
                unsafe { std::slice::from_raw_parts(lent.0, lent.1) == b"5" }
            })
        });
        go.wait();
        for expiry in 2000..2050 {
            assert_eq!(run(&mut mem, None, Op::Expire, b"k", b"", expiry, 10, &NoTables), R::Int(1));
        }
        assert!(reader.join().unwrap());
    });
    loan.release();
    assert_eq!(mem.active().get(h(b"k"), b"k").unwrap().loans(), 0);

    let (mut mem, _) = setup(Place::Frozen, E);
    let loan = mem.frozen()[1].get(h(b"k"), b"k").unwrap().lend();
    assert_eq!(run(&mut mem, None, Op::Expire, b"k", b"", LATER, 10, &NoTables), R::Int(1));
    assert_eq!(dump(mem.active())[&b"k"[..]], val(b"5", LATER));
    assert_eq!(dump(&mem.frozen()[1])[&b"k"[..]], val(b"5", E), "the frozen store is immutable");
    mem.flushed();
    mem.flushed();
    assert_eq!(loan.as_slice(), b"5");
    loan.release();
}
