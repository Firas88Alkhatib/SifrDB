//! Expiry where several copies of a key exist (ADR 0013): every combination of missing, live, expiring and deleted in
//! the active store, a frozen one and a table. The newest copy alone decides, for every multi-key command (with
//! repeated keys, and with the expiry passing between the table reads and the command's last run), and for GET, KEYS
//! and DBSIZE over real tables, where an expired copy hides live ones below it. The expected results come from the
//! combination itself, never from the stores.

mod common;

use std::collections::BTreeMap;

use common::h;
use kv::{
    Log, Memtables, Store, Value,
    exec::{self, Args, Exec, NoTables, Op, Outcome, TableState},
    gather::{GatherError, Reads, gather},
    logged::NoLog,
    redo::{self, TableRead},
};

/// When the expiring copies expire.
const E: u64 = 1000;

/// A copy of a key in one layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Copy {
    Missing,
    Live,
    /// Alive before `E`.
    Expiring,
    Deleted,
}

const COPIES: [Copy; 4] = [Copy::Missing, Copy::Live, Copy::Expiring, Copy::Deleted];

/// Every combination of copies in `N` layers, newest first.
fn combinations<const N: usize>() -> Vec<[Copy; N]> {
    (0..4usize.pow(N as u32)).map(|i| std::array::from_fn(|l| COPIES[i / 4usize.pow(l as u32) % 4])).collect()
}

/// The layer of the newest copy that is there, if it is alive at `now`.
fn newest(copies: &[Copy], now: u64) -> Option<usize> {
    let layer = copies.iter().position(|c| *c != Copy::Missing)?;
    (copies[layer] == Copy::Live || (copies[layer] == Copy::Expiring && now < E)).then_some(layer)
}

/// The value of a copy in `layer`, of `len` bytes.
fn value(layer: usize, len: usize) -> Vec<u8> {
    vec![b'0' + layer as u8; len]
}

/// Runs a one-key command unlogged at time 0.
fn put(mem: &mut Memtables, op: Op, key: &[u8], value: &[u8], expiry: u64) {
    let args = Args::Key { hash: h(key), key, value, n: 0, expiry };
    let r = exec::execute::<NoLog>(mem, None, op, args, &NoTables, 0, &mut Vec::new());
    assert!(matches!(r, Exec::Done(Outcome::Ok | Outcome::Int(1))), "{op:?}: {r:?}");
}

/// Writes the copies of `layer` into the active store.
fn fill<const N: usize>(mem: &mut Memtables, keys: &[(&[u8], [Copy; N])], layer: usize, len: usize) {
    for (key, copies) in keys {
        match copies[layer] {
            Copy::Missing => {}
            Copy::Live => put(mem, Op::Set, key, &value(layer, len), 0),
            Copy::Expiring => put(mem, Op::Set, key, &value(layer, len), E),
            Copy::Deleted => {
                put(mem, Op::Set, key, b"", 0);
                put(mem, Op::Del, key, b"", 0);
            }
        }
    }
}

/// Memtables with the keys' copies in the active store (layer 0) and a frozen one (layer 1).
fn memtables(keys: &[(&[u8], [Copy; 3])], len: usize) -> Memtables {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    fill(&mut mem, keys, 1, len);
    mem.freeze().unwrap();
    fill(&mut mem, keys, 0, len);
    mem
}

/// The key's state in the table (layer 2).
fn table(copies: [Copy; 3], len: usize) -> TableState<'static> {
    let data = &[b'2'; 1000][..len];
    match copies[2] {
        Copy::Missing => TableState::Absent,
        Copy::Live => TableState::plain(data),
        Copy::Expiring => TableState::Value { data, expiry: E },
        Copy::Deleted => TableState::Deleted,
    }
}

type Val = Option<(Vec<u8>, u64)>;

fn dump(s: &Store) -> BTreeMap<Vec<u8>, Val> {
    assert_eq!(s.used(), s.charged(), "the charge is off");
    let d: BTreeMap<_, _> =
        s.iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| (v.as_slice().to_vec(), v.expiry())))).collect();
    assert_eq!(s.tombstones(), d.values().filter(|v| v.is_none()).count(), "the tombstones are off");
    assert_eq!(s.len(), d.values().filter(|v| v.is_some()).count());
    d
}

#[derive(Default)]
struct MemLog(Vec<Vec<u8>>);

impl Log for MemLog {
    type Error = std::convert::Infallible;
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, Self::Error> {
        self.0.push(parts.concat());
        Ok(self.0.len() as u64)
    }
}

/// The tables under a replay.
struct Tables<'a>(&'a [(&'a [u8], [Copy; 3])]);

impl TableRead for Tables<'_> {
    type Error = ();
    fn get(&mut self, key: &[u8]) -> Result<TableState<'_>, ()> {
        Ok(table(self.0.iter().find(|(k, _)| *k == key).unwrap().1, 1))
    }
}

/// Runs `op` on `mentions` (indexes into `keys`): its first run at `start`, the ones after a table read at `end`.
/// Reads are asked for only for keys no memtable has, each index once. The reply (`Ok` is -1), and the time of the
/// run that gave it.
fn run(
    mem: &mut Memtables,
    mut log: Option<&mut MemLog>,
    op: Op,
    keys: &[(&[u8], [Copy; 3])],
    mentions: &[usize],
    start: u64,
    end: u64,
) -> (i64, u64) {
    let list: Vec<(u64, &[u8])> = mentions.iter().map(|&i| (h(keys[i].0), keys[i].0)).collect();
    // Each pair's value tells its position.
    let values: Vec<[u8; 2]> = (0..mentions.len()).map(|at| [b'n', at as u8]).collect();
    let pairs: Vec<(u64, &[u8], &[u8])> = list.iter().zip(&values).map(|(&(h, k), v)| (h, k, &v[..])).collect();
    let args = if matches!(op, Op::MSet | Op::MSetNx) { Args::Pairs(&pairs) } else { Args::Keys(&list) };
    let mut known: Vec<Option<TableState<'_>>> = vec![None; mentions.len()];
    let mut now = start;
    loop {
        let mut scratch = Vec::new();
        let r = match log.as_deref_mut() {
            Some(l) => exec::execute(mem, Some(l), op, args, &known, now, &mut scratch),
            None => exec::execute::<NoLog>(mem, None, op, args, &known, now, &mut scratch),
        };
        let i = match r {
            Exec::Read(i) => i,
            Exec::Done(Outcome::Ok) => return (-1, now),
            Exec::Done(Outcome::Int(n)) => return (n, now),
            e => panic!("{e:?}"),
        };
        let copies = keys[mentions[i]].1;
        assert!(copies[..2] == [Copy::Missing; 2], "{op:?}: a read of a key that memory has: {copies:?}");
        assert!(known[i].is_none(), "{op:?}: key {i} read twice");
        known[i] = Some(table(copies, 1));
        now = end;
    }
}

/// DEL, EXISTS, MSETNX (its check over several cores, and with its write) and MSET of two keys, the first one named
/// twice, in every combination of copies; before, at, and across the expiry; logged (the record and its replay) and
/// not.
#[test]
fn multi_key_commands_over_every_combination() {
    let all = combinations::<3>();
    // Miri is slow: a few pairs. Expiring in the table, with itself, nothing, an expiring copy over a live one in the
    // active and in the frozen store; deleted over live, with live in the table.
    let few = [(32, 32), (32, 0), (18, 32), (24, 32), (19, 16)].map(|(a, b)| a * all.len() + b);
    let pairs = if cfg!(miri) { few.to_vec() } else { (0..all.len() * all.len()).collect() };
    let (mut across, mut writes) = (0, 0);
    for n in pairs {
        let keys: [(&[u8], [Copy; 3]); 2] = [(b"a", all[n / all.len()]), (b"bb", all[n % all.len()])];
        let mentions = [0, 1, 0];
        for (start, end) in [(E - 1, E - 1), (E - 1, E), (E, E)] {
            for op in [Op::DelMany, Op::ExistsMany, Op::NoneExist, Op::MSetNx, Op::MSet] {
                for logged in [false, true] {
                    let mut mem = memtables(&keys, 1);
                    let mut want = dump(mem.active());
                    let frozen = dump(&mem.frozen()[0]);
                    let mut log = MemLog::default();
                    let (got, now) = run(&mut mem, logged.then_some(&mut log), op, &keys, &mentions, start, end);
                    let what = || format!("{op:?} of {keys:?}, from {start}, done at {now}, logged: {logged}");
                    let alive = |i: usize| newest(&keys[i].1, now).is_some();
                    across += usize::from((0..2).any(|i| newest(&keys[i].1, start).is_some() && !alive(i)));
                    let none = !alive(0) && !alive(1);
                    let set = op == Op::MSet || (op == Op::MSetNx && none);
                    let reply = match op {
                        Op::DelMany => i64::from(alive(0)) + i64::from(alive(1)),
                        Op::ExistsMany => 2 * i64::from(alive(0)) + i64::from(alive(1)),
                        Op::MSet => -1,
                        _ => i64::from(none),
                    };
                    assert_eq!(got, reply, "{}", what());
                    let mut record = Vec::new();
                    if op == Op::DelMany {
                        for i in mentions.into_iter().filter(|&i| alive(i)) {
                            want.insert(keys[i].0.to_vec(), None);
                            record.extend([&redo::key_len(keys[i].0)[..], keys[i].0].concat());
                        }
                    }
                    if set {
                        for (at, i) in mentions.into_iter().enumerate() {
                            let v = [b'n', at as u8];
                            want.insert(keys[i].0.to_vec(), Some((v.to_vec(), 0)));
                            record.extend([&redo::pair_header(keys[i].0, &v)[..], keys[i].0, &v].concat());
                        }
                    }
                    assert_eq!(dump(mem.active()), want, "{}", what());
                    assert_eq!(dump(&mem.frozen()[0]), frozen, "{}: the frozen store", what());
                    if !logged {
                        continue;
                    }
                    if record.is_empty() {
                        assert!(log.0.is_empty(), "{}: logged {:?}", what(), log.0);
                        continue;
                    }
                    writes += 1;
                    record.insert(0, if set { redo::SET_MANY } else { redo::DEL });
                    assert_eq!(log.0, [record], "{}", what());
                    let mut back = memtables(&keys, 1);
                    back.replay(1, &log.0[0], h, &mut Tables(&keys)).unwrap();
                    assert_eq!(dump(back.active()), want, "{}: replayed", what());
                }
            }
        }
    }
    let least = if cfg!(miri) { 1 } else { 1000 };
    assert!(across >= least && writes >= least, "{across} runs across the expiry, {writes} writes");
}

/// MGET over the same combinations, with copied and lent values: each value from the newest copy, judged when it is
/// gathered. A lent one stays as it was when its key's expiry and then its bytes change, and every loan comes back.
#[test]
fn mget_over_every_combination() {
    let names: Vec<Vec<u8>> = (0..64u8).map(|i| vec![b'k', i]).collect();
    let keys: Vec<(&[u8], [Copy; 3])> = names.iter().map(|n| &n[..]).zip(combinations::<3>()).collect();
    // Every key twice.
    let list: Vec<(u64, &[u8])> = keys.iter().chain(&keys).map(|(k, _)| (h(k), *k)).collect();
    for len in [1, 600] {
        for (start, end) in [(E - 1, E), (E - 1, E - 1), (E, E)] {
            // Miri is slow: the most telling one only.
            if cfg!(miri) && start == end {
                continue;
            }
            let mut mem = memtables(&keys, len);
            let (mut reads, mut now) = (Reads::new(), start);
            let part = loop {
                match gather(&mem, &list, &reads, 0, now) {
                    Ok(p) => break p,
                    Err(GatherError::Read(i)) => {
                        let copies = keys[i % 64].1;
                        assert_eq!(copies[..2], [Copy::Missing; 2]);
                        let v = match table(copies, len) {
                            TableState::Value { data, expiry } => {
                                let mut v = Value::try_from_slice(data).unwrap();
                                v.set_expiry(expiry);
                                Some(v)
                            }
                            _ => None,
                        };
                        assert!(!reads.has(i));
                        reads.insert(i, v).unwrap();
                        now = end;
                    }
                    Err(e) => panic!("{e:?}"),
                }
            };
            assert_eq!(now, end);
            let check = |part: &kv::gather::Part| {
                assert_eq!(part.items().len(), 128);
                for (i, item) in part.items().iter().enumerate() {
                    // SAFETY: a value's item points to `len` bytes that live as long as the part.
                    let got = (!item.is_nil()).then(|| unsafe { std::slice::from_raw_parts(item.ptr, item.len) });
                    let want = newest(&keys[i % 64].1, end).map(|layer| value(layer, len));
                    assert_eq!(got, want.as_deref(), "{:?} from {start} to {end}", keys[i % 64].1);
                }
            };
            check(&part);
            let here: Vec<&[u8]> = keys.iter().filter(|(_, c)| newest(c, end) == Some(0)).map(|(k, _)| *k).collect();
            let per_key = if len == 1 { 0 } else { 2 };
            let loans: usize = mem.active().iter().map(|(_, v)| v.loans()).sum();
            assert_eq!(loans, per_key * here.len());
            // EXPIRE in place, then an APPEND that copies the lent value.
            for key in here {
                put(&mut mem, Op::Expire, key, b"", E + 5);
                assert_eq!(mem.active().get(h(key), key).unwrap().loans(), per_key);
                let args = Args::Key { hash: h(key), key, value: b"+", n: 0, expiry: 0 };
                let r = exec::execute::<NoLog>(&mut mem, None, Op::Append, args, &NoTables, end, &mut Vec::new());
                assert!(matches!(r, Exec::Done(Outcome::Int(n)) if n == len as i64 + 1), "{key:?}");
                let v = mem.active().get(h(key), key).unwrap();
                assert_eq!((v.len(), v.expiry(), v.loans()), (len + 1, E + 5, 0));
            }
            check(&part);
            mem.active_mut().flush();
            check(&part);
            drop(part);
            assert_eq!(mem.frozen()[0].iter().map(|(_, v)| v.loans()).sum::<usize>(), 0);
        }
    }
}

/// GET, DBSIZE and KEYS over every combination in the active store, a frozen one and two real tables, before and at
/// the expiry: an expired copy hides the live ones below it, in memory over tables and in a newer table over an older.
#[test]
#[cfg(not(miri))]
fn reads_and_scans_over_every_combination_of_layers() {
    use common::Lsm;
    use lsm::{Found, GetStep};

    let names: Vec<Vec<u8>> = (0..=255u8).map(|i| vec![b'k', i]).collect();
    let keys: Vec<(&[u8], [Copy; 4])> = names.iter().map(|n| &n[..]).zip(combinations::<4>()).collect();
    let mut hidden = 0;
    for now in [E - 1, E, u64::MAX] {
        let mut lsm = Lsm::new();
        let mut mem = Memtables::new(1 << 20);
        mem.set_tables(true);
        for layer in [3, 2, 1] {
            fill(&mut mem, &keys, layer, 40);
            let store = mem.freeze().unwrap();
            if layer > 1 {
                lsm.flush_store(&store, 7);
                mem.flushed();
            }
        }
        fill(&mut mem, &keys, 0, 40);
        assert_eq!((lsm.version().tables().len(), mem.frozen().len()), (2, 1));
        for (key, copies) in &keys {
            // The newest table copy (`lsm::Get`), then the command with it: a value and its expiry, or a tombstone.
            let mut state: Option<Option<(Vec<u8>, u64)>> = None;
            let mut get = lsm.engine.get(key);
            while state.is_none()
                && let GetStep::Read { lba, blocks } = get.step()
            {
                state = get.feed(&lsm.disk.read_vec(lba, blocks)).unwrap().map(|f| match f {
                    Found::Deleted => None,
                    Found::Value { data, expiry } => Some((data.to_vec(), expiry)),
                });
            }
            let known = match &state {
                None => TableState::Absent,
                Some(None) => TableState::Deleted,
                Some(Some((data, expiry))) => TableState::Value { data, expiry: *expiry },
            };
            let args = Args::Key { hash: h(key), key, value: b"", n: 0, expiry: 0 };
            let got = match exec::execute::<NoLog>(&mut mem, None, Op::Get, args, &known, now, &mut Vec::new()) {
                Exec::Done(Outcome::Nil) => None,
                Exec::Done(Outcome::Value(v)) => Some(v.as_slice().to_vec()),
                Exec::Done(Outcome::Bytes(b)) => Some(b.to_vec()),
                e => panic!("{e:?}"),
            };
            assert_eq!(got, newest(copies, now).map(|layer| value(layer, 40)), "GET of {copies:?} at {now}");
        }
        let want: Vec<&[u8]> = keys.iter().filter(|(_, c)| newest(c, now).is_some()).map(|(k, _)| *k).collect();
        hidden += keys.iter().filter(|(_, c)| newest(c, now).is_none() && c.contains(&Copy::Live)).count();
        // A memory-only answer would miss the tables.
        assert_eq!(mem.len_in_memory(), None);
        for pattern in [None, Some(&b"*"[..]), Some(b"k*"), Some(b"x*")] {
            let scan = mem.begin_scan(lsm.version(), pattern, now).unwrap();
            let r = lsm.run_scan(&mut mem, scan, 3, |_| {});
            let matching = if pattern == Some(b"x*") { &[][..] } else { &want[..] };
            assert_eq!(r.count as usize, matching.len(), "{pattern:?} at {now}");
            if pattern.is_some() {
                let mut got: Vec<&[u8]> = r.keys().collect();
                got.sort();
                assert_eq!(got, matching, "{pattern:?} at {now}");
            }
        }
    }
    assert!(hidden > 100, "only {hidden} live copies were hidden");
}
