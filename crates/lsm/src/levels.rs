//! The leveled compaction policy (roadmap 7.4a): level targets, the picker, and the headroom flushes leave for
//! compactions.
//!
//! # Levels
//!
//! L0 holds the flushes' tables, which overlap. Levels `1..=MAX_LEVEL` each hold tables that do not overlap, sorted
//! by key. Level targets are *dynamic* (RocksDB's `level_compaction_dynamic_level_bytes`): the bottom level
//! ([`MAX_LEVEL`]) targets the size of the largest level (at least the base size); each level above targets a
//! [`ratio`](LevelConfig::ratio)th of the one below, up to the first one at or below the base size, the *base
//! level*. Levels above the base level target nothing. So most data sits in the bottom level and the levels above
//! add about `1/ratio + 1/ratio² + ...` (11 % at ratio 10) to it: the space amplification of a steady state is about
//! 1.1 plus L0 and the slack of tables being rewritten.
//!
//! L0 compacts into the base level, or into the first level holding tables if that is higher (a newer key must
//! never sit below an older one); level `n` into level `n + 1`.
//!
//! # Sizes (functions of the table area `A`, in 4 KiB pages)
//!
//! | parameter | rule | 190 MiB area (tests) | 1 TiB |
//! |---|---|---|---|
//! | target table size `T` | `clamp(A / 128, 16, 16384)` pages | 380 pages (1.5 MiB) | 64 MiB |
//! | base level size | `clamp(A / 16, 4 T, max(4 T, 65536))` pages | 3040 pages (11.9 MiB) | 256 MiB |
//! | ratio | 10 | | |
//! | L0 trigger / stop | 4 / 12 tables | | |
//!
//! `T` keeps a full area to about 128 tables per level of data (index and filter memory, manifest size) and the
//! largest compaction of one table to about `(ratio + 2) T`; the base size follows RocksDB's 4 tables of L0's worth.
//!
//! # Picking (scores in per mille)
//!
//! L0 scores its table count over the trigger; a level `1..MAX_LEVEL` its pages over its target (a level above the
//! base level that holds tables scores the maximum: it must drain); the bottom level never compacts. The highest
//! score at or above 1000 compacts (ties: the lower level). L0 takes all its tables and the base level's tables
//! that overlap any of them; level `n` takes one table, round-robin in the level's order (LevelDB's compact pointer,
//! kept in memory only: after a restart it starts at the level's first table), and the tables of `n + 1` that
//! overlap it. Overlap is judged on the cut bounds and is conservative (bounds that may share a key overlap). When
//! the choice does not fit the free pages, a cheaper one does (below, "Progress").
//!
//! # Headroom
//!
//! A compaction writes its outputs before its inputs are freed, so it needs free pages about the size of its inputs
//! ([`room_for`](LevelConfig::room_for)). With [`headroom`](LevelConfig::headroom) on, a flush is refused
//! ([`FlushError::NoSpace`](crate::FlushError)) when it would leave less free than the larger of the next L0
//! compaction's room (all of L0 with the new table, plus its output level) and a deep compaction's room
//! (`(ratio + 2) T`), capped at half the area. [`LevelConfig::for_area`] leaves it off: without compactions running
//! the reserve would only bring "disk full" sooner (the kernel turns it on with its compaction task, roadmap 7.4b).
//! While the live data, written as one table, stays under 40 % of the area the reserve leaves compactions room to
//! run (measured by `tests/compact.rs`: no "disk full" at 40 %; it came at 78 % of new unique keys); beyond it
//! "disk full" is reported.
//!
//! # Progress
//!
//! [`Engine::begin_compaction`](crate::Engine::begin_compaction) takes the picker's choice when its room fits the
//! free pages, else the cheapest that fits ([`pick_fitting`](crate::Engine::pick_fitting)): of each level that may
//! compact, highest score first, L0's oldest table alone (newer L0 tables stay above it) or the level's table with
//! the fewest pages of its own and overlapping below. So compaction stops for want of room only when none of these
//! fits, and what they need is bounded. Let `T'` be the largest table of a level below L0 (`T` plus the slack of
//! its last block, index, filter and footer, or one large entry):
//!
//! - **Level `n >= 1`**: a table of `n + 1` overlaps consecutive tables of `n`, so the tables of `n` overlap at most
//!   `pages(n+1)` pages of `n + 1` plus one table per boundary between them; the cheapest of `tables(n)` (at least
//!   `pages(n) / T'`) overlaps at most `T' (pages(n+1) / pages(n) + 1)` pages and takes with itself at most
//!   `T' (pages(n+1) / pages(n) + 2)`. Take the deepest level over its target: the level below it is at or under
//!   its own target (the bottom always is: its target is at least its size), so `pages(n+1) <= ratio pages(n)` and
//!   the pick takes at most `(ratio + 2) T'`: the reserve's deep term holds it. (A level above the base level left
//!   holding tables after the data shrank must drain whatever it overlaps: not covered by this bound.)
//! - **L0**: all of L0 and the output level: the reserve's L0 term, as long as it is under half the area. The
//!   caller must stop flushing at [`l0_stop`](LevelConfig::l0_stop) tables so L0 stays well under that; the oldest
//!   table alone with the output level is the fallback.
//!
//! Outputs also end where they would overlap more than `ratio T` pages of the level below their own (LevelDB's
//! grandparent limit), so the picker's own round-robin choice of one table usually fits the deep term too.

use crate::{Version, table::LEVELS};

/// The bottom level.
pub const MAX_LEVEL: usize = crate::MAX_LEVEL as usize;

/// The compaction policy's sizes (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelConfig {
    /// Pages a compaction output grows to before the next one starts.
    pub target_table_pages: u64,
    /// The base level's size, in pages.
    pub base_level_pages: u64,
    /// Size ratio of consecutive levels (at least 2).
    pub ratio: u64,
    /// L0 tables at which L0 compacts.
    pub l0_trigger: usize,
    /// L0 tables at which the caller should stop flushing until a compaction catches up (a hint: the engine
    /// refuses nothing because of it).
    pub l0_stop: usize,
    /// Pages a compaction reads at once from one input (whole blocks; at least one block).
    pub read_pages: u64,
    /// Whether flushes keep the compaction headroom free (module docs). [`for_area`](Self::for_area) leaves it off:
    /// turn it on together with running compactions.
    pub headroom: bool,
}

impl LevelConfig {
    /// The sizes for a table area of `pages` pages (module docs).
    pub fn for_area(pages: u64) -> LevelConfig {
        let target = (pages / 128).clamp(16, 16384);
        let base = (pages / 16).clamp(4 * target, (4 * target).max(65536));
        LevelConfig {
            target_table_pages: target,
            base_level_pages: base,
            ratio: 10,
            l0_trigger: 4,
            l0_stop: 12,
            read_pages: 32,
            // Off until the kernel runs compactions (7.4b): without them the reserve only makes disk full come
            // sooner.
            headroom: false,
        }
    }

    /// Free pages a compaction of `input` pages needs for its outputs: the input (re-packing can add a little), plus
    /// for every output table a block, index, filter and footer slack.
    pub fn room_for(&self, input: u64) -> u64 {
        let outputs = input / self.target_table_pages.max(1) + 2;
        input.saturating_add(input / 8).saturating_add(outputs.saturating_mul(8))
    }

    /// Room for a compaction of one table of a level below L0 and `ratio + 1` tables' worth of the next (module
    /// docs, "Progress").
    fn deep_room(&self) -> u64 {
        self.room_for(self.target_table_pages.saturating_mul(self.ratio + 2))
    }
}

/// Per-level pages, targets and the base level of a version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelSizes {
    pub pages: [u64; LEVELS],
    pub tables: [usize; LEVELS],
    /// Target pages of each level (0 above the base level and for L0).
    pub targets: [u64; LEVELS],
    pub base: usize,
}

impl LevelSizes {
    pub fn of(cfg: &LevelConfig, v: &Version) -> LevelSizes {
        let mut pages = [0; LEVELS];
        let mut tables = [0; LEVELS];
        for (l, (p, t)) in pages.iter_mut().zip(tables.iter_mut()).enumerate() {
            *p = v.level_pages(l);
            *t = v.level(l).len();
        }
        let mut targets = [0; LEVELS];
        let largest = pages[1..].iter().copied().max().unwrap_or(0);
        targets[MAX_LEVEL] = largest.max(cfg.base_level_pages);
        let mut base = MAX_LEVEL;
        while base > 1 && targets[base] > cfg.base_level_pages {
            targets[base - 1] = targets[base] / cfg.ratio.max(2);
            base -= 1;
        }
        LevelSizes { pages, tables, targets, base }
    }

    /// The level L0 compacts into: the base level, or the first level holding tables if that is higher.
    pub fn l0_output(&self) -> usize {
        (1..=MAX_LEVEL).find(|&l| self.tables[l] > 0).map_or(self.base, |l| l.min(self.base))
    }

    /// The score of `level` in per mille (module docs).
    pub fn score(&self, cfg: &LevelConfig, level: usize) -> u64 {
        if level == 0 {
            (self.tables[0] as u64 * 1000) / cfg.l0_trigger.max(1) as u64
        } else if level >= MAX_LEVEL || self.pages[level] == 0 {
            0
        } else {
            // A level above the base level (no target) that holds tables must drain.
            self.pages[level].saturating_mul(1000).checked_div(self.targets[level]).unwrap_or(u64::MAX)
        }
    }

    /// The level with the highest score, and the score (ties: the lower level).
    pub fn best(&self, cfg: &LevelConfig) -> (usize, u64) {
        (0..MAX_LEVEL).map(|l| (l, self.score(cfg, l))).fold((0, 0), |b, x| if x.1 > b.1 { x } else { b })
    }
}

/// Whether tables `a` and `b` may share a key (their cut bounds say so).
pub(crate) fn overlaps(a: &crate::TableMeta, b: &crate::TableMeta) -> bool {
    !(a.largest.as_bound().is_below(&b.smallest.key) || b.largest.as_bound().is_below(&a.smallest.key))
}

/// Pages the headroom keeps free when a flush adds a table of `flush_pages` (module docs).
pub(crate) fn reserve(cfg: &LevelConfig, v: &Version, area: u64, flush_pages: u64) -> u64 {
    if !cfg.headroom {
        return 0;
    }
    let s = LevelSizes::of(cfg, v);
    let l0 = s.pages[0].saturating_add(flush_pages).saturating_add(s.pages[s.l0_output()]);
    cfg.room_for(l0).max(cfg.deep_room()).min(area / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_follow_the_area() {
        let c = LevelConfig::for_area(48640);
        assert_eq!((c.target_table_pages, c.base_level_pages), (380, 3040));
        let c = LevelConfig::for_area(1 << 28);
        assert_eq!((c.target_table_pages, c.base_level_pages), (16384, 65536));
        let c = LevelConfig::for_area(1536);
        assert_eq!((c.target_table_pages, c.base_level_pages), (16, 96));
        let c = LevelConfig::for_area(4);
        assert_eq!((c.target_table_pages, c.base_level_pages), (16, 64));
        assert!(c.room_for(100) >= 100 && c.room_for(0) > 0);
    }
}
