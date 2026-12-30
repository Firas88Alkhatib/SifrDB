//! The merge scan (roadmap 7.3b-i): DBSIZE and KEYS, exact, over a core's memtables and all its tables. An I/O-free
//! step machine like `lsm::Get`: it asks for one table block at a time ([`ScanStep::Read`]) and is fed the bytes.
//!
//! **What it counts.** The keys whose newest state is a value: the memtables first (the active store, then the frozen
//! one), then the tables newest first; a tombstone hides every older copy. KEYS keeps the keys that match its glob
//! pattern (Redis semantics, [`glob`](crate::glob)). An expired value is as a tombstone (ADR 0013), by the time the
//! scan began.
//!
//! **When.** The result is the keyspace as it was when the scan began ([`Memtables::begin_scan`]), however long the
//! scan runs and whatever is written, frozen, flushed or cleared meanwhile: the scan begins by freezing the active
//! store (if it has entries), then holds every frozen store (`Rc`: immutable) and the caller's `lsm::Version`
//! (immutable) until it ends. The stores are counted at the start, in one synchronous pass (`O(memtable entries)`); a
//! key in the tables is left to the stores if one of the held stores has an entry for it. No per-entry or per-scan
//! bookkeeping exists in the stores: overlapping scans are independent, and a store a scan holds is freed when the
//! last holder lets go. The price: a scan over a non-empty active store adds a frozen store (a small table to flush),
//! and is refused ([`ScanError::Busy`]) while [`MAX_FROZEN`](crate::mem::MAX_FROZEN) are waiting for their flush.
//!
//! **Cost.** `O(entries)` in all: the tables' blocks are read once each, one at a time (each block's keys are copied
//! out of it, so only one block buffer is needed, the caller's); the merge keeps one block's keys per table and picks
//! the smallest key among them (`O(tables)` per key).

use alloc::{rc::Rc, vec::Vec};

use lsm::{GetError, Lookup, Version};

use crate::{Memtables, Store, glob};

/// What a scan asks for next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStep {
    /// Read `blocks` device blocks from `lba` (from the range's start) and [`feed`](Scan::feed) them.
    Read { lba: u64, blocks: u64 },
    /// The step's budget is used up: call [`step`](Scan::step) again (the core serves other work in between).
    Yield,
    /// Every table is merged: [`finish`](Scan::finish).
    Done,
}

/// Why a scan failed (drop it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanError {
    /// A block read does not decode (damage, or a read from the wrong place), or `feed` came without a read.
    Get(GetError),
    OutOfMemory,
    /// The scan would freeze the active store, but every frozen slot waits for its flush: retry after one. Nothing
    /// changed.
    Busy,
}

/// A scan's result.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Keys (KEYS: the matching ones).
    pub count: u64,
    /// KEYS: the matching keys back to back, in no particular order; `ends[i]` is the end of key `i`.
    pub keys: Vec<u8>,
    pub ends: Vec<usize>,
}

impl ScanResult {
    /// KEYS's keys.
    pub fn keys(&self) -> impl Iterator<Item = &[u8]> {
        let mut start = 0;
        self.ends.iter().map(move |&e| {
            let k = &self.keys[start..e];
            start = e;
            k
        })
    }

    fn push(&mut self, key: &[u8]) -> Result<(), ScanError> {
        self.keys.try_reserve(key.len()).map_err(|_| ScanError::OutOfMemory)?;
        self.ends.try_reserve(1).map_err(|_| ScanError::OutOfMemory)?;
        self.keys.extend_from_slice(key);
        self.ends.push(self.keys.len());
        Ok(())
    }
}

/// One table's place in the merge: the keys of its current block (copied out), the next of them, the next block.
#[derive(Debug, Default)]
struct Cursor {
    next_block: usize,
    keys: Vec<u8>,
    ends: Vec<u32>,
    live: Vec<bool>,
    at: usize,
}

impl Cursor {
    fn current(&self) -> Option<(&[u8], bool)> {
        let end = *self.ends.get(self.at)? as usize;
        let start = if self.at == 0 { 0 } else { self.ends[self.at - 1] as usize };
        Some((&self.keys[start..end], self.live[self.at]))
    }
}

/// A running merge scan (module docs). Dropping it ends it.
pub struct Scan {
    version: Rc<Version>,
    /// The stores when the scan began, newest first (the active store was frozen into them).
    stores: Vec<Rc<Store>>,
    /// When the scan began: what expiries are judged by.
    now: u64,
    /// KEYS's pattern (`None`: DBSIZE).
    pattern: Option<Vec<u8>>,
    cursors: Vec<Cursor>,
    /// The table whose block was asked for.
    pending: Option<usize>,
    /// The key being merged (copied: the cursors move on).
    key: Vec<u8>,
    result: ScanResult,
}

impl core::fmt::Debug for Scan {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Scan").field("stores", &self.stores.len()).field("count", &self.result.count).finish()
    }
}

impl Memtables {
    /// Begins a scan at `now` over the memtables and `version`'s tables (DBSIZE with `pattern` `None`, else KEYS):
    /// freezes the active store if it has entries, and counts the stores now (module docs). `version` must hold every
    /// table whose store was [`flushed`](Memtables::flushed) (the current one).
    pub fn begin_scan(&mut self, version: Rc<Version>, pattern: Option<&[u8]>, now: u64) -> Result<Scan, ScanError> {
        let oom = |_| ScanError::OutOfMemory;
        let mut cursors = Vec::new();
        cursors.try_reserve_exact(version.tables().len()).map_err(oom)?;
        cursors.extend((0..version.tables().len()).map(|_| Cursor::default()));
        let pattern = match pattern {
            Some(p) => {
                let mut v = Vec::new();
                v.try_reserve_exact(p.len()).map_err(oom)?;
                v.extend_from_slice(p);
                Some(v)
            }
            None => None,
        };
        let mut stores = Vec::new();
        stores.try_reserve_exact(self.frozen.len() + 1).map_err(oom)?;
        if self.active.entries() > 0 {
            self.freeze().map_err(|e| match e {
                crate::mem::FreezeError::Busy => ScanError::Busy,
                crate::mem::FreezeError::Oom => ScanError::OutOfMemory,
            })?;
        }
        stores.extend(self.frozen.iter().rev().cloned());
        let mut result = ScanResult::default();
        for (i, store) in stores.iter().enumerate() {
            for e in store.table.iter() {
                if e.value.as_ref().is_some_and(|v| !v.is_expired(now))
                    && pattern.as_deref().is_none_or(|p| glob::keys_match(p, &e.key))
                    && !stores[..i].iter().any(|newer| newer.find(e.hash, &e.key).is_some())
                {
                    result.count += 1;
                    if pattern.is_some() {
                        result.push(&e.key)?;
                    }
                }
            }
        }
        Ok(Scan { version, stores, now, pattern, cursors, pending: None, key: Vec::new(), result })
    }
}

impl Scan {
    /// Merges up to `budget` keys, or asks for a block. `hash` is the key hash the memtables use.
    pub fn step(&mut self, hash: impl Fn(&[u8]) -> u64, budget: usize) -> Result<ScanStep, ScanError> {
        if self.pending.is_some() {
            return Err(ScanError::Get(GetError::State));
        }
        for _ in 0..budget.max(1) {
            // Every table with keys left must have its current block before the smallest key is known.
            for (t, c) in self.cursors.iter().enumerate() {
                if c.at >= c.ends.len() && c.next_block < self.version.blocks(t) {
                    let (lba, blocks) =
                        self.version.block_read(t, c.next_block).ok_or(ScanError::Get(GetError::State))?;
                    self.pending = Some(t);
                    return Ok(ScanStep::Read { lba, blocks });
                }
            }
            // The smallest current key; on a tie the newest table (the lowest index) decides.
            let mut best: Option<(usize, &[u8])> = None;
            for (t, c) in self.cursors.iter().enumerate() {
                if let Some((k, _)) = c.current()
                    && best.is_none_or(|(_, b)| k < b)
                {
                    best = Some((t, k));
                }
            }
            let Some((t, k)) = best else { return Ok(ScanStep::Done) };
            let live = self.cursors[t].current().is_some_and(|(_, live)| live);
            self.key.clear();
            self.key.try_reserve(k.len()).map_err(|_| ScanError::OutOfMemory)?;
            self.key.extend_from_slice(k);
            for c in &mut self.cursors {
                if c.current().is_some_and(|(k, _)| k == self.key.as_slice()) {
                    c.at += 1;
                }
            }
            if !live || !self.pattern.as_deref().is_none_or(|p| glob::keys_match(p, &self.key)) {
                continue;
            }
            let h = hash(&self.key);
            if self.stores.iter().any(|s| s.find(h, &self.key).is_some()) {
                // In memory when the scan began: counted (or hidden) by the stores.
                continue;
            }
            self.result.count += 1;
            if self.pattern.is_some() {
                self.result.push(&self.key)?;
            }
        }
        Ok(ScanStep::Yield)
    }

    /// The block [`ScanStep::Read`] asked for.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), ScanError> {
        let t = self.pending.take().ok_or(ScanError::Get(GetError::State))?;
        let c = &mut self.cursors[t];
        c.keys.clear();
        c.ends.clear();
        c.live.clear();
        c.at = 0;
        let mut oom = false;
        let now = self.now;
        self.version
            .for_each_entry(t, c.next_block, bytes, |k, v| {
                let ok = c.keys.try_reserve(k.len()).is_ok()
                    && c.ends.try_reserve(1).is_ok()
                    && c.live.try_reserve(1).is_ok()
                    && u32::try_from(c.keys.len() + k.len()).is_ok();
                if !ok {
                    oom = true;
                    return;
                }
                c.keys.extend_from_slice(k);
                c.ends.push(c.keys.len() as u32);
                c.live.push(v != Lookup::Deleted && !v.is_expired(now));
            })
            .map_err(ScanError::Get)?;
        if oom {
            return Err(ScanError::OutOfMemory);
        }
        c.next_block += 1;
        Ok(())
    }

    /// The scan's result once [`ScanStep::Done`]; lets go of the stores and the `Version`.
    pub fn finish(mut self) -> ScanResult {
        core::mem::take(&mut self.result)
    }
}
