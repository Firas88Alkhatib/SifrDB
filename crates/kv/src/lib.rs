//! SifrDB's per-core in-memory string store (roadmap 4.5, ADR 0005): one [`Store`] per core, touched only by that
//! core. The table is a `hashbrown::HashTable` keyed by a hash the caller supplies (the one `crates/shard` computed
//! once to route the key), so a key is hashed once per request. Values are [`Value`]s: reference counted by their
//! owner, lent zero-copy to readers ([`Loan`]) and copied on write while lent.
//!
//! **Memory.** Every entry is charged [`entry_cost`]: its key, its value's allocation (each rounded as the kernel heap
//! rounds it, [`heap_cost`]) and a fixed overhead for the table slot and the headers. A write that would grow the store
//! past its cap is refused with [`KvError::Oom`] (Redis's `OOM ...` reply), as is a write whose allocation fails (the
//! heap is shared); the store is unchanged then. A write that does not grow the store (an overwrite with a shorter
//! value, a refused NX) is never refused. A value still lent when it leaves the table stops being charged at once; its
//! bytes are freed when the last loan returns.
//!
//! `no_std` + `alloc`. Allocation is fallible everywhere (`try_reserve`, checked layouts): an out-of-memory heap gives
//! an error, never a panic.

#![no_std]

extern crate alloc;

pub mod fifo;
pub mod logged;
pub mod redo;
pub mod value;

use alloc::boxed::Box;

pub use fifo::Fifo;
use hashbrown::HashTable;
pub use logged::{Log, LoggedError};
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

struct Entry {
    hash: u64,
    key: Box<[u8]>,
    value: Value,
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

/// What an entry with a `key_len`-byte key and `value_footprint` heap bytes of value costs ([`heap_cost`] of each
/// allocation, plus [`ENTRY_OVERHEAD`]).
#[inline]
pub fn entry_cost(key_len: usize, value_footprint: usize) -> usize {
    ENTRY_OVERHEAD.saturating_add(heap_cost(key_len)).saturating_add(heap_cost(value_footprint))
}

/// One core's keys and values (module docs).
pub struct Store {
    table: HashTable<Entry>,
    used: usize,
    cap: usize,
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

impl Store {
    /// An empty store that may use up to `cap` bytes (as charged by [`entry_cost`]). Allocates nothing yet.
    pub fn new(cap: usize) -> Store {
        Store { table: HashTable::new(), used: 0, cap }
    }

    /// Bytes charged now.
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

    /// Keys stored.
    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    #[inline]
    fn find(&self, hash: u64, key: &[u8]) -> Option<&Entry> {
        self.table.find(hash, |e| e.hash == hash && *e.key == *key)
    }

    /// The value of `key` (`hash` is its key hash).
    #[inline]
    pub fn get(&self, hash: u64, key: &[u8]) -> Option<&Value> {
        self.find(hash, key).map(|e| &e.value)
    }

    pub fn exists(&self, hash: u64, key: &[u8]) -> bool {
        self.find(hash, key).is_some()
    }

    /// STRLEN: the value's length, 0 if absent.
    pub fn strlen(&self, hash: u64, key: &[u8]) -> usize {
        self.get(hash, key).map_or(0, Value::len)
    }

    /// Inserts a new entry (the key is absent); charges it.
    fn insert_new(&mut self, hash: u64, key: &[u8], value: Value) -> Result<(), KvError> {
        let cost = entry_cost(key.len(), value.footprint());
        if !admits(self.used, self.cap, 0, cost) {
            return Err(KvError::Oom);
        }
        let key = boxed_key(key)?;
        self.table.try_reserve(1, rehash).map_err(|_| KvError::Oom)?;
        // Room was reserved: no allocation here.
        self.table.insert_unique(hash, Entry { hash, key, value }, rehash);
        self.used += cost;
        Ok(())
    }

    /// SET with `cond`: whether it was set (`false`: NX found the key, or XX did not).
    pub fn set(&mut self, hash: u64, key: &[u8], data: &[u8], cond: Cond) -> Result<bool, KvError> {
        match self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            Some(_) if cond == Cond::Nx => Ok(false),
            None if cond == Cond::Xx => Ok(false),
            Some(_) => {
                self.replace(hash, key, data)?;
                Ok(true)
            }
            None => {
                let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
                self.insert_new(hash, key, value)?;
                Ok(true)
            }
        }
    }

    /// Replaces an existing key's value with a copy of `data`; returns the old value.
    fn replace(&mut self, hash: u64, key: &[u8], data: &[u8]) -> Result<Value, KvError> {
        let (cap, used) = (self.cap, self.used);
        let entry = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key).ok_or(KvError::Oom)?;
        let old_fp = heap_cost(entry.value.footprint());
        let new_fp = heap_cost(Value::footprint_of(data.len()));
        if !admits(used, cap, old_fp, new_fp) {
            return Err(KvError::Oom);
        }
        let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
        self.used = used - old_fp + heap_cost(value.footprint());
        Ok(core::mem::replace(&mut entry.value, value))
    }

    /// GETSET: sets `key` to `data` and returns the old value (moved out: lend it or drop it).
    pub fn getset(&mut self, hash: u64, key: &[u8], data: &[u8]) -> Result<Option<Value>, KvError> {
        if self.exists(hash, key) {
            self.replace(hash, key, data).map(Some)
        } else {
            let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
            self.insert_new(hash, key, value)?;
            Ok(None)
        }
    }

    /// DEL of one key: whether it existed.
    pub fn del(&mut self, hash: u64, key: &[u8]) -> bool {
        match self.table.find_entry(hash, |e| e.hash == hash && *e.key == *key) {
            Ok(occupied) => {
                let (e, _) = occupied.remove();
                self.used -= entry_cost(e.key.len(), e.value.footprint());
                true
            }
            Err(_) => false,
        }
    }

    /// INCRBY `delta` (INCR, DECR and DECRBY are this with 1, -1 and the negation): the new value. A missing key
    /// counts as 0.
    pub fn incr_by(&mut self, hash: u64, key: &[u8], delta: i64) -> Result<i64, KvError> {
        let mut digits = [0u8; 20];
        let (cap, used) = (self.cap, self.used);
        if let Some(entry) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            let current = resp::parse_i64(entry.value.as_slice()).ok_or(KvError::NotInteger)?;
            let new = current.checked_add(delta).ok_or(KvError::Overflow)?;
            let text = format_i64(new, &mut digits);
            let old_fp = heap_cost(entry.value.footprint());
            if !admits(used, cap, old_fp, heap_cost(entry.value.footprint_after_assign(text.len()))) {
                return Err(KvError::Oom);
            }
            entry.value.try_assign(text).map_err(|_| KvError::Oom)?;
            self.used = used - old_fp + heap_cost(entry.value.footprint());
            return Ok(new);
        }
        let text = format_i64(delta, &mut digits);
        let value = Value::try_from_slice(text).map_err(|_| KvError::Oom)?;
        self.insert_new(hash, key, value)?;
        Ok(delta)
    }

    /// APPEND: the new length. A missing key is created.
    pub fn append(&mut self, hash: u64, key: &[u8], data: &[u8]) -> Result<usize, KvError> {
        let (cap, used) = (self.cap, self.used);
        if let Some(entry) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
            let old_fp = heap_cost(entry.value.footprint());
            let new_fp = heap_cost(entry.value.footprint_after_append(data.len()).map_err(|_| KvError::Oom)?);
            if !admits(used, cap, old_fp, new_fp) {
                return Err(KvError::Oom);
            }
            entry.value.try_append(data).map_err(|_| KvError::Oom)?;
            self.used = used - old_fp + heap_cost(entry.value.footprint());
            return Ok(entry.value.len());
        }
        let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
        let len = value.len();
        self.insert_new(hash, key, value)?;
        Ok(len)
    }

    /// FLUSHALL: removes every key (lent values live on until their loans return). Frees the table.
    pub fn flush(&mut self) {
        self.table = HashTable::new();
        self.used = 0;
    }

    /// Every key and its value, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Value)> {
        self.table.iter().map(|e| (&*e.key, &e.value))
    }

    /// Recomputes the charge from the entries (tests: must equal [`used`](Self::used)).
    pub fn charged(&self) -> usize {
        self.table.iter().map(|e| entry_cost(e.key.len(), e.value.footprint())).sum()
    }
}

#[cfg(test)]
mod tests;
