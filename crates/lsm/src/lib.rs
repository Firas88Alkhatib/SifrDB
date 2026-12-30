//! SifrDB's LSM engine logic (roadmap 7.3a and 7.4a, ADRs 0002 and 0010), per core and without I/O: the parts of a
//! core's range, the manifest, the extent allocator of the table area, flush, leveled compaction, point reads with a
//! block cache, and recovery. The kernel (7.3b)
//! owns the memtable (`crates/kv`'s hash store), the log writer (`crates/wal`) and the NVMe queue; this crate tells
//! it what to write, flush and read.
//!
//! # Data model (ADR 0010)
//!
//! Memory holds only recent writes: the active memtable, and while a flush runs the frozen one before it. Everything
//! older lives in SSTables (`crates/sstable`) in the range's table area, in levels: L0 holds the flushes' tables (they
//! overlap), levels 1 to [`MAX_LEVEL`] hold tables that do not overlap, each level about ten times the one above. A
//! read that misses the memtables asks the tables, newest first ([`Get`]): every L0 table, then in each deeper level
//! the one table whose key range holds the key. A write is durable once its log record is; a flush turns a frozen
//! memtable into a table and then moves the log's checkpoint past its records, so the log reuses their sectors.
//!
//! # The range (`wal::superblock`)
//!
//! Header (the superblock), manifest, circular write-ahead log, table area; sizes as functions of the range's size
//! ([`wal::superblock::layout`]). Tables live in extents: runs of whole 4 KiB pages of the table area.
//!
//! # Manifest
//!
//! Two halves of the manifest region, each a log in the WAL's sector format (4 KiB sectors, CRC32C chained, a batch
//! lands whole or is dropped whole), whose records are [`Edit`]s; a commit is one batch. A half begins with a
//! snapshot of the state; when a commit does not fit, the state with it applied is written as a snapshot of the next
//! generation into the other half. Recovery keeps the valid half of the highest generation. Edits (little-endian):
//!
//! | tag | edit | fields |
//! |---|---|---|
//! | 1 | generation | `u64` (first record of a half, at least 1) |
//! | 2 | add table | id `u64`, level `u8`, extent page `u64` and pages `u64`, entries, tombstones, min LSN, max LSN, entries with an expiry, min expiry, max expiry (`u64` each; the last two 0 without any), footer CRC `u32`, smallest and largest key bounds |
//! | 3 | remove table | id `u64` |
//! | 4 | checkpoint | log position: seq `u64`, next LSN `u64`, chain `u32`; then the last LSN in tables `u64` |
//! | 5 | next table id | `u64` |
//!
//! A bound is flags `u8` (bit 0: cut), length `u16`, then the key: a key longer than [`MAX_BOUND`] bytes is cut to
//! them ([`Bound`]). [`decode`] is a pure function that checks every field's range and never panics.
//!
//! # Flush
//!
//! [`Engine::begin_flush`] allocates an extent (an upper bound of the table's pages); the caller adds the frozen
//! memtable's entries in key order (sorted with [`StepSort`] in bounded steps); [`Flush`] hands out the table's
//! page writes as blocks fill, then a device flush, then the manifest commit (next table id, add table, checkpoint)
//! and a device flush. Only then is the table read and the log's space before the checkpoint free. A crash at any
//! step before the commit is durable leaves the extent unnamed by the manifest: recovery frees it.
//!
//! # Compaction
//!
//! The policy (level targets, picking, the headroom flushes leave free) is in the `levels` module's docs, the merge in
//! the `compact` module's: [`Engine::begin_compaction`] picks, and the [`Compaction`] step machine reads its inputs
//! ([`CompactStep::Read`]), merges them newest first (older versions, tombstones nothing below needs and what the
//! caller's [`ExpiryRule`] lets expire are dropped), writes the outputs, and commits "add the outputs, remove the
//! inputs" as one manifest batch. It runs alongside a flush; the two commits take turns.
//!
//! # Block cache
//!
//! [`BlockCache`]: decoded data blocks per core, keyed by table id and page, under a byte budget (sampled LRU). The
//! engine owns one ([`Engine::set_cache`]) and drops a table's blocks when a commit removes it; reads use it through
//! [`Get::step_cached`] and [`Get::feed_cached`].
//!
//! # Extents
//!
//! [`Extents`] is rebuilt from the manifest at recovery. A table's extent is reused only after the commit removing it
//! is durable and no running read holds the table ([`Engine::reclaim`]).
//!
//! # Recovery
//!
//! [`recover`]: the manifest, then every table it names (footer checked against the manifest's id, size, counts, LSNs,
//! expiry range and footer CRC; index and filter decoded and kept in memory, their bytes counted by
//! [`Engine::table_memory`]), the extents. Then [`replay`]: the log from the checkpoint into the caller's memtable,
//! records the tables already hold skipped; each record comes with a [`Resolver`] that reads the tables, for records
//! relative to a base value (APPEND) whose base lives only in a table. A manifest older than the log (a later lap of
//! the log in its checkpoint's slot: a newer half was lost) is refused rather than replayed.
//!
//! No `unsafe`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod cache;
mod compact;
mod edit;
mod engine;
mod extents;
mod flush;
mod levels;
mod manifest;
mod recover;
mod sort;
mod table;

pub use cache::{BlockCache, CacheAllocError, CacheStats};
pub use compact::{
    CLEANUP_DELETES, CleanupProgress, CompactDone, CompactError, CompactStats, CompactStep, Compaction, ExpiryRule,
    KeepAll, Pick,
};
pub use edit::{
    Bound, Checkpoint, DecodeError, Edit, Extent, MAX_BOUND, MAX_EDIT, MAX_LEVEL, MIN_TABLE_PAGES, OwnedBound, State,
    StateError, TableEdit, TableMeta, decode, encode, encoded_len,
};
pub use engine::{Commit, Config, ConfigError, Engine};
pub use extents::{ExtentError, Extents, Fragmentation};
pub use flush::{Flush, FlushDone, FlushError, FlushPlan};
pub use levels::{LevelConfig, LevelSizes};
pub use manifest::{CommitError, MAX_GENERATION, Manifest, ManifestError, claimed_generation, half_log_id};
pub use recover::{ReadDisk, RecoverError, Recovered, Replayed, Resolved, Resolver, recover, replay};
pub use sort::{RUN, StepSort};
pub use table::{CachedStep, Found, Get, GetError, GetStats, GetStep, LEVELS, OpenError, OpenTable, Version};

pub use sstable::{Lookup, PAGE};

/// One I/O a step machine asks for. Block addresses are device blocks from the start of the core's range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io<'a> {
    /// Write `bytes` (whole pages) at block `lba`.
    Write { lba: u64, bytes: &'a [u8] },
    /// Make every write done so far durable (NVMe Flush; nothing to do without a volatile write cache).
    Flush,
}
