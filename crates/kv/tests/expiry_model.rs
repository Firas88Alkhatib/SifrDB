//! Expiry against a model (ADR 0013): random commands with expiries under a clock that moves on, through a real log
//! into real tables, with freezes, flushes through [`Memtables::to_table`], compactions whose rule asks
//! [`Memtables::has_entry`] (commands run between the steps of both), FLUSHALL (whose tables go only once its record
//! is durable; it abandons a running flush and makes a running compaction stale, as in the kernel) and crashes at any
//! of these steps that lose the log's unwritten tail. Every reply must be the model's, the newest copy of a live key
//! must hold the model's value and expiry, and after a restart every key is as the model had it at the last durable
//! record: the state is a prefix of what was done, and no dropped value was still needed. The clock goes on across
//! restarts, and also between a command's table read and its second run, as the ADR has it.
//!
//! The model knows nothing of copies, records or tables: a map from key to value and expiry, judged when read.

#![cfg(not(miri))]

mod common;

use std::{cell::Cell, collections::BTreeMap, rc::Rc};

use common::{Disk, Lsm, Rng, WAL_BATCH, config, h};
use kv::{
    KvError, Log, Memtables, Store,
    exec::{self, Args, Error, Exec, KeyList, Op, Outcome, TableState},
    gather::{GatherError, Reads, gather},
    mem::{FlushEntry, FreezeError, MAX_FROZEN},
    redo::ReplayError,
};
use lsm::{
    Checkpoint, CommitError, CompactError, CompactStep, Compaction, ExpiryRule, Flush, FlushError, Io, Lookup, Resolved,
};
use proptest::prelude::*;

type Val = (Vec<u8>, u64);
type Model = BTreeMap<Vec<u8>, Val>;

const NKEYS: u64 = 10;

fn key(i: u64) -> Vec<u8> {
    format!("k{i}").into_bytes()
}

fn is_live(v: &Val, now: u64) -> bool {
    v.1 == 0 || now < v.1
}

struct WalLog<'a>(&'a mut wal::Writer<Vec<u8>>);

impl Log for WalLog<'_> {
    type Error = wal::AppendError;
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, wal::AppendError> {
        self.0.append_parts(parts)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum R {
    Ok,
    Nil,
    Int(i64),
    Bytes(Vec<u8>),
    NotInteger,
}

/// What a run went through: named counters, summed over runs (a test asserts that all of them were reached).
macro_rules! counts {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        #[derive(Clone, Copy, Debug, Default)]
        struct Counts { $($(#[$doc])* $name: u64,)* }

        impl Counts {
            fn add(&mut self, c: &Counts) {
                $(self.$name += c.$name;)*
            }

            fn all(&self) -> Vec<(&'static str, u64)> {
                vec![$((stringify!($name), self.$name)),*]
            }
        }
    };
}

counts! {
    restarts,
    /// A restart that lost records.
    lost_tail,
    flushes,
    /// Expired values a flush, or a compaction, dropped; and those a flush kept for a newer entry.
    flush_dropped,
    flush_kept,
    compact_dropped,
    compactions,
    /// A restart in the middle of a flush, of a compaction.
    crashed_flushing,
    crashed_compacting,
    removals,
    /// A FLUSHALL while a flush ran (abandoned; or too late: committed first), while a compaction ran.
    flushall_flushing,
    flushall_too_late,
    flushall_compacting,
    /// A compaction that a removal made stale.
    stale,
    /// Expired values a compaction kept only because a FLUSHALL waited.
    kept_waiting,
    /// A restart while a FLUSHALL waited: its record durable, or lost (the old keys come back).
    crashed_waiting,
    crashed_waiting_lost,
    replayed_expire,
    replayed_append,
    /// A replayed relative record whose base, in a table, had expired by then: what the drop rule protects.
    replayed_dead_base,
    expired_reads,
    /// A value read from the tables alive that had expired when the command ran again with it.
    expired_after_read,
    mget_expired_after_read,
    scans,
}

/// A flush under way.
struct Flushing {
    flush: Flush,
    /// The store being flushed.
    store: Rc<Store>,
    /// The store's entries in key order: hash, key, value.
    entries: Vec<(u64, Vec<u8>, Option<Val>)>,
    /// The next one to add.
    at: usize,
    cp: Checkpoint,
    /// Entries with an expiry the plan allows for, and those written.
    expiring: (u64, u64),
    /// Every entry is in: it goes on to its commit, whatever happens to its store.
    finished: bool,
    /// A FLUSHALL dropped its store after that.
    stale: bool,
}

struct Sim {
    lsm: Lsm,
    mem: Memtables,
    /// Per frozen store: where the log is replayed from once its table is in.
    cps: Vec<Checkpoint>,
    now: u64,
    model: Model,
    /// The model after every record, by LSN.
    history: Vec<(u64, Model)>,
    /// A FLUSHALL waits for its record to be durable and then for the tables to go.
    waiting: bool,
    /// The LSN of the FLUSHALL that waits.
    flushall: u64,
    running: Option<Compaction>,
    flushing: Option<Flushing>,
    /// Lets time pass and work go on between a table read and the command's second run (`None`: not).
    jitter: Option<Rng>,
    counts: Counts,
}

/// A failed assertion unwinds through here: a flush or a compaction that still runs would panic when dropped, and abort
/// the test without its message.
impl Drop for Sim {
    fn drop(&mut self) {
        std::mem::forget(self.running.take());
        std::mem::forget(self.flushing.take().map(|f| f.flush));
    }
}

struct Rule<'a> {
    now: u64,
    mem: &'a Memtables,
    waiting: bool,
    /// Values kept only because a FLUSHALL waits.
    kept: Cell<u64>,
}

impl ExpiryRule for Rule<'_> {
    fn now(&self) -> u64 {
        self.now
    }
    fn may_drop(&self, key: &[u8]) -> bool {
        let free = !self.mem.has_entry(h(key), key);
        self.kept.set(self.kept.get() + u64::from(self.waiting && free));
        !self.waiting && free
    }
}

impl Sim {
    fn new() -> Sim {
        Sim {
            lsm: Lsm::new(),
            mem: Memtables::new(1 << 20),
            cps: Vec::new(),
            now: 1_000,
            model: Model::new(),
            history: vec![(0, Model::new())],
            waiting: false,
            flushall: 0,
            running: None,
            flushing: None,
            jitter: None,
            counts: Counts::default(),
        }
    }

    /// The key's newest copy in the tables, unjudged.
    fn table(&self, key: &[u8]) -> Option<Option<Val>> {
        let mut g = self.lsm.engine.get(key);
        loop {
            match g.step() {
                lsm::GetStep::Absent => return None,
                lsm::GetStep::Read { lba, blocks } => {
                    let bytes = self.lsm.disk.read_vec(lba, blocks);
                    match g.feed(&bytes).unwrap() {
                        None => {}
                        Some(lsm::Found::Deleted) => return Some(None),
                        Some(lsm::Found::Value { data, expiry }) => return Some(Some((data.to_vec(), expiry))),
                    }
                }
            }
        }
    }

    fn state(v: &Option<Option<Val>>) -> TableState<'_> {
        match v {
            None => TableState::Absent,
            Some(None) => TableState::Deleted,
            Some(Some((data, expiry))) => TableState::Value { data, expiry: *expiry },
        }
    }

    /// The newest copy of the key, wherever it is, unjudged (`Some(None)`: a tombstone).
    fn newest(&self, key: &[u8]) -> Option<Option<Val>> {
        for s in [self.mem.active()].into_iter().chain(self.mem.frozen().iter().rev().map(|f| &**f)) {
            match s.lookup(h(key), key) {
                kv::Found::Value(v) => return Some(Some((v.as_slice().to_vec(), v.expiry()))),
                kv::Found::Tombstone => return Some(None),
                kv::Found::Missing => {}
            }
        }
        if self.mem.has_older() { self.table(key) } else { None }
    }

    /// What is stored for the key says what the model does: the value and its expiry, or nothing alive.
    fn check_newest(&self, key: &[u8]) {
        let got = self.newest(key).flatten().filter(|v| is_live(v, self.now));
        let want = self.model.get(key).filter(|v| is_live(v, self.now));
        assert_eq!(got.as_ref(), want, "the newest copy of {key:?} at {}", self.now);
    }

    /// The charge and the tombstone count of every store are what its entries say.
    fn check_accounts(&self) {
        for s in [self.mem.active()].into_iter().chain(self.mem.frozen().iter().map(|f| &**f)) {
            assert_eq!(s.used(), s.charged());
            assert_eq!(s.tombstones(), s.iter_all().filter(|(_, v)| v.is_none()).count());
        }
    }

    /// Between a table read and what is done with it: time passes, a flush or a compaction goes on.
    fn pause(&mut self) {
        let Some(rng) = &mut self.jitter else { return };
        let (what, n) = (rng.below(6), rng.below(12));
        match what {
            0 | 1 => self.now += n,
            2 => self.compact(n as usize),
            3 => self.flush_steps(n as usize, 1),
            _ => {}
        }
    }

    /// Runs a command and compares its reply with the model's, answering its reads from the tables and making room in
    /// the log when it is full; notes the model's state for the record it logged.
    fn exec(&mut self, op: Op, keys: &[Vec<u8>], value: &[u8], n: i64, expiry: u64) -> R {
        let list: Vec<(u64, &[u8])> = keys.iter().map(|k| (h(k), &k[..])).collect();
        let pairs: Vec<(u64, &[u8], &[u8])> = keys.iter().map(|k| (h(k), &k[..], value)).collect();
        let args = match op {
            Op::DelMany | Op::ExistsMany | Op::NoneExist => Args::Keys(&list),
            Op::MSet | Op::MSetNx => Args::Pairs(&pairs),
            Op::FlushAll => Args::None,
            _ => Args::Key { hash: list[0].0, key: list[0].1, value, n, expiry },
        };
        let mut read: Vec<Option<Option<Option<Val>>>> = vec![None; keys.len()];
        loop {
            let known: Vec<Option<TableState<'_>>> = read.iter().map(|r| r.as_ref().map(Sim::state)).collect();
            let before = self.lsm.wal.next_lsn();
            let mut log = WalLog(&mut self.lsm.wal);
            let r = match exec::execute(&mut self.mem, Some(&mut log), op, args, &known, self.now, &mut Vec::new()) {
                Exec::Read(i) => {
                    assert!(known[i].is_none(), "{op:?}: key {i} read twice");
                    drop(known);
                    assert!(!self.waiting, "nothing older exists after a FLUSHALL");
                    read[i] = Some(self.table(&keys[i]));
                    let alive = |s: &Sim| read[i].iter().flatten().flatten().any(|v| is_live(v, s.now));
                    let was = alive(self);
                    self.pause();
                    self.counts.expired_after_read += u64::from(was && !alive(self));
                    continue;
                }
                Exec::Done(o) => match o {
                    Outcome::Ok => R::Ok,
                    Outcome::Nil => R::Nil,
                    Outcome::Int(n) => R::Int(n),
                    Outcome::Value(v) => R::Bytes(v.as_slice().to_vec()),
                    Outcome::Old(v) => R::Bytes(v.as_slice().to_vec()),
                    Outcome::Bytes(b) => R::Bytes(b.to_vec()),
                    Outcome::Err(Error::Kv(KvError::NotInteger)) => R::NotInteger,
                    Outcome::Err(Error::Log(wal::AppendError::BatchFull)) => {
                        self.lsm.commit_log();
                        continue;
                    }
                    Outcome::Err(Error::Log(wal::AppendError::NeedsFlush)) => {
                        // Room in the log: everything goes to tables. What was read is read again.
                        self.freeze();
                        self.flush_all_frozen();
                        read.iter_mut().for_each(|r| *r = None);
                        continue;
                    }
                    e => panic!("{op:?}: {e:?}"),
                },
                e => panic!("{op:?}: {e:?}"),
            };
            let logged = self.lsm.wal.next_lsn() - before;
            assert!(logged <= 1);
            let was = self.model.clone();
            let want = self.apply(op, keys, value, n, expiry);
            assert_eq!(r, want, "{op:?} of {keys:?}, expiry {expiry} at {}", self.now);
            assert!(logged == 1 || self.model == was, "{op:?} changed the model and logged nothing");
            if logged == 1 {
                self.history.push((before, self.model.clone()));
            }
            if self.mem.take_tables_dropped() {
                self.cps.clear();
                self.waiting = true;
                self.flushall = before;
                self.counts.flushall_compacting += u64::from(self.running.is_some());
                self.drop_flushing();
            }
            self.check_accounts();
            keys.iter().for_each(|k| self.check_newest(k));
            return r;
        }
    }

    /// The command on the model: its reply.
    fn apply(&mut self, op: Op, keys: &[Vec<u8>], value: &[u8], n: i64, expiry: u64) -> R {
        let now = self.now;
        let m = &mut self.model;
        let live = |m: &Model, k: &Vec<u8>| m.get(k).filter(|v| is_live(v, now)).cloned();
        let int = |b: bool| R::Int(i64::from(b));
        if op == Op::FlushAll {
            m.clear();
            return R::Ok;
        }
        let k = &keys[0];
        let old = live(m, k);
        self.counts.expired_reads += u64::from(old.is_none() && m.contains_key(k));
        match op {
            Op::Get => old.map_or(R::Nil, |v| R::Bytes(v.0)),
            Op::Exists => int(old.is_some()),
            Op::Strlen => R::Int(old.map_or(0, |v| v.0.len() as i64)),
            Op::Set | Op::SetNx | Op::SetXx => {
                if (op == Op::SetNx && old.is_some()) || (op == Op::SetXx && old.is_none()) {
                    return R::Nil;
                }
                if is_live(&(Vec::new(), expiry), now) {
                    m.insert(k.clone(), (value.to_vec(), expiry));
                } else if old.is_some() {
                    m.remove(k);
                }
                R::Ok
            }
            Op::GetSet => {
                m.insert(k.clone(), (value.to_vec(), 0));
                old.map_or(R::Nil, |v| R::Bytes(v.0))
            }
            Op::IncrBy => {
                let (base, e) = old.unwrap_or((b"0".to_vec(), 0));
                let Some(base) = std::str::from_utf8(&base).ok().and_then(|s| s.parse::<i64>().ok()) else {
                    return R::NotInteger;
                };
                m.insert(k.clone(), ((base + n).to_string().into_bytes(), e));
                R::Int(base + n)
            }
            Op::Append => {
                let (base, e) = old.unwrap_or_default();
                let new = [&base, value].concat();
                let len = new.len() as i64;
                m.insert(k.clone(), (new, e));
                R::Int(len)
            }
            Op::Expire => match old {
                None => R::Int(0),
                Some((_, 0)) if expiry == 0 => R::Int(0),
                Some((v, _)) => {
                    if is_live(&(Vec::new(), expiry), now) {
                        m.insert(k.clone(), (v, expiry));
                    } else {
                        m.remove(k);
                    }
                    R::Int(1)
                }
            },
            Op::Del | Op::DelMany => {
                let mut hits = 0;
                for k in keys {
                    if live(m, k).is_some() {
                        m.remove(k);
                        hits += 1;
                    }
                }
                R::Int(hits)
            }
            Op::ExistsMany => R::Int(keys.iter().filter(|k| live(m, k).is_some()).count() as i64),
            Op::NoneExist => int(keys.iter().all(|k| live(m, k).is_none())),
            Op::MSet | Op::MSetNx => {
                if op == Op::MSetNx && keys.iter().any(|k| live(m, k).is_some()) {
                    return R::Int(0);
                }
                for k in keys {
                    m.insert(k.clone(), (value.to_vec(), 0));
                }
                if op == Op::MSet { R::Ok } else { R::Int(1) }
            }
            _ => unreachable!(),
        }
    }

    /// Freezes the active store, its records durable first: its checkpoint is the log's durable end.
    fn freeze(&mut self) {
        self.remove_tables();
        if self.mem.active().entries() == 0 && self.mem.active().lsn_range().is_none() {
            return;
        }
        self.lsm.commit_log();
        match self.mem.freeze() {
            Ok(_) => self.note_checkpoint(),
            Err(FreezeError::Busy) => {}
            Err(e) => panic!("{e:?}"),
        }
    }

    fn note_checkpoint(&mut self) {
        let wal = &self.lsm.wal;
        self.cps.push(Checkpoint { position: wal.durable_position(), lsn: wal.durable_lsn() });
    }

    /// A FLUSHALL dropped the store being flushed: the flush is abandoned, unless it is on its way to its commit.
    fn drop_flushing(&mut self) {
        match self.flushing.take() {
            Some(f) if !f.finished => {
                f.flush.abandon(&mut self.lsm.engine);
                self.counts.flushall_flushing += 1;
            }
            Some(f) => {
                self.flushing = Some(Flushing { stale: true, ..f });
                self.counts.flushall_too_late += 1;
            }
            None => {}
        }
    }

    /// Begins a flush of the oldest frozen store, if there is one and no commit is in the way.
    fn begin_flush(&mut self) {
        let Some(store) = self.mem.to_flush().cloned() else { return };
        assert!(!self.waiting, "a frozen store while a FLUSHALL waits");
        let cp = self.cps[0];
        let mut order = store.flush_order().unwrap();
        while !order.step(3).unwrap() {}
        let plan = order.plan(cp).unwrap();
        let entries = order.entries().unwrap();
        let entries = entries.map(|e| match e.value {
            Lookup::Value { data, expiry } => (e.hash, e.key.to_vec(), Some((data.to_vec(), expiry))),
            Lookup::Deleted => (e.hash, e.key.to_vec(), None),
        });
        let entries = entries.collect();
        let flush = match self.lsm.engine.begin_flush(plan) {
            Ok(f) => f,
            Err(FlushError::Busy) => return self.compact(1),
            Err(e) => panic!("{e:?}"),
        };
        let expiring = (plan.expiring, 0);
        self.flushing =
            Some(Flushing { flush, store: store.clone(), entries, at: 0, cp, expiring, finished: false, stale: false });
    }

    /// Up to `steps` steps of the running flush (begins one if none runs): each writes, or judges and adds an entry,
    /// or goes on with the commit; the clock moves on by `tick` per entry.
    fn flush_steps(&mut self, steps: usize, tick: u64) {
        for _ in 0..steps {
            let Some(mut f) = self.flushing.take() else {
                self.begin_flush();
                if self.flushing.is_none() {
                    return;
                }
                continue;
            };
            let io = f.flush.io(&self.lsm.engine);
            if let Some(Io::Write { lba, bytes }) = io {
                self.lsm.disk.write(lba, bytes);
            }
            let done = if io.is_some() || f.finished {
                f.flush.io_done(&mut self.lsm.engine)
            } else if let Some((hash, key, v)) = f.entries.get(f.at) {
                let value =
                    v.as_ref().map_or(Lookup::Deleted, |(data, expiry)| Lookup::Value { data, expiry: *expiry });
                let e = FlushEntry { hash: *hash, key, value };
                let to = self.mem.to_table(&f.store, &e, self.now);
                if to != value {
                    assert_eq!(to, Lookup::Deleted);
                    assert!(value.is_expired(self.now));
                    self.counts.flush_dropped += 1;
                } else if value.is_expired(self.now) {
                    self.counts.flush_kept += 1;
                }
                f.expiring.1 += u64::from(matches!(to, Lookup::Value { expiry: 1.., .. }));
                assert!(f.expiring.1 <= f.expiring.0);
                f.flush.add(key, to).expect("add");
                f.at += 1;
                self.now += tick;
                Ok(None)
            } else {
                f.finished = true;
                f.flush.finish(&mut self.lsm.engine).map(|()| None)
            };
            match done {
                Ok(None) => self.flushing = Some(f),
                Ok(Some(_)) => {
                    self.lsm.wal.release(f.cp.position).unwrap();
                    if !f.stale {
                        self.mem.flushed();
                        self.cps.remove(0);
                    }
                    self.counts.flushes += 1;
                    return;
                }
                Err(FlushError::Commit(CommitError::Busy)) => {
                    // A compaction's commit is staged: it goes first.
                    self.flushing = Some(f);
                    self.compact(1);
                }
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// Runs the flush under way, or one of the oldest frozen store, to its end.
    fn flush(&mut self, tick: u64) {
        let target = self.counts.flushes + 1;
        for _ in 0..100_000 {
            if self.counts.flushes == target || (self.flushing.is_none() && self.mem.to_flush().is_none()) {
                return;
            }
            self.flush_steps(1, tick);
        }
        panic!("a flush that does not end");
    }

    fn flush_all_frozen(&mut self) {
        while self.mem.to_flush().is_some() {
            self.flush(0);
        }
    }

    /// The end of a FLUSHALL: its record durable, the tables removed.
    fn remove_tables(&mut self) {
        if !self.waiting {
            return;
        }
        self.lsm.commit_log();
        if self.flushing.is_some() {
            self.flush(0);
        }
        // A compaction's commit in the way goes first; one that runs on goes stale.
        let (ids, removal) = loop {
            let ids: Vec<u64> = self.lsm.engine.version().tables().iter().map(|t| t.id()).collect();
            if ids.is_empty() {
                break (ids, None);
            }
            match self.lsm.engine.begin_remove(&ids) {
                Ok(c) => break (ids, Some(c)),
                Err(CommitError::Busy) => self.compact(1),
                Err(e) => panic!("{e:?}"),
            }
        };
        if let Some(mut c) = removal {
            loop {
                if let Some(Io::Write { lba, bytes }) = c.io(&self.lsm.engine) {
                    self.lsm.disk.write(lba, bytes);
                }
                if c.io_done(&mut self.lsm.engine) {
                    break;
                }
            }
            assert!(self.lsm.engine.version().tables().iter().all(|t| !ids.contains(&t.id())));
        }
        self.waiting = false;
        self.counts.removals += 1;
    }

    /// Up to `steps` steps of the running compaction (begins one if none runs).
    fn compact(&mut self, steps: usize) {
        if self.running.is_none() {
            self.running = self.lsm.engine.begin_compaction(true).unwrap();
        }
        let Some(mut c) = self.running.take() else { return };
        for _ in 0..steps {
            let rule = Rule { now: self.now, mem: &self.mem, waiting: self.waiting, kept: Cell::new(0) };
            let step = c.step(&mut self.lsm.engine, 1, &rule);
            self.counts.kept_waiting += rule.kept.get();
            let step = match step {
                Err(CompactError::Stale) => {
                    c.abandon(&mut self.lsm.engine);
                    self.counts.stale += 1;
                    return;
                }
                step => step.unwrap(),
            };
            match step {
                CompactStep::Read { lba, blocks } => c.feed(&self.lsm.disk.read_vec(lba, blocks)).unwrap(),
                CompactStep::Io => {
                    if let Some(Io::Write { lba, bytes }) = c.io(&self.lsm.engine) {
                        self.lsm.disk.write(lba, bytes);
                    }
                    c.io_done(&mut self.lsm.engine).unwrap();
                }
                CompactStep::Yield => {}
                CompactStep::Committed(_) => {}
                CompactStep::Done(d) => {
                    self.counts.compactions += 1;
                    self.counts.compact_dropped += d.stats.expired;
                    return;
                }
            }
        }
        self.running = Some(c);
    }

    fn finish_compaction(&mut self) {
        while self.running.is_some() {
            self.compact(100);
            if self.running.is_some() && self.flushing.as_ref().is_some_and(|f| f.finished) {
                // The flush's commit may be what the compaction's waits for.
                self.flush(0);
            }
        }
    }

    /// The machine stops: what the log had not written is gone, and so is all memory. Then recovery.
    fn restart(&mut self) {
        let durable = self.lsm.wal.durable_lsn();
        self.counts.restarts += 1;
        self.counts.lost_tail += u64::from(self.history.last().unwrap().0 > durable);
        self.counts.crashed_waiting += u64::from(self.waiting && self.flushall <= durable);
        self.counts.crashed_waiting_lost += u64::from(self.waiting && self.flushall > durable);
        self.counts.crashed_compacting += u64::from(self.running.is_some());
        self.counts.crashed_flushing += u64::from(self.flushing.is_some());
        // The model as of the last durable record.
        self.history.retain(|(lsn, _)| *lsn <= durable);
        self.model = self.history.last().unwrap().1.clone();
        // A compaction and a flush stop where they are: they refuse to be dropped halfway.
        std::mem::forget(self.running.take());
        std::mem::forget(self.flushing.take().map(|f| f.flush));
        let mut disk = Disk(std::mem::take(&mut self.lsm.disk.0));
        let rec = lsm::recover(config(), WAL_BATCH, &mut disk).expect("recover");
        let mut mem = Memtables::new(1 << 20);
        mem.set_tables(!rec.engine.version().tables().is_empty());
        let (counts, now) = (&mut self.counts, self.now);
        let replayed = lsm::replay(&rec, &mut disk, |resolver, r| {
            let mut buf = vec![0; r.len()];
            r.copy_to(&mut buf);
            let (expire, append) = (buf[0] == kv::redo::EXPIRE, buf[0] == kv::redo::APPEND);
            if expire || append {
                // Its base must be there: every such record saw a live value, and nothing may drop it before.
                let k = match kv::redo::decode(&buf).unwrap() {
                    kv::redo::Redo::Expire { key, .. } | kv::redo::Redo::Append { key, .. } => key.to_vec(),
                    _ => unreachable!(),
                };
                let there = match mem.active().lookup(h(&k), &k) {
                    kv::Found::Value(_) => true,
                    kv::Found::Tombstone => false,
                    kv::Found::Missing if mem.has_older() => match resolver.get(&k)? {
                        Resolved::Value { expiry, .. } => {
                            counts.replayed_dead_base += u64::from(expiry != 0 && now >= expiry);
                            true
                        }
                        _ => false,
                    },
                    kv::Found::Missing => false,
                };
                counts.replayed_expire += u64::from(expire && there);
                counts.replayed_append += u64::from(append && there);
            }
            mem.replay(r.lsn(), &buf, h, resolver).map_err(|e| match e {
                ReplayError::Tables(e) => e,
                e => panic!("replay: {e:?}"),
            })
        })
        .expect("replay");
        self.waiting = mem.take_tables_dropped();
        let wcfg = rec.wal_config;
        let b = || vec![0u8; wcfg.batch_bytes()];
        let wal = wal::Writer::new(wcfg, [b(), b()], replayed.wal.resume()).unwrap();
        self.lsm = Lsm { disk, engine: rec.engine, wal, fake_seq: 0 };
        self.mem = mem;
        self.cps.clear();
        // Boot ends with a FLUSHALL's removal, before anything is served.
        self.remove_tables();
        self.check();
    }

    /// Every key, read without changing anything, is the model's.
    fn check(&mut self) {
        self.check_accounts();
        for i in 0..NKEYS {
            self.check_newest(&key(i));
            self.exec(Op::Get, &[key(i)], b"", 0, 0);
        }
    }

    fn mget(&mut self, keys: &[Vec<u8>]) {
        let list: Vec<(u64, &[u8])> = keys.iter().map(|k| (h(k), &k[..])).collect();
        let list: &dyn KeyList = &list;
        let mut reads = Reads::new();
        // The expiries of the values read alive.
        let mut alive = Vec::new();
        let part = loop {
            match gather(&self.mem, list, &reads, 0, self.now) {
                Ok(p) => break p,
                Err(GatherError::Read(i)) => {
                    let v = self.table(&keys[i]).flatten().map(|(data, expiry)| {
                        let mut v = kv::Value::try_from_slice(&data).unwrap();
                        v.set_expiry(expiry);
                        v
                    });
                    alive.extend(v.as_ref().map(kv::Value::expiry).filter(|&e| e > self.now));
                    reads.insert(i, v).unwrap();
                    (0..3).for_each(|_| self.pause());
                }
                Err(e) => panic!("{e:?}"),
            }
        };
        self.counts.mget_expired_after_read += alive.iter().filter(|&&e| self.now >= e).count() as u64;
        for (k, item) in keys.iter().zip(part.items()) {
            let want = self.model.get(k).filter(|v| is_live(v, self.now));
            // SAFETY: a value's item points to `len` bytes that live as long as the part.
            let got = (!item.is_nil()).then(|| unsafe { std::slice::from_raw_parts(item.ptr, item.len) });
            assert_eq!(got, want.map(|v| &v.0[..]), "MGET of {k:?}");
        }
    }

    /// DBSIZE and KEYS by a merge scan: the model when it began, whatever time passes meanwhile.
    fn scan(&mut self) {
        self.remove_tables();
        let want: Vec<Vec<u8>> =
            self.model.iter().filter(|(_, v)| is_live(v, self.now)).map(|(k, _)| k.clone()).collect();
        for keys in [false, true] {
            let frozen = self.mem.frozen().len();
            if frozen == MAX_FROZEN {
                return;
            }
            self.lsm.commit_log();
            let version: Rc<lsm::Version> = self.lsm.version();
            let scan = self.mem.begin_scan(version, keys.then_some(b"*"), self.now).unwrap();
            if self.mem.frozen().len() > frozen {
                self.note_checkpoint();
            }
            let r = self.lsm.run_scan(&mut self.mem, scan, 2, |_| {});
            assert_eq!(r.count as usize, want.len());
            if keys {
                let mut got: Vec<Vec<u8>> = r.keys().map(<[u8]>::to_vec).collect();
                got.sort();
                assert_eq!(got, want);
            }
        }
        self.counts.scans += 1;
    }
}

/// Runs `steps` random steps; what they covered.
fn run(seed: u64, steps: usize) -> Counts {
    let mut rng = Rng(seed);
    let mut s = Sim::new();
    s.jitter = Some(Rng(!seed));
    for _ in 0..steps {
        let k = key(rng.below(NKEYS));
        // Mostly soon, so that expiries pass between a write, its flush, its compaction and a restart.
        let expiry = match rng.below(8) {
            0 => 1 + rng.below(s.now),
            1 => s.now,
            2 => s.now + 100_000,
            _ => s.now + 1 + rng.below(60),
        };
        let value = match rng.below(3) {
            0 => rng.below(1000).to_string().into_bytes(),
            1 => vec![b'v'; rng.below(40) as usize],
            _ => vec![b'w'; 300 + rng.below(600) as usize],
        };
        let many: Vec<Vec<u8>> = (0..1 + rng.below(3)).map(|_| key(rng.below(NKEYS))).collect();
        match rng.below(64) {
            0..=3 => _ = s.exec(Op::Get, &[k], b"", 0, 0),
            4..=6 => _ = s.exec(Op::Set, &[k], &value, 0, 0),
            7..=14 => _ = s.exec(Op::Set, &[k], &value, 0, expiry),
            15 => _ = s.exec(Op::SetNx, &[k], &value, 0, if rng.below(2) == 0 { 0 } else { expiry }),
            16 => _ = s.exec(Op::SetXx, &[k], &value, 0, if rng.below(2) == 0 { 0 } else { expiry }),
            17 => _ = s.exec(Op::GetSet, &[k], &value, 0, 0),
            18..=20 => _ = s.exec(Op::IncrBy, &[k], b"", 1 + rng.below(9) as i64, 0),
            21..=25 => _ = s.exec(Op::Append, &[k], &value[..value.len().min(5)], 0, 0),
            26..=31 => _ = s.exec(Op::Expire, &[k], b"", 0, expiry),
            32..=35 => _ = s.exec(Op::Expire, &[k], b"", 0, 0),
            36 => _ = s.exec(Op::Del, &[k], b"", 0, 0),
            37 => {
                let op = [Op::DelMany, Op::ExistsMany, Op::NoneExist, Op::MSet, Op::MSetNx][rng.below(5) as usize];
                s.exec(op, &many, &value, 0, 0);
            }
            38 => _ = s.exec(if rng.below(2) == 0 { Op::Exists } else { Op::Strlen }, &[k], b"", 0, 0),
            39 | 60 => s.mget(&many),
            40..=42 => s.freeze(),
            43 | 44 => {
                let tick = rng.below(3);
                s.flush(tick);
            }
            45 | 46 => {
                let steps = 1 + rng.below(12) as usize;
                s.flush_steps(steps, 1);
            }
            47..=52 => {
                let steps = 1 + rng.below(30) as usize;
                s.compact(steps);
            }
            53..=55 => s.lsm.commit_log(),
            56 if rng.below(3) == 0 => _ = s.exec(Op::FlushAll, &[], b"", 0, 0),
            57 => s.remove_tables(),
            // Often while a FLUSHALL waits: a state that does not last.
            58 if rng.below(3) == 0 => s.restart(),
            61 if s.waiting => s.restart(),
            62 if s.waiting => {
                let steps = 1 + rng.below(30) as usize;
                s.compact(steps);
            }
            59 => s.scan(),
            _ => s.now += rng.below(25),
        }
    }
    s.check();
    s.lsm.commit_log();
    // Nothing is left running at the end.
    s.jitter = None;
    s.restart();
    s.counts
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn matches_the_model(seed in any::<u64>()) {
        run(seed, 400);
    }
}

/// The same over fixed seeds, with proof that they covered every path the model is there for.
#[test]
fn fixed_runs_cover_every_path() {
    const THREADS: u64 = 4;
    let mut sum = Counts::default();
    std::thread::scope(|s| {
        let part = |t| move || (0..200).map(|i| run(i * THREADS + t, 500)).collect::<Vec<_>>();
        let parts: Vec<_> = (0..THREADS).map(|t| s.spawn(part(t))).collect();
        parts.into_iter().for_each(|p| p.join().unwrap().iter().for_each(|c| sum.add(c)));
    });
    println!("{sum:#?}");
    // The runs are the same every time; the rarest path is taken several times as often as asked for.
    for (what, n) in sum.all() {
        assert!(n >= 30, "`{what}` was hardly reached: {n} times");
    }
}

/// The ADR's example: PERSIST of a key whose value lies in a table with an expiry; that time passes, a compaction
/// runs, and the machine stops before the PERSIST is flushed. The value must still be in the tables. With the record
/// flushed, and the key expiring again, the value goes.
#[test]
fn a_persist_keeps_its_base_in_the_tables() {
    for other in [Op::Expire, Op::Append] {
        let mut s = Sim::new();
        let k = key(1);
        let to = s.now + 10;
        s.exec(Op::Set, std::slice::from_ref(&k), b"base", 0, to);
        s.exec(Op::Set, &[key(2)], b"gone", 0, to);
        s.freeze();
        s.flush(0);
        s.exec(Op::Set, &[key(3)], b"another table", 0, 0);
        s.freeze();
        s.flush(0);
        // EXPIRE further off, or APPEND and then PERSIST: relative records both.
        if other == Op::Append {
            s.exec(Op::Append, std::slice::from_ref(&k), b"+", 0, 0);
        }
        s.exec(Op::Expire, std::slice::from_ref(&k), b"", 0, 0);
        s.lsm.commit_log();
        s.now = to;
        s.compact(1);
        s.finish_compaction();
        assert!(s.counts.compactions == 1 && s.counts.compact_dropped == 1, "only key 2 may go: {:?}", s.counts);
        assert_eq!(s.table(&k), Some(Some((b"base".to_vec(), to))), "the base stays, expired");
        assert_eq!(s.table(&key(2)).flatten(), None);
        s.restart();
        let want = if other == Op::Append { &b"base+"[..] } else { b"base" };
        assert_eq!(s.exec(Op::Get, &[k], b"", 0, 0), R::Bytes(want.to_vec()));
        assert_eq!(s.counts.replayed_expire, 1);
    }
}

/// A FLUSHALL waits: it took the PERSIST's entry out of the memtable, but its record is not durable. A compaction
/// meanwhile must keep the expired base: after a crash there was no FLUSHALL, and the PERSIST needs it.
#[test]
fn a_waiting_flushall_keeps_the_bases() {
    for durable in [false, true] {
        let mut s = Sim::new();
        let k = key(1);
        let to = s.now + 10;
        s.exec(Op::Set, std::slice::from_ref(&k), b"base", 0, to);
        s.freeze();
        s.flush(0);
        s.exec(Op::Set, &[key(3)], b"another table", 0, 0);
        s.freeze();
        s.flush(0);
        s.exec(Op::Expire, std::slice::from_ref(&k), b"", 0, 0);
        s.lsm.commit_log();
        s.exec(Op::FlushAll, &[], b"", 0, 0);
        assert!(s.waiting && !s.mem.has_entry(h(&k), &k));
        s.now = to;
        s.compact(1);
        s.finish_compaction();
        assert_eq!((s.counts.compactions, s.counts.compact_dropped, s.counts.kept_waiting), (1, 0, 1));
        if durable {
            s.lsm.commit_log();
        }
        s.restart();
        let want = if durable { R::Nil } else { R::Bytes(b"base".to_vec()) };
        assert_eq!(s.exec(Op::Get, &[k], b"", 0, 0), want);
        assert_eq!((s.counts.crashed_waiting, s.counts.crashed_waiting_lost), (durable.into(), (!durable).into()));
        assert_eq!(s.counts.replayed_dead_base, 1, "the PERSIST found its base");
    }
}

/// The same through a flush: the PERSIST comes while the store with its base is being flushed, before its entry is
/// written; the entry then sits in the active store, or in a frozen one. It expires before it is written.
#[test]
fn a_persist_during_the_flush_of_its_base() {
    for frozen in [false, true] {
        let mut s = Sim::new();
        let k = key(5);
        let to = s.now + 10;
        s.exec(Op::Set, &[key(1)], b"first", 0, to);
        s.exec(Op::Set, std::slice::from_ref(&k), b"base", 0, to);
        s.freeze();
        while s.flushing.as_ref().is_none_or(|f| f.at == 0) {
            s.flush_steps(1, 0);
        }
        s.exec(Op::Expire, std::slice::from_ref(&k), b"", 0, 0);
        if frozen {
            s.freeze();
        }
        s.lsm.commit_log();
        s.now = to;
        s.flush(0);
        assert_eq!((s.counts.flushes, s.counts.flush_kept, s.counts.flush_dropped), (1, 1, 0));
        assert_eq!(s.table(&k), Some(Some((b"base".to_vec(), to))), "the base stays, expired");
        s.restart();
        assert_eq!(s.exec(Op::Get, &[k], b"", 0, 0), R::Bytes(b"base".to_vec()));
        assert_eq!(s.counts.replayed_dead_base, 1);
    }
}
