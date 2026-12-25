//! The block cache (roadmap 7.4a): one per core, single-threaded, no locks. It holds data blocks whose CRC was
//! checked when they were read ([`sstable::Block::decode`]), keyed by (table id, first page of the block); a hit only
//! re-parses the block's trailer ([`sstable::Block::parse`], `O(restarts)`), so it skips the CRC and the read.
//!
//! - **Layout**: one open-addressing table (linear probing, at most half full) whose entries hold the key, the
//!   reference bit and the block's bytes: a hit reads one entry, then the block.
//! - **Budget**: every cached block is charged its allocation (the caller's `footprint` of its bytes: the kernel heap
//!   rounds to size classes and page runs) plus two table entries; the sum never exceeds the budget. The table
//!   itself ([`fixed_memory`](BlockCache::fixed_memory)) has up to four entries per page of budget (two per block
//!   rounded up to a power of two), so the slots no block is charged for add up to two entries per page: about 2 %
//!   over the budget (96 bytes per 4 KiB), allocated once. A block of a
//!   large entry (more than [`MAX_SMALL_PAGES`] pages) that takes more than an eighth of the budget is not cached (it
//!   would evict too much for one key).
//! - **Eviction**: sampled LRU (as Redis approximates LRU): an insert or a hit stamps the entry with a counter (a
//!   [`Cell`], so lookups take `&self`); an insert that needs room evicts the oldest of the next [`SAMPLE`] held
//!   entries from a rotating hand. (Entries sit in hash order, so a plain CLOCK hand would often evict a block
//!   inserted just ahead of it.)
//! - **No allocation on a hit**: the table is allocated once by [`BlockCache::new`] (two entries per page of budget:
//!   no block is smaller); only an insert allocates its block's bytes.
//! - **Invalidation**: the engine drops the blocks of every table a durable commit removes
//!   ([`invalidate`](BlockCache::invalidate)). Table ids are never reused within a boot, so a stale block can never
//!   answer for another table; a read still holding an older `Version` may put a removed table's block back, which
//!   then only ages out.

use alloc::{boxed::Box, vec::Vec};
use core::{cell::Cell, mem::size_of};

use sstable::{MAX_SMALL_PAGES, PAGE};

/// Held entries an eviction compares.
pub const SAMPLE: usize = 16;

/// One table entry: a cached block, or vacant (no bytes).
#[derive(Debug, Default)]
struct Entry {
    id: u64,
    page: u32,
    /// When it was inserted or last hit (the cache's counter).
    stamp: Cell<u64>,
    /// Bytes charged for it (footprint of `bytes` plus two entries).
    charge: usize,
    /// Empty: vacant.
    bytes: Box<[u8]>,
}

/// Counters of the cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    /// Inserts refused: a large entry's block above an eighth of the budget, or no memory for its bytes.
    pub refused: u64,
    pub invalidated: u64,
}

/// The block cache (module docs).
pub struct BlockCache {
    budget: usize,
    used: usize,
    footprint: fn(usize) -> usize,
    /// A power of two of entries (or none: disabled), at most half of them held.
    table: Vec<Entry>,
    len: usize,
    hand: usize,
    /// The stamp counter.
    clock: Cell<u64>,
    hits: Cell<u64>,
    misses: Cell<u64>,
    inserts: u64,
    evictions: u64,
    refused: u64,
    invalidated: u64,
}

impl core::fmt::Debug for BlockCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BlockCache")
            .field("budget", &self.budget)
            .field("used", &self.used)
            .field("blocks", &self.len)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// The footprint of `n` bytes when the caller gives none: the bytes themselves.
fn exact(n: usize) -> usize {
    n
}

/// Why a cache could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheAllocError;

/// Bytes charged per block besides its own: two table entries.
const PER_BLOCK: usize = 2 * size_of::<Entry>();

impl BlockCache {
    /// An empty cache that holds nothing (budget 0).
    pub const fn disabled() -> Self {
        BlockCache {
            budget: 0,
            used: 0,
            footprint: exact,
            table: Vec::new(),
            len: 0,
            hand: 0,
            clock: Cell::new(0),
            hits: Cell::new(0),
            misses: Cell::new(0),
            inserts: 0,
            evictions: 0,
            refused: 0,
            invalidated: 0,
        }
    }

    /// A cache of `budget` bytes; `footprint(n)` is what an allocation of `n` bytes really takes (`None`: `n`).
    /// Allocates its table now: two entries per page of budget, rounded up to a power of two (the rounding is not
    /// charged to the budget: module docs).
    pub fn new(budget: usize, footprint: Option<fn(usize) -> usize>) -> Result<Self, CacheAllocError> {
        let mut c = Self::disabled();
        c.footprint = footprint.unwrap_or(exact);
        let blocks = (budget / (PAGE + PER_BLOCK)).min(u32::MAX as usize / 4);
        if blocks == 0 {
            return Ok(c);
        }
        let cap = (2 * blocks).next_power_of_two().max(8);
        c.table.try_reserve_exact(cap).map_err(|_| CacheAllocError)?;
        c.table.resize_with(cap, Entry::default);
        c.budget = budget;
        Ok(c)
    }

    /// The budget in bytes (blocks and their entries).
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Bytes charged now (at most the budget).
    pub fn used(&self) -> usize {
        self.used
    }

    /// Blocks held.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes of the table, allocated once (part of what the budget charges per block: two entries each).
    pub fn fixed_memory(&self) -> usize {
        self.table.capacity() * size_of::<Entry>()
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.get(),
            misses: self.misses.get(),
            inserts: self.inserts,
            evictions: self.evictions,
            refused: self.refused,
            invalidated: self.invalidated,
        }
    }

    /// Whether the block of table `id` at `page` is cached (no counters, no stamp).
    pub fn contains(&self, id: u64, page: u32) -> bool {
        self.find(id, page).is_some()
    }

    #[inline]
    fn home(&self, id: u64, page: u32) -> usize {
        // Multiply-shift of id and page (Fibonacci hashing): consecutive pages of a table spread out.
        let h = (id ^ (u64::from(page) << 40) ^ u64::from(page)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h >> 32) as usize & (self.table.len() - 1)
    }

    /// The position of the block, if cached.
    #[inline]
    fn find(&self, id: u64, page: u32) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut i = self.home(id, page);
        loop {
            let e = &self.table[i];
            if e.bytes.is_empty() {
                return None;
            }
            if e.id == id && e.page == page {
                return Some(i);
            }
            i = (i + 1) & mask;
        }
    }

    /// The bytes of the block of table `id` at `page` (CRC checked when it was inserted), counted as a hit or a miss.
    /// No allocation.
    #[inline]
    pub fn get(&self, id: u64, page: u32) -> Option<&[u8]> {
        match self.find(id, page) {
            Some(i) => {
                let e = &self.table[i];
                e.stamp.set(self.tick());
                self.hits.set(self.hits.get() + 1);
                Some(&e.bytes)
            }
            None => {
                self.misses.set(self.misses.get() + 1);
                None
            }
        }
    }

    #[inline]
    fn tick(&self) -> u64 {
        let t = self.clock.get() + 1;
        self.clock.set(t);
        t
    }

    /// Caches a copy of `bytes`, the block of table `id` at `page` whose CRC the caller checked. Evicts (sampled LRU)
    /// until it fits. Returns whether it is cached now (`false`: too large for the budget, or no memory for it).
    pub fn insert(&mut self, id: u64, page: u32, bytes: &[u8]) -> bool {
        if let Some(i) = self.find(id, page) {
            self.table[i].stamp.set(self.tick());
            return true;
        }
        let charge = (self.footprint)(bytes.len()).max(bytes.len()) + PER_BLOCK;
        let large = bytes.len() > MAX_SMALL_PAGES * PAGE && charge > self.budget / 8;
        if self.budget == 0 || bytes.is_empty() || charge > self.budget || large {
            self.refused += 1;
            return false;
        }
        while self.used + charge > self.budget || 2 * (self.len + 1) > self.table.len() {
            if !self.evict_one() {
                self.refused += 1;
                return false;
            }
        }
        let mut v = Vec::new();
        if v.try_reserve_exact(bytes.len()).is_err() {
            self.refused += 1;
            return false;
        }
        v.extend_from_slice(bytes);
        let mask = self.table.len() - 1;
        let mut i = self.home(id, page);
        while !self.table[i].bytes.is_empty() {
            i = (i + 1) & mask;
        }
        let stamp = Cell::new(self.tick());
        self.table[i] = Entry { id, page, stamp, charge, bytes: v.into_boxed_slice() };
        self.used += charge;
        self.len += 1;
        self.inserts += 1;
        true
    }

    /// Evicts the oldest of the next [`SAMPLE`] held entries from the hand; `false` if none is held.
    fn evict_one(&mut self) -> bool {
        if self.len == 0 {
            return false;
        }
        let mask = self.table.len() - 1;
        let (mut seen, mut oldest): (usize, Option<(u64, usize)>) = (0, None);
        // The table is at most half full: a whole lap sees every held entry.
        for _ in 0..self.table.len() {
            let i = self.hand;
            self.hand = (self.hand + 1) & mask;
            let e = &self.table[i];
            if e.bytes.is_empty() {
                continue;
            }
            if oldest.is_none_or(|(s, _)| e.stamp.get() < s) {
                oldest = Some((e.stamp.get(), i));
            }
            seen += 1;
            if seen == SAMPLE.min(self.len) {
                break;
            }
        }
        let Some((_, i)) = oldest else { return false };
        self.remove(i);
        self.evictions += 1;
        true
    }

    /// Frees the entry at `i` (held) and closes the gap in its probe run (backward shift: a later entry moves into
    /// the hole unless its home lies cyclically in `(hole, its position]`).
    fn remove(&mut self, i: usize) {
        let mask = self.table.len() - 1;
        let gone = core::mem::take(&mut self.table[i]);
        self.used -= gone.charge;
        self.len -= 1;
        let mut hole = i;
        let mut j = (i + 1) & mask;
        while !self.table[j].bytes.is_empty() {
            let home = self.home(self.table[j].id, self.table[j].page);
            let stays = if hole <= j { hole < home && home <= j } else { hole < home || home <= j };
            if !stays {
                self.table.swap(hole, j);
                hole = j;
            }
            j = (j + 1) & mask;
        }
    }

    /// Drops every block of the tables `ids` (any order). `O(table * log ids)`.
    pub fn invalidate(&mut self, ids: &[u64]) {
        if ids.is_empty() || self.len == 0 {
            return;
        }
        let mut sorted: Vec<u64> = Vec::new();
        let sorted: &[u64] = if ids.is_sorted() {
            ids
        } else if sorted.try_reserve_exact(ids.len()).is_ok() {
            sorted.extend_from_slice(ids);
            sorted.sort_unstable();
            &sorted
        } else {
            // No memory for a sorted copy: one pass per table.
            for &id in ids {
                self.invalidate(core::slice::from_ref(&id));
            }
            return;
        };
        self.remove_where(|e| sorted.binary_search(&e.id).is_ok());
    }

    /// Removes every held entry `f` picks, in one pass over the positions. A removal at `p` moves later entries of
    /// the run into holes from `p` on (looked at again before moving on), or, for a run that wraps past the end,
    /// entries from the start (seen already) to the end (seen again): every entry is seen.
    fn remove_where(&mut self, f: impl Fn(&Entry) -> bool) {
        let mut p = 0;
        while p < self.table.len() && self.len > 0 {
            if !self.table[p].bytes.is_empty() && f(&self.table[p]) {
                self.remove(p);
                self.invalidated += 1;
                continue;
            }
            p += 1;
        }
    }

    /// Drops every block.
    pub fn clear(&mut self) {
        let invalidated = self.invalidated;
        self.remove_where(|_| true);
        self.invalidated = invalidated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn block(tag: u8, pages: usize) -> Vec<u8> {
        vec![tag; pages * PAGE]
    }

    fn per_block() -> usize {
        PAGE + PER_BLOCK
    }

    #[test]
    fn hits_misses_and_the_budget() {
        let mut c = BlockCache::new(16 * per_block(), None).unwrap();
        assert!(c.get(1, 0).is_none());
        assert!(c.insert(1, 0, &block(7, 1)));
        assert_eq!(c.get(1, 0).map(|b| b[0]), Some(7));
        assert!(c.get(1, 1).is_none() && c.get(2, 0).is_none());
        let s = c.stats();
        assert_eq!((s.hits, s.misses, s.inserts), (1, 3, 1));
        // Twice the same block: one copy.
        assert!(c.insert(1, 0, &block(9, 1)));
        assert_eq!(c.len(), 1);
        assert_eq!(c.get(1, 0).map(|b| b[0]), Some(7));
        // Fill past the budget: never above it.
        for p in 1..100u32 {
            assert!(c.insert(1, p, &block(p as u8, 1)));
            assert!(c.used() <= c.budget(), "{} > {}", c.used(), c.budget());
            assert_eq!(c.get(1, p).map(|b| b[0]), Some(p as u8), "the block just inserted is there");
        }
        assert_eq!(c.len(), 16);
        assert!(c.stats().evictions >= 84);
        // A large entry's block above an eighth of the budget is refused; a two-page block is not.
        assert!(!c.insert(5, 0, &block(1, 3)));
        assert_eq!(c.stats().refused, 1);
        assert!(c.insert(5, 1, &block(1, 2)));
        assert!(!BlockCache::disabled().insert(1, 0, &block(1, 1)));
        assert!(BlockCache::new(100, None).unwrap().table.is_empty());
    }

    #[test]
    fn eviction_keeps_recently_read_blocks() {
        let mut c = BlockCache::new(8 * per_block(), None).unwrap();
        for p in 0..8u32 {
            assert!(c.insert(1, p, &block(1, 1)));
        }
        // Blocks 0..4 are read again; inserting 4 more evicts the four that were not.
        for p in 0..4u32 {
            assert!(c.get(1, p).is_some());
        }
        for p in 8..12u32 {
            assert!(c.insert(1, p, &block(1, 1)));
        }
        for p in 0..4u32 {
            assert!(c.contains(1, p), "referenced block {p} was evicted");
        }
        for p in 4..8u32 {
            assert!(!c.contains(1, p), "block {p} not read again stayed");
        }
    }

    #[test]
    fn footprint_counts_the_allocators_rounding() {
        let mut c = BlockCache::new(64 * per_block(), Some(|n| n.next_power_of_two() * 2)).unwrap();
        let charge = 2 * PAGE * 2 + PER_BLOCK;
        for p in 0..64u32 {
            assert!(c.insert(3, p, &block(1, 2)));
            assert!(c.used() <= c.budget());
        }
        assert_eq!(c.len(), c.budget() / charge);
    }

    #[test]
    fn invalidation_and_probe_runs() {
        // A tiny table (8 entries for 4 blocks) forces collisions and wrap-around runs.
        let mut c = BlockCache::new(4 * per_block() + 10, None).unwrap();
        assert_eq!(c.table.len(), 8);
        let mut rng = 0x1234_5678u64;
        let mut live: std::collections::BTreeSet<(u64, u32)> = Default::default();
        for _ in 0..20_000 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let (id, page) = (rng >> 60, ((rng >> 40) & 7) as u32);
            match (rng >> 20) % 5 {
                0 => {
                    c.invalidate(&[id]);
                    live.retain(|&(i, _)| i != id);
                }
                _ => {
                    if !c.contains(id, page) {
                        let before: Vec<(u64, u32)> = live.iter().copied().collect();
                        assert!(c.insert(id, page, &block(id as u8 ^ page as u8, 1)));
                        live.insert((id, page));
                        live.retain(|&(i, p)| c.contains(i, p) || (i, p) == (id, page));
                        assert!(before.iter().filter(|k| !live.contains(k)).count() <= 1, "one eviction per insert");
                    }
                }
            }
            for &(i, p) in &live {
                assert_eq!(c.get(i, p).map(|b| b[0]), Some(i as u8 ^ p as u8), "{i} {p}");
            }
            assert_eq!(c.len(), live.len());
            assert!(c.used() <= c.budget());
        }
        c.invalidate(&[3, 1, 2, 0, 9, 15, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14]);
        assert!(c.is_empty());
        assert_eq!(c.used(), 0);
        c.insert(1, 1, &block(1, 1));
        c.clear();
        assert!(c.is_empty() && c.used() == 0);
    }

    /// Invalidating some tables of a full table with long probe runs drops exactly their blocks.
    #[test]
    fn invalidation_sees_every_entry() {
        let mut c = BlockCache::new(64 * per_block(), None).unwrap();
        for id in 0..8u64 {
            for p in 0..8u32 {
                assert!(c.insert(id, p, &block(1, 1)));
            }
        }
        assert_eq!(c.len(), 64);
        c.invalidate(&[1, 3, 5, 7]);
        for id in 0..8u64 {
            for p in 0..8u32 {
                assert_eq!(c.contains(id, p), id % 2 == 0, "{id} {p}");
            }
        }
        assert_eq!((c.len(), c.stats().invalidated), (32, 32));
    }
}
