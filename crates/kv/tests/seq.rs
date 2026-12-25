//! The per-key sequencer (roadmap 7.3b-i): unit tests of its rules, and the ordering check: random commands over few
//! keys, run through `exec::execute` on memtables over older data, with every table read completing in random order
//! and commands queued behind reads per key; every reply must equal the reply of running the commands one by one in
//! arrival order against a model. A small sequencer makes back-pressure ([`Full`]) part of the run.
//!
//! Under miri the proptest runners are left out; a fixed pseudo-random run of the same check stays.

mod common;

use std::collections::{BTreeMap, VecDeque};

use common::{Rng, h};
use kv::{
    KvError, Memtables,
    exec::{self, Args, Exec, Op, Outcome, TableState},
    logged::NoLog,
    seq::{Admit, Full, INLINE_KEYS, Keys, Sequencer, Ticket},
};
use proptest::prelude::*;

#[test]
fn admits_runs_queues_and_releases_in_arrival_order() {
    let mut s: Sequencer<u32> = Sequencer::new(4).unwrap();
    assert!(s.is_idle() && !s.conflicts(Keys::One(1)) && !s.conflicts(Keys::All));
    assert_eq!(s.admit(Keys::One(1), 0), Ok(Admit::Run), "nothing held: run");
    let t0 = s.hold(Keys::One(1), 0).unwrap();
    assert!(!s.is_idle() && s.conflicts(Keys::One(1)) && !s.conflicts(Keys::One(2)));
    assert_eq!(s.admit(Keys::One(2), 1), Ok(Admit::Run), "another key runs");
    let Ok(Admit::Wait(t2)) = s.admit(Keys::One(1), 2) else { panic!() };
    // A later command on key 3 and key 1 waits behind the queued one (it holds key 1 for it).
    let Ok(Admit::Wait(t3)) = s.admit(Keys::Many(&[3, 1]), 3) else { panic!() };
    assert!(s.conflicts(Keys::One(3)), "key 3 is held by the waiting command");
    assert_eq!(s.next_ready(), None, "still behind the read");
    assert_eq!(s.admit(Keys::One(9), 4).err(), None);
    let Err(Full) = s.admit(Keys::One(1), 5).and_then(|_| s.admit(Keys::One(1), 6)) else { panic!("a full table") };
    s.finish(t0);
    assert_eq!(s.next_ready(), Some((t2, 2)));
    assert_eq!(s.next_ready(), None, "3 waits for 2, which is active");
    s.finish(t2);
    assert_eq!(s.next_ready(), Some((t3, 3)));
    s.finish(t3);
    // The one queued before `Full` comes out last.
    let (t5, 5) = s.next_ready().unwrap() else { panic!() };
    s.finish(t5);
    assert!(s.is_idle() && s.next_ready().is_none());
    // A stale ticket changes nothing.
    s.finish(t0);
    assert!(s.is_idle());
}

/// A command told to `Run` that then needs a read `hold`s its keys: a later command on the same key waits until it
/// finishes, one on another key does not. With every slot taken, `hold` is `Full` and registers nothing (the command
/// must not run: it is retried later).
#[test]
fn hold_after_run_queues_later_commands_and_can_be_full() {
    let mut s: Sequencer<u32> = Sequencer::new(2).unwrap();
    assert_eq!(s.admit(Keys::One(7), 0), Ok(Admit::Run));
    let held = s.hold(Keys::One(7), 0).unwrap();
    let Ok(Admit::Wait(later)) = s.admit(Keys::One(7), 1) else { panic!("a later command on the held key waits") };
    assert_eq!(s.admit(Keys::One(8), 2), Ok(Admit::Run), "another key runs");
    assert_eq!(s.len(), 2);
    assert_eq!(s.hold(Keys::One(8), 2), Err(Full), "no slot left for the read of key 8");
    assert_eq!(s.len(), 2, "a refused hold registers nothing");
    assert!(!s.conflicts(Keys::One(8)), "key 8 is not held");
    assert_eq!(s.next_ready(), None, "the later command still waits for the read");
    s.finish(held);
    assert_eq!(s.next_ready(), Some((later, 1)));
    s.finish(later);
    assert!(s.is_idle());
    // Retried once a slot is free.
    assert_eq!(s.admit(Keys::One(8), 2), Ok(Admit::Run));
    let t = s.hold(Keys::One(8), 2).unwrap();
    s.finish(t);
    assert!(s.is_idle());
}

#[test]
fn barriers_wait_for_everything_and_hold_everything() {
    let mut s: Sequencer<u32> = Sequencer::new(8).unwrap();
    let a = s.hold(Keys::One(1), 0).unwrap();
    let Ok(Admit::Wait(all)) = s.admit(Keys::All, 1) else { panic!("a barrier waits for any held key") };
    let Ok(Admit::Wait(other)) = s.admit(Keys::One(2), 2) else { panic!("everything waits behind a barrier") };
    let many: Vec<u64> = (10..10 + INLINE_KEYS as u64 + 1).collect();
    let Ok(Admit::Wait(big)) = s.admit(Keys::Many(&many), 3) else { panic!("more than INLINE_KEYS: a barrier") };
    assert_eq!(s.next_ready(), None);
    s.finish(a);
    assert_eq!(s.next_ready(), Some((all, 1)));
    assert_eq!(s.next_ready(), None);
    s.finish(all);
    assert_eq!(s.next_ready(), Some((other, 2)));
    assert_eq!(s.next_ready(), None, "the wide command waits for the earlier one on key 2");
    s.finish(other);
    assert_eq!(s.next_ready(), Some((big, 3)));
    s.finish(big);
    assert!(s.is_idle());
    // INLINE_KEYS keys are tracked one by one.
    let few: Vec<u64> = (20..20 + INLINE_KEYS as u64).collect();
    let t = s.hold(Keys::Many(&few), 4).unwrap();
    assert!(s.conflicts(Keys::One(20 + INLINE_KEYS as u64 - 1)) && !s.conflicts(Keys::One(99)));
    s.finish(t);
}

/// `cancel` withdraws a waiting or an active command as if it never arrived: its slot is free, later commands on its
/// keys no longer wait for it; a stale ticket (finished, or cancelled twice) changes nothing.
#[test]
fn cancel_withdraws_a_waiting_or_active_command() {
    let mut s: Sequencer<u32> = Sequencer::new(3).unwrap();
    let active = s.hold(Keys::One(1), 0).unwrap();
    let Ok(Admit::Wait(waiting)) = s.admit(Keys::One(1), 1) else { panic!() };
    let Ok(Admit::Wait(later)) = s.admit(Keys::Many(&[1, 2]), 2) else { panic!() };
    assert_eq!(s.admit(Keys::One(3), 3).and_then(|_| s.hold(Keys::One(3), 3)), Err(Full));
    s.cancel(waiting);
    assert_eq!(s.len(), 2, "the waiting command's slot is free");
    assert_eq!(s.next_ready(), None, "the later one still waits for the active one");
    s.cancel(active);
    assert_eq!(s.next_ready(), Some((later, 2)), "nothing earlier holds key 1 any more");
    s.cancel(waiting);
    s.cancel(active);
    assert_eq!(s.len(), 1, "stale tickets change nothing");
    s.finish(later);
    s.cancel(later);
    assert!(s.is_idle());
    // A slot freed by `cancel` is reused, and the reused slot's ticket is not the stale one.
    let t = s.hold(Keys::One(4), 4).unwrap();
    s.cancel(waiting);
    s.cancel(active);
    assert!(s.conflicts(Keys::One(4)));
    s.finish(t);
    assert!(s.is_idle());
}

// ---------------------------------------------------------------------------------------------------------------------
// The ordering check

const KEYS: usize = 4;

fn key(i: usize) -> Vec<u8> {
    format!("key{i}").into_bytes()
}

#[derive(Clone, Debug)]
enum Cmd {
    Get(usize),
    Set(usize, Vec<u8>),
    SetNx(usize, Vec<u8>),
    SetXx(usize, Vec<u8>),
    GetSet(usize, Vec<u8>),
    Del(usize),
    Exists(usize),
    Incr(usize, i64),
    Append(usize, Vec<u8>),
    Strlen(usize),
    /// Up to 6 keys: more than `INLINE_KEYS` is a barrier.
    DelMany(Vec<usize>),
    ExistsMany(Vec<usize>),
    FlushAll,
}

impl Cmd {
    fn keys(&self) -> Vec<usize> {
        match self {
            Cmd::Get(k)
            | Cmd::Set(k, _)
            | Cmd::SetNx(k, _)
            | Cmd::SetXx(k, _)
            | Cmd::GetSet(k, _)
            | Cmd::Del(k)
            | Cmd::Exists(k)
            | Cmd::Incr(k, _)
            | Cmd::Append(k, _)
            | Cmd::Strlen(k) => vec![*k],
            Cmd::DelMany(ks) | Cmd::ExistsMany(ks) => ks.clone(),
            Cmd::FlushAll => vec![],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum R {
    Ok,
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    Err(KvError),
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The reply of `c` run alone on `m` (Redis's rules).
fn model(m: &mut Model, c: &Cmd) -> R {
    let int = |m: &Model, k: &[u8], d: i64| -> Result<i64, KvError> {
        let cur = match m.get(k) {
            None => 0,
            Some(v) => resp::parse_i64(v).ok_or(KvError::NotInteger)?,
        };
        cur.checked_add(d).ok_or(KvError::Overflow)
    };
    match c {
        Cmd::Get(k) => m.get(&key(*k)).map_or(R::Nil, |v| R::Bytes(v.clone())),
        Cmd::Set(k, v) => {
            m.insert(key(*k), v.clone());
            R::Ok
        }
        Cmd::SetNx(k, v) | Cmd::SetXx(k, v) => {
            let exists = m.contains_key(&key(*k));
            if exists == matches!(c, Cmd::SetXx(..)) {
                m.insert(key(*k), v.clone());
                R::Ok
            } else {
                R::Nil
            }
        }
        Cmd::GetSet(k, v) => m.insert(key(*k), v.clone()).map_or(R::Nil, R::Bytes),
        Cmd::Del(k) => R::Int(i64::from(m.remove(&key(*k)).is_some())),
        Cmd::Exists(k) => R::Int(i64::from(m.contains_key(&key(*k)))),
        Cmd::Incr(k, d) => match int(m, &key(*k), *d) {
            Ok(v) => {
                m.insert(key(*k), v.to_string().into_bytes());
                R::Int(v)
            }
            Err(e) => R::Err(e),
        },
        Cmd::Append(k, v) => {
            let e = m.entry(key(*k)).or_default();
            e.extend_from_slice(v);
            R::Int(e.len() as i64)
        }
        Cmd::Strlen(k) => R::Int(m.get(&key(*k)).map_or(0, |v| v.len() as i64)),
        Cmd::DelMany(ks) => R::Int(ks.iter().filter(|k| m.remove(&key(**k)).is_some()).count() as i64),
        Cmd::ExistsMany(ks) => R::Int(ks.iter().filter(|k| m.contains_key(&key(**k))).count() as i64),
        Cmd::FlushAll => {
            m.clear();
            R::Ok
        }
    }
}

fn owned(o: Outcome<'_, std::convert::Infallible>) -> R {
    match o {
        Outcome::Ok => R::Ok,
        Outcome::Nil => R::Nil,
        Outcome::Int(v) => R::Int(v),
        Outcome::Value(v) => R::Bytes(v.as_slice().to_vec()),
        Outcome::Old(v) => R::Bytes(v.as_slice().to_vec()),
        Outcome::Bytes(b) => R::Bytes(b.to_vec()),
        Outcome::Err(exec::Error::Kv(e)) => R::Err(e),
        Outcome::Err(exec::Error::Log(i)) => match i {},
    }
}

/// One command in the system under test.
struct Req {
    cmd: Cmd,
    /// Table states read so far, by key position.
    states: Vec<Option<Option<Vec<u8>>>>,
    ticket: Option<Ticket>,
}

/// The system under test: memtables over `base` (the tables: key -> value, or `None` for a tombstone), a sequencer of
/// `slots`, reads completing when the schedule says.
struct Sut {
    mem: Memtables,
    base: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    seq: Sequencer<usize>,
    reqs: Vec<Req>,
    results: Vec<Option<R>>,
    /// Reads in flight: (request, key position).
    reads: Vec<(usize, usize)>,
    /// Commands that ran synchronously while others were active (the per-key concurrency the check is about).
    overtakes: usize,
}

impl Sut {
    fn hashes(cmd: &Cmd) -> Vec<u64> {
        cmd.keys().iter().map(|k| h(&key(*k))).collect()
    }

    /// Runs request `id` once: `Ok(true)` if done, `Ok(false)` if it asked for a read (now in flight); `Err(Full)` if
    /// it needed a slot to hold its keys and none was free (nothing changed).
    fn run(&mut self, id: usize) -> Result<bool, Full> {
        let req = &self.reqs[id];
        let names: Vec<Vec<u8>> = req.cmd.keys().iter().map(|k| key(*k)).collect();
        let list: Vec<(u64, &[u8])> = names.iter().map(|k| (h(k), &k[..])).collect();
        let states: Vec<Option<TableState<'_>>> = req
            .states
            .iter()
            .map(|s| s.as_ref().map(|v| v.as_deref().map_or(TableState::Absent, TableState::Value)))
            .collect();
        let (op, args) = match &req.cmd {
            Cmd::Get(_) => (Op::Get, Args::Key { hash: list[0].0, key: list[0].1, value: b"", n: 0 }),
            Cmd::Set(_, v) => (Op::Set, Args::Key { hash: list[0].0, key: list[0].1, value: v, n: 0 }),
            Cmd::SetNx(_, v) => (Op::SetNx, Args::Key { hash: list[0].0, key: list[0].1, value: v, n: 0 }),
            Cmd::SetXx(_, v) => (Op::SetXx, Args::Key { hash: list[0].0, key: list[0].1, value: v, n: 0 }),
            Cmd::GetSet(_, v) => (Op::GetSet, Args::Key { hash: list[0].0, key: list[0].1, value: v, n: 0 }),
            Cmd::Del(_) => (Op::Del, Args::Key { hash: list[0].0, key: list[0].1, value: b"", n: 0 }),
            Cmd::Exists(_) => (Op::Exists, Args::Key { hash: list[0].0, key: list[0].1, value: b"", n: 0 }),
            Cmd::Incr(_, d) => (Op::IncrBy, Args::Key { hash: list[0].0, key: list[0].1, value: b"", n: *d }),
            Cmd::Append(_, v) => (Op::Append, Args::Key { hash: list[0].0, key: list[0].1, value: v, n: 0 }),
            Cmd::Strlen(_) => (Op::Strlen, Args::Key { hash: list[0].0, key: list[0].1, value: b"", n: 0 }),
            Cmd::DelMany(_) => (Op::DelMany, Args::Keys(&list)),
            Cmd::ExistsMany(_) => (Op::ExistsMany, Args::Keys(&list)),
            Cmd::FlushAll => (Op::FlushAll, Args::None),
        };
        let mut scratch = Vec::new();
        match exec::execute::<NoLog>(&mut self.mem, None, op, args, &states, &mut scratch) {
            Exec::Done(o) => {
                self.results[id] = Some(owned(o));
                if let Some(t) = self.reqs[id].ticket.take() {
                    self.seq.finish(t);
                } else if !self.seq.is_idle() {
                    self.overtakes += 1;
                }
                Ok(true)
            }
            Exec::Read(i) => {
                assert!(self.reqs[id].states[i].is_none(), "a key asked for twice");
                if self.reqs[id].ticket.is_none() {
                    let hs = Self::hashes(&self.reqs[id].cmd);
                    let keys = if hs.len() == 1 { Keys::One(hs[0]) } else { Keys::Many(&hs) };
                    self.reqs[id].ticket = Some(self.seq.hold(keys, id)?);
                }
                self.reads.push((id, i));
                Ok(false)
            }
            Exec::Scan => unreachable!("no DBSIZE here"),
        }
    }

    /// Runs every command the sequencer releases.
    fn drain(&mut self) {
        while let Some((t, id)) = self.seq.next_ready() {
            self.reqs[id].ticket = Some(t);
            self.run(id).expect("a released command holds its slot");
        }
    }

    /// Command `id` arrives; `Err(Full)`: back-pressure (it did not arrive).
    fn arrive(&mut self, id: usize) -> Result<(), Full> {
        let hs = Self::hashes(&self.reqs[id].cmd);
        let keys = match hs.len() {
            0 => Keys::All,
            1 => Keys::One(hs[0]),
            _ => Keys::Many(&hs),
        };
        match self.seq.admit(keys, id)? {
            Admit::Run => {
                self.run(id)?;
            }
            Admit::Wait(t) => self.reqs[id].ticket = Some(t),
        }
        Ok(())
    }

    /// Read `n` (of those in flight) completes.
    fn complete(&mut self, n: usize) {
        let (id, i) = self.reads.swap_remove(n);
        let k = key(self.reqs[id].cmd.keys()[i]);
        self.reqs[id].states[i] = Some(self.base.get(&k).cloned().flatten());
        let done = self.run(id).expect("a held command keeps its slot");
        if done {
            self.drain();
        }
    }
}

/// Runs `cmds` over tables `base` with a sequencer of `slots`; `choices` picks, at each event, an arrival or which
/// read completes. Checks every reply against the model run in arrival order.
fn check(base: &BTreeMap<Vec<u8>, Option<Vec<u8>>>, cmds: &[Cmd], slots: usize, choices: &[u16]) -> usize {
    let mut mem = Memtables::new(1 << 30);
    mem.set_tables(true);
    let mut sut = Sut {
        mem,
        base: base.clone(),
        seq: Sequencer::new(slots).unwrap(),
        reqs: cmds
            .iter()
            .map(|c| Req { cmd: c.clone(), states: vec![None; c.keys().len().max(1)], ticket: None })
            .collect(),
        results: vec![None; cmds.len()],
        reads: Vec::new(),
        overtakes: 0,
    };
    let mut next = 0;
    let mut choice = choices.iter().copied().cycle();
    let mut order = VecDeque::new();
    let mut guard = 0;
    while next < cmds.len() || !sut.reads.is_empty() {
        guard += 1;
        assert!(guard < 100_000, "no progress");
        let c = usize::from(choice.next().unwrap_or(0));
        let arrive = next < cmds.len() && (sut.reads.is_empty() || c % 3 != 0);
        if arrive && sut.arrive(next).is_ok() {
            order.push_back(next);
            next += 1;
        } else if !sut.reads.is_empty() {
            let n = c % sut.reads.len();
            sut.complete(n);
        } else {
            panic!("back-pressure with no read in flight");
        }
    }
    assert!(sut.seq.is_idle(), "every command finished");
    // The model: arrival order.
    let mut m: Model = base.iter().filter_map(|(k, v)| Some((k.clone(), v.clone()?))).collect();
    for id in order {
        let want = model(&mut m, &cmds[id]);
        assert_eq!(sut.results[id].as_ref(), Some(&want), "command {id} {:?}", cmds[id]);
    }
    sut.overtakes
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        (-3i64..3).prop_map(|v| v.to_string().into_bytes()),
        proptest::collection::vec(b'a'..b'e', 0..4),
        Just(b"9223372036854775807".to_vec()),
    ]
}

fn cmd() -> impl Strategy<Value = Cmd> {
    let k = 0..KEYS;
    prop_oneof![
        4 => k.clone().prop_map(Cmd::Get),
        2 => (k.clone(), value()).prop_map(|(k, v)| Cmd::Set(k, v)),
        1 => (k.clone(), value()).prop_map(|(k, v)| Cmd::SetNx(k, v)),
        1 => (k.clone(), value()).prop_map(|(k, v)| Cmd::SetXx(k, v)),
        1 => (k.clone(), value()).prop_map(|(k, v)| Cmd::GetSet(k, v)),
        2 => k.clone().prop_map(Cmd::Del),
        1 => k.clone().prop_map(Cmd::Exists),
        2 => (k.clone(), prop_oneof![Just(1i64), Just(-1), Just(i64::MAX)]).prop_map(|(k, d)| Cmd::Incr(k, d)),
        2 => (k.clone(), value()).prop_map(|(k, v)| Cmd::Append(k, v)),
        1 => k.clone().prop_map(Cmd::Strlen),
        1 => proptest::collection::vec(k.clone(), 1..7).prop_map(Cmd::DelMany),
        1 => proptest::collection::vec(k, 1..7).prop_map(Cmd::ExistsMany),
        1 => Just(Cmd::FlushAll),
    ]
}

fn base() -> impl Strategy<Value = BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
    proptest::collection::btree_map((0..KEYS).prop_map(key), proptest::option::of(value()), 0..=KEYS)
}

// Proptest's file persistence is not available under miri.
#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The acceptance check: random commands over few keys, reads completing in random order, replies equal to the
    /// sequential model in arrival order.
    #[test]
    fn replies_equal_the_sequential_model(
        base in base(),
        cmds in proptest::collection::vec(cmd(), 1..60),
        slots in 1usize..10,
        choices in proptest::collection::vec(any::<u16>(), 1..200),
    ) {
        check(&base, &cmds, slots, &choices);
    }
}

/// A fixed pseudo-random run of the same check (the one miri runs), that must see commands overtake others.
#[test]
fn ordering_fixed_runs() {
    let (runs, len) = if cfg!(miri) { (3, 30) } else { (200, 80) };
    let mut rng = Rng(42);
    let mut overtakes = 0;
    for _ in 0..runs {
        let mut base = BTreeMap::new();
        for k in 0..KEYS {
            match rng.below(3) {
                0 => {}
                1 => {
                    base.insert(key(k), None);
                }
                _ => {
                    base.insert(key(k), Some(rng.below(5).to_string().into_bytes()));
                }
            }
        }
        let v = |rng: &mut Rng| rng.below(4).to_string().into_bytes();
        let cmds: Vec<Cmd> = (0..len)
            .map(|_| {
                let k = rng.below(KEYS as u64) as usize;
                match rng.below(12) {
                    0 | 1 => Cmd::Get(k),
                    2 => Cmd::Set(k, v(&mut rng)),
                    3 => Cmd::SetNx(k, v(&mut rng)),
                    4 => Cmd::GetSet(k, v(&mut rng)),
                    5 => Cmd::Del(k),
                    6 => Cmd::Incr(k, 1),
                    7 => Cmd::Append(k, v(&mut rng)),
                    8 => Cmd::Strlen(k),
                    9 => Cmd::DelMany((0..=rng.below(5)).map(|_| rng.below(KEYS as u64) as usize).collect()),
                    10 => Cmd::ExistsMany((0..=rng.below(5)).map(|_| rng.below(KEYS as u64) as usize).collect()),
                    _ => Cmd::SetXx(k, v(&mut rng)),
                }
            })
            .collect();
        let choices: Vec<u16> = (0..100).map(|_| rng.next() as u16).collect();
        overtakes += check(&base, &cmds, 1 + rng.below(8) as usize, &choices);
    }
    assert!(overtakes > 0, "no command ever ran past a pending read: the check is vacuous");
}
