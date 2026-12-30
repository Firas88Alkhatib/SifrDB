//! Writes through a write-ahead log (roadmap 6.2): each computes the write's outcome and allocates everything it needs
//! (*stages* it: admitted by the cap, the new value and key allocated, the table slot reserved), then appends its redo
//! record ([`redo`](crate::redo)) to the [`Log`], and only then applies it, which cannot fail. So a write that the log
//! refuses (full) or that the store refuses (cap, heap) changes nothing, and every applied write has its record in the
//! log, in the order the writes were applied. A write that changes nothing appends nothing. The store records the
//! LSN of every record it applied ([`Store::lsn_range`]).
//!
//! The results are those of the unlogged commands (`Store::set` and the others); the unlogged ones stay for a server
//! without a log (no staging cost). The `_over` forms take the key's older state for a key the store does not have
//! (`Store::set_over` and the others, roadmap 7.3b-i), and the time expiries are judged by (ADR 0013).
//!
//! **What a record may rely on.** Replay judges no expiry, so a write to a key that reads as absent logs an absolute
//! record: an `Append` always had a live base when it was logged, and an `Expire` a live value.

use alloc::{boxed::Box, vec::Vec};

use crate::{
    Cond, Entry, Found, KvError, Older, Prev, Store, Value, WriteError, admits, boxed_key, entry_cost,
    exec::{KeyList, PairList},
    format_i64, heap_cost, incr_result, no_older, redo, rehash,
    value::expired,
    value_cost,
};

/// Where logged writes append their records.
pub trait Log {
    type Error;
    /// Appends one record: the concatenation of `parts`; its LSN. On an error nothing was appended.
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, Self::Error>;
}

/// Why a logged write failed. Nothing changed in the store, and nothing was appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoggedError<E> {
    Kv(KvError),
    Log(E),
}

impl<E> From<WriteError<E>> for LoggedError<E> {
    fn from(e: WriteError<E>) -> Self {
        match e {
            WriteError::Kv(e) => LoggedError::Kv(e),
            WriteError::Log(e) => LoggedError::Log(e),
            WriteError::NeedsRead => {
                debug_assert!(false, "kv: an older state was supplied, yet a read was asked for");
                LoggedError::Kv(KvError::Oom)
            }
        }
    }
}

/// Pairs an MSET sets on one core without an allocation for its staging and its record.
pub const FEW_PAIRS: usize = 8;

/// An MSET's pair, copied: the key (if the store has no entry for it) and the value.
type StagedPair = (Option<Box<[u8]>>, Value);

/// A write that was admitted and allocated: [`Store::apply`] cannot fail. Valid only until the store changes.
enum Staged<'a> {
    /// A new key (the table has room reserved for it); `None`: a tombstone.
    Insert { hash: u64, key: Box<[u8]>, value: Option<Value>, cost: usize },
    /// An existing key's value (or tombstone) replaced.
    Replace { hash: u64, key: &'a [u8], value: Value },
    /// An existing key's unique value appended to in place (it has the room).
    AppendInPlace { hash: u64, key: &'a [u8], data: &'a [u8] },
}

/// A key iterator as a [`KeyList`] (each lookup walks it from the start: for few keys).
struct IterKeys<'k, I>(I, core::marker::PhantomData<&'k [u8]>);

impl<'k, I: Iterator<Item = (u64, &'k [u8])> + Clone> KeyList for IterKeys<'k, I> {
    fn count(&self) -> usize {
        self.0.clone().count()
    }

    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        self.0.clone().nth(i)
    }
}

/// Appends `parts` to `log`; the store notes the LSN.
fn append<L: Log>(s: &mut Store, log: &mut L, parts: &[&[u8]]) -> Result<(), WriteError<L::Error>> {
    let lsn = log.append(parts).map_err(WriteError::Log)?;
    s.note_lsn(lsn);
    Ok(())
}

/// Appends the record of `key` = `value`: `Set`, or `SetEx` with an `expiry`.
fn append_set<L: Log>(
    s: &mut Store,
    log: &mut L,
    key: &[u8],
    value: &[u8],
    expiry: u64,
) -> Result<(), WriteError<L::Error>> {
    let len = redo::key_len(key);
    match expiry {
        0 => append(s, log, &[&[redo::SET], &len, key, value]),
        _ => append(s, log, &[&[redo::SET_EX], &expiry.to_le_bytes(), &len, key, value]),
    }
}

impl Store {
    /// Stages `key` = a copy of `data` with `expiry` (insert, or replace a value or a tombstone).
    fn stage_value<'a>(&mut self, hash: u64, key: &'a [u8], data: &[u8], expiry: u64) -> Result<Staged<'a>, KvError> {
        match self.stage_replace(hash, key, data, expiry)? {
            Some(staged) => Ok(staged),
            None => self.stage_insert(hash, key, Some(data), expiry),
        }
    }

    /// Stages a copy of `data` with `expiry` over `key`'s entry (a value or a tombstone); `None` if the key has none.
    fn stage_replace<'a>(
        &mut self,
        hash: u64,
        key: &'a [u8],
        data: &[u8],
        expiry: u64,
    ) -> Result<Option<Staged<'a>>, KvError> {
        let Some(e) = self.find(hash, key) else { return Ok(None) };
        if !admits(self.used, self.cap, value_cost(&e.value), heap_cost(Value::footprint_of(data.len()))) {
            return Err(KvError::Oom);
        }
        let mut value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
        value.set_expiry(expiry);
        Ok(Some(Staged::Replace { hash, key, value }))
    }

    /// Stages a new entry for the absent `key`: a copy of `data` with `expiry`, or a tombstone.
    fn stage_insert<'a>(
        &mut self,
        hash: u64,
        key: &[u8],
        data: Option<&[u8]>,
        expiry: u64,
    ) -> Result<Staged<'a>, KvError> {
        let cost = entry_cost(key.len(), data.map_or(0, |d| Value::footprint_of(d.len())));
        if !admits(self.used, self.cap, 0, cost) {
            return Err(KvError::Oom);
        }
        let value = match data {
            Some(d) => {
                let mut v = Value::try_from_slice(d).map_err(|_| KvError::Oom)?;
                v.set_expiry(expiry);
                Some(v)
            }
            None => None,
        };
        let boxed = boxed_key(key)?;
        self.table.try_reserve(1, rehash).map_err(|_| KvError::Oom)?;
        Ok(Staged::Insert { hash, key: boxed, value, cost })
    }

    /// Applies a staged write (nothing changed the store since it was staged); a replaced value comes back.
    fn apply(&mut self, staged: Staged<'_>) -> Option<Value> {
        match staged {
            Staged::Insert { hash, key, value, cost } => {
                self.dead += usize::from(value.is_none());
                // Room was reserved when staged: no allocation here.
                self.table.insert_unique(hash, Entry { hash, key, value }, rehash);
                self.used += cost;
                None
            }
            Staged::Replace { hash, key, value } => {
                let used = self.used;
                let Some(e) = self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) else {
                    debug_assert!(false, "kv: a staged key vanished");
                    return None;
                };
                self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
                let old = e.value.replace(value);
                self.dead -= usize::from(old.is_none());
                old
            }
            Staged::AppendInPlace { hash, key, data } => {
                let done = self
                    .table
                    .find_mut(hash, |e| e.hash == hash && *e.key == *key)
                    .and_then(|e| e.value.as_mut())
                    .is_some_and(|v| v.append_in_place(data));
                debug_assert!(done, "kv: a staged in-place append no longer fits");
                None
            }
        }
    }

    /// SET with `cond` through `log`: whether it was set. Logs `Set`.
    pub fn set_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
        cond: Cond,
    ) -> Result<bool, LoggedError<L::Error>> {
        Ok(self.set_logged_over(log, hash, key, data, 0, cond, 0, no_older())?)
    }

    /// `set_logged` with `expiry` at `now` over `older` (`Store::set_over`). Logs `SetEx` if there is an expiry.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_logged_over<'o, L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
        expiry: u64,
        cond: Cond,
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<bool, WriteError<L::Error>> {
        if cond != Cond::Always {
            let exists = match self.lookup_at(hash, key, now) {
                Found::Value(_) => true,
                Found::Tombstone => false,
                Found::Missing => older.ok_or(WriteError::NeedsRead)?.bytes().is_some(),
            };
            if (cond == Cond::Nx) == exists {
                return Ok(false);
            }
        }
        let staged = self.stage_value(hash, key, data, expiry)?;
        append_set(self, log, key, data, expiry)?;
        self.apply(staged);
        Ok(true)
    }

    /// GETSET through `log`: the old value. Logs `Set`.
    pub fn getset_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
    ) -> Result<Option<Value>, LoggedError<L::Error>> {
        match self.getset_logged_over(log, hash, key, data, 0, no_older())? {
            Prev::Own(v) => Ok(Some(v)),
            _ => Ok(None),
        }
    }

    /// `getset_logged` at `now` over `older` (`Store::getset_over`).
    pub(crate) fn getset_logged_over<'o, L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<Prev<'o>, WriteError<L::Error>> {
        // One lookup: a miss asks for the older state before anything is copied.
        let (staged, below) = match self.stage_replace(hash, key, data, 0)? {
            Some(staged) => (staged, None),
            None => {
                let o = older.ok_or(WriteError::NeedsRead)?;
                (self.stage_insert(hash, key, Some(data), 0)?, Some(o))
            }
        };
        append_set(self, log, key, data, 0)?;
        let old = self.apply(staged);
        Ok(match below {
            Some(o) => Prev::Older(o),
            None => Prev::own(old, now),
        })
    }

    /// INCRBY through `log`: the new value. Logs `Set` of its decimal text, or `SetEx` when the key has an expiry (an
    /// absolute record: replay needs no base).
    pub fn incr_by_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        delta: i64,
    ) -> Result<i64, LoggedError<L::Error>> {
        Ok(self.incr_logged_over(log, hash, key, delta, 0, no_older())?)
    }

    /// `incr_by_logged` at `now` over `older` (`Store::incr_over`).
    pub(crate) fn incr_logged_over<'o, L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        delta: i64,
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<i64, WriteError<L::Error>> {
        let (new, expiry) = match self.lookup_at(hash, key, now) {
            Found::Value(v) => (incr_result(Some(v.as_slice()), delta)?, v.expiry()),
            Found::Tombstone => (incr_result(None, delta)?, 0),
            Found::Missing => {
                let o = older.ok_or(WriteError::NeedsRead)?;
                (incr_result(o.bytes(), delta)?, o.expiry())
            }
        };
        let mut digits = [0u8; 20];
        let text = format_i64(new, &mut digits);
        let staged = self.stage_value(hash, key, text, expiry)?;
        append_set(self, log, key, text, expiry)?;
        self.apply(staged);
        Ok(new)
    }

    /// APPEND through `log`: the new length. Logs `Append` of `data`, or `Set` if the key was absent.
    pub fn append_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
    ) -> Result<usize, LoggedError<L::Error>> {
        Ok(self.append_logged_over(log, hash, key, data, 0, no_older())?)
    }

    /// `append_logged` at `now` over `older` (`Store::append_over`). Over a live base the record is relative (`Append`
    /// of `data`): replay resolves the base again ([`Memtables::replay`](crate::Memtables::replay)). A key that is
    /// absent, deleted or expired logs a `Set`: replay would append to the dead value (ADR 0013).
    pub(crate) fn append_logged_over<'o, L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<usize, WriteError<L::Error>> {
        // `based`: there is a live value to append to.
        let (staged, len, based) = match self.lookup_at(hash, key, now) {
            Found::Value(v) => {
                let len = v.len().checked_add(data.len()).ok_or(KvError::Oom)?;
                let old_fp = heap_cost(v.footprint());
                let new_fp = heap_cost(v.footprint_after_append(data.len()).map_err(|_| KvError::Oom)?);
                if !admits(self.used, self.cap, old_fp, new_fp) {
                    return Err(KvError::Oom.into());
                }
                if v.loans() == 0 && v.capacity() - v.len() >= data.len() {
                    (Staged::AppendInPlace { hash, key, data }, len, true)
                } else {
                    let value = v.try_concat(data).map_err(|_| KvError::Oom)?;
                    (Staged::Replace { hash, key, value }, len, true)
                }
            }
            Found::Tombstone => (self.stage_value(hash, key, data, 0)?, data.len(), false),
            Found::Missing => match older.ok_or(WriteError::NeedsRead)? {
                Older::Absent => (self.stage_insert(hash, key, Some(data), 0)?, data.len(), false),
                o @ (Older::Frozen(_) | Older::Table { .. }) => {
                    let base = o.bytes().unwrap_or_default();
                    let mut value = Value::try_concat_slices(base, data).map_err(|_| KvError::Oom)?;
                    value.set_expiry(o.expiry());
                    let cost = entry_cost(key.len(), value.footprint());
                    if !admits(self.used, self.cap, 0, cost) {
                        return Err(KvError::Oom.into());
                    }
                    let boxed = boxed_key(key)?;
                    self.table.try_reserve(1, rehash).map_err(|_| KvError::Oom)?;
                    let len = value.len();
                    (Staged::Insert { hash, key: boxed, value: Some(value), cost }, len, true)
                }
            },
        };
        if based {
            append(self, log, &[&[redo::APPEND], &redo::key_len(key), key, data])?;
        } else {
            // No expiry, so a plain `Set`. Written out: calling `append_set` here slowed the `Append` branch too.
            append(self, log, &[&[redo::SET], &redo::key_len(key), key, data])?;
        }
        self.apply(staged);
        Ok(len)
    }

    /// DEL of one key through `log`: whether it existed. Logs `Del` if it did.
    pub fn del_logged<L: Log>(&mut self, log: &mut L, hash: u64, key: &[u8]) -> Result<bool, L::Error> {
        match self.del_logged_over(log, hash, key, 0, no_older()) {
            Ok(hit) => Ok(hit),
            Err(WriteError::Log(e)) => Err(e),
            // No tombstone is inserted without an older copy: neither the cap nor a read can refuse it.
            Err(_) => Ok(false),
        }
    }

    /// `del_logged` at `now` over `older` (`Store::del_over`).
    pub(crate) fn del_logged_over<'o, L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<bool, WriteError<L::Error>> {
        let staged = match self.lookup_at(hash, key, now) {
            Found::Value(_) => None,
            Found::Tombstone => return Ok(false),
            Found::Missing => {
                if older.ok_or(WriteError::NeedsRead)?.bytes().is_none() {
                    return Ok(false);
                }
                Some(self.stage_insert(hash, key, None, 0)?)
            }
        };
        append(self, log, &[&[redo::DEL], &redo::key_len(key), key])?;
        match staged {
            Some(s) => {
                self.apply(s);
            }
            None => {
                let _ = self.delete_entry(hash, key, now);
            }
        }
        Ok(true)
    }

    /// EXPIRE and PERSIST at `now`, through `log` if any: `key`'s value gets `expiry` (0: none; a time already past is
    /// a DEL, which the caller runs instead) over `older` (asked for when the key is not here). Whether it did:
    /// `false` for an absent key, and for a value without expiry that is to have none. A value here changes in place,
    /// also while lent; one that lives only below is copied here with the new expiry, staged before anything is
    /// logged. Logs `Expire`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn expire_over<'o, L: Log>(
        &mut self,
        log: Option<&mut L>,
        hash: u64,
        key: &[u8],
        expiry: u64,
        now: u64,
        older: Option<Older<'o>>,
    ) -> Result<bool, WriteError<L::Error>> {
        debug_assert!(!expired(expiry, now), "kv: an EXPIRE into the past is a DEL");
        let staged = match self.lookup_at(hash, key, now) {
            Found::Value(v) if expiry == 0 && v.expiry() == 0 => return Ok(false),
            Found::Value(_) => None,
            Found::Tombstone => return Ok(false),
            Found::Missing => {
                let o = older.ok_or(WriteError::NeedsRead)?;
                let Some(base) = o.bytes() else { return Ok(false) };
                if expiry == 0 && o.expiry() == 0 {
                    return Ok(false);
                }
                Some(self.stage_insert(hash, key, Some(base), expiry)?)
            }
        };
        if let Some(log) = log {
            append(self, log, &[&[redo::EXPIRE], &expiry.to_le_bytes(), &redo::key_len(key), key])?;
        }
        match staged {
            Some(s) => {
                self.apply(s);
            }
            None => {
                if let Some(v) = self.value_mut(hash, key) {
                    v.set_expiry(expiry);
                }
            }
        }
        Ok(true)
    }

    /// Replays an `Expire` record: the value here gets `expiry`; a key not here is copied from `base`, its value below
    /// (`None`: it has none, or the key has an entry here), with it. Nothing to change: nothing done (a FLUSHALL later
    /// in the log already removed the base).
    pub(crate) fn replay_expire(
        &mut self,
        hash: u64,
        key: &[u8],
        expiry: u64,
        base: Option<&[u8]>,
    ) -> Result<(), KvError> {
        match (self.lookup(hash, key), base) {
            (Found::Value(_), _) => {
                if let Some(v) = self.value_mut(hash, key) {
                    v.set_expiry(expiry);
                }
            }
            (Found::Missing, Some(base)) => {
                let staged = self.stage_insert(hash, key, Some(base), expiry)?;
                self.apply(staged);
            }
            (Found::Tombstone, _) | (Found::Missing, None) => {}
        }
        Ok(())
    }

    /// DEL of several keys (`(hash, key)`; repeats count once, as Redis's) through `log`: how many existed. Logs one
    /// `Del` record with the keys that exist, built in `scratch` (reused: it allocates only to grow).
    pub fn del_many_logged<'k, L: Log>(
        &mut self,
        log: &mut L,
        keys: impl Iterator<Item = (u64, &'k [u8])> + Clone,
        scratch: &mut Vec<u8>,
    ) -> Result<usize, LoggedError<L::Error>> {
        let r = self.del_many_over(
            Some(log),
            &IterKeys(keys, core::marker::PhantomData),
            0,
            |_, _, _| Some(false),
            scratch,
        );
        Ok(r?)
    }

    /// DEL at `now` of the keys of `keys` this store owns (repeats count once), through `log` if any: how many existed.
    /// Logs one `Del` record with the keys that exist (built in `scratch`). `below(i, hash, key)` tells whether a key
    /// the store does not have exists below it (`None`: not known yet: [`WriteError::NeedsRead`], nothing changed).
    /// Keys that exist only below get tombstones, staged (cap, key copies, table room) before anything is logged.
    pub(crate) fn del_many_over<L: Log>(
        &mut self,
        log: Option<&mut L>,
        keys: &dyn KeyList,
        now: u64,
        below: impl Fn(usize, u64, &[u8]) -> Option<bool>,
        scratch: &mut Vec<u8>,
    ) -> Result<usize, WriteError<L::Error>> {
        // Pass 1: what exists, and the tombstones to insert (an upper bound: a repeated key is counted per mention).
        let (mut record, mut inserts, mut insert_cost) = (1usize, 0usize, 0usize);
        for i in 0..keys.count() {
            let Some((hash, key)) = keys.key(i) else { continue };
            let exists = match self.lookup_at(hash, key, now) {
                Found::Value(_) => true,
                Found::Tombstone => false,
                Found::Missing => {
                    let below = below(i, hash, key).ok_or(WriteError::NeedsRead)?;
                    if below {
                        inserts += 1;
                        insert_cost = insert_cost.saturating_add(entry_cost(key.len(), 0));
                    }
                    below
                }
            };
            if exists {
                record = record.saturating_add(redo::KEY_RECORD_OVERHEAD - 1 + key.len());
            }
        }
        if record == 1 {
            return Ok(0);
        }
        let mut boxes: Vec<Box<[u8]>> = Vec::new();
        if inserts > 0 {
            if !admits(self.used, self.cap, 0, insert_cost) {
                return Err(KvError::Oom.into());
            }
            boxes.try_reserve_exact(inserts).map_err(|_| KvError::Oom)?;
            for i in 0..keys.count() {
                let Some((hash, key)) = keys.key(i) else { continue };
                if matches!(self.lookup(hash, key), Found::Missing) && below(i, hash, key) == Some(true) {
                    boxes.push(boxed_key(key)?);
                }
            }
            self.table.try_reserve(inserts, rehash).map_err(|_| KvError::Oom)?;
        }
        if let Some(log) = log {
            scratch.clear();
            scratch.try_reserve(record).map_err(|_| KvError::Oom)?;
            scratch.push(redo::DEL);
            for i in 0..keys.count() {
                let Some((hash, key)) = keys.key(i) else { continue };
                let exists = match self.lookup_at(hash, key, now) {
                    Found::Value(_) => true,
                    Found::Tombstone => false,
                    Found::Missing => below(i, hash, key) == Some(true),
                };
                if exists {
                    scratch.extend_from_slice(&redo::key_len(key));
                    scratch.extend_from_slice(key);
                }
            }
            append(self, log, &[scratch])?;
        }
        // Pass 2: apply, in order (a repeat finds the tombstone or the removal of its first mention).
        let mut boxes = boxes.into_iter();
        let mut n = 0;
        for i in 0..keys.count() {
            let Some((hash, key)) = keys.key(i) else { continue };
            match self.delete_entry(hash, key, now) {
                Some(hit) => n += usize::from(hit),
                None if below(i, hash, key) == Some(true) => {
                    // Boxes are in mention order; a repeated key's extra box (never used) is skipped.
                    let Some(boxed) = boxes.by_ref().find(|b| **b == *key) else {
                        debug_assert!(false, "kv: a staged tombstone is missing");
                        continue;
                    };
                    // Room and charge were staged above: no allocation, no refusal.
                    self.table.insert_unique(hash, Entry { hash, key: boxed, value: None }, rehash);
                    self.used += entry_cost(key.len(), 0);
                    self.dead += 1;
                    n += 1;
                }
                None => {}
            }
        }
        Ok(n)
    }

    /// Sets every pair of `pairs` this store owns, without expiry (a blind write; a key named twice ends with its last
    /// value), all or nothing, through `log` if any: one `SetMany` record. Staged first: the cap judges the end state
    /// (a replaced value's charge is credited and a repeated key counts once), then every key and value is copied and
    /// the table room reserved; then the record is appended (its lengths built in `scratch`, the keys and values as
    /// they are), and the apply cannot fail. Up to [`FEW_PAIRS`] pairs need no allocation beyond the entries' own.
    pub(crate) fn set_many_over<L: Log>(
        &mut self,
        log: Option<&mut L>,
        pairs: &dyn PairList,
        scratch: &mut Vec<u8>,
    ) -> Result<(), WriteError<L::Error>> {
        let owned = || (0..pairs.count()).filter_map(|i| pairs.key(i).map(|(hash, key)| (hash, key, pairs.value(i))));
        // An upper bound of the growth first (nothing credited): exact only when that does not fit.
        let (mut n, mut grow) = (0usize, 0usize);
        for (_, key, value) in owned() {
            n += 1;
            grow = grow.saturating_add(entry_cost(key.len(), Value::footprint_of(value.len())));
        }
        if n == 0 {
            return Ok(());
        }
        if !admits(self.used, self.cap, 0, grow) {
            let (old, new) = self.many_charges(pairs);
            if !admits(self.used, self.cap, old, new) {
                return Err(KvError::Oom.into());
            }
        }
        // The new entries: the value, and the key's copy if the store has no entry for it.
        let mut few = [const { None }; FEW_PAIRS];
        let mut many = Vec::new();
        let staged: &mut [Option<StagedPair>] = if n <= FEW_PAIRS {
            &mut few[..n]
        } else {
            many.try_reserve_exact(n).map_err(|_| KvError::Oom)?;
            many.resize_with(n, || None);
            &mut many
        };
        let mut inserts = 0;
        for (slot, (hash, key, value)) in staged.iter_mut().zip(owned()) {
            let boxed = match self.find(hash, key) {
                Some(_) => None,
                None => {
                    inserts += 1;
                    Some(boxed_key(key)?)
                }
            };
            *slot = Some((boxed, Value::try_from_slice(value).map_err(|_| KvError::Oom)?));
        }
        self.table.try_reserve(inserts, rehash).map_err(|_| KvError::Oom)?;
        if let Some(log) = log {
            scratch.clear();
            scratch.try_reserve(n * redo::PAIR_OVERHEAD).map_err(|_| KvError::Oom)?;
            for (_, key, value) in owned() {
                scratch.extend_from_slice(&redo::pair_header(key, value));
            }
            // The tag, then three parts per pair.
            let mut few: [&[u8]; 1 + 3 * FEW_PAIRS] = [&[]; 1 + 3 * FEW_PAIRS];
            let mut many = Vec::new();
            let parts: &mut [&[u8]] = if n <= FEW_PAIRS {
                &mut few[..1 + 3 * n]
            } else {
                many.try_reserve_exact(1 + 3 * n).map_err(|_| KvError::Oom)?;
                many.resize(1 + 3 * n, &[][..]);
                &mut many
            };
            parts[0] = &[redo::SET_MANY];
            let headers = scratch.as_chunks::<{ redo::PAIR_OVERHEAD }>().0;
            for ((part, header), (_, key, value)) in
                parts[1..].as_chunks_mut::<3>().0.iter_mut().zip(headers).zip(owned())
            {
                *part = [header, key, value];
            }
            append(self, log, parts)?;
        }
        // Applied in order (a repeated new key finds the entry of its first mention: its own copy is dropped).
        for (slot, (hash, key, _)) in staged.iter_mut().zip(owned()) {
            let Some((boxed, value)) = slot.take() else { continue };
            let used = self.used;
            match self.table.find_mut(hash, |e| e.hash == hash && *e.key == *key) {
                Some(e) => {
                    self.used = used - value_cost(&e.value) + heap_cost(value.footprint());
                    self.dead -= usize::from(e.value.replace(value).is_none());
                }
                None => {
                    let Some(key) = boxed else {
                        debug_assert!(false, "kv: a staged key vanished");
                        continue;
                    };
                    self.used += entry_cost(key.len(), value.footprint());
                    // Room was reserved above: no allocation here.
                    self.table.insert_unique(hash, Entry { hash, key, value: Some(value) }, rehash);
                }
            }
        }
        Ok(())
    }

    /// The charges `pairs`' keys have now and would have with their last values, each key once. Quadratic in the
    /// pairs (at most half a request's arguments), and only for a store near its cap.
    fn many_charges(&self, pairs: &dyn PairList) -> (usize, usize) {
        let n = pairs.count();
        let (mut old, mut new) = (0usize, 0usize);
        for i in 0..n {
            let Some((hash, key)) = pairs.key(i) else { continue };
            if (i + 1..n).any(|j| pairs.key(j).is_some_and(|(h, k)| h == hash && k == key)) {
                continue;
            }
            if let Some(e) = self.find(hash, key) {
                old = old.saturating_add(entry_cost(key.len(), e.value.as_ref().map_or(0, Value::footprint)));
            }
            new = new.saturating_add(entry_cost(key.len(), Value::footprint_of(pairs.value(i).len())));
        }
        (old, new)
    }

    /// FLUSHALL through `log`. Logs `FlushAll` unless the store is empty.
    pub fn flush_logged<L: Log>(&mut self, log: &mut L) -> Result<(), L::Error> {
        if self.entries() == 0 {
            return Ok(());
        }
        let lsn = log.append(&[&[redo::FLUSH_ALL]])?;
        self.flush();
        self.note_lsn(lsn);
        Ok(())
    }
}

/// No log: for [`exec::execute`](crate::exec::execute) on a server without durability (`None` for its log).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoLog;

impl Log for NoLog {
    type Error = core::convert::Infallible;

    fn append(&mut self, _: &[&[u8]]) -> Result<u64, Self::Error> {
        Ok(0)
    }
}
