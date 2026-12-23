//! Writes through a write-ahead log (roadmap 6.2): each computes the write's outcome and allocates everything it needs
//! (*stages* it: admitted by the cap, the new value and key allocated, the table slot reserved), then appends its redo
//! record ([`redo`](crate::redo)) to the [`Log`], and only then applies it, which cannot fail. So a write that the log
//! refuses (full) or that the store refuses (cap, heap) changes nothing, and every applied write has its record in the
//! log, in the order the writes were applied. A write that changes nothing appends nothing.
//!
//! The results are those of the unlogged commands (`Store::set` and the others); the unlogged ones stay for a server
//! without a log (no staging cost).

use alloc::{boxed::Box, vec::Vec};

use crate::{Cond, Entry, KvError, Store, Value, admits, boxed_key, entry_cost, format_i64, heap_cost, redo, rehash};

/// Where logged writes append their records.
pub trait Log {
    type Error;
    /// Appends one record: the concatenation of `parts`. On an error nothing was appended.
    fn append(&mut self, parts: &[&[u8]]) -> Result<(), Self::Error>;
}

/// Why a logged write failed. Nothing changed in the store, and nothing was appended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoggedError<E> {
    Kv(KvError),
    Log(E),
}

/// A write that was admitted and allocated: [`Store::apply`] cannot fail. Valid only until the store changes.
enum Staged<'a> {
    /// A new key (the table has room reserved for it).
    Insert { hash: u64, key: Box<[u8]>, value: Value, cost: usize },
    /// An existing key's value replaced.
    Replace { hash: u64, key: &'a [u8], value: Value },
    /// An existing key's unique value appended to in place (it has the room).
    AppendInPlace { hash: u64, key: &'a [u8], data: &'a [u8] },
}

/// The SET record of `key` = `value`, in parts.
fn set_record<'a>(key: &'a [u8], len: &'a [u8; 4], value: &'a [u8]) -> [&'a [u8]; 4] {
    [&[redo::SET], len, key, value]
}

impl Store {
    /// Stages `key` = a copy of `data` (insert or replace).
    fn stage_value<'a>(&mut self, hash: u64, key: &'a [u8], data: &[u8]) -> Result<Staged<'a>, KvError> {
        let new_fp = Value::footprint_of(data.len());
        if let Some(e) = self.find(hash, key) {
            if !admits(self.used, self.cap, heap_cost(e.value.footprint()), heap_cost(new_fp)) {
                return Err(KvError::Oom);
            }
            let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
            return Ok(Staged::Replace { hash, key, value });
        }
        let cost = entry_cost(key.len(), new_fp);
        if !admits(self.used, self.cap, 0, cost) {
            return Err(KvError::Oom);
        }
        let value = Value::try_from_slice(data).map_err(|_| KvError::Oom)?;
        let boxed = boxed_key(key)?;
        self.table.try_reserve(1, rehash).map_err(|_| KvError::Oom)?;
        Ok(Staged::Insert { hash, key: boxed, value, cost })
    }

    /// Applies a staged write (nothing changed the store since it was staged); a replaced value comes back.
    fn apply(&mut self, staged: Staged<'_>) -> Option<Value> {
        match staged {
            Staged::Insert { hash, key, value, cost } => {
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
                self.used = used - heap_cost(e.value.footprint()) + heap_cost(value.footprint());
                Some(core::mem::replace(&mut e.value, value))
            }
            Staged::AppendInPlace { hash, key, data } => {
                let done = self
                    .table
                    .find_mut(hash, |e| e.hash == hash && *e.key == *key)
                    .is_some_and(|e| e.value.append_in_place(data));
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
        let exists = self.exists(hash, key);
        if (cond == Cond::Nx && exists) || (cond == Cond::Xx && !exists) {
            return Ok(false);
        }
        let staged = self.stage_value(hash, key, data).map_err(LoggedError::Kv)?;
        log.append(&set_record(key, &redo::key_len(key), data)).map_err(LoggedError::Log)?;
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
        let staged = self.stage_value(hash, key, data).map_err(LoggedError::Kv)?;
        log.append(&set_record(key, &redo::key_len(key), data)).map_err(LoggedError::Log)?;
        Ok(self.apply(staged))
    }

    /// INCRBY through `log`: the new value. Logs `Set` of its decimal text.
    pub fn incr_by_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        delta: i64,
    ) -> Result<i64, LoggedError<L::Error>> {
        let new = match self.get(hash, key) {
            Some(v) => {
                let current = resp::parse_i64(v.as_slice()).ok_or(LoggedError::Kv(KvError::NotInteger))?;
                current.checked_add(delta).ok_or(LoggedError::Kv(KvError::Overflow))?
            }
            None => delta,
        };
        let mut digits = [0u8; 20];
        let text = format_i64(new, &mut digits);
        let staged = self.stage_value(hash, key, text).map_err(LoggedError::Kv)?;
        log.append(&set_record(key, &redo::key_len(key), text)).map_err(LoggedError::Log)?;
        self.apply(staged);
        Ok(new)
    }

    /// APPEND through `log`: the new length. Logs `Append` of `data`.
    pub fn append_logged<L: Log>(
        &mut self,
        log: &mut L,
        hash: u64,
        key: &[u8],
        data: &[u8],
    ) -> Result<usize, LoggedError<L::Error>> {
        let (staged, len) = match self.find(hash, key) {
            Some(e) => {
                let len = e.value.len().checked_add(data.len()).ok_or(LoggedError::Kv(KvError::Oom))?;
                let old_fp = heap_cost(e.value.footprint());
                let new_fp = heap_cost(
                    e.value.footprint_after_append(data.len()).map_err(|_| KvError::Oom).map_err(LoggedError::Kv)?,
                );
                if !admits(self.used, self.cap, old_fp, new_fp) {
                    return Err(LoggedError::Kv(KvError::Oom));
                }
                let in_place = e.value.loans() == 0 && e.value.capacity() - e.value.len() >= data.len();
                if in_place {
                    (Staged::AppendInPlace { hash, key, data }, len)
                } else {
                    let value = e.value.try_concat(data).map_err(|_| LoggedError::Kv(KvError::Oom))?;
                    (Staged::Replace { hash, key, value }, len)
                }
            }
            None => (self.stage_value(hash, key, data).map_err(LoggedError::Kv)?, data.len()),
        };
        log.append(&[&[redo::APPEND], &redo::key_len(key), key, data]).map_err(LoggedError::Log)?;
        self.apply(staged);
        Ok(len)
    }

    /// DEL of one key through `log`: whether it existed. Logs `Del` if it did.
    pub fn del_logged<L: Log>(&mut self, log: &mut L, hash: u64, key: &[u8]) -> Result<bool, L::Error> {
        if !self.exists(hash, key) {
            return Ok(false);
        }
        log.append(&[&[redo::DEL], &redo::key_len(key), key])?;
        Ok(self.del(hash, key))
    }

    /// DEL of several keys (`(hash, key)`; repeats count once, as Redis's) through `log`: how many existed. Logs one
    /// `Del` record with the keys that exist, built in `scratch` (reused: it allocates only to grow).
    pub fn del_many_logged<'k, L: Log>(
        &mut self,
        log: &mut L,
        keys: impl Iterator<Item = (u64, &'k [u8])> + Clone,
        scratch: &mut Vec<u8>,
    ) -> Result<usize, LoggedError<L::Error>> {
        scratch.clear();
        let mut need = 1usize;
        for (hash, key) in keys.clone() {
            if self.exists(hash, key) {
                need = need.saturating_add(redo::KEY_RECORD_OVERHEAD - 1 + key.len());
            }
        }
        if need == 1 {
            return Ok(0);
        }
        scratch.try_reserve(need).map_err(|_| LoggedError::Kv(KvError::Oom))?;
        scratch.push(redo::DEL);
        for (hash, key) in keys.clone() {
            if self.exists(hash, key) {
                scratch.extend_from_slice(&redo::key_len(key));
                scratch.extend_from_slice(key);
            }
        }
        log.append(&[scratch]).map_err(LoggedError::Log)?;
        Ok(keys.filter(|&(hash, key)| self.del(hash, key)).count())
    }

    /// FLUSHALL through `log`. Logs `FlushAll` unless the store is empty.
    pub fn flush_logged<L: Log>(&mut self, log: &mut L) -> Result<(), L::Error> {
        if self.is_empty() {
            return Ok(());
        }
        log.append(&[&[redo::FLUSH_ALL]])?;
        self.flush();
        Ok(())
    }
}
