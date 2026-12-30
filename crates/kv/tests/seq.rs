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
    seq::{Admit, Full, INLINE_KEYS, KEEP_KEYS, Keys, Sequencer, Ticket},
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
    let Ok(Admit::Wait(big)) = s.admit(Keys::Many(&many), 3) else { panic!("a wide command waits behind a barrier") };
    assert_eq!(s.next_ready(), None);
    s.finish(a);
    assert_eq!(s.next_ready(), Some((all, 1)));
    assert_eq!(s.next_ready(), None);
    s.finish(all);
    // The wide command shares no key with the one on key 2: both run.
    assert_eq!(s.next_ready(), Some((other, 2)));
    assert_eq!(s.next_ready(), Some((big, 3)), "more than INLINE_KEYS keys is no barrier");
    s.finish(other);
    s.finish(big);
    assert!(s.is_idle());
    // INLINE_KEYS keys are tracked one by one.
    let few: Vec<u64> = (20..20 + INLINE_KEYS as u64).collect();
    let t = s.hold(Keys::Many(&few), 4).unwrap();
    assert!(s.conflicts(Keys::One(20 + INLINE_KEYS as u64 - 1)) && !s.conflicts(Keys::One(99)));
    s.finish(t);
}

/// More keys released before `next_ready` than it keeps (`4 * KEEP_KEYS`): it rechecks every waiting command, so the
/// ones behind the released commands still come out, earliest first; a waiting command behind a released one with no
/// keys at all (a barrier waits for those too) comes out as well.
#[test]
fn many_released_keys_and_keyless_releases_still_wake_their_waiters() {
    let mut s: Sequencer<u32> = Sequencer::new(8).unwrap();
    let wide: Vec<u64> = (0..5 * KEEP_KEYS as u64).collect();
    let a = s.hold(Keys::Many(&wide), 0).unwrap();
    let b = s.hold(Keys::Many(&[10_000]), 1).unwrap();
    assert!(matches!(s.admit(Keys::One(7), 2), Ok(Admit::Wait(_))));
    assert!(matches!(s.admit(Keys::Many(&[10_000, 3]), 3), Ok(Admit::Wait(_))));
    s.finish(a);
    // 7 is free now; [10000, 3] still waits for b.
    assert!(matches!(s.next_ready(), Some((_, 2))));
    assert_eq!(s.next_ready(), None);
    s.finish(b);
    assert!(matches!(s.next_ready(), Some((_, 3))));
    assert_eq!(s.next_ready(), None);
    // A keyless command held, a barrier behind it.
    let mut s: Sequencer<u32> = Sequencer::new(4).unwrap();
    let k = s.hold(Keys::Many(&[]), 0).unwrap();
    assert!(matches!(s.admit(Keys::All, 1), Ok(Admit::Wait(_))));
    assert_eq!(s.next_ready(), None);
    s.finish(k);
    assert!(matches!(s.next_ready(), Some((_, 1))));
    assert_eq!(s.next_ready(), None);
}

/// A command over many keys (in any order, with repeats) holds exactly those keys: commands on others run, commands
/// on any of them wait, a wide command overlapping it in one key waits, one beside it does not; past `KEEP_KEYS` keys
/// too, and slots reused after a wide command track small ones exactly again.
#[test]
fn wide_commands_hold_exactly_their_keys() {
    let mut s: Sequencer<u32> = Sequencer::new(4).unwrap();
    for n in [INLINE_KEYS + 1, 40, KEEP_KEYS + 7, 1024] {
        // Odd keys from 1, reversed, every one twice.
        let keys: Vec<u64> = (0..n as u64).rev().flat_map(|i| [2 * i + 1, 2 * i + 1]).collect();
        let t = s.hold(Keys::Many(&keys), 0).unwrap();
        for k in 0..2 * n as u64 + 4 {
            let held = k % 2 == 1 && k < 2 * n as u64;
            assert_eq!(s.conflicts(Keys::One(k)), held, "{n} keys: key {k}");
        }
        let evens: Vec<u64> = (0..n as u64 + 3).map(|i| 2 * i).collect();
        assert!(!s.conflicts(Keys::Many(&evens)), "{n} keys: a wide command beside it");
        let mut one_shared = evens.clone();
        one_shared.push(2 * (n as u64 / 2) + 1);
        assert!(s.conflicts(Keys::Many(&one_shared)), "{n} keys: a wide command sharing one key");
        assert_eq!(s.admit(Keys::Many(&evens), 1), Ok(Admit::Run));
        let Ok(Admit::Wait(w)) = s.admit(Keys::Many(&one_shared), 2) else { panic!("{n} keys") };
        // A single-key command behind the waiting wide one, on a key only it has: waits for it (arrival order).
        let Ok(Admit::Wait(after)) = s.admit(Keys::One(0), 3) else { panic!("{n} keys") };
        assert_eq!(s.next_ready(), None);
        s.finish(t);
        assert_eq!(s.next_ready(), Some((w, 2)));
        assert_eq!(s.next_ready(), None);
        s.finish(w);
        assert_eq!(s.next_ready(), Some((after, 3)));
        s.finish(after);
        assert!(s.is_idle());
        // The slots that held wide commands hold one key exactly again.
        let t = s.hold(Keys::One(5), 4).unwrap();
        assert!(s.conflicts(Keys::One(5)) && !s.conflicts(Keys::One(3)));
        s.finish(t);
    }
    // An empty key list holds nothing.
    let t = s.hold(Keys::Many(&[]), 5).unwrap();
    assert!(!s.conflicts(Keys::One(1)) && s.conflicts(Keys::All));
    s.finish(t);
    assert!(s.is_idle());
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
// The sequencer against a model of its rule

/// One step of the rule check.
#[derive(Clone, Debug)]
enum Step {
    /// A command arrives over these keys (`None`: every key); `hold`: if told to run, it holds its keys (a read, or a
    /// part kept until its release), else it is done at once.
    Arrive(Option<Vec<u64>>, bool),
    /// The `n`th active command (of those registered) finishes.
    Finish(usize),
    /// The `n`th registered command is withdrawn.
    Cancel(usize),
}

/// A registered command of the model: arrival number, keys (`None`: every key), active.
struct Reg {
    seq: u64,
    keys: Option<Vec<u64>>,
    active: bool,
    ticket: Ticket,
}

fn model_overlap(a: &Option<Vec<u64>>, b: &Option<Vec<u64>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.iter().any(|k| b.contains(k)),
        _ => true,
    }
}

/// Runs `steps` on a sequencer of `slots` and on the model (the rule of the module docs, over plain key lists),
/// comparing every decision; after each step every released command comes out, earliest first.
fn rule_check(slots: usize, steps: &[Step]) {
    let mut s: Sequencer<u64> = Sequencer::new(slots).unwrap();
    let mut regs: Vec<Reg> = Vec::new();
    let mut next = 0u64;
    for step in steps {
        match step {
            Step::Arrive(keys, hold) => {
                let seq = next;
                next += 1;
                let k = match keys {
                    None => Keys::All,
                    Some(ks) if ks.len() == 1 => Keys::One(ks[0]),
                    Some(ks) => Keys::Many(ks),
                };
                let conflict = regs.iter().any(|r| model_overlap(&r.keys, keys));
                assert_eq!(s.conflicts(k), conflict, "conflicts of {keys:?}");
                match s.admit(k, seq) {
                    Ok(Admit::Run) => {
                        assert!(!conflict, "{keys:?} ran past a registered command");
                        if *hold {
                            match s.hold(k, seq) {
                                Ok(t) => regs.push(Reg { seq, keys: keys.clone(), active: true, ticket: t }),
                                Err(Full) => assert_eq!(regs.len(), slots, "Full with a free slot"),
                            }
                        }
                    }
                    Ok(Admit::Wait(t)) => {
                        assert!(conflict, "{keys:?} waited for nothing");
                        regs.push(Reg { seq, keys: keys.clone(), active: false, ticket: t });
                    }
                    Err(Full) => assert!(conflict && regs.len() == slots, "Full with a free slot"),
                }
            }
            Step::Finish(n) => {
                let active: Vec<usize> = (0..regs.len()).filter(|&i| regs[i].active).collect();
                if active.is_empty() {
                    continue;
                }
                let r = regs.remove(active[n % active.len()]);
                s.finish(r.ticket);
                // Twice: stale.
                s.finish(r.ticket);
            }
            Step::Cancel(n) => {
                if regs.is_empty() {
                    continue;
                }
                let r = regs.remove(n % regs.len());
                s.cancel(r.ticket);
                s.cancel(r.ticket);
            }
        }
        // Released: the earliest waiting one no earlier registered one overlaps, again and again.
        loop {
            let want = (0..regs.len())
                .filter(|&i| !regs[i].active)
                .find(|&i| !regs.iter().any(|u| u.seq < regs[i].seq && model_overlap(&u.keys, &regs[i].keys)));
            let got = s.next_ready();
            match want {
                None => {
                    assert_eq!(got, None, "released with an earlier overlapping command registered");
                    break;
                }
                Some(i) => {
                    assert_eq!(got, Some((regs[i].ticket, regs[i].seq)), "the wrong command came out");
                    regs[i].active = true;
                }
            }
        }
        assert_eq!(s.len(), regs.len());
        assert_eq!(s.is_idle(), regs.is_empty());
    }
}

#[cfg(not(miri))]
fn step() -> impl Strategy<Value = Step> {
    // 24 keys: wide commands (up to 12, past INLINE_KEYS) share some keys and miss others.
    let keys = proptest::collection::vec(0u64..24, 0..13);
    prop_oneof![
        6 => (keys, any::<bool>()).prop_map(|(k, h)| Step::Arrive(Some(k), h)),
        1 => any::<bool>().prop_map(|h| Step::Arrive(None, h)),
        4 => any::<usize>().prop_map(Step::Finish),
        1 => any::<usize>().prop_map(Step::Cancel),
    ]
}

#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Every decision (run, wait, full, the order of releases) equals the model's, for commands over many keys and
    /// holds that end in any order.
    #[test]
    fn decisions_equal_the_rule(slots in 1usize..12, steps in proptest::collection::vec(step(), 1..120)) {
        rule_check(slots, &steps);
    }
}

/// A fixed pseudo-random run of the rule check (the one miri runs).
#[test]
fn rule_fixed_runs() {
    let (runs, len) = if cfg!(miri) { (4, 40) } else { (200, 150) };
    let mut rng = Rng(7);
    for _ in 0..runs {
        let steps: Vec<Step> = (0..len)
            .map(|_| match rng.below(12) {
                0..=6 => {
                    let n = rng.below(13) as usize;
                    Step::Arrive(Some((0..n).map(|_| rng.below(24)).collect()), rng.below(2) == 0)
                }
                7 => Step::Arrive(None, rng.below(2) == 0),
                8..=10 => Step::Finish(rng.next() as usize),
                _ => Step::Cancel(rng.next() as usize),
            })
            .collect();
        rule_check(1 + rng.below(10) as usize, &steps);
    }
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
    /// Up to 6 keys (more than `INLINE_KEYS`: still tracked one by one).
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
            Exec::Scan | Exec::Gather => unreachable!("no DBSIZE here"),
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
