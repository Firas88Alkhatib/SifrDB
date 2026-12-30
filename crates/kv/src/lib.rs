//! SifrDB's per-core in-memory string store (roadmap 4.5, ADR 0005), the memtable of the core's LSM engine (roadmap
//! 7.3b, ADR 0010): one [`Store`] per core, touched only by that core. The table is a `hashbrown::HashTable` keyed by
//! a hash the caller supplies (the one `crates/shard` computed once to route the key), so a key is hashed once per
//! request. Values are [`Value`]s: reference counted by their owner, lent zero-copy to readers ([`Loan`]) and copied
//! on write while lent.
//!
//! **Memory.** Every entry is charged [`entry_cost`]: its key, its value's allocation (each rounded as the kernel heap
//! rounds it, [`heap_cost`]) and a fixed overhead for the table slot and the headers. A write that would grow the store
//! past its cap is refused with [`KvError::Oom`] (Redis's `OOM ...` reply), as is a write whose allocation fails (the
//! heap is shared); the store is unchanged then. A write that does not grow the store (an overwrite with a shorter
//! value, a refused NX) is never refused. A value still lent when it leaves the table stops being charged at once; its
//! bytes are freed when the last loan returns.
//!
//! **As a memtable** ([`Memtables`], roadmap 7.3b-i). Once older data may live below the store (SSTables, or a frozen
//! store being flushed), a delete cannot just drop the key: it leaves a *tombstone* (an entry without a value, charged
//! as an entry with an empty value) that shadows the older copies, and a command that needs a key's old value finds
//! out that the store does not know it ([`exec`]). The store records the LSN range of the log records it holds.
//!
//! **Expiry** (ADR 0013). A value carries the time its key expires (0: never). From then on the key reads as absent,
//! but its entry stays, still hides older copies and still counts in [`Store::len`]. The commands judge it by the time
//! they are given, in one place per kind of copy: `Store::lookup_at` and `live` for an entry of a store (active or
//! frozen), [`TableState::judge`](exec::TableState::judge) for a table's. The store's own unlogged and logged methods
//! ([`Store::set`], [`Store::set_logged`] and the others) are for keys without expiry: they judge nothing.
//!
//! `no_std` + `alloc`. Allocation is fallible everywhere (`try_reserve`, checked layouts): an out-of-memory heap gives
//! an error, never a panic (the one exception: [`Memtables::freeze`]'s small `Rc`).

#![no_std]

extern crate alloc;

pub mod exec;
pub mod fifo;
pub mod gather;
pub mod glob;
pub mod logged;
pub mod mem;
pub mod redo;
pub mod scan;
pub mod seq;
pub mod value;

use alloc::boxed::Box;
use core::convert::Infallible;

pub use exec::{Exec, Outcome};
pub use fifo::Fifo;
use hashbrown::HashTable;
pub use logged::{Log, LoggedError};
pub use mem::{FlushOrder, Memtables};
pub use value::{AllocError, Loan, Value};

/// Why a command failed on the store. Nothing changed in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvError {
    /// INCR family: the stored value is not a canonical `i64` (Redis `string2ll`).
    NotInteger,
    /// INCR family: the result does not fit an `i64`.
    Overflow,
    /// The write would grow the store past its cap, or the heap refused an allocation.
    Oom,
}

/// SET's condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cond {
    Always,
    /// Only if the key does not exist.
    Nx,
    /// Only if the key exists.
    Xx,
}

pub(crate) struct Entry {
    pub(crate) hash: u64,
    pub(crate) key: Box<[u8]>,
    /// `None`: a tombstone.
    pub(crate) value: Option<Value>,
}

/// Fixed bytes charged per entry besides its key and value bytes: the table slot (entry and control byte) and the
/// value's header.
pub const ENTRY_OVERHEAD: usize = size_of::<Entry>() + 1 + value::HEADER;

/// Heap bytes an allocation of `n` bytes really takes, as charged: the kernel heap's footprint (`crates/heap`: its size
/// class up to 64 KiB, else the power-of-two page run it takes, so a 4 MiB + 1 byte value is charged 8 MiB and the cap
/// bounds real memory); 0 for an empty key, which allocates nothing. Every allocation of the store is aligned to at
/// most 16 bytes, which the heap's classes all serve.
#[inline]
pub fn heap_cost(n: usize) -> usize {
    if n == 0 { 0 } else { heap::footprint(n, heap::MIN_ALIGN) }
}

const _: () = assert!(value::ALIGN <= heap::MIN_ALIGN && align_of::<Entry>() <= heap::MIN_ALIGN);
// An entry is half a cache line (hash, boxed key, value): growing it costs every key's memory and the table's locality.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Entry>() == 32);

/// What an entry with a `key_len`-byte key and `value_footprint` heap bytes of value costs ([`heap_cost`] of each
/// allocation, plus [`ENTRY_OVERHEAD`]). A tombstone costs `entry_cost(key_len, 0)`.
#[inline]
pub fn entry_cost(key_len: usize, value_footprint: usize) -> usize {
    ENTRY_OVERHEAD.saturating_add(heap_cost(key_len)).saturating_add(heap_cost(value_footprint))
}

/// Charged heap bytes of an entry's value (0 for a tombstone).
#[inline]
fn value_cost(v: &Option<Value>) -> usize {
    v.as_ref().map_or(0, |v| heap_cost(v.footprint()))
}

/// The value of an entry, if it has one that has not expired at `now`.
#[inline]
fn live(v: &mut Option<Value>, now: u64) -> Option<&mut Value> {
    v.as_mut().filter(|v| !v.is_expired(now))
}

/// A key's state in one store.
#[derive(Clone, Copy, Debug)]
pub enum Found<'a> {
    Value(&'a Value),
    /// A tombstone: deleted here, which shadows older copies.
    Tombstone,
    /// The store does not have the key (older layers may).
    Missing,
}

/// A key's state below the store a write goes to: in a frozen store, or in the tables (a read the caller did), judged
/// already.
#[derive(Clone, Copy, Debug)]
pub enum Older<'o> {
    /// Absent, deleted or expired.
    Absent,
    Frozen(&'o Value),
    Table {
        data: &'o [u8],
        expiry: u64,
    },
}

impl<'o> Older<'o> {
    #[inline]
    pub fn bytes(&self) -> Option<&'o [u8]> {
        match *self {
            Older::Absent => None,
            Older::Frozen(v) => Some(v.as_slice()),
            Older::Table { data, .. } => Some(data),
        }
    }

    /// The value's expiry (0: none, or no value).
    #[inline]
    pub fn expiry(&self) -> u64 {
        match *self {
            Older::Absent => 0,
            Older::Frozen(v) => v.expiry(),
            Older::Table { expiry, .. } => expiry,
        }
    }
}

/// A write's previous value, as GETSET replies it.
#[derive(Debug)]
pub enum Prev<'o> {
    /// The value was in this store (moved out: lend it or drop it).
    Own(Value),
    /// The key was not in this store: its older state.
    Older(Older<'o>),
    /// A tombstone in this store, or a value that had expired.
    None,
}

impl Prev<'_> {
    /// The value an entry of this store had before a GETSET at `now`.
    #[inline]
    fn own(old: Option<Value>, now: u64) -> Self {
        match old {
            Some(v) if !v.is_expired(now) => Prev::Own(v),
            _ => Prev::None,
        }
    }
}

/// Why a write that may need a key's older state failed. Nothing changed (in the store, or in the log).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError<E> {
    Kv(KvError),
    Log(E),
    /// The key is not in this store, and its older state is not known yet: read the tables, then run it again.
    NeedsRead,
}

impl<E> From<KvError> for WriteError<E> {
    fn from(e: KvError) -> Self {
        WriteError::Kv(e)
    }
}

/// An older state that is known to be absent (a store with nothing below it).
#[inline]
pub(crate) fn no_older<'o>() -> Option<Older<'o>> {
    Some(Older::Absent)
}

/// A `WriteError` of an unlogged write whose older state was supplied: only the store's own errors are possible.
#[inline]
pub(crate) fn kv_only(e: WriteError<Infallible>) -> KvError {
    match e {
        WriteError::Kv(e) => e,
        WriteError::Log(i) => match i {},
        WriteError::NeedsRead => {
            debug_assert!(false, "kv: an older state was supplied, yet a read was asked for");
            KvError::Oom
        }
    }
}

/// One core's keys and values (module docs).
pub struct Store {
    table: HashTable<Entry>,
    used: usize,
    cap: usize,
    /// Tombstones in the table.
    dead: usize,
    /// Deletes leave tombstones (older data may exist below this store).
    tombstones: bool,
    /// The lowest and highest LSN of the log records applied to this store.
    lsns: Option<(u64, u64)>,
}

/// Whether an entry going from `old` to `new` charged bytes is allowed in a store using `used` of `cap` (module
/// docs: only growth past the cap is refused).
#[inline]
fn admits(used: usize, cap: usize, old: usize, new: usize) -> bool {
    new <= old || (used - old).checked_add(new).is_some_and(|n| n <= cap)
}

fn rehash(e: &Entry) -> u64 {
    e.hash
}

/// Box a key, fallibly.
fn boxed_key(key: &[u8]) -> Result<Box<[u8]>, KvError> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(key.len()).map_err(|_| KvError::Oom)?;
    v.extend_from_slice(key);
    Ok(v.into_boxed_slice())
}

/// Decimal text of `v` into `buf`; returns its bytes.
pub fn format_i64(v: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut mag = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// INCRBY's new value over a base (`None`: the key is absent, 0).
#[inline]
fn incr_result(base: Option<&[u8]>, delta: i64) -> Result<i64, KvError> {
    let current = match base {
        Some(b) => resp::parse_i64(b).ok_or(KvError::NotInteger)?,
        None => 0,
    };
    current.checked_add(delta).ok_or(KvError::Overflow)
}

impl Store {
    /// An empty store that may use up to `cap` bytes (as charged by [`entry_cost`]). Allocates nothing yet.
    pub fn new(cap: usize) -> Store {
        Store { table: HashTable::new(), used: 0, cap, dead: 0, tombstones: false, lsns: None }
    }

    /// Bytes charged now (tombstones included).
    pub fn used(&self) -> usize {
        self.used
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Changes the cap; entries already stored stay (writes that grow are refused until under it again).
    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
    }

    /// Keys stored with a value (tombstones are not keys), expired ones included.
    pub fn len(&self) -> usize {
        self.table.len() - self.dead
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Entries, tombstones included.
    pub fn entries(&self) -> usize {
        self.table.len()
    }

    /// Tombstones stored.
    pub fn tombstones(&self) -> usize {
        self.dead
    }

    /// Whether deletes leave tombstones.
    pub fn keeps_tombstones(&self) -> bool {
        self.tombstones
    }

    /// Makes deletes leave tombstones (`true`) or drop the key (`false`; tombstones already stored stay).
    pub fn set_tombstones(&mut self, on: bool) {
        self.tombstones = on;
    }

    /// The lowest and highest LSN of the log records applied to the store (`None`: none, or no log).
    pub fn lsn_range(&self) -> Option<(u64, u64)> {
        self.lsns
    }

    /// Records that the log record `lsn` was applied to the store (LSNs only grow).
    #[inline]
    pub fn note_lsn(&mut self, lsn: u64) {
        self.lsns = Some(match self.lsns {
            None => (lsn, lsn),
            Some((lo, hi)) => (lo.min(lsn), hi.max(lsn)),
        });
    }

    #[inline]
    fn find(&self, hash: u64, key: &[u8]) -> Option<&Entry> {
        self.table.find(hash, |e| e.hash == hash && *e.key == *key)
    }

    /// The key's state here, whatever its expiry.
    #[inline]
    pub fn lookup(&self, hash: u64, key: &[u8]) -> Found<'_> {
        match self.find(hash, key) {
            Some(Entry { value: Some(v), .. }) => Found::Value(v),
            Some(_) => Found::Tombstone,
            None => Found::Missing,
        }
    }

    /// The key's state here at `now`: an expired value is a [`Found::Tombstone`] (absent, and hiding older copies).
    #[inline]
    pub fn lookup_at(&self, hash: u64, key: &[u8], now: u64) -> Found<'_> {
        match self.lookup(hash, key) {
            Found::Value(v) if v.is_expired(now) => Found::Tombstone,
            found => found,
        }
    }

    /// The value of `key` (`hash` is its key hash), whatever its expiry.
    #[inline]
    pub fn get(&self, hash: u64, key: &[u8]) -> Option<&Value> {
        self.find(hash, key).and_then(|e| e.value.as_ref())
    }

    pub fn exists(&self, hash: u64, key: &[u8]) -> bool {
        self.get(hash, key).is_some()
    }

    /// STRLEN: the value's length, 0 if absent.
    pub fn strlen(&self, hash: u64, key: &[u8]) -> usize {
        self.get(hash, key).map_or(0, Value::len)
    }

    /// The value of `key`, to change its expiry.
    pub(crate) fn value_mut(&mut self, hash: u64, key: &[u8]) -> Option<&mut Value> {
        self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key)?.value.as_mut()
    }

    /// Inserts a new entry (the key is absent); charges it.
    fn insert_new(&mut self, hash: u64, key: &[u8], value: Option<Value>) -> Result<(), KvError> {
        let cost = entry_cost(key.len(), value.as_ref().map_or(0, Value::footprint));
        if !admits(self.used, self.cap, 0, cost) {
            return Err(KvError::Oom);
        }
        let key = boxed_key(key)?;
        self.table.try_reserve(1, rehash).map_err(|_| KvError::Oom)?;
        let dead = value.is_none();
        // Room was reserved: no allocation here.
        self.table.insert_unique(hash, Entry { hash, key, value }, rehash);
        self.used += cost;
        self.dead += usize::from(dead);
        Ok(())
    }

    /// A new value holding `data`, or the cap's or the heap's refusal, for an entry whose value is now `old` (one
    /// hash lookup: the caller holds the entry).
    #[inline]
    fn new_value(used: usize, cap: usize, old: &Option<Value>, data: &[u8]) -> Result<Value, KvError> {
        if !admits(used, cap, value_cost(old), heap_cost(Value::footprint_of(data.len()))) {
            return Err(KvError::Oom);
        }
        Value::try_from_slice(data).map_err(|_| KvError::Oom)
    }

    /// SET with `cond`: whether it was set (`false`: NX found the key, or XX did not).
    pub fn set(&mut self, hash: u64, key: &[u8], data: &[u8], cond: Cond) -> Result<bool, KvError> {
        self.set_over(hash, key, data, 0, cond, 0, no_older()).map_err(kv_only)
    }

    /// SET with `cond` and `expiry` (0: none) at `now` over `older` (the key's state below this store, asked for only
    /// when the key is not here and `cond` needs to know whether it exists; `None`: not known yet).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_over<'o>(
        &mut self,
        hash: u64,
        key: &[u8],
        data: &[u8],
        expiry: u64,
        cond: Cond,
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<bool, WriteError<Infallible>> {
        let (used, cap) = (self.used, self.cap);
        match self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            Some(e) => {
                if cond != Cond::Always && (cond == Cond::Nx) == live(&mut e.value, now).is_some() {
                    return Ok(false);
                }
                let mut value = Self::new_value(used, cap, &e.value, data)?;
                value.set_expiry(expiry);
                self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
                self.dead -= usize::from(e.value.is_none());
                e.value = Some(value);
                Ok(true)
            }
            None => {
                if cond != Cond::Always {
                    let exists = older.ok_or(WriteError::NeedsRead)?.bytes().is_some();
                    if (cond == Cond::Nx) == exists {
                        return Ok(false);
                    }
                }
                let mut value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
                value.set_expiry(expiry);
                self.insert_new(hash, key, Some(value))?;
                Ok(true)
            }
        }
    }

    /// GETSET: sets `key` to `data` and returns the old value (moved out: lend it or drop it).
    pub fn getset(&mut self, hash: u64, key: &[u8], data: &[u8]) -> Result<Option<Value>, KvError> {
        match self.getset_over(hash, key, data, 0, no_older()).map_err(kv_only)? {
            Prev::Own(v) => Ok(Some(v)),
            _ => Ok(None),
        }
    }

    /// GETSET at `now` over `older` (asked for when the key is not here: the reply is its older value). The new value
    /// has no expiry.
    pub(crate) fn getset_over<'o>(
        &mut self,
        hash: u64,
        key: &[u8],
        data: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<Prev<'o>, WriteError<Infallible>> {
        let (used, cap) = (self.used, self.cap);
        if let Some(e) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            let value = Self::new_value(used, cap, &e.value, data)?;
            self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
            let old = e.value.replace(value);
            self.dead -= usize::from(old.is_none());
            return Ok(Prev::own(old, now));
        }
        let prev = older.ok_or(WriteError::NeedsRead)?;
        let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
        self.insert_new(hash, key, Some(value))?;
        Ok(Prev::Older(prev))
    }

    /// Deletes `key`: a tombstone, or no entry when the store keeps none. `Some(existed)`, `None` if the store has no
    /// entry for it (one hash lookup). A value expired at `now` did not exist, and stays.
    fn delete_entry(&mut self, hash: u64, key: &[u8], now: u64) -> Option<bool> {
        let Ok(mut occupied) = self.table.find_entry(hash, |e| e.hash == hash && *e.key == *key) else { return None };
        let e = occupied.get_mut();
        if live(&mut e.value, now).is_none() {
            return Some(false);
        }
        if self.tombstones {
            self.used -= value_cost(&e.value);
            e.value = None;
            self.dead += 1;
        } else {
            let (e, _) = occupied.remove();
            self.used -= entry_cost(e.key.len(), e.value.as_ref().map_or(0, Value::footprint));
        }
        Some(true)
    }

    /// DEL of one key: whether it existed.
    pub fn del(&mut self, hash: u64, key: &[u8]) -> bool {
        self.delete_entry(hash, key, 0).unwrap_or(false)
    }

    /// DEL at `now` over `older` (asked for when the key is not here: an older copy gets a tombstone, which may be
    /// refused by the cap).
    pub(crate) fn del_over<'o>(
        &mut self,
        hash: u64,
        key: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<bool, WriteError<Infallible>> {
        if let Some(existed) = self.delete_entry(hash, key, now) {
            return Ok(existed);
        }
        if older.ok_or(WriteError::NeedsRead)?.bytes().is_none() {
            return Ok(false);
        }
        self.insert_new(hash, key, None)?;
        Ok(true)
    }

    /// INCRBY `delta` (INCR, DECR and DECRBY are this with 1, -1 and the negation): the new value. A missing key
    /// counts as 0.
    pub fn incr_by(&mut self, hash: u64, key: &[u8], delta: i64) -> Result<i64, KvError> {
        self.incr_over(hash, key, delta, 0, no_older()).map_err(kv_only)
    }

    /// INCRBY at `now` over `older` (asked for when the key is not here: its base). The expiry of the base stays; an
    /// expired one counts as a missing key.
    pub(crate) fn incr_over<'o>(
        &mut self,
        hash: u64,
        key: &[u8],
        delta: i64,
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<i64, WriteError<Infallible>> {
        let mut digits = [0u8; 20];
        let (cap, used) = (self.cap, self.used);
        if let Some(e) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            let base = live(&mut e.value, now);
            let new = incr_result(base.as_deref().map(Value::as_slice), delta)?;
            let text = format_i64(new, &mut digits);
            match base {
                Some(v) => {
                    let old_fp = heap_cost(v.footprint());
                    if !admits(used, cap, old_fp, heap_cost(v.footprint_after_assign(text.len()))) {
                        return Err(KvError::Oom.into());
                    }
                    v.try_assign(text).map_err(|_| KvError::Oom)?;
                    self.used = used - old_fp + heap_cost(v.footprint());
                }
                None => {
                    let value = Self::new_value(used, cap, &e.value, text)?;
                    self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
                    self.dead -= usize::from(e.value.is_none());
                    e.value = Some(value);
                }
            }
            return Ok(new);
        }
        let older = older.ok_or(WriteError::NeedsRead)?;
        let new = incr_result(older.bytes(), delta)?;
        let text = format_i64(new, &mut digits);
        let mut value = Value::try_from_slice(text).map_err(|_| KvError::Oom)?;
        value.set_expiry(older.expiry());
        self.insert_new(hash, key, Some(value))?;
        Ok(new)
    }

    /// APPEND: the new length. A missing key is created.
    pub fn append(&mut self, hash: u64, key: &[u8], data: &[u8]) -> Result<usize, KvError> {
        self.append_over(hash, key, data, 0, no_older()).map_err(kv_only)
    }

    /// APPEND at `now` over `older` (asked for when the key is not here: its base, copied in front of `data`). The
    /// expiry of the base stays; an expired one counts as a missing key.
    pub(crate) fn append_over<'o>(
        &mut self,
        hash: u64,
        key: &[u8],
        data: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<usize, WriteError<Infallible>> {
        let (cap, used) = (self.cap, self.used);
        if let Some(e) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            match live(&mut e.value, now) {
                Some(v) => {
                    let old_fp = heap_cost(v.footprint());
                    let new_fp = heap_cost(v.footprint_after_append(data.len()).map_err(|_| KvError::Oom)?);
                    if !admits(used, cap, old_fp, new_fp) {
                        return Err(KvError::Oom.into());
                    }
                    v.try_append(data).map_err(|_| KvError::Oom)?;
                    self.used = used - old_fp + heap_cost(v.footprint());
                    return Ok(v.len());
                }
                None => {
                    let value = Self::new_value(used, cap, &e.value, data)?;
                    self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
                    self.dead -= usize::from(e.value.is_none());
                    let len = value.len();
                    e.value = Some(value);
                    return Ok(len);
                }
            }
        }
        let older = older.ok_or(WriteError::NeedsRead)?;
        let mut value = match older.bytes() {
            Some(base) => Value::try_concat_slices(base, data),
            None => Value::try_from_slice(data),
        }
        .map_err(|_| KvError::Oom)?;
        value.set_expiry(older.expiry());
        let len = value.len();
        self.insert_new(hash, key, Some(value))?;
        Ok(len)
    }

    /// Makes `key` a tombstone whatever its state here (replay of a `Del` record over older data).
    pub(crate) fn put_tombstone(&mut self, hash: u64, key: &[u8]) -> Result<(), KvError> {
        match self.lookup(hash, key) {
            Found::Value(_) => {
                let keep = core::mem::replace(&mut self.tombstones, true);
                let _ = self.delete_entry(hash, key, 0);
                self.tombstones = keep;
                Ok(())
            }
            Found::Tombstone => Ok(()),
            Found::Missing => self.insert_new(hash, key, None),
        }
    }

    /// FLUSHALL: removes every key (lent values live on until their loans return). Frees the table.
    pub fn flush(&mut self) {
        self.table = HashTable::new();
        self.used = 0;
        self.dead = 0;
    }

    /// Every key and its value, in no particular order (tombstones left out, expired values not).
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Value)> {
        self.table.iter().filter_map(|e| Some((&*e.key, e.value.as_ref()?)))
    }

    /// Every entry: its key and value (`None`: a tombstone), in no particular order.
    pub fn iter_all(&self) -> impl Iterator<Item = (&[u8], Option<&Value>)> {
        self.table.iter().map(|e| (&*e.key, e.value.as_ref()))
    }

    /// Recomputes the charge from the entries (tests: must equal [`used`](Self::used)).
    pub fn charged(&self) -> usize {
        self.table.iter().map(|e| entry_cost(e.key.len(), e.value.as_ref().map_or(0, Value::footprint))).sum()
    }
}

#[cfg(test)]
mod tests;
