//! Command execution on a core's [`Memtables`] (roadmap 7.3b-i; moved here from the kernel's `kv` module so it is
//! host-testable): [`execute`] runs one [`Op`] through the log (if any) and gives its [`Outcome`], or says what it
//! needs first.
//!
//! **Older values.** A command that needs a key's current value or existence (GET, GETSET, DEL for its count, EXISTS,
//! INCR and family, APPEND, STRLEN, SET NX/XX, and per key multi-key DEL/EXISTS and MSETNX) and finds the key in no
//! memtable, while older data may exist in the tables, cannot answer: [`execute`] returns [`Exec::Read`] with the index
//! of the key, and nothing changed (not in the stores, not in the log). The caller reads the tables (`lsm::Get`) and
//! runs it again with the result ([`Known`]); a multi-key command may ask for several keys, one at a time, before it
//! applies anything (atomic per core). MGET's part carries values, not one outcome: [`Exec::Gather`] sends the caller
//! to [`gather`](crate::gather). Plain SET and MSET are blind writes and never ask (a SET whose expiry has already
//! passed is a DEL, and asks). DBSIZE with older data needs a merge scan ([`Exec::Scan`], [`scan`](crate::scan)).
//!
//! **Expiry** (ADR 0013). A command judges expiries once, when it runs, by the time it is given (`now`; milliseconds
//! since the Unix epoch): the newest copy of a key decides, in the active store, a frozen one or a table alike, and if
//! that has expired the key is absent; no older copy is looked at. Such a key is written as an absent one would be
//! (a DEL of it changes nothing and logs nothing). INCR and APPEND keep a live key's expiry, SET sets the given one
//! (0: none), GETSET, MSET and MSETNX leave none. The records are such that replay judges nothing
//! ([`logged`](crate::logged)). Table states carry the expiry as read; a scan and [`gather`](crate::gather) take
//! `now` themselves, and DBSIZE from memory alone counts expired keys that are still there.
//!
//! **The hit path.** A key found in the active store, or any key while nothing lies below, is answered at once with
//! the same hash lookups as before and no allocation beyond the write's own; `known` is not consulted.
//!
//! The caller sequences commands on keys with a read pending ([`seq`](crate::seq)) and runs every command of a key in
//! arrival order.

use alloc::vec::Vec;

use crate::{
    Cond, KvError, Log, Memtables, Older, Prev, Store, Value, WriteError, logged::NoLog, redo, value::expired,
};

/// What a command does on its owner (the kernel's message flags, low byte: [`Op::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    Get = 1,
    Set,
    SetNx,
    SetXx,
    GetSet,
    Del,
    Exists,
    /// INCRBY by `n` (INCR, DECR, DECRBY too).
    IncrBy,
    Append,
    Strlen,
    /// DEL of the keys in a key list that this core owns.
    DelMany,
    ExistsMany,
    DbSize,
    FlushAll,
    /// KEYS of a glob pattern (the key argument): always a scan ([`Exec::Scan`]); the caller lists the active store
    /// when nothing lies below it, else runs a merge scan ([`scan`](crate::scan)).
    Keys,
    /// MSET of the pairs in a pair list that this core owns: a blind write of all of them, or none.
    MSet,
    /// MSETNX of the pairs this core owns, when it owns them all: checked and set in one step (1), or not set (0).
    MSetNx,
    /// MSETNX's check over several cores: whether none of a key list's keys that this core owns exists (1 or 0). A
    /// read; the pairs are then set by `MSet`.
    NoneExist,
    /// MGET of the keys in a key list that this core owns: always [`Exec::Gather`], answered by
    /// [`gather`](crate::gather::gather).
    GetMany,
    /// EXPIRE's family and PERSIST: the key's expiry becomes the given one (0: none), 1; or 0 when the key does not
    /// exist, or has no expiry to remove. A time already past deletes the key (1). Not reachable from the server yet
    /// (roadmap 8.3).
    Expire,
}

impl Op {
    /// The op's code (`Op as u8`).
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Op> {
        Some(match code {
            1 => Op::Get,
            2 => Op::Set,
            3 => Op::SetNx,
            4 => Op::SetXx,
            5 => Op::GetSet,
            6 => Op::Del,
            7 => Op::Exists,
            8 => Op::IncrBy,
            9 => Op::Append,
            10 => Op::Strlen,
            11 => Op::DelMany,
            12 => Op::ExistsMany,
            13 => Op::DbSize,
            14 => Op::FlushAll,
            15 => Op::Keys,
            16 => Op::MSet,
            17 => Op::MSetNx,
            18 => Op::NoneExist,
            19 => Op::GetMany,
            20 => Op::Expire,
            _ => return None,
        })
    }

    /// Whether the command takes one value (SET, GETSET, APPEND; not a pair list's).
    pub fn has_value(self) -> bool {
        matches!(self, Op::Set | Op::SetNx | Op::SetXx | Op::GetSet | Op::Append)
    }

    /// Whether the command may write.
    pub fn writes(self) -> bool {
        !matches!(
            self,
            Op::Get | Op::Exists | Op::Strlen | Op::ExistsMany | Op::DbSize | Op::Keys | Op::NoneExist | Op::GetMany
        )
    }
}

/// The keys of a multi-key command: `count` positions, of which `key(i)` gives `(hash, key)` for the ones this store
/// owns (`None`: another core's).
pub trait KeyList {
    fn count(&self) -> usize;
    fn key(&self, i: usize) -> Option<(u64, &[u8])>;
}

/// Every key of the list is this store's.
impl KeyList for Vec<(u64, &[u8])> {
    fn count(&self) -> usize {
        self.len()
    }

    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        self.get(i).copied()
    }
}

/// The keys of an MSET or MSETNX with their values.
pub trait PairList: KeyList {
    /// The value set for the key at position `i` (one `key(i)` gives).
    fn value(&self, i: usize) -> &[u8];
}

/// Pairs that are all this store's: `(hash, key, value)`.
impl KeyList for Vec<(u64, &[u8], &[u8])> {
    fn count(&self) -> usize {
        self.len()
    }

    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        self.get(i).map(|&(hash, key, _)| (hash, key))
    }
}

impl PairList for Vec<(u64, &[u8], &[u8])> {
    fn value(&self, i: usize) -> &[u8] {
        self.get(i).map_or(&[], |&(_, _, value)| value)
    }
}

/// The arguments of one command.
#[derive(Clone, Copy)]
pub enum Args<'a> {
    /// One key (with its hash), a value (SET, GETSET, APPEND), a number (INCRBY's increment) and an expiry (SET with
    /// or without a condition: the new value's; [`Op::Expire`]; milliseconds since the Unix epoch, 0: none).
    Key {
        hash: u64,
        key: &'a [u8],
        value: &'a [u8],
        n: i64,
        expiry: u64,
    },
    /// Keys of several owners: this store takes the ones the list says are its own.
    Keys(&'a dyn KeyList),
    /// Keys of several owners with their values, likewise.
    Pairs(&'a dyn PairList),
    None,
}

/// A key's state in the tables, as a read (`lsm::Get`) found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableState<'t> {
    /// The value (bytes of the block read) and its expiry (0: none), not judged.
    Value { data: &'t [u8], expiry: u64 },
    /// A tombstone.
    Deleted,
    /// No table has the key.
    Absent,
}

impl<'t> TableState<'t> {
    /// A value without an expiry.
    pub const fn plain(data: &'t [u8]) -> Self {
        TableState::Value { data, expiry: 0 }
    }

    /// The state as a command at `now` sees it: an expired value is absent.
    #[inline]
    pub(crate) fn judge(self, now: u64) -> Older<'t> {
        match self {
            TableState::Value { data, expiry } if !expired(expiry, now) => Older::Table { data, expiry },
            _ => Older::Absent,
        }
    }
}

/// The table states the caller has read for a command so far, by key index (0 for a one-key command).
pub trait Known {
    fn state(&self, i: usize) -> Option<TableState<'_>>;
}

/// Nothing read (and nothing to read: the first run of a command).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTables;

impl Known for NoTables {
    fn state(&self, _: usize) -> Option<TableState<'_>> {
        None
    }
}

/// The table state of a one-key command.
impl Known for TableState<'_> {
    fn state(&self, i: usize) -> Option<TableState<'_>> {
        (i == 0).then_some(*self)
    }
}

/// Table states by key index.
impl Known for Vec<Option<TableState<'_>>> {
    fn state(&self, i: usize) -> Option<TableState<'_>> {
        self.get(i).copied().flatten()
    }
}

/// Why a command failed. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    Kv(KvError),
    /// The log refused the record (full, I/O).
    Log(E),
}

/// A command's result.
#[derive(Debug)]
pub enum Outcome<'s, E> {
    Ok,
    Nil,
    Int(i64),
    /// A value in a memtable (lend it, or copy it).
    Value(&'s Value),
    /// GETSET's old value, moved out of the active store (lend it with `into_loan`, or drop it).
    Old(Value),
    /// A value read from a table (the caller's block bytes).
    Bytes(&'s [u8]),
    Err(Error<E>),
}

/// What [`execute`] did.
#[derive(Debug)]
pub enum Exec<'s, E> {
    Done(Outcome<'s, E>),
    /// Key `i` (0 for a one-key command) must be read from the tables first ([`Known`]); nothing changed.
    Read(usize),
    /// DBSIZE with older data, or KEYS: a scan answers it ([`scan`](crate::scan)); nothing changed.
    Scan,
    /// MGET: [`gather`](crate::gather::gather) answers it (its many values fit no [`Outcome`]); nothing changed.
    Gather,
}

impl<'s, E> Exec<'s, E> {
    fn of<T>(r: Result<T, WriteError<E>>, f: impl FnOnce(T) -> Outcome<'s, E>) -> Self {
        match r {
            Ok(v) => Exec::Done(f(v)),
            Err(WriteError::Kv(e)) => Exec::Done(Outcome::Err(Error::Kv(e))),
            Err(WriteError::Log(e)) => Exec::Done(Outcome::Err(Error::Log(e))),
            Err(WriteError::NeedsRead) => Exec::Read(0),
        }
    }
}

/// An unlogged write's error in the log's error type.
fn widen<T, E>(r: Result<T, WriteError<core::convert::Infallible>>) -> Result<T, WriteError<E>> {
    r.map_err(|e| match e {
        WriteError::Kv(k) => WriteError::Kv(k),
        WriteError::Log(i) => match i {},
        WriteError::NeedsRead => WriteError::NeedsRead,
    })
}

/// The reply to a value below the active store.
fn older_value<'s, E>(o: Older<'s>) -> Outcome<'s, E> {
    match o {
        Older::Absent => Outcome::Nil,
        Older::Frozen(v) => Outcome::Value(v),
        Older::Table { data, .. } => Outcome::Bytes(data),
    }
}

/// Runs `op` on `mem` through `log` (`None`: no durability) at the time `now`, with the table states read so far
/// (`known`; module docs). `scratch` builds a multi-key write's record (reused; allocates only to grow).
#[inline]
pub fn execute<'s, L: Log>(
    mem: &'s mut Memtables,
    log: Option<&mut L>,
    op: Op,
    args: Args<'_>,
    known: &'s dyn Known,
    now: u64,
    scratch: &mut Vec<u8>,
) -> Exec<'s, L::Error> {
    // GET first, whole: the most common command stays out of the general dispatch's stack frame, with one lookup.
    if let (Op::Get, Args::Key { hash, key, .. }) = (op, &args) {
        return match mem.active.lookup_at(*hash, key, now) {
            crate::Found::Value(v) => Exec::Done(Outcome::Value(v)),
            crate::Found::Tombstone => Exec::Done(Outcome::Nil),
            crate::Found::Missing => match Memtables::below(&mem.frozen, mem.older, *hash, key, now) {
                Some(o) => Exec::Done(older_value(o)),
                None => match known.state(0) {
                    Some(s) => Exec::Done(older_value(s.judge(now))),
                    None => Exec::Read(0),
                },
            },
        };
    }
    match (op, args) {
        (Op::DbSize, _) => match mem.len_in_memory() {
            Some(n) => Exec::Done(Outcome::Int(n as i64)),
            None => Exec::Scan,
        },
        (Op::Keys, _) => Exec::Scan,
        (Op::GetMany, Args::Keys(_)) => Exec::Gather,
        (Op::FlushAll, _) => {
            // Logged first, then applied: `flush_all` cannot fail, so a logged FLUSHALL is never left unapplied.
            // Its LSN goes to the emptied active store (the next flush's range covers it).
            let lsn = match log {
                Some(log) if mem.active.entries() > 0 || mem.older => match log.append(&[&[redo::FLUSH_ALL]]) {
                    Ok(lsn) => Some(lsn),
                    Err(e) => return Exec::Done(Outcome::Err(Error::Log(e))),
                },
                _ => None,
            };
            mem.flush_all();
            if let Some(lsn) = lsn {
                mem.active.note_lsn(lsn);
            }
            Exec::Done(Outcome::Ok)
        }
        (Op::DelMany | Op::ExistsMany, Args::Keys(keys)) => many(mem, log, op, keys, known, now, scratch),
        (Op::MSet, Args::Pairs(pairs)) => Exec::of(set_many(mem, log, pairs, scratch), |()| Outcome::Ok),
        (Op::MSetNx, Args::Pairs(pairs)) => match none_exist(mem, pairs, known, now) {
            Err(i) => Exec::Read(i),
            Ok(false) => Exec::Done(Outcome::Int(0)),
            Ok(true) => Exec::of(set_many(mem, log, pairs, scratch), |()| Outcome::Int(1)),
        },
        (Op::NoneExist, Args::Keys(keys)) => match none_exist(mem, keys, known, now) {
            Err(i) => Exec::Read(i),
            Ok(none) => Exec::Done(Outcome::Int(i64::from(none))),
        },
        (_, Args::Key { hash, key, value, n, expiry }) => one(mem, log, op, hash, key, value, n, expiry, known, now),
        _ => Exec::Done(Outcome::Err(Error::Kv(KvError::Oom))),
    }
}

/// A one-key command.
#[allow(clippy::too_many_arguments)]
#[inline]
fn one<'s, L: Log>(
    mem: &'s mut Memtables,
    log: Option<&mut L>,
    op: Op,
    hash: u64,
    key: &[u8],
    value: &[u8],
    n: i64,
    expiry: u64,
    known: &'s dyn Known,
    now: u64,
) -> Exec<'s, L::Error> {
    let Memtables { active, frozen, older, .. } = mem;
    let older = *older;
    let frozen = &*frozen;
    // The key's state below the active store, asked for only on a miss there.
    let below = || -> Option<Older<'s>> {
        Memtables::below(frozen, older, hash, key, now).or_else(|| Some(known.state(0)?.judge(now)))
    };
    // What a write over a miss gets at first: known absent when nothing lies below (no second lookup), else not
    // known yet (`twice` asks `below` and runs it again).
    let first = if older { None } else { Some(Older::Absent) };
    let int = |v: usize| Outcome::Int(v as i64);
    match op {
        Op::Exists | Op::Strlen => {
            let len = match active.lookup_at(hash, key, now) {
                crate::Found::Value(v) => Some(v.len()),
                crate::Found::Tombstone => None,
                crate::Found::Missing => match below() {
                    Some(o) => o.bytes().map(<[u8]>::len),
                    None => return Exec::Read(0),
                },
            };
            Exec::Done(if op == Op::Exists { int(usize::from(len.is_some())) } else { int(len.unwrap_or(0)) })
        }
        // An expiry already past: the key is deleted if the condition holds, and that is all the log gets.
        Op::SetNx if expired(expiry, now) => {
            let exists = match active.lookup_at(hash, key, now) {
                crate::Found::Value(_) => true,
                crate::Found::Tombstone => false,
                crate::Found::Missing => match below() {
                    Some(o) => o.bytes().is_some(),
                    None => return Exec::Read(0),
                },
            };
            Exec::Done(if exists { Outcome::Nil } else { Outcome::Ok })
        }
        Op::Set | Op::SetXx if expired(expiry, now) => {
            Exec::of(del(active, log, hash, key, now, first, below), |hit| match op {
                Op::SetXx if !hit => Outcome::Nil,
                _ => Outcome::Ok,
            })
        }
        Op::Set | Op::SetNx | Op::SetXx => {
            let cond = match op {
                Op::SetNx => Cond::Nx,
                Op::SetXx => Cond::Xx,
                _ => Cond::Always,
            };
            let r = match log {
                Some(log) => {
                    twice(first, below, |o| active.set_logged_over(log, hash, key, value, expiry, cond, now, o))
                }
                None => twice(first, below, |o| widen(active.set_over(hash, key, value, expiry, cond, now, o))),
            };
            Exec::of(r, |set| if set { Outcome::Ok } else { Outcome::Nil })
        }
        Op::GetSet => {
            let r = match log {
                Some(log) => twice(first, below, |o| active.getset_logged_over(log, hash, key, value, now, o)),
                None => twice(first, below, |o| widen(active.getset_over(hash, key, value, now, o))),
            };
            Exec::of(r, |prev| match prev {
                Prev::Own(v) => Outcome::Old(v),
                Prev::Older(o) => older_value(o),
                Prev::None => Outcome::Nil,
            })
        }
        Op::Del => Exec::of(del(active, log, hash, key, now, first, below), |hit| int(usize::from(hit))),
        Op::Expire if expired(expiry, now) => {
            Exec::of(del(active, log, hash, key, now, first, below), |hit| int(usize::from(hit)))
        }
        Op::Expire => {
            let r = match log {
                Some(log) => twice(first, below, |o| active.expire_over(Some(&mut *log), hash, key, expiry, now, o)),
                None => twice(first, below, |o| widen(active.expire_over::<NoLog>(None, hash, key, expiry, now, o))),
            };
            Exec::of(r, |hit| int(usize::from(hit)))
        }
        Op::IncrBy => {
            let r = match log {
                Some(log) => twice(first, below, |o| active.incr_logged_over(log, hash, key, n, now, o)),
                None => twice(first, below, |o| widen(active.incr_over(hash, key, n, now, o))),
            };
            Exec::of(r, Outcome::Int)
        }
        Op::Append => {
            let r = match log {
                Some(log) => twice(first, below, |o| active.append_logged_over(log, hash, key, value, now, o)),
                None => twice(first, below, |o| widen(active.append_over(hash, key, value, now, o))),
            };
            Exec::of(r, int)
        }
        // GET is answered in `execute`, the others take other arguments.
        Op::Get
        | Op::DelMany
        | Op::ExistsMany
        | Op::DbSize
        | Op::FlushAll
        | Op::Keys
        | Op::MSet
        | Op::MSetNx
        | Op::NoneExist
        | Op::GetMany => Exec::Done(Outcome::Err(Error::Kv(KvError::Oom))),
    }
}

/// DEL of one key: whether it existed.
fn del<'o, L: Log>(
    active: &mut Store,
    log: Option<&mut L>,
    hash: u64,
    key: &[u8],
    now: u64,
    first: Option<Older<'o>>,
    below: impl FnOnce() -> Option<Older<'o>>,
) -> Result<bool, WriteError<L::Error>> {
    match log {
        Some(log) => twice(first, below, |o| active.del_logged_over(log, hash, key, now, o)),
        None => twice(first, below, |o| widen(active.del_over(hash, key, now, o))),
    }
}

/// Runs a write with the older state `first`; if it missed and `first` was not known, once more with `below`'s
/// (or asks for a read). The store's methods take the older state as a plain value, so their hit path is one
/// function for every caller (a closure argument made the hit path measurably slower).
#[inline]
fn twice<'o, T, E>(
    first: Option<Older<'o>>,
    below: impl FnOnce() -> Option<Older<'o>>,
    mut write: impl FnMut(Option<Older<'o>>) -> Result<T, WriteError<E>>,
) -> Result<T, WriteError<E>> {
    match write(first) {
        Err(WriteError::NeedsRead) if first.is_none() => match below() {
            Some(o) => write(Some(o)),
            None => Err(WriteError::NeedsRead),
        },
        r => r,
    }
}

/// The first index before `i` that names `key`, if any.
fn first_mention(keys: &dyn KeyList, i: usize, key: &[u8]) -> Option<usize> {
    (0..i).find(|&j| keys.key(j).is_some_and(|(_, k)| k == key))
}

/// MSET's write (`Store::set_many_over`).
fn set_many<L: Log>(
    mem: &mut Memtables,
    log: Option<&mut L>,
    pairs: &dyn PairList,
    scratch: &mut Vec<u8>,
) -> Result<(), WriteError<L::Error>> {
    match log {
        Some(log) => mem.active.set_many_over(Some(log), pairs, scratch),
        None => widen(mem.active.set_many_over::<NoLog>(None, pairs, scratch)),
    }
}

/// Whether no key of `keys` this store owns exists; `Err(i)`: key `i` must be read from the tables first. A key found
/// in a memtable answers without any read.
fn none_exist(mem: &Memtables, keys: &(impl KeyList + ?Sized), known: &dyn Known, now: u64) -> Result<bool, usize> {
    let mut read = None;
    for i in 0..keys.count() {
        let Some((hash, key)) = keys.key(i) else { continue };
        let exists = match mem.active.lookup_at(hash, key, now) {
            crate::Found::Value(_) => true,
            crate::Found::Tombstone => false,
            crate::Found::Missing => match Memtables::below(&mem.frozen, mem.older, hash, key, now) {
                Some(o) => o.bytes().is_some(),
                None => match known.state(i) {
                    Some(s) => s.judge(now).bytes().is_some(),
                    None => {
                        read = read.or(Some(i));
                        false
                    }
                },
            },
        };
        if exists {
            return Ok(false);
        }
    }
    read.map_or(Ok(true), Err)
}

/// A multi-key DEL or EXISTS over the keys this store owns.
fn many<'s, L: Log>(
    mem: &'s mut Memtables,
    log: Option<&mut L>,
    op: Op,
    keys: &dyn KeyList,
    known: &'s dyn Known,
    now: u64,
    scratch: &mut Vec<u8>,
) -> Exec<'s, L::Error> {
    let Memtables { active, frozen, older, .. } = mem;
    let older = *older;
    let frozen = &*frozen;
    // Whether key `i`, not in the active store, exists below it (`None`: read it first).
    let below = |i: usize, hash: u64, key: &[u8]| -> Option<bool> {
        let o = match Memtables::below(frozen, older, hash, key, now) {
            Some(o) => o,
            // A key named twice is read once: a later mention takes the first one's state.
            None => known.state(i).or_else(|| first_mention(keys, i, key).and_then(|j| known.state(j)))?.judge(now),
        };
        Some(o.bytes().is_some())
    };
    if op == Op::ExistsMany {
        // Every key first: a read asked for leaves nothing half done (reads are idempotent anyway).
        let mut n = 0i64;
        for i in 0..keys.count() {
            let Some((hash, key)) = keys.key(i) else { continue };
            let hit = match active.lookup_at(hash, key, now) {
                crate::Found::Value(_) => true,
                crate::Found::Tombstone => false,
                crate::Found::Missing => match below(i, hash, key) {
                    Some(b) => b,
                    None => return Exec::Read(i),
                },
            };
            n += i64::from(hit);
        }
        return Exec::Done(Outcome::Int(n));
    }
    // The first key whose state is not known: asked for before anything is applied.
    for i in 0..keys.count() {
        let Some((hash, key)) = keys.key(i) else { continue };
        if matches!(active.lookup(hash, key), crate::Found::Missing) && below(i, hash, key).is_none() {
            return Exec::Read(i);
        }
    }
    let r = match log {
        Some(log) => active.del_many_over(Some(log), keys, now, below, scratch),
        None => widen(active.del_many_over::<NoLog>(None, keys, now, below, scratch)),
    };
    Exec::of(r, |n| Outcome::Int(n as i64))
}
