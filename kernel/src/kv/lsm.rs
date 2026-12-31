//! The LSM engine in the kernel (roadmap 7.3b-ii, ADR 0010): with the write-ahead log on, each core's store is the
//! active memtable of its LSM tree; full memtables are frozen, flushed into SSTables in the core's table area by a
//! flusher task, and the log is reused past each flush's checkpoint. Reads that miss memory go to the tables over the
//! core's NVMe queue, asynchronously. With the log off nothing here exists: memory is the whole dataset, as before.
//!
//! # Freezing
//!
//! Before a write (`admit`), the active store is frozen when it has reached its freeze size (`FREEZE_DEFAULT`, or
//! fw_cfg [`MEMTABLE_FILE`] in MiB, at most a third of the log), when the write would push it past its hard cap
//! (`kv::MEMORY_CAP`), when its records take [`log_share`] of the log (a third, or twice the freeze size if less: an
//! overwrite-heavy store that does not grow still flushes, so the log is reused and recovery replays little), or when
//! the log has no room for the write's record.
//! At most `kvstore::mem::MAX_FROZEN` stores wait for their flush; the active and the frozen stores share one memory
//! budget, [`BUDGET`]. A full check costs several borrows of the store, the log and this state, so it leaves a window:
//! the store bytes and log sectors (a record's sectors plus one for padding) later writes may add before any of these
//! limits can be reached; a write inside the window only shrinks it. A freeze, a FLUSHALL or a test hook closes it.
//! A freeze records the store's checkpoint: the start of the log's pending batch (the sectors after the batch in
//! flight, or after the durable position: a batch boundary at or before the first record after the freeze) and the
//! last LSN appended. Records of the store that share that
//! batch are skipped at replay by their LSN, so the batch need not be sealed at the freeze.
//!
//! # Back-pressure
//!
//! A write that finds no room (the log, the hard cap, the budget, or `MAX_FROZEN` stores waiting) is parked through
//! the log's existing `Busy` path (a local request stays in its socket, a remote one is queued unexecuted) until a
//! flush frees room; nothing changed. A command that waits for a job or a scan slot (none free), and a remote job's
//! answer that met a full ring, are run again by the retrier task (`kv::jobs`) when a job or a slot comes free or the
//! ring has room (`want_retry`); `retry_q` is also run after every log batch and every flush. Flushes stall while L0
//! holds `l0_stop` tables or a level below it holds twice its target ([`STALL_SCORE`]; one above the base level holding
//! anything too): the flusher waits for the compactor (woken by each compaction commit), writes park as above. Without
//! the second rule a fast writer kept L0 at its stop while the base level, picked first for its score, grew to about
//! the size of the bottom one (twice the live data below L0, measured). Only a full table area (below, "Disk full") or
//! a broken table write turn that into an error (`-ERR disk full`, `-ERR table read failed`).
//!
//! # Disk full
//!
//! A flush refused for room (`FlushError::NoSpace`, at its begin or when its table moves to a larger extent) or
//! for manifest room (`CommitError::Full`) is abandoned (its store stays frozen) and forces a compaction
//! (`begin_compaction(true)`); the flusher tries again once something changed (`changes`: a flush, compaction or
//! removal committed, or a reclaim freed pages), forcing another while still refused: each forced compaction moves
//! data a level down, so they end with everything in the bottom level. When no compaction of a pick fits while one
//! is needed, a *cleanup* is tried (`lsm` compaction docs, "Cleanup": the bottom level rewritten one table at a time
//! without what the tables above delete; only when they hold enough tombstones). The core is *full* when the free
//! pages fall under a floor (after a flush or compaction commit, or a refused flush: room for every store that may
//! wait, `MAX_FROZEN` frozen and the active one, plus one flush and half a deep compaction's room; at most a fifth
//! of the area), when a forced compaction cannot run (nothing to compact, or none fits), or when flushes stall at
//! `l0_stop` and none fits. The floor keeps room for the acknowledged writes in the stores and for the deletes that
//! end the state. While full (like Redis at `maxmemory` with its deny-OOM commands):
//!
//! - writes that add data (every write but DEL and FLUSHALL) are refused at once with `-ERR disk full`, even when
//!   the active store has room; DEL is accepted (logged and durable like any write) while the active store is under
//!   its hard cap (`kv::MEMORY_CAP`, past its freeze size while a store waits) and the memory budget, and the log has
//!   room for it and a FLUSHALL's record; with no store waiting, a DEL freezes the active store at its freeze size or
//!   once its entries make the deletes above the bottom level worth a cleanup (`deletes_worth`: the tombstones, and
//!   the entries of tables whose every expiry has passed by this core's cached time; the tables a shadow-mode cleanup
//!   already ran against left out, whenever their entries expire: `lsm` compaction docs, "Baseline"; not when they are
//!   worth one without it); FLUSHALL always (it needs only log room) and removes every table;
//! - a flush the headroom refused may go into the headroom (`LevelConfig::headroom`) if at least half of it stays
//!   free afterwards: so the stores that met the full area and the deletes behind them still reach the tables;
//! - the compactor tries a cleanup first (picks only rewrite in a nearly full area, and do not drop what the deletes
//!   free in the bottom level; a shadow-mode one abandoned for room resumes where it stopped while the tables above
//!   and the bottom level stay, a merge-mode one starts over); with no compaction to run and no store waiting it
//!   freezes the active store (once worth a cleanup, as above) so its deletes reach the tables. An expiry that
//!   passes can make a cleanup worth it by time alone, with no change event: the compactor keeps a timer for the
//!   next such expiry and looks then (below, "Compaction");
//! - the state ends once the free pages hold the headroom (or the floor, if larger) plus a flush, after a compaction
//!   or cleanup step commits, a flush, or a reclaim; or with a table removal (FLUSHALL); reads keep working.
//!
//! # Flushing
//!
//! A flusher task per core flushes the frozen stores oldest first: it waits until the store's last record is
//! durable, sorts the store in bounded steps (`kvstore::FlushOrder`), builds the table (`lsm::Flush`) writing its pages
//! through the core's NVMe queue as blocks fill, flushes the device cache, commits the manifest, and once the table is
//! in the current `lsm::Version` drops the frozen store (`Memtables::flushed`) and releases the log up to the
//! checkpoint. A FLUSHALL drops the frozen stores and, when tables may exist, asks for the tables to be removed: the
//! flusher commits their removal once the FLUSHALL's record is durable and before any further flush, a flush of a
//! dropped store that has not staged its commit is abandoned, and no freeze happens until the removal is durable (so
//! no read sees a dropped table).
//!
//! # Reads that miss memory, and the per-key order
//!
//! A command that needs a key no memtable has (`kvstore::exec::Exec::Read`) or a scan (DBSIZE, KEYS with tables) is
//! *deferred*: it becomes a job of the core (`kv::jobs`, which owns the jobs, the sequencer and the holds of
//! multi-key writes, log on or off) and its arguments stay lent by the requester until it is answered. A
//! `kvstore::seq::Sequencer` holds later commands on the job's keys (from any connection and any core) until it is
//! done; commands on other keys run on. This module only keeps the jobs that wait for a reader and the scan slots.
//! Reader tasks run the table reads (`lsm::Get`, one data block at a time into the core's DMA pages) and run the
//! command again with what they found, or step the merge scan. Replies still wait for durability: a local job's reply
//! carries its log tag; a remote one waits here until the tag is durable.
//!
//! **Fair reads** (roadmap 8.1d). A reader keeps a job to its end, and the keys of one job are read one after another.
//! So the jobs wait in two rings: *short* ones (one key) and *long* ones (the multi-key commands' parts and the scans;
//! `jobs::is_long`). [`READERS`] general readers serve both, in turns when both hold jobs, so neither kind keeps the
//! other from starting; [`SHORT_READERS`] more take short jobs only, so long jobs on every general reader do not hold
//! up a one-key read. Long jobs alone still use every general reader. A new job wakes one parked reader that serves its
//! kind (a short one a short-only reader first); a reader parks only when the rings it serves are empty, and takes its
//! waker back when it takes a job, so a wake never goes to a busy reader while another is parked. A general reader may
//! take another job than the one it was woken for, so each reader that takes one wakes the next while a ring still holds
//! jobs. Between its keys a
//! long job lets the network and the mesh run (`gather::Pace`), also when every block is cached. Limits: a command on a
//! key that a long job holds waits for that job, and so does what queues behind a barrier waiting for it; long jobs can
//! take all [`jobs::MAX_JOBS`] jobs of a core, and then a one-key read that misses memory finds none.
//!
//! # Compaction
//!
//! A compactor task per core (beside the flusher, the readers and the retrier) runs `lsm::Compaction`s (policy in
//! `lsm::levels`, the merge in `lsm::compact`; the headroom is on): after each flush commit and each compaction
//! commit (`compact_want`: the picker decides whether one is due), and when a flush was refused for room
//! (`compact_force`). It steps the merge [`COMPACT_STEP`] entries at a time (yielding between steps), reads inputs
//! over the core's NVMe queue in reads of up to `LevelConfig::read_pages` (32 pages, 128 KiB) into DMA pages, and
//! writes outputs, the device flush and the manifest commit through the same gathered writes as a flush (`Batch`,
//! up to [`IO_PAGES`] pages per command). It runs alongside a flush (their commits take turns: `Yield`,
//! `Commit(Busy)`). A FLUSHALL makes it stale (abandoned at its next step, its outputs freed). No compaction fits the
//! free pages (`NoSpace`): the compactor waits until `changes` moves (a flush, compaction or removal committed, or a
//! reader's `reclaim` freed pages). A failed read or write breaks the engine (`broke`, like a flush).
//!
//! What wakes the compactor: a flush or compaction commit, a table removal's end and a reclaim that freed pages
//! (`changed`), a flush that starts to wait for it (`flush_waits`: refused for room, or stalled), the engine stopping,
//! and, **while the core is full**, a timer (a DEL that makes the active store's deletes worth a cleanup wakes only the
//! flusher, `admit`: the flush's commit wakes the compactor). The timer: the next time a cleanup's worth changes by
//! time alone (`Engine::cleanup_next_expiry` after `looked_at`, this core's cached time at the compactor's last look:
//! the smallest last expiry later than that among the unflagged tables above the bottom level). When it has passed by
//! the cached time the compactor judges the worth once (with the active store's entries when no store waits, which
//! `compact_one` would freeze): worth it, it clears `compact_stuck` and runs one `compact_one`
//! (`LsmStats::expiry_wakes`); not worth it, it attempts nothing and arms for the expiry after. So an expiry is judged
//! once, and costs at most one attempt refused for room. The timer is a `Sleep` held by the task, keyed by its deadline
//! on the monotonic clock (`time::wall::instant_of_ms`; an expiry past what the clock can show gets none), replaced
//! whenever the parked state gives another deadline and dropped when it gives none: the parked state depends on the
//! core being full and able to compact (not broken, no removal pending), `looked_at`, the tables and their flags, and
//! every change of those that can make the timer wrong polls the compactor (`changed`, or the compactor made it). A
//! deadline that passed by the clock while the pass's cached time is still behind it waits for the next pass
//! (`reactor::next_turn`): one poll per pass, not a spin (unless that queue, shared with the readers, or the core's
//! timer heap is full: then it is polled again in the same pass, up to the pass's task budget). A deadline far away is
//! the LAPIC's to clamp (`lapic::MAX_ONESHOT`). Not full: no timer and no table walk (nothing is refused, and the next
//! flush's commit looks); a restart starts at `looked_at` 0, so every expiry that passed is news once.
//!
//! Lines: `kv: CPU <c>: compaction of L<a> into L<b> begins (...)`, `... commits` (merged: the device flush and the
//! manifest write follow), then `compacted L<a> into L<b>: ...; table area <used>/<total> pages, levels <p> pages, L0
//! <n> tables` or `... abandoned (<why>)`; xtask's crash loop anchors kills on them.
//!
//! # Expiry
//!
//! A flush and a compaction turn an expired value into a tombstone (which then goes like any tombstone) under ADR
//! 0013's rule, checked at that moment on this core, with no `await` between the checks and the decision:
//!
//! 1. the value is expired by this core's cached time (`reactor::now_ms`, the one the commands judge by; never a
//!    fresher one: a command of this pass may just have seen the value alive and logged a record relative to it);
//! 2. no memtable has an entry for the key (a flush: none newer than the store it flushes), since a relative record
//!    (APPEND, a changed expiry) still in the log builds on the value and left an entry there; in the kernel a record
//!    is appended and applied to the store in one synchronous stretch, so the entry is there whenever the record is;
//! 3. no FLUSHALL waits for its table removal to be durable (`drop_tables`): it emptied the memtables, yet a crash
//!    before its record is durable replays the records before it, with their bases.
//!
//! A refusal keeps the value as it is, which is always right. A decision to drop stays right until the table's
//! commit: the clock never goes back, so no later command sees the value alive and none logs a record relative to
//! it; before the commit the log (a flush) or the inputs (a compaction) still hold the value.
//!
//! - **Flush** (`flush_value`): each expired entry is judged once, before its first `Flush::add`, and the answer is
//!   kept across that add's retries; a flush that starts over in a larger extent judges every entry again.
//!   `Memtables::to_table` answers for the oldest frozen store only, so a store that a FLUSHALL dropped is never
//!   judged against the stores that came after it; such a flush is abandoned before it finishes anyway (one already
//!   past its finish commits what it decided before, and the removal takes its table). No frozen store exists with
//!   a removal pending outside the tests (no freeze happens then), so (3) is a defence here.
//! - **Compaction** ([`Drops`]): a rule built for every step inside the step's borrow of the engine, with the time
//!   and `drop_tables` of that moment; it asks the store per expired key (the engine is borrowed: it borrows only
//!   the store). (3) is needed although a FLUSHALL makes a compaction stale: staleness is looked at only where a
//!   compaction yields, and a small one (or a cleanup's range) that began before the FLUSHALL merges and commits
//!   without yielding.
//!
//! Counters ([`LsmStats`]): `flush_expired`, `compact_expired` (values that became tombstones in committed flushes,
//! compactions and cleanup steps), `expiry_kept` and `expiry_held` (refusals by (2) and by (3); they count questions:
//! a flush that starts over and a compaction that splits an output ask again).
//!
//! # Block cache
//!
//! One `lsm::BlockCache` per core (`Engine::set_cache`, charged with the heap's `footprint`), of fw_cfg
//! [`CACHE_FILE`] MiB ([`CACHE_DEFAULT_MIB`] without it; 0: off). Point reads look in it first (`Get::step_cached`
//! inside the engine's borrow: a hit searches the cached block, no read, no CRC, no allocation; a value found is
//! copied into the reader's buffer, which grows only for a larger value) and insert what they read
//! (`Get::feed_cached`). Scans and compactions read through without inserting (a scan must not evict the hot set).
//! Commits that remove tables drop their blocks. Memory: the VM has 4 GiB for 4 cores, all heaps drawing from one
//! frame allocator; a core holds at most `BUDGET` (2 x 24 MiB) of stores, the cache's budget (64 MiB) plus its table
//! (about 2 % over), its DMA pools (16 MiB of packet and 24 MiB of block buffers), and MGET's parts with the values
//! read for them (`gather::GATHER_CAP`, 64 MiB): 217 MiB, about 224 with the tables' indexes and filters, 900 MiB for
//! four cores. On top, while they read, each of the 12 readers ([`READERS`] and [`SHORT_READERS`]) holds the block and
//! the value at hand (`ReadBuf`), up to 8 MiB each; an idle one keeps a DMA page and up to 64 KiB of each. The block
//! pool's 6144 pages hold two log batches of the largest record (2 x 2057) and the reserve of everything else, 1868
//! (`wal::POOL_RESERVE`: 63 PRP lists, 2 x 64 write pages, 13 x 129 read pages).

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::{Cell, UnsafeCell},
    future::{Future, poll_fn},
    pin::Pin,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
    task::{Poll, Waker},
};

use ::lsm::{
    BlockCache, CachedStep, Checkpoint, CommitError, CompactError, CompactStep, Compaction, Engine, ExpiryRule,
    FlushError, Found, LevelConfig, Lookup,
};
use ::wal::superblock::Superblock;
use kvstore::{
    Memtables,
    exec::{Known, TableState},
    mem::{FlushEntry, MAX_FROZEN},
    scan::{Scan, ScanError, ScanStep},
    value::expired,
};

use super::{
    Fail, MEMORY_CAP, Outcome,
    jobs::{self, JobState, Ring},
    wal,
};
use crate::{
    cpu::{get_cpu_id, smp::call::MAX_CPUS},
    dma::{self, DmaBuf, SizeClass},
    drivers::{
        block::{BlockDevice, IoError, pages_for},
        fw_cfg,
        nvme::{
            io::{Disk, disk},
            storage,
        },
    },
    reactor::{self, Sleep, block_on},
    time,
};
#[cfg(test)]
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};

/// The fw_cfg file with the memtable's freeze size in MiB (xtask's `--memtable`; tests force many flushes with it).
pub const MEMTABLE_FILE: &str = "opt/sifrdb/memtable";
/// The freeze size without the fw_cfg file (also capped at a third of the log).
pub const FREEZE_DEFAULT: usize = 16 << 20;
/// The fw_cfg file with each core's block cache budget in MiB (xtask's `--cache`; 0: no cache).
pub const CACHE_FILE: &str = "opt/sifrdb/cache";
/// The block cache budget per core without the fw_cfg file, in MiB (module docs, "Block cache").
pub const CACHE_DEFAULT_MIB: usize = 64;
/// The largest budget [`CACHE_FILE`] may ask for, in MiB.
pub const CACHE_MAX_MIB: usize = 1024;
/// Entries a compaction merges per step before it yields.
pub const COMPACT_STEP: usize = 512;
/// The score (per mille of its target) at which a level below L0 stalls flushes until compactions bring it down
/// (module docs, "Back-pressure"): bounds what the levels above the bottom hold beyond their targets.
pub const STALL_SCORE: u64 = 2000;
/// Bytes the active and the frozen stores may charge together (module docs).
pub const BUDGET: usize = 2 * MEMORY_CAP;
/// Bytes a reader keeps of its block and value copies between jobs ([`ReadBuf::trim`]).
const READ_KEEP: usize = 64 << 10;
/// Log sectors a DEL accepted while the core is full must leave free: a FLUSHALL's record (header, padding, the
/// pending batch's last sector) always fits, so it can end the full state.
const FLUSHALL_LOG_RESERVE: u64 = 8;
/// General reader tasks per core: they take any job (module docs, "Fair reads").
pub const READERS: usize = 8;
/// Reader tasks per core, beside the general ones, that take only short jobs (table reads of one key).
pub const SHORT_READERS: usize = 4;
/// Every reader task of a core: the general ones have the slots below [`READERS`].
const ALL_READERS: usize = READERS + SHORT_READERS;
/// Scans begun and not yet taken by a reader, per core.
const SCANS: usize = 4;
/// Units of the flush sort per step, entries added per step, keys merged per scan step.
const SORT_STEP: usize = 4096;
const ADD_STEP: usize = 512;
const SCAN_STEP: usize = 1024;
/// Pages one write command of a flush or a compaction carries at most (larger staged runs go out in pieces).
pub const IO_PAGES: usize = 64;
/// DMA pages the compactor keeps for its reads (`LevelConfig::read_pages` of the kernel's areas).
const COMPACT_READ_PAGES: usize = 32;
/// Pages one read command of a reader or the compactor carries at most (512 KiB, a device's usual MDTS): a larger block
/// (a large value's) is read in pieces, so the DMA pages a task holds do not grow with the value.
const READ_PAGES: usize = 128;
/// The DMA pages this core's engine holds at most at once (part of `wal::POOL_RESERVE`): the flusher's and the
/// compactor's write pages, and a one-page buffer plus a piece's pages for each reader and the compactor.
pub(crate) const DMA_PAGES: usize = 2 * IO_PAGES + (ALL_READERS + 1) * (1 + READ_PAGES);
/// Bytes of a page.
const PAGE: usize = ::lsm::PAGE;

const _: () = assert!(PAGE == SizeClass::Block.size(), "a table page is one DMA block page");

/// The freeze size from fw_cfg (bytes; 0: the default), read once by `kv::init`.
static FREEZE_AT: AtomicUsize = AtomicUsize::new(0);
/// The block cache budget from fw_cfg in MiB (`usize::MAX`: the default), read once by `kv::init`.
static CACHE_MIB: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Reads [`MEMTABLE_FILE`] and [`CACHE_FILE`] (module docs).
///
/// # Panics
///
/// If a file is there but is not a whole number of MiB in its range (`1..=1024`, `0..=CACHE_MAX_MIB`).
pub fn read_fw_cfg() {
    let mut buf = [0u8; 16];
    if let Some(s) = fw_cfg::read_string(MEMTABLE_FILE, &mut buf).map(str::trim) {
        match s.parse::<usize>() {
            Ok(mib @ 1..=1024) => {
                FREEZE_AT.store(mib << 20, Ordering::Relaxed);
                info!("kv: memtables freeze at {mib} MiB (fw_cfg {MEMTABLE_FILE})");
            }
            _ => panic!("fw_cfg {MEMTABLE_FILE} is `{s}`: expected MiB in 1..=1024"),
        }
    }
    let mut buf = [0u8; 16];
    if let Some(s) = fw_cfg::read_string(CACHE_FILE, &mut buf).map(str::trim) {
        match s.parse::<usize>() {
            Ok(mib) if mib <= CACHE_MAX_MIB => {
                CACHE_MIB.store(mib, Ordering::Relaxed);
                info!("kv: block cache of {mib} MiB per core (fw_cfg {CACHE_FILE})");
            }
            _ => panic!("fw_cfg {CACHE_FILE} is `{s}`: expected MiB in 0..={CACHE_MAX_MIB}"),
        }
    }
}

/// Each core's block cache budget in bytes (0: no cache).
fn cache_budget() -> usize {
    match CACHE_MIB.load(Ordering::Relaxed) {
        usize::MAX => CACHE_DEFAULT_MIB << 20,
        mib => mib << 20,
    }
}

/// What a cached block's copy takes in the kernel heap (`Box<[u8]>`: the size class, or the page run).
fn block_footprint(n: usize) -> usize {
    heap::footprint(n, 1)
}

/// The freeze size for a log of `log_bytes`: the configured one (or the default), at most a third of the log.
fn freeze_size(log_bytes: u64) -> usize {
    let want = match FREEZE_AT.load(Ordering::Relaxed) {
        0 => FREEZE_DEFAULT,
        n => n,
    };
    want.min((log_bytes / 3) as usize).max(PAGE)
}

// ---------------------------------------------------------------------------------------------------------------------
// Per-core state

/// Counters of one core's LSM engine (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LsmStats {
    pub freezes: u64,
    /// Flushes committed (empty ones included), the entries and bytes (keys and values) they wrote, table pages,
    /// and the time from the start of the sort to the commit (total and largest), in ns.
    pub flushes: u64,
    pub flushed_entries: u64,
    pub flushed_bytes: u64,
    pub table_pages: u64,
    pub flush_ns: u64,
    pub flush_max_ns: u64,
    /// Flushes abandoned because a FLUSHALL dropped their store, table removals committed.
    pub flushes_dropped: u64,
    pub removals: u64,
    /// Flushes that moved to a larger extent (their table outgrew the estimate).
    pub flush_restarts: u64,
    /// Writes parked for room (back-pressure) and refused because the table area is full.
    pub parked: u64,
    pub refused: u64,
    /// Commands deferred: waiting for an earlier one on a key, reading the tables, scanning.
    pub waited: u64,
    pub reads: u64,
    pub scans: u64,
    /// Data blocks read for reads and scans, and the time of each table read from submission to the answer
    /// (total and largest, ns).
    pub blocks_read: u64,
    pub read_ns: u64,
    pub read_max_ns: u64,
    /// Remote answers a full ring refused (each sent again by the retrier).
    pub answer_retries: u64,
    /// Compactions committed, the bytes they read (input blocks) and wrote (output pages), and their time from the
    /// begin to the commit (total and largest, ns).
    pub compactions: u64,
    pub compact_read_bytes: u64,
    pub compact_written_bytes: u64,
    pub compact_ns: u64,
    pub compact_max_ns: u64,
    /// Compactions abandoned because a FLUSHALL removed an input (stale), and refused or abandoned for room or memory
    /// (none fitted the free pages, an output found none mid-way, memory ran out, the manifest was full).
    pub compactions_stale: u64,
    pub compactions_refused: u64,
    /// Times the flusher began to wait on a stall (`l0_stop`, or a level at [`STALL_SCORE`]).
    pub flush_stalls: u64,
    /// Flush stalls waived because the compaction they waited for found no room and no cleanup could make it
    /// (`stall_waived`).
    pub stall_waivers: u64,
    /// Flushes refused for room (each forced a compaction or waited for a change), flushes that went into the
    /// headroom while the core was full, and times the core became full (module docs, "Disk full").
    pub flushes_refused: u64,
    pub flushes_headroom: u64,
    pub disk_fulls: u64,
    /// Flushes split into several tables because no free run held the table whole (`lsm` flush docs).
    pub flushes_split: u64,
    /// Cleanups begun (`lsm` compaction docs, "Cleanup": no compaction of a pick fitted), their committed steps
    /// (one bottom table rewritten each), and those that reached their final drop.
    pub cleanups: u64,
    pub cleanup_steps: u64,
    pub cleanups_done: u64,
    /// Looks of a full core's compactor at an expiry that passed (its timer, or a wake that found one passed) which
    /// found a cleanup worth it and let the compactor go (module docs, "Compaction").
    pub expiry_wakes: u64,
    /// The block cache's counters (point reads; module docs, "Block cache"): blocks found, not found, inserted,
    /// evicted for room.
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_inserts: u64,
    pub cache_evictions: u64,
    /// Expired values that became tombstones in flushes that committed (module docs, "Expiry").
    pub flush_expired: u64,
    /// The same in committed compactions and cleanup steps (written as tombstones or dropped with them).
    pub compact_expired: u64,
    /// Expired values a flush or a compaction kept as they are because a memtable has an entry for the key. Counts
    /// questions, not entries (a flush that starts over in a larger extent and a compaction that splits an output
    /// ask again), also of flushes and compactions abandoned later.
    pub expiry_kept: u64,
    /// The same, kept because a FLUSHALL waits for its table removal (also a flush whose store a FLUSHALL dropped).
    pub expiry_held: u64,
}

struct LsmCore {
    engine: Engine,
    freeze_at: usize,
    /// A third of the log, in sectors, and the log sector where the active store's records begin.
    log_third: u64,
    active_seq: u64,
    /// The checkpoints of the frozen stores, oldest first (one per frozen store).
    cps: [Checkpoint; MAX_FROZEN],
    ncps: usize,
    frozen_charged: usize,
    /// Bumped by every FLUSHALL: a flush of a store frozen before it must not install it.
    generation: u64,
    /// A FLUSHALL asked for the tables to be removed; no freeze until that is durable.
    drop_tables: bool,
    /// That FLUSHALL's LSN: its record must be durable before the removal is committed (`drop_tables`).
    drop_lsn: u64,
    /// The core is full (module docs, "Disk full"): set under the floor of free pages or when a forced compaction
    /// could not make room, cleared once the free pages hold the headroom (or the floor) and a flush, or a removal.
    disk_full: bool,
    /// Bumped whenever a refused flush or compaction may fit now: a flush, compaction or table removal committed,
    /// or a reclaim freed pages ([`LsmCore::changed`]).
    changes: u64,
    /// The last flush was refused for room when `changes` was this: the flusher waits until it moves.
    flush_blocked: Option<u64>,
    /// No compaction fitted (or one ran out of room or memory) when `changes` was this: the compactor waits until it
    /// moves. The flag: a flush waited for that compaction (refused for room, or stalled); a verdict reached without
    /// one is revisited when one starts waiting (`refused`, the flusher's stall).
    compact_stuck: Option<(u64, bool)>,
    /// The flusher waits on a stall (`LsmStats::flush_stalls` counts each start).
    stalled: bool,
    /// A compaction may be due (a flush or a compaction committed): the compactor asks the picker.
    compact_want: bool,
    /// A flush was refused for room: the next compaction is forced (`begin_compaction(true)`).
    compact_force: bool,
    /// No compaction of a pick fitted while one was needed (refused or out of room mid-way, forced or with a flush
    /// waiting): the next attempt is a cleanup (`begin_cleanup`).
    compact_cleanup: bool,
    /// A compaction ran out of room again on the retry `compact_cleanup` gave it, or with no cleanup worth trying:
    /// the stall on flushes is waived (`flush_stalled`) for one flush. A stalled flush waits for a compaction; that
    /// compaction may need what the flush carries (the deletes a cleanup would drop): without the waiver both wait
    /// for ever, the compactor retrying the same pick on every wake of the stalled flusher. Cleared when that flush
    /// commits (all its tables), a compaction commits, or a removal (FLUSHALL) ends: the stall holds again, so the
    /// next store waits and the compactor (woken by the commit) may try the cleanup the landed deletes are worth.
    stall_waived: bool,
    /// Where a shadow-mode cleanup abandoned partway stopped, with the tables above the bottom level it ran against
    /// and that level (`upper_tables`): one over the same tables resumes there (`Engine::begin_cleanup`'s `after`).
    /// (Which deletes a cleanup already ran against is the engine's to know: `Engine::cleanup_new`.)
    cleanup_resume: Option<(Upper, Vec<u8>)>,
    /// This core's cached time (`reactor::now_ms`) when the compactor last judged what the expiries that had passed
    /// make a cleanup worth: at each `compact_one`, and at each look of a full core's parked compactor at an expiry
    /// that passed. Its timer is for the next one after this (module docs, "Compaction"). 0: every expiry is news
    /// (a boot; the core just became full: `no_room`).
    looked_at: u64,
    compactor: Option<Waker>,
    /// A table or manifest write failed: no more flushes until a restart.
    broken: bool,
    /// Jobs for a reader (`jobs`; one is woken by `wake_reader` at each push): table reads of one key, and multi-key
    /// jobs and scans. A job is in at most one of them, and each has room for every job.
    short_q: Ring,
    long_q: Ring,
    scans: [Option<(u16, Scan)>; SCANS],
    /// The parked readers, the general ones first.
    readers: [Option<Waker>; ALL_READERS],
    flusher: Option<Waker>,
    /// What writes may add before `admit` must look again (module docs, "Freezing"): active-store bytes and log
    /// sectors. Zeroed whenever the limits change (a freeze, a FLUSHALL, a test hook).
    fast_mem: usize,
    fast_sectors: u64,
    stop: bool,
    stats: LsmStats,
    /// The jobs' counters when this engine was installed (`stats` counts from there).
    jobs_base: jobs::JobStats,
}

impl LsmCore {
    fn wake_flusher(&mut self) {
        if let Some(w) = self.flusher.take() {
            w.wake();
        }
    }

    fn wake_compactor(&mut self) {
        if let Some(w) = self.compactor.take() {
            w.wake();
        }
    }

    /// Something a refused flush or compaction waits for happened (`changes`): both look again.
    fn changed(&mut self) {
        self.changes = self.changes.wrapping_add(1);
        self.wake_flusher();
        self.wake_compactor();
    }

    /// Gives back the pages of removed tables no read holds any more (module docs); a change if any came free.
    fn reclaim(&mut self) {
        if self.engine.reclaim() > 0 {
            self.end_full_if_room();
            self.changed();
        }
    }

    /// Ends the full state once the table area holds a freeze-size flush outside the compaction headroom (module
    /// docs, "Disk full"): after a compaction commit, a flush into the headroom, or a reclaim. Not on `changed` itself,
    /// which `no_room` calls: a verdict of full must stand until space came free.
    fn end_full_if_room(&mut self) {
        if !self.disk_full {
            return;
        }
        let flush = self.flush_pages();
        let free = self.engine.extents().free_pages();
        if free >= self.engine.headroom(flush).max(self.full_floor()).saturating_add(flush) {
            self.disk_full = false;
            self.close_window();
            info!("kv: CPU {}: the table area has room again ({free} pages free): writes are accepted", get_cpu_id());
        }
    }

    /// Pages a flush of a full store takes (its data, the table's slack).
    fn flush_pages(&self) -> u64 {
        (self.freeze_at as u64).div_ceil(PAGE as u64) * 9 / 8 + 8
    }

    /// Free pages under which a refused flush makes the core full at once (module docs, "Disk full"): room for
    /// every store that may wait (the frozen ones and the active one) and one more flush, plus half a deep
    /// compaction's room for the cleanups that drop what deletes free.
    fn full_floor(&self) -> u64 {
        #[cfg(test)]
        if let f @ 1.. = FLOOR_PAGES[get_cpu_id()].load(Ordering::Relaxed) {
            return f;
        }
        let lc = self.engine.level_config();
        let deep = lc.room_for(lc.target_table_pages.saturating_mul(lc.ratio + 2));
        let floor = (MAX_FROZEN as u64 + 2).saturating_mul(self.flush_pages()).saturating_add(deep / 2);
        // Large stores against a small area: at most a fifth of it (recovery from full is then not assured).
        floor.min(self.engine.extents().total() / 5)
    }

    /// Enters the full state once the free pages fall under [`full_floor`](Self::full_floor) (module docs, "Disk
    /// full"): after a flush or compaction commit, and when a flush is refused.
    fn full_if_low(&mut self) {
        let (free, floor) = (self.engine.extents().free_pages(), self.full_floor());
        if !self.disk_full && free < floor {
            no_room(self, format_args!("{free} pages free, under the {floor} kept for the stores that wait"));
        }
    }

    /// A flush now waits for a compaction (refused for room, or stalled): a "no compaction fits" verdict reached
    /// while none waited is revisited (it may now mean full).
    fn flush_waits(&mut self) {
        if matches!(self.compact_stuck, Some((_, false))) {
            self.compact_stuck = None;
        }
        self.wake_compactor();
    }

    /// Whether flushes stall until a compaction catches up (module docs, "Back-pressure"): L0 holds `l0_stop`
    /// tables, or a level below it holds [`STALL_SCORE`] per mille of its target (or must drain).
    fn flush_stalled(&self) -> bool {
        if self.stall_waived {
            return false;
        }
        #[cfg(test)]
        if STALL_FORCE[get_cpu_id()].load(Ordering::Relaxed) {
            return true;
        }
        let cfg = self.engine.level_config();
        if self.engine.version().level(0).len() >= cfg.l0_stop {
            return true;
        }
        let sizes = self.engine.level_sizes();
        (1..::lsm::LEVELS - 1).any(|level| sizes.score(cfg, level) >= STALL_SCORE)
    }

    /// The counters, with the block cache's and the jobs' (`js`).
    fn stats(&self, js: &jobs::JobStats) -> LsmStats {
        let c = self.engine.cache().stats();
        let base = &self.jobs_base;
        LsmStats {
            waited: js.waited - base.waited,
            reads: js.reads - base.reads,
            answer_retries: js.answer_retries - base.answer_retries,
            cache_hits: c.hits,
            cache_misses: c.misses,
            cache_inserts: c.inserts,
            cache_evictions: c.evictions,
            ..self.stats
        }
    }

    /// The limits `admit` checks changed: its next call looks again.
    fn close_window(&mut self) {
        self.fast_mem = 0;
        self.fast_sectors = 0;
    }

    /// Wakes one parked reader for a job just pushed: a short one goes to a short-only reader if one is parked.
    fn wake_reader(&mut self, long: bool) {
        let (general, short_only) = self.readers.split_at_mut(READERS);
        let first = if long { None } else { short_only.iter_mut().find_map(Option::take) };
        if let Some(w) = first.or_else(|| general.iter_mut().find_map(Option::take)) {
            w.wake();
        }
    }

    /// The next job of a reader, and whether it is a long one. A general reader that finds both kinds takes the one
    /// it did not take last (`last_long`): maybe not the job it was woken for, and the reader woken for the one it took
    /// may not serve what is left. So whoever takes a job passes the wake on while a ring still holds one.
    fn next_job(&mut self, general: bool, last_long: bool) -> Option<(u16, bool)> {
        let job = self.pop_job(general, last_long)?;
        if !self.short_q.is_empty() {
            self.wake_reader(false);
        }
        if !self.long_q.is_empty() {
            self.wake_reader(true);
        }
        Some(job)
    }

    fn pop_job(&mut self, general: bool, last_long: bool) -> Option<(u16, bool)> {
        if !general {
            return self.short_q.pop().map(|id| (id, false));
        }
        #[cfg(test)]
        let both = !self.short_q.is_empty() && !self.long_q.is_empty();
        let job = if last_long {
            self.short_q.pop().map(|id| (id, false)).or_else(|| self.long_q.pop().map(|id| (id, true)))
        } else {
            self.long_q.pop().map(|id| (id, true)).or_else(|| self.short_q.pop().map(|id| (id, false)))
        };
        #[cfg(test)]
        if let Some((_, long)) = job
            && both
        {
            TAKEN_OVER[get_cpu_id()][usize::from(long)].fetch_add(1, Ordering::Relaxed);
        }
        job
    }

    /// Test hook: where this core's jobs and readers are.
    #[cfg(test)]
    fn readers_info(&self) -> ReadersInfo {
        let n = |r: &[Option<Waker>]| r.iter().flatten().count() as u8;
        let (general, short_only) = self.readers.split_at(READERS);
        ReadersInfo {
            parked: [n(short_only), n(general)],
            busy: BUSY[get_cpu_id()].each_ref().map(|b| b.load(Ordering::Relaxed) as u8),
            queued: [self.short_q.len() as u8, self.long_q.len() as u8],
        }
    }

    /// Whether a FLUSHALL's table removal is due. A failed log never makes the FLUSHALL durable: the tables stay for
    /// the restart.
    fn may_drop(&self) -> bool {
        #[cfg(test)]
        if DROP_HOLD[get_cpu_id()].load(Ordering::Relaxed) {
            return false;
        }
        self.drop_tables && !self.broken && !wal::failed()
    }

    /// Whether a flush may start now (test hook: held).
    fn may_flush(&self) -> bool {
        #[cfg(test)]
        if FLUSH_HOLD[get_cpu_id()].load(Ordering::Relaxed) {
            return false;
        }
        // A failed log makes no checkpoint durable: no flush can finish (and the flusher must sleep, ADR 0009). A
        // refused flush waits for a change (module docs, "Disk full").
        !self.broken && !wal::failed() && self.flush_blocked.is_none_or(|at| at != self.changes)
    }
}

/// One core's engine (module docs). Allocated by its core, used only there.
#[repr(align(64))]
struct LsmCell {
    /// `state` is borrowed (a nested borrow would be a bug).
    lent: Cell<bool>,
    /// Tasks of this core still running (flusher, compactor and readers).
    tasks: Cell<usize>,
    state: UnsafeCell<Option<LsmCore>>,
}

impl LsmCell {
    /// Runs `f` on this core's engine state. Borrow order: `f` may borrow the store inside (`kv::with_store`; a
    /// flush's and a compaction's expiry rule do), never the other way round.
    fn with<R>(&self, f: impl FnOnce(&mut LsmCore) -> R) -> Option<R> {
        assert!(!self.lent.replace(true), "kv: LSM state re-entered on CPU {}", get_cpu_id());
        // SAFETY: `lent` was false, so this is the only reference to the state; it ends before `lent` is cleared.
        // The cell is only used on its own core.
        let r = unsafe { &mut *self.state.get() }.as_mut().map(f);
        self.lent.set(false);
        r
    }

    fn set(&self, state: Option<LsmCore>) -> Option<LsmCore> {
        assert!(!self.lent.get(), "kv: LSM state replaced while borrowed on CPU {}", get_cpu_id());
        // SAFETY: not borrowed (checked), and only this core uses the cell.
        core::mem::replace(unsafe { &mut *self.state.get() }, state)
    }
}

/// Each core's engine, allocated by that core in `install` and never freed.
static CELLS: [AtomicPtr<LsmCell>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

/// This core's engine cell, if it has one.
#[inline]
fn here() -> Option<&'static LsmCell> {
    let p = CELLS.get(get_cpu_id())?.load(Ordering::Acquire);
    // SAFETY: a non-null pointer is this core's leaked `LsmCell`, never freed; only this core uses it.
    unsafe { p.as_ref() }
}

fn cell_here() -> Option<&'static LsmCell> {
    if let Some(c) = here() {
        return Some(c);
    }
    let slot = CELLS.get(get_cpu_id())?;
    let cell = Box::new(LsmCell { lent: Cell::new(false), tasks: Cell::new(0), state: UnsafeCell::new(None) });
    slot.store(Box::into_raw(cell), Ordering::Release);
    here()
}

/// Whether this core runs an engine (the log is on and started).
#[inline]
fn with_core<R>(f: impl FnOnce(&mut LsmCore) -> R) -> Option<R> {
    here()?.with(f)
}

/// This core's counters.
pub fn stats() -> LsmStats {
    let js = jobs::stats();
    with_core(|l| l.stats(&js)).unwrap_or_default()
}

/// The prefix of a core's LSM report line ([`print_report`]; `cargo xtask bench --wal on` parses it, `LSM_REPORT` in
/// `xtask/src/bench.rs`).
pub const LSM_REPORT: &str = "lsm: core ";

/// Prints this core's engine counters (reads, the block cache, flushes, compactions) as one `key=value` line after
/// [`LSM_REPORT`] (the quiet-period report, `kv::report_storage`). Nothing without an engine.
#[cold]
pub fn print_report() {
    let js = jobs::stats();
    let Some(s) = with_core(|l| l.stats(&js)) else { return };
    s_println!(
        "{LSM_REPORT}{}: reads={} blocks_read={} read_ns={} read_max_ns={} scans={} waited={} cache_hits={} \
         cache_misses={} cache_inserts={} cache_evictions={} freezes={} flushes={} flushed_entries={} flush_ns={} \
         compactions={} compact_ns={} parked={} refused={} gather_refused={}",
        get_cpu_id(),
        s.reads,
        s.blocks_read,
        s.read_ns,
        s.read_max_ns,
        s.scans,
        s.waited,
        s.cache_hits,
        s.cache_misses,
        s.cache_inserts,
        s.cache_evictions,
        s.freezes,
        s.flushes,
        s.flushed_entries,
        s.flush_ns,
        s.compactions,
        s.compact_ns,
        s.parked,
        s.refused,
        super::gather::refused(get_cpu_id())
    );
}

/// Test hooks: hold the flusher before it starts a flush (per core); a table area of at most this many pages (0:
/// the real one) so a test can fill it.
#[cfg(test)]
pub(crate) static FLUSH_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static TABLE_LIMIT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test hook: the flusher starts no table removal (per core).
#[cfg(test)]
pub(crate) static DROP_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hooks: readers take no job (per core; `wake_readers_here` after clearing it); the flusher waits before a
/// flush's commit I/O (its table built and finished) and says so in `COMMIT_WAITING`.
#[cfg(test)]
pub(crate) static READ_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMMIT_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMMIT_WAITING: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hooks: the compactor begins no compaction (per core; `kick_compactor_here` after clearing it); a begun
/// compaction waits right after its begin line, before its first step, and says so in `COMPACT_PAUSED`; the
/// compactor's next table write fails (an I/O error).
#[cfg(test)]
pub(crate) static COMPACT_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMPACT_PAUSE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMPACT_PAUSED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMPACT_FAIL: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hooks: every compaction begin is refused `NoSpace` while set (per core); the compactor's next input read
/// meets a fault instead (`FAULT_*`, taken once); a table read of a point lookup waits right before its device read
/// while `READ_PAUSE` is set (its block asked for), saying so in `READ_PAUSED`.
#[cfg(test)]
pub(crate) static COMPACT_NOSPACE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hooks: every compaction run stops for want of room (`Stop::NoRoom`) while `COMPACT_NOROOM` is set; flushes
/// stall (as at `l0_stop`) while `STALL_FORCE` is set, unless the stall is waived.
#[cfg(test)]
pub(crate) static COMPACT_NOROOM: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static STALL_FORCE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMPACT_FAULT: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(FAULT_NONE) }; MAX_CPUS];
#[cfg(test)]
pub(crate) const FAULT_NONE: u8 = 0;
#[cfg(test)]
pub(crate) const FAULT_READ: u8 = 1;
#[cfg(test)]
pub(crate) const FAULT_NOSPACE: u8 = 2;
#[cfg(test)]
pub(crate) const FAULT_OOM: u8 = 3;
#[cfg(test)]
pub(crate) static READ_PAUSE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static READ_PAUSED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hook: bytes of values a core's point lookups copied out of the block cache (`table_state`).
#[cfg(test)]
pub(crate) static CACHE_COPIED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test hooks: a general reader waits right before each device read (a point lookup's or a scan's) while
/// `GENERAL_PAUSE` is set; the general readers waiting there now.
#[cfg(test)]
pub(crate) static GENERAL_PAUSE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static GENERAL_PAUSED: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
/// Test counters: looks of a core's idle readers for a job (short-only readers, general ones); jobs that general
/// readers took while the other kind had some waiting too (short ones, long ones).
#[cfg(test)]
pub(crate) static READER_LOOKS: [[AtomicUsize; 2]; MAX_CPUS] = [const { [const { AtomicUsize::new(0) }; 2] }; MAX_CPUS];
#[cfg(test)]
pub(crate) static TAKEN_OVER: [[AtomicUsize; 2]; MAX_CPUS] = [const { [const { AtomicUsize::new(0) }; 2] }; MAX_CPUS];
/// Test counters: a core's readers with a job (short-only ones, general ones); looks after which a job was left in a
/// ring with a reader parked that serves it and none woken for it (`LsmCore::readers_info`).
#[cfg(test)]
pub(crate) static BUSY: [[AtomicUsize; 2]; MAX_CPUS] = [const { [const { AtomicUsize::new(0) }; 2] }; MAX_CPUS];
#[cfg(test)]
pub(crate) static STRANDED: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
/// Test hooks: the commands of multi-page table reads so far (per core); the next one after a read's first fails.
#[cfg(test)]
pub(crate) static PIECES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static PIECE_FAIL: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hook: a cleanup stops for want of room (`Stop::NoRoom`) right after this many of its steps committed (per
/// core, 0: off; taken once): an abandoned pass with ranges done, as one whose next output found no room.
#[cfg(test)]
pub(crate) static CLEANUP_STOP_AFTER: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test counter: the looks of a core's compactor at what to do (`compact_one`), whether or not one began something:
/// a test that expects no cleanup shows with it that the compactor did look.
#[cfg(test)]
pub(crate) static COMPACT_RUNS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test counters: the polls of a core's compactor task while it looks for work (each a look at the flags, and on a
/// full core a walk over the tables for the next expiry); the wall-clock time (Unix ms) its timer is armed for (0:
/// no timer).
#[cfg(test)]
pub(crate) static COMPACT_POLLS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static COMPACT_TIMER: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test counter: the `Sleep`s a core's compactor made for its timer (one that stands at the deadline wanted is kept,
/// not made again).
#[cfg(test)]
pub(crate) static COMPACT_ARMS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test hook: records the timer the compactor holds as its poll returns, in [`COMPACT_TIMER`]: the wall-clock time
/// its `Sleep` stands at (0: it holds none). Taken from the `Sleep` itself, not from the time the poll meant to arm,
/// so a `Sleep` left behind shows.
#[cfg(test)]
fn note_timer(timer: &Option<Sleep>) {
    let at = timer.as_ref().map_or(0, |s| time::wall::wall_ms_at(s.deadline()).max(1));
    COMPACT_TIMER[get_cpu_id()].store(at, Ordering::Relaxed);
}

/// Test hook: the full state's floor in pages instead of `LsmCore::full_floor`'s (per core, 0: off).
#[cfg(test)]
pub(crate) static FLOOR_PAGES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Test counter: adds a core's flushes tried again after writing the pages the entry before staged
/// (`FlushError::Pending` in `build_table`).
#[cfg(test)]
pub(crate) static FLUSH_PENDING: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

// ---------------------------------------------------------------------------------------------------------------------
// Admission and freezing

/// Why a write cannot run now (as `wal::Room`).
pub(crate) use super::wal::Room;

/// What a write does to the data, for admission while the core is full (module docs, "Disk full").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteKind {
    /// Adds or replaces data (SET, APPEND, INCRBY, ...): refused while the core is full.
    Adds,
    /// DEL: accepted while the memtables have room.
    Deletes,
    /// FLUSHALL: needs only log room (it empties the memtables and removes the tables).
    FlushAll,
}

/// Makes room for a write of `kind` that may grow the active store by `grow` bytes and log a record of up to
/// `bound` bytes (module docs, "Freezing", "Back-pressure" and "Disk full"): may freeze the active store.
/// `Err(Busy)`: park it; nothing changed. Call right before the write, in the same synchronous step.
pub(crate) fn admit(grow: usize, bound: usize, kind: WriteKind) -> Result<(), Room> {
    let Some(cell) = here() else { return Ok(()) };
    // The fast window: room the last full check left (one borrow, no store or log access); never while full.
    let sectors = wal::sectors_for(bound);
    let fast = cell.with(|l| {
        let ok = !l.disk_full && grow <= l.fast_mem && sectors <= l.fast_sectors;
        if ok {
            l.fast_mem -= grow;
            l.fast_sectors -= sectors;
        }
        ok
    });
    if fast != Some(false) {
        return Ok(());
    }
    let Some((freeze_at, log_third, active_seq, may_freeze, full)) =
        cell.with(|l| (l.freeze_at, l.log_third, l.active_seq, !l.drop_tables && !l.broken, l.disk_full))
    else {
        return Ok(());
    };
    if full && kind == WriteKind::Adds {
        cell.with(|l| l.stats.refused += 1);
        return Err(Room::Fail(Fail::DiskFull));
    }
    let Some((used, cap, has, nfrozen, entries)) = super::with_store(|m| {
        let a = m.active();
        (a.used(), a.cap(), a.entries() > 0 || a.lsn_range().is_some(), m.frozen().len(), a.entries())
    }) else {
        return Ok(());
    };
    let Some(log) = wal::log_room(bound) else { return Ok(()) };
    let tight = log.need > log.free;
    if kind == WriteKind::FlushAll {
        // It drops every store and table: only its record needs room.
        return if tight { Err(park(cell)) } else { Ok(()) };
    }
    // While full a DEL may grow the active store past its freeze size, up to its cap, while a store waits (module
    // docs, "Disk full").
    let want = if full && kind == WriteKind::Deletes {
        // Flushes may not free the log soon: leave a FLUSHALL its record's room.
        let tight = log.need.saturating_add(FLUSHALL_LOG_RESERVE) > log.free;
        if used.saturating_add(grow) > cap || tight {
            cell.with(|l| l.stats.refused += 1);
            return Err(Room::Fail(Fail::DiskFull));
        }
        // The deletes must reach the tables for a cleanup to drop what they free: the store freezes (its flush may go
        // into the headroom) at its freeze size, or once its entries are worth a cleanup, when no store waits.
        may_freeze
            && nfrozen == 0
            && (used >= freeze_at || cell.with(|l| deletes_wait(l, entries as u64)).unwrap_or(false))
    } else {
        used >= freeze_at
            || used.saturating_add(grow) > cap
            || log.seq.saturating_sub(active_seq) >= log_share(freeze_at, log_third)
            || tight
    };
    // A full store that cannot freeze (`MAX_FROZEN` wait for their flush, or a FLUSHALL's table removal is not
    // durable yet) parks the write.
    let stuck = want && has && !(may_freeze && nfrozen < MAX_FROZEN && freeze(cell));
    let (used, nfrozen, frozen_charged) = super::with_store(|m| (m.active().used(), m.frozen().len()))
        .zip(cell.with(|l| l.frozen_charged))
        .map_or((0, 0, 0), |((u, n), f)| (u, n, f));
    let over_budget = nfrozen > 0 && frozen_charged.saturating_add(used).saturating_add(grow) > BUDGET;
    if stuck || tight || over_budget {
        return Err(park(cell));
    }
    // What later writes may add before a limit can be reached: the window the next calls check first.
    let budget = if nfrozen > 0 { BUDGET.saturating_sub(frozen_charged.saturating_add(used)) } else { usize::MAX };
    let mem = freeze_at.saturating_sub(used).min(cap.saturating_sub(used)).min(budget).saturating_sub(grow);
    cell.with(|l| {
        let share = log_share(l.freeze_at, l.log_third).saturating_sub(log.seq.saturating_sub(l.active_seq));
        l.fast_mem = mem;
        l.fast_sectors = log.free.saturating_sub(log.need).min(share).saturating_sub(sectors);
    });
    Ok(())
}

/// The log sectors the active store's records may take before it freezes: a third of the log, or twice the freeze
/// size if that is less (module docs).
fn log_share(freeze_at: usize, log_third: u64) -> u64 {
    log_third.min((freeze_at as u64 * 2).div_ceil(wal::SECTOR_BYTES as u64).max(1))
}

/// Why this core cannot take writes that add data now, if it cannot (its log failed, its engine broke, or the disk is
/// full: module docs, "Disk full"), counted as a refusal: MSETNX's check pass asks, so that it fails before any core
/// wrote. A broken engine still takes writes until its stores are full; a walk must not start on what is left.
pub(crate) fn refuses_adds() -> Option<Fail> {
    if wal::failed() {
        return Some(Fail::WalIo);
    }
    here()?
        .with(|l| {
            let why = if l.broken { Some(Fail::TableIo) } else { l.disk_full.then_some(Fail::DiskFull) };
            l.stats.refused += u64::from(why.is_some());
            why
        })
        .flatten()
}

/// A write must wait for a flush: `Busy`, or an error when no flush can make room (a failed log makes no checkpoint
/// durable, so no flush ends: the write would wait for ever).
fn park(cell: &LsmCell) -> Room {
    cell.with(|l| {
        l.wake_flusher();
        if wal::failed() {
            l.stats.refused += 1;
            Room::Fail(Fail::WalIo)
        } else if l.broken {
            l.stats.refused += 1;
            Room::Fail(Fail::TableIo)
        } else if l.disk_full {
            l.stats.refused += 1;
            Room::Fail(Fail::DiskFull)
        } else {
            l.stats.parked += 1;
            Room::Busy
        }
    })
    .unwrap_or(Room::Busy)
}

/// Freezes the active store (it has records) with its checkpoint (module docs); wakes the flusher.
fn freeze(cell: &LsmCell) -> bool {
    let Some((position, lsn)) = wal::freeze_point() else { return false };
    let frozen = super::with_store(|m| {
        let charged = m.active().used();
        m.freeze().ok().map(|_| charged)
    })
    .flatten();
    let Some(charged) = frozen else { return false };
    note_freeze(cell, Checkpoint { position, lsn }, charged);
    true
}

/// Records a freeze done (by `freeze` or a scan's begin) with the frozen store's checkpoint and charge.
fn note_freeze(cell: &LsmCell, cp: Checkpoint, charged: usize) {
    cell.with(|l| {
        l.close_window();
        debug_assert!(l.ncps < MAX_FROZEN, "kv: more freezes than frozen stores");
        if l.ncps < MAX_FROZEN {
            l.cps[l.ncps] = cp;
            l.ncps += 1;
        }
        l.frozen_charged += charged;
        l.active_seq = cp.position.seq;
        l.stats.freezes += 1;
        l.wake_flusher();
    });
}

/// Begins a merge scan (DBSIZE with tables, or KEYS of `pattern`), freezing the active store if it has entries
/// (`kvstore::scan`). `Err(Busy)`: every frozen slot waits for its flush (retry after one).
pub(crate) fn begin_scan(pattern: Option<&[u8]>) -> Result<Scan, Room> {
    let cell = here().ok_or(Room::Fail(Fail::Internal))?;
    let version = cell.with(|l| l.engine.version()).ok_or(Room::Fail(Fail::Internal))?;
    let point = wal::freeze_point();
    let r = super::with_store(|m| {
        let (n, charged) = (m.frozen().len(), m.active().used());
        // The scan keeps this time across its awaits (table reads) on purpose: it is one command, and judges every
        // key by the moment it began, like the snapshot it reads.
        let r = m.begin_scan(version, pattern, reactor::now_ms());
        (r, m.frozen().len() > n, charged)
    })
    .ok_or(Room::Fail(Fail::Internal))?;
    let (r, froze, charged) = r;
    if froze && let Some((position, lsn)) = point {
        note_freeze(cell, Checkpoint { position, lsn }, charged);
    }
    match r {
        Ok(scan) => {
            cell.with(|l| l.stats.scans += 1);
            Ok(scan)
        }
        Err(ScanError::Busy) => Err(park(cell)),
        Err(_) => Err(Room::Fail(Fail::Oom)),
    }
}

/// A FLUSHALL ran (`kv::execute`): the frozen stores are gone; tables, if any may exist, are removed next (module
/// docs, "Flushing").
pub(crate) fn after_flush_all() {
    let dropped = super::with_store(Memtables::take_tables_dropped).unwrap_or(false);
    // Its record is the last one appended (nothing ran on this core since).
    let lsn = wal::freeze_point().map_or(0, |(_, lsn)| lsn);
    debug_assert!(!dropped || lsn != 0, "kv: a FLUSHALL dropped tables without a log record");
    with_core(|l| {
        // Tables exist only below older data or with a removal pending: a compaction's rule holds expired values
        // by `drop_tables` alone (module docs, "Expiry"), which rests on it.
        debug_assert!(
            dropped || l.drop_tables || l.engine.version().tables().is_empty(),
            "kv: a FLUSHALL found tables that no memtable knew of and no removal waits for"
        );
        l.close_window();
        l.ncps = 0;
        l.frozen_charged = 0;
        l.generation += 1;
        if dropped {
            l.drop_tables = true;
            l.drop_lsn = lsn;
            l.wake_flusher();
        }
    });
}

// ---------------------------------------------------------------------------------------------------------------------
// Deferred commands (the jobs themselves are `jobs`')

/// Job `id` (`jobs`) needs a table read or holds a scan: to a reader.
pub(crate) fn to_reader(id: u16) {
    let long = jobs::is_long(id);
    with_core(|l| {
        if long {
            l.long_q.push(id)
        } else {
            l.short_q.push(id)
        }
        l.wake_reader(long);
    });
}

/// Keeps job `id`'s begun scan in a scan slot: `false` if none is free (the scan is dropped: it may have held the
/// last reference to removed tables).
pub(crate) fn put_scan(id: u16, scan: Scan) -> bool {
    with_core(|l| {
        let Some(slot) = l.scans.iter_mut().find(|s| s.is_none()) else {
            drop(scan);
            l.reclaim();
            return false;
        };
        *slot = Some((id, scan));
        true
    })
    .unwrap_or(false)
}

/// Job `id` was withdrawn: its scan, if it has one, goes (and the pages only it held come free).
pub(crate) fn drop_scan(id: u16) {
    with_core(|l| {
        for s in l.scans.iter_mut() {
            if s.as_ref().is_some_and(|(j, _)| *j == id) {
                *s = None;
            }
        }
        l.reclaim();
    });
}

// ---------------------------------------------------------------------------------------------------------------------
// Disk I/O

/// DMA pages for one transfer, kept between uses up to `keep`.
struct Pages {
    pages: Vec<Option<DmaBuf>>,
    keep: usize,
}

impl Pages {
    fn new(keep: usize) -> Pages {
        Pages { pages: Vec::new(), keep }
    }

    /// `n` pages, backed.
    fn take(&mut self, n: usize) -> Result<&mut [Option<DmaBuf>], IoError> {
        if self.pages.len() < n {
            self.pages.try_reserve(n - self.pages.len()).map_err(|_| IoError::Dma(dma::DmaError::Exhausted))?;
            self.pages.resize_with(n, || None);
        }
        for p in self.pages.iter_mut().take(n).filter(|p| p.is_none()) {
            *p = Some(dma::alloc(SizeClass::Block).map_err(IoError::Dma)?);
        }
        Ok(&mut self.pages[..n])
    }

    /// Gives pages past `keep` back to the pool.
    fn trim(&mut self) {
        self.pages.truncate(self.keep);
    }
}

/// Writes `bytes` (whole blocks) at block `lba` of this core's range.
async fn write_bytes(d: &Disk, lba: u64, bytes: &[u8], pages: &mut Pages) -> Result<(), IoError> {
    let bs = d.block_size() as usize;
    for (i, chunk) in bytes.chunks(IO_PAGES * PAGE).enumerate() {
        let blocks = chunk.len().div_ceil(bs) as u64;
        let n = pages_for(d.block_size(), blocks);
        let ps = pages.take(n)?;
        for (page, part) in ps.iter_mut().zip(chunk.chunks(PAGE)) {
            let b = page.as_mut().ok_or(IoError::Buffers)?.as_bytes_mut();
            b[..part.len()].copy_from_slice(part);
            b[part.len()..].fill(0);
        }
        d.write(lba + (i * IO_PAGES * PAGE / bs) as u64, blocks, ps).await?;
    }
    Ok(())
}

/// Makes the writes so far durable: the device flush shared by every core (`nvme::group`; a no-op without a volatile
/// write cache).
async fn flush_disk() -> Result<(), IoError> {
    storage::flush_shared().await
}

/// A table read's buffer: one page kept for one-page blocks, a contiguous copy for larger ones; and the copy of a
/// value found in the block cache (`hit`, grown only for a larger value).
struct ReadBuf {
    one: [Option<DmaBuf>; 1],
    many: Pages,
    big: Vec<u8>,
    hit: Vec<u8>,
    /// Test hook: a general reader's (`GENERAL_PAUSE`).
    #[cfg(test)]
    general: bool,
}

impl ReadBuf {
    fn new() -> ReadBuf {
        ReadBuf::keeping(0)
    }

    /// A buffer that keeps up to `keep` DMA pages between multi-page reads (the compactor's).
    fn keeping(keep: usize) -> ReadBuf {
        ReadBuf {
            one: [None],
            many: Pages::new(keep),
            big: Vec::new(),
            hit: Vec::new(),
            #[cfg(test)]
            general: false,
        }
    }

    /// Gives back the copies a large block or value grew past [`READ_KEEP`] bytes (after each job: a reader holds at
    /// most one large value at a time, not the largest it ever met).
    fn trim(&mut self) {
        if self.hit.capacity() > READ_KEEP {
            self.hit = Vec::new();
        }
        if self.big.capacity() > READ_KEEP {
            self.big = Vec::new();
        }
    }

    /// Reads `blocks` blocks at `lba`: their bytes.
    async fn read(&mut self, lba: u64, blocks: u64) -> Result<&[u8], IoError> {
        let d = disk().ok_or(IoError::NoQueue)?;
        let bytes = (blocks * u64::from(d.block_size())) as usize;
        let n = pages_for(d.block_size(), blocks);
        if n == 1 {
            if self.one[0].is_none() {
                self.one[0] = Some(dma::alloc(SizeClass::Block).map_err(IoError::Dma)?);
            }
            d.read(lba, blocks, &mut self.one).await?;
            return Ok(&self.one[0].as_ref().ok_or(IoError::Buffers)?.as_bytes()[..bytes]);
        }
        self.big.clear();
        self.big.try_reserve(n * PAGE).map_err(|_| IoError::Dma(dma::DmaError::Exhausted))?;
        let read = self.read_pieces(&d, lba, blocks).await;
        // After an error too: the pages go back.
        self.many.trim();
        read?;
        self.big.truncate(bytes);
        Ok(&self.big)
    }

    /// Reads `blocks` blocks at `lba` into `big` (room reserved), up to [`READ_PAGES`] pages per command.
    async fn read_pieces(&mut self, d: &Disk, lba: u64, blocks: u64) -> Result<(), IoError> {
        let step = (READ_PAGES * PAGE) as u64 / u64::from(d.block_size());
        let mut at = 0;
        while at < blocks {
            let now = (blocks - at).min(step);
            #[cfg(test)]
            {
                PIECES[get_cpu_id()].fetch_add(1, Ordering::Relaxed);
                if at > 0 && PIECE_FAIL[get_cpu_id()].swap(false, Ordering::Relaxed) {
                    return Err(IoError::Broken);
                }
            }
            let ps = self.many.take(pages_for(d.block_size(), now))?;
            d.read(lba + at, now, ps).await?;
            for p in ps.iter() {
                self.big.extend_from_slice(p.as_ref().ok_or(IoError::Buffers)?.as_bytes());
            }
            at += now;
        }
        Ok(())
    }
}

/// The range read synchronously for recovery (`lsm::recover`, `lsm::replay`): runs inside `block_on`, at boot.
pub(crate) struct DiskRead {
    disk: Disk,
    pages: Pages,
}

impl DiskRead {
    pub(crate) fn new(disk: Disk) -> DiskRead {
        DiskRead { disk, pages: Pages::new(IO_PAGES) }
    }
}

impl ::lsm::ReadDisk for DiskRead {
    type Error = IoError;

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let bs = self.disk.block_size() as usize;
        for (i, chunk) in buf.chunks_mut(IO_PAGES * PAGE).enumerate() {
            let blocks = (chunk.len() / bs) as u64;
            let n = pages_for(self.disk.block_size(), blocks);
            let ps = self.pages.take(n)?;
            block_on(self.disk.read(lba + (i * IO_PAGES * PAGE / bs) as u64, blocks, ps))?;
            for (dst, p) in chunk.chunks_mut(PAGE).zip(ps.iter()) {
                dst.copy_from_slice(&p.as_ref().ok_or(IoError::Buffers)?.as_bytes()[..dst.len()]);
            }
        }
        Ok(())
    }
}

/// Carries out one manifest or table I/O a step machine gave (`lsm::Io`), in pieces of `IO_PAGES`; `bytes` are
/// copied while `get` borrows the engine.
async fn do_io(
    cell: &LsmCell,
    get: impl Fn(&LsmCore) -> Option<IoReq>,
    copy: impl Fn(&LsmCore, usize, &mut [Option<DmaBuf>]) -> Result<(), IoError>,
    pages: &mut Pages,
) -> Result<(), IoError> {
    let d = disk().ok_or(IoError::NoQueue)?;
    let Some(req) = cell.with(|l| get(l)).flatten() else { return Ok(()) };
    match req {
        IoReq::Flush => flush_disk().await,
        IoReq::Write { lba, len } => {
            let bs = d.block_size() as usize;
            let mut at = 0;
            while at < len {
                let n = (len - at).min(IO_PAGES * PAGE);
                let blocks = n.div_ceil(bs) as u64;
                let ps = pages.take(pages_for(d.block_size(), blocks))?;
                cell.with(|l| copy(l, at, ps)).ok_or(IoError::NoQueue)??;
                d.write(lba + (at / bs) as u64, blocks, ps).await?;
                at += n;
            }
            pages.trim();
            Ok(())
        }
    }
}

/// An I/O request without its bytes.
#[derive(Clone, Copy)]
enum IoReq {
    Write { lba: u64, len: usize },
    Flush,
}

fn req_of(io: Option<::lsm::Io<'_>>) -> Option<IoReq> {
    match io? {
        ::lsm::Io::Write { lba, bytes } => Some(IoReq::Write { lba, len: bytes.len() }),
        ::lsm::Io::Flush => Some(IoReq::Flush),
    }
}

/// Copies `bytes[at..]` (up to the pages' room) into `pages`.
fn copy_into(io: Option<::lsm::Io<'_>>, at: usize, pages: &mut [Option<DmaBuf>]) -> Result<(), IoError> {
    let Some(::lsm::Io::Write { bytes, .. }) = io else { return Err(IoError::Buffers) };
    let mut src = bytes.get(at..).ok_or(IoError::Buffers)?;
    for p in pages.iter_mut() {
        let b = p.as_mut().ok_or(IoError::Buffers)?.as_bytes_mut();
        let n = src.len().min(PAGE);
        b[..n].copy_from_slice(&src[..n]);
        b[n..].fill(0);
        src = &src[n..];
    }
    Ok(())
}

/// Table pages a flush staged (`lsm::Flush` stages each finished block and wants it written before the next add),
/// gathered into one write of up to `IO_PAGES` contiguous pages: their copies sit in the first `n` pages of the
/// flusher's `Pages`, for blocks from `lba` on. Written before anything that needs them on the disk (the device
/// flush before the commit) and whenever the next pages do not follow or do not fit.
struct Batch {
    lba: u64,
    n: usize,
}

impl Batch {
    /// Writes the gathered pages.
    async fn write(&mut self, pages: &mut Pages) -> Result<(), IoError> {
        if self.n == 0 {
            return Ok(());
        }
        let d = disk().ok_or(IoError::NoQueue)?;
        let blocks = (self.n * PAGE) as u64 / u64::from(d.block_size());
        let n = core::mem::take(&mut self.n);
        d.write(self.lba, blocks, pages.take(n)?).await
    }
}

/// Carries out a step machine's next I/O (a flush's or a compaction's; `req` and `copy` reach it while they borrow
/// the engine): staged table pages go into `batch` (written later), anything else (a block larger than a batch, the
/// device flush, the manifest commit's writes) after the batch is written. Returns the request carried out.
async fn table_io(
    cell: &LsmCell,
    req: impl Fn(&LsmCore) -> Option<IoReq>,
    copy: impl Fn(&LsmCore, usize, &mut [Option<DmaBuf>]) -> Result<(), IoError>,
    batch: &mut Batch,
    pages: &mut Pages,
) -> Result<Option<IoReq>, alloc::string::String> {
    let (r, layout) = cell.with(|l| (req(l), l.engine.config().layout)).ok_or("no engine")?;
    let per_page = layout.blocks_per_page();
    let table_page = |lba: u64| lba >= layout.tables.start && lba < layout.tables.start + layout.tables.blocks;
    match r {
        Some(IoReq::Write { lba, len }) if table_page(lba) && len % PAGE == 0 && len / PAGE <= IO_PAGES => {
            let np = len / PAGE;
            if batch.n > 0 && (lba != batch.lba + batch.n as u64 * per_page || batch.n + np > IO_PAGES) {
                batch.write(pages).await.map_err(|e| alloc::format!("a table write failed ({e:?})"))?;
            }
            if batch.n == 0 {
                batch.lba = lba;
            }
            let at = batch.n;
            let ps = pages.take(at + np).map_err(|e| alloc::format!("no pages for a table write ({e:?})"))?;
            cell.with(|l| copy(l, 0, &mut ps[at..]))
                .ok_or("no engine")?
                .map_err(|e| alloc::format!("staging a table page failed ({e:?})"))?;
            batch.n += np;
        }
        Some(_) => {
            batch.write(pages).await.map_err(|e| alloc::format!("a table write failed ({e:?})"))?;
            do_io(cell, &req, &copy, pages)
                .await
                .map_err(|e| alloc::format!("a table or manifest write failed ({e:?})"))?;
        }
        None => {}
    }
    Ok(r)
}

/// Carries out the flush's next I/O ([`table_io`]). The flush's answer to it: `Some` once the commit is durable. A
/// commit the manifest refuses for now (`Busy`: another commit is staged) is retried by the next call; one it cannot
/// take (`Full`: not even a snapshot fits a half) is [`FlushFail::Full`].
async fn flush_io(
    cell: &LsmCell,
    flush: &mut ::lsm::Flush,
    batch: &mut Batch,
    pages: &mut Pages,
) -> Result<Option<::lsm::FlushDone>, FlushFail> {
    table_io(cell, |l| req_of(flush.io(&l.engine)), |l, at, ps| copy_into(flush.io(&l.engine), at, ps), batch, pages)
        .await?;
    let (r, at) = cell.with(|l| (flush.io_done(&mut l.engine), l.changes)).unwrap_or((Err(FlushError::State), 0));
    match r {
        Ok(done) => Ok(done),
        Err(FlushError::Commit(CommitError::Busy)) => {
            // Nothing changed: the flush waits for the compaction's commit to end, `io_done` retries.
            wait_change(cell, at).await;
            Ok(None)
        }
        Err(FlushError::Commit(CommitError::Full)) => Err(FlushFail::Full),
        // A split flush's next part found no run (module docs, "Disk full").
        Err(FlushError::NoSpace { needed, largest }) => Err(FlushFail::NoSpace { needed, largest }),
        Err(e) => Err(FlushFail::Broken(alloc::format!("a flush failed ({e:?})"))),
    }
}

/// Why [`flush_io`] stopped a flush.
enum FlushFail {
    /// A write failed or the flush broke: no more flushes until a restart.
    Broken(alloc::string::String),
    /// The manifest has no room for the commit: like a full table area (FLUSHALL frees both).
    Full,
    /// The table area has no room for the table (outside the compaction headroom).
    NoSpace { needed: u64, largest: u64 },
}

impl From<alloc::string::String> for FlushFail {
    fn from(why: alloc::string::String) -> FlushFail {
        FlushFail::Broken(why)
    }
}

impl From<&str> for FlushFail {
    fn from(why: &str) -> FlushFail {
        FlushFail::Broken(why.into())
    }
}

/// A flush was refused for room (module docs, "Disk full"): the flusher waits for a change, and unless the core is
/// full already a forced compaction makes room.
fn refused(cell: &LsmCell, what: core::fmt::Arguments<'_>) {
    cell.with(|l| {
        l.stats.flushes_refused += 1;
        l.flush_blocked = Some(l.changes);
        if !l.disk_full {
            info!("kv: CPU {}: {what}: compacting to make room", get_cpu_id());
            l.compact_force = true;
            l.flush_waits();
            l.full_if_low();
        }
    });
}

/// No compaction can make room (module docs, "Disk full"): the core is full (logged once). The transition is a
/// change: the flusher tries once more, now allowed into the headroom (`may_use_headroom`); refused again, it waits
/// for the next change (`flush_blocked`), as the compactor does (`compact_stuck`).
fn no_room(l: &mut LsmCore, why: core::fmt::Arguments<'_>) {
    l.close_window();
    if !l.disk_full {
        warn!(
            "kv: CPU {}: the table area is full ({why}): writes that add data are refused until space is freed",
            get_cpu_id()
        );
        l.stats.disk_fulls += 1;
        l.disk_full = true;
        // A `compact_one` that makes the core full saw it not full: it tried a cleanup only as a fallback, and did
        // not weigh the active store's deletes (`freeze_deletes`). So the compactor, polled by the change, looks at
        // every expiry that passed once more.
        l.looked_at = 0;
        l.changed();
    }
}

/// Ends a flush [`flush_io`] stopped.
fn fail(cell: &LsmCell, why: FlushFail) {
    match why {
        FlushFail::Broken(why) => broke(cell, &why),
        FlushFail::Full => refused(cell, format_args!("the manifest has no room for a flush's commit")),
        FlushFail::NoSpace { needed, largest } => refused(
            cell,
            format_args!("the table area has no room for a flush ({needed} pages, {largest} free in one run)"),
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The flusher

/// Lets the rest of this pass run.
async fn yield_once() {
    wal::yield_once().await;
}

/// Parks the flusher (whose waker slot it takes) until `changes` moves past `at`, the engine breaks or stops: a
/// staged compaction commit (`CommitError::Busy`) ends with a change (installed: `compact_one`; abandoned: `broke`),
/// so a removal or a flush commit waiting for it sleeps instead of spinning (ADR 0009).
async fn wait_change(cell: &LsmCell, at: u64) {
    poll_fn(|cx| {
        let r = cell.with(|l| {
            if l.changes != at || l.stop || l.broken {
                true
            } else {
                l.flusher = Some(cx.waker().clone());
                false
            }
        });
        if r.unwrap_or(true) { Poll::Ready(()) } else { Poll::Pending }
    })
    .await;
}

/// What the flusher does next.
enum Work {
    Stop,
    Drop,
    Flush,
}

/// The flusher task of one core (module docs, "Flushing").
async fn flusher(cell: &'static LsmCell) {
    let mut pages = Pages::new(IO_PAGES);
    loop {
        let work = poll_fn(|cx| {
            let r = cell.with(|l| {
                if l.stop {
                    Some(Work::Stop)
                } else if l.may_drop() {
                    Some(Work::Drop)
                } else if l.ncps > 0 && l.may_flush() && !l.flush_stalled() {
                    l.stalled = false;
                    Some(Work::Flush)
                } else {
                    if l.ncps > 0 && l.flush_stalled() {
                        // Stalled (`l0_stop`, or a level far past its target): a compaction commit (`changed`)
                        // wakes it.
                        if !l.stalled {
                            l.stalled = true;
                            l.stats.flush_stalls += 1;
                        }
                        l.compact_want = true;
                        l.flush_waits();
                    }
                    l.flusher = Some(cx.waker().clone());
                    None
                }
            });
            match r {
                None => Poll::Ready(Work::Stop),
                Some(Some(w)) => Poll::Ready(w),
                Some(None) => Poll::Pending,
            }
        })
        .await;
        match work {
            Work::Stop => break,
            Work::Drop => drop_tables(cell, &mut pages).await,
            Work::Flush => flush_one(cell, &mut pages).await,
        }
        wal::run_stalled_here();
        jobs::kick();
    }
    cell.tasks.set(cell.tasks.get() - 1);
}

/// Marks the engine broken after a failed write (logged once). The commands parked for a flush run again, to their
/// error: a flusher that was stalled when a compaction broke the engine flushes nothing more, so it kicks nobody.
fn broke(cell: &LsmCell, what: &str) {
    cell.with(|l| {
        if !l.broken {
            l.broken = true;
            error!("kv: CPU {}: {what}; no more flushes on this core until a restart", get_cpu_id());
            // Tasks waiting for a commit to end (`wait_change`) look again.
            l.changed();
        }
    });
    jobs::want_retry();
}

/// Test hook: this core's engine breaks, as after a failed write.
#[cfg(test)]
pub(crate) fn break_here() {
    if let Some(cell) = here() {
        broke(cell, "test hook");
    }
}

/// Removes every table (a FLUSHALL asked for it), once the FLUSHALL's record is durable: after a crash before that the
/// log has no FLUSHALL, and only the tables hold what was flushed (the base of a replayed APPEND too). The ids and the
/// removal are taken in one borrow, so a compaction that commits meanwhile cannot leave its outputs out; a
/// compaction's commit in flight makes it wait (`Busy`), a running one goes stale.
async fn drop_tables(cell: &LsmCell, pages: &mut Pages) {
    let Some(lsn) = cell.with(|l| l.drop_lsn) else { return };
    while wal::durable() < lsn {
        if wal::failed() || cell.with(|l| l.stop || l.broken).unwrap_or(true) {
            return;
        }
        yield_once().await;
    }
    let (mut commit, n) = loop {
        let begun = cell.with(|l| {
            let ids: Vec<u64> = l.engine.version().tables().iter().map(|t| t.id()).collect();
            let r = if ids.is_empty() { Ok(None) } else { l.engine.begin_remove(&ids).map(|c| Some((c, ids.len()))) };
            (r, l.changes)
        });
        let at = begun.as_ref().map_or(0, |(_, at)| *at);
        match begun.map(|(r, _)| r) {
            Some(Ok(Some(c))) => break c,
            Some(Ok(None)) | None => {
                cell.with(|l| {
                    l.drop_tables = false;
                    l.disk_full = false;
                    l.flush_blocked = None;
                    l.stall_waived = false;
                    l.changed();
                });
                return;
            }
            // A compaction's commit is staged: the removal follows it (its end is a change).
            Some(Err(CommitError::Busy)) => {
                wait_change(cell, at).await;
                if cell.with(|l| l.stop || l.broken).unwrap_or(true) {
                    return;
                }
            }
            Some(Err(e)) => {
                broke(cell, &alloc::format!("the manifest refused a table removal ({e:?})"));
                return;
            }
        }
    };
    loop {
        let r =
            do_io(cell, |l| req_of(commit.io(&l.engine)), |l, at, ps| copy_into(commit.io(&l.engine), at, ps), pages)
                .await;
        if let Err(e) = r {
            cell.with(|l| commit.abandon(&mut l.engine));
            broke(cell, &alloc::format!("removing tables failed ({e:?})"));
            return;
        }
        if cell.with(|l| commit.io_done(&mut l.engine)).unwrap_or(true) {
            break;
        }
    }
    cell.with(|l| {
        l.drop_tables = false;
        l.disk_full = false;
        l.flush_blocked = None;
        l.stall_waived = false;
        l.stats.removals += 1;
        l.reclaim();
        l.changed();
    });
    info!("kv: CPU {}: FLUSHALL removed {n} tables", get_cpu_id());
}

/// Runs `f` on the engine with the compaction headroom off (a flush into the headroom while the core is full:
/// module docs, "Disk full").
fn without_headroom<R>(e: &mut Engine, f: impl FnOnce(&mut Engine) -> R) -> R {
    let cfg = *e.level_config();
    e.set_level_config(LevelConfig { headroom: false, ..cfg });
    let r = f(e);
    e.set_level_config(cfg);
    r
}

/// Whether a flush of at least `min` pages may go into the headroom: the core is full and at least half of the
/// headroom stays free after it (module docs, "Disk full").
fn may_use_headroom(l: &LsmCore, min: u64) -> bool {
    let reserve = l.engine.headroom(min);
    l.disk_full && reserve > 0 && l.engine.extents().free_pages().saturating_sub(min) >= reserve / 2
}

/// Flushes the oldest frozen store (module docs).
async fn flush_one(cell: &LsmCell, pages: &mut Pages) {
    let Some(store) = super::with_store(|m| m.to_flush().cloned()).flatten() else { return };
    let Some((cp, generation)) = cell.with(|l| (l.cps[0], l.generation)) else { return };
    let current = |cell: &LsmCell| cell.with(|l| l.generation == generation && !l.stop).unwrap_or(false);
    // The store's records must be durable before its table replaces them in the log.
    while wal::durable() < cp.lsn {
        if wal::failed() || !current(cell) {
            return;
        }
        yield_once().await;
    }
    let t0 = time::now();
    let Ok(mut order) = store.flush_order() else {
        yield_once().await;
        return;
    };
    loop {
        match order.step(SORT_STEP) {
            Ok(true) => break,
            Ok(false) => {
                yield_once().await;
                if !current(cell) {
                    return;
                }
            }
            Err(_) => {
                yield_once().await;
                return;
            }
        }
    }
    let Some(plan) = order.plan(cp) else { return };
    let begun = cell.with(|l| {
        let (min, _) = plan.page_bounds(l.engine.config().bits_per_key);
        #[cfg(test)]
        {
            let limit = TABLE_LIMIT[get_cpu_id()].load(Ordering::Relaxed);
            if limit != 0 && plan.entries > 0 && l.engine.extents().used_pages() + min > limit {
                return Err(FlushError::NoSpace { needed: min, largest: 0 });
            }
        }
        match l.engine.begin_flush(plan) {
            // Full: into the headroom, if half of it stays free (module docs, "Disk full").
            Err(FlushError::NoSpace { .. }) if may_use_headroom(l, min) => {
                without_headroom(&mut l.engine, |e| e.begin_flush(plan)).map(|f| (f, true))
            }
            r => r.map(|f| (f, false)),
        }
    });
    let (mut flush, headroom) = match begun {
        Some(Ok((f, headroom))) => {
            // Xtask's crash loop tells a kill inside a flush (its commit included) by this line and `flushed`.
            info!("kv: CPU {}: flush of table {} begins", get_cpu_id(), f.table_id());
            (f, headroom)
        }
        Some(Err(FlushError::NoSpace { needed, largest })) => {
            refused(
                cell,
                format_args!("the table area has no room for a flush ({needed} pages, {largest} free in one run)"),
            );
            return;
        }
        Some(Err(e)) => {
            broke(cell, &alloc::format!("a flush could not start ({e:?})"));
            return;
        }
        None => return,
    };
    let abandon = |cell: &LsmCell, flush: ::lsm::Flush| {
        cell.with(|l| flush.abandon(&mut l.engine));
    };
    let mut batch = Batch { lba: 0, n: 0 };
    let Built { bytes, expired } =
        match build_table(cell, &order, &mut flush, &mut batch, pages, generation, headroom).await {
            Ok(built) => built,
            Err(stop) => {
                abandon(cell, flush);
                match stop {
                    Some(why) => fail(cell, why),
                    None => {
                        cell.with(|l| l.stats.flushes_dropped += 1);
                    }
                }
                return;
            }
        };
    let table = flush.pages();
    #[cfg(test)]
    while COMMIT_HOLD[get_cpu_id()].load(Ordering::Relaxed) {
        COMMIT_WAITING[get_cpu_id()].store(true, Ordering::Relaxed);
        yield_once().await;
    }
    #[cfg(test)]
    COMMIT_WAITING[get_cpu_id()].store(false, Ordering::Relaxed);
    info!("kv: CPU {}: flush of table {} commits", get_cpu_id(), flush.table_id());
    // The table's pages, the device flush, the manifest commit and its flush.
    let done = loop {
        match flush_io(cell, &mut flush, &mut batch, pages).await {
            Ok(Some(done)) => break done,
            Ok(None) => {}
            Err(why) => {
                abandon(cell, flush);
                fail(cell, why);
                return;
            }
        }
    };
    pages.trim();
    drop(flush);
    let installed = cell.with(|l| l.generation == generation).unwrap_or(false);
    if installed {
        super::with_store(Memtables::flushed);
        cell.with(|l| {
            l.cps.copy_within(1.., 0);
            l.ncps = l.ncps.saturating_sub(1);
            l.frozen_charged = l.frozen_charged.saturating_sub(store.used());
        });
    }
    if let Err(e) = wal::release_to(done.checkpoint.position) {
        broke(cell, &alloc::format!("the log refused its checkpoint ({e:?})"));
    }
    let took = time::now().saturating_duration_since(t0).as_nanos() as u64;
    let entries = store.entries() as u64;
    cell.with(|l| {
        let s = &mut l.stats;
        s.flushes += 1;
        s.flushed_entries += entries;
        s.flushed_bytes += bytes;
        s.flush_expired += expired;
        s.table_pages += table;
        s.flush_ns += took;
        s.flush_max_ns = s.flush_max_ns.max(took);
        if headroom {
            // Full until the compaction it forces drops what its deletes shadow (or this left room already).
            s.flushes_headroom += 1;
            l.compact_force = true;
        }
        l.end_full_if_room();
        l.full_if_low();
        l.flush_blocked = None;
        // The waiver covered this flush only (`stall_waived`).
        l.stall_waived = false;
        l.compact_want = true;
        l.changed();
    });
    // Xtask's crash loop anchors kills on this line (after the commit).
    info!(
        "kv: CPU {}: flushed {entries} entries ({} KiB) into table {:?} ({table} pages) in {} us",
        get_cpu_id(),
        bytes >> 10,
        done.table,
        took / 1000
    );
    if done.tables > 1 {
        info!("kv: CPU {}: the flush was split into {} tables (no free run held it whole)", get_cpu_id(), done.tables);
        cell.with(|l| l.stats.flushes_split += 1);
    }
}

/// What [`build_table`] wrote: the bytes of keys and values, and the expired values it wrote as tombstones.
struct Built {
    bytes: u64,
    expired: u64,
}

/// What a flush of generation `generation` writes for entry `e` of its store (module docs, "Expiry"): a tombstone
/// for a value that has expired by this core's cached time, unless a FLUSHALL came since the flush began or waits for
/// its table removal (counted in `expiry_held`), or a newer memtable has an entry for the key (`expiry_kept`); else
/// the entry as it is. One synchronous stretch: the time, the checks and the answer belong together. A value that
/// became a tombstone is counted in `expired`. An entry without an expiry costs one compare.
#[inline]
fn flush_value<'f>(
    cell: &LsmCell,
    order: &kvstore::FlushOrder<'f>,
    e: &FlushEntry<'f>,
    generation: u64,
    expired: &mut u64,
) -> Lookup<'f> {
    if !matches!(e.value, Lookup::Value { expiry: 1.., .. }) {
        return e.value;
    }
    let now = reactor::now_ms();
    if !e.value.is_expired(now) {
        return e.value;
    }
    let to = judge_expired(cell, order, e, generation, now);
    // `e` is a value: a tombstone here is that value, dropped.
    *expired += u64::from(matches!(to, Lookup::Deleted));
    to
}

/// [`flush_value`] for a value that has expired at `now`, this core's cached time.
#[inline(never)]
fn judge_expired<'f>(
    cell: &LsmCell,
    order: &kvstore::FlushOrder<'f>,
    e: &FlushEntry<'f>,
    generation: u64,
    now: u64,
) -> Lookup<'f> {
    cell.with(|l| {
        // The generation: a FLUSHALL dropped the store (the flush is abandoned at its next look; `to_table` would
        // refuse too, by the store's identity). `drop_tables` is a defence only: no frozen store exists while a
        // removal waits, since nothing freezes then (only the tests' `freeze_now_here` does).
        if l.generation != generation || l.drop_tables {
            l.stats.expiry_held += 1;
            return e.value;
        }
        // The engine's borrow holds the store's inside it, as a compaction's rule does (`Drops`).
        let to = super::with_store(|m| m.to_table(order.store(), e, now)).unwrap_or(e.value);
        if !matches!(to, Lookup::Deleted) {
            l.stats.expiry_kept += 1;
        }
        to
    })
    .unwrap_or(e.value)
}

/// Adds the sorted store's entries to `flush` and finishes it (its last pages staged or gathered into `batch`); a
/// table that outgrows its extent (`FlushError::Outgrown`) starts over in a larger one (in the headroom too if
/// `headroom`: the flush began there). An expired value may go in as a tombstone ([`flush_value`]: judged once per
/// entry, before its first add; a table that starts over judges every entry again). Returns what the last pass
/// wrote; `Err(None)` when a FLUSHALL or a restart dropped the store meanwhile. On an error the caller abandons the
/// flush.
async fn build_table(
    cell: &LsmCell,
    order: &kvstore::FlushOrder<'_>,
    flush: &mut ::lsm::Flush,
    batch: &mut Batch,
    pages: &mut Pages,
    generation: u64,
    headroom: bool,
) -> Result<Built, Option<FlushFail>> {
    let current = |cell: &LsmCell| cell.with(|l| l.generation == generation && !l.stop).unwrap_or(false);
    let no_space = |needed, largest| Some(FlushFail::NoSpace { needed, largest });
    // Once per extent.
    loop {
        let Some(entries) = order.entries() else { return Err(Some("no sorted entries".into())) };
        let (mut bytes, mut expired) = (0u64, 0u64);
        let mut outgrown = false;
        'entries: for (n, e) in entries.enumerate() {
            // Decided here, once: the retries below (awaits) add what was decided.
            let (k, v) = (e.key, flush_value(cell, order, &e, generation, &mut expired));
            bytes += (k.len() + v.stored_len()) as u64;
            loop {
                match flush.add(k, v) {
                    Ok(()) => break,
                    Err(FlushError::Pending) => {
                        #[cfg(test)]
                        FLUSH_PENDING[get_cpu_id()].fetch_add(1, Ordering::Relaxed);
                        flush_io(cell, flush, batch, pages).await.map_err(Some)?;
                    }
                    Err(FlushError::Outgrown) => {
                        outgrown = true;
                        break 'entries;
                    }
                    Err(FlushError::NoSpace { needed, largest }) => return Err(no_space(needed, largest)),
                    Err(e) => return Err(Some(alloc::format!("a flush failed ({e:?})").into())),
                }
            }
            if n % ADD_STEP == ADD_STEP - 1 {
                yield_once().await;
                if !current(cell) {
                    return Err(None);
                }
            }
        }
        if !outgrown {
            // Pages the last add staged.
            let staged = cell.with(|l| flush.io(&l.engine).is_some()).unwrap_or(false);
            if staged {
                flush_io(cell, flush, batch, pages).await.map_err(Some)?;
            }
            // A FLUSHALL dropped the store: not committed.
            if !current(cell) {
                return Err(None);
            }
            match cell.with(|l| flush.finish(&mut l.engine)) {
                Some(Ok(())) => return Ok(Built { bytes, expired }),
                // An empty flush stages its commit here: a compaction's staged commit (`Busy`) or a full manifest
                // leaves it waiting, and `flush_io` retries it (yields on `Busy`, forces a compaction on `Full`).
                Some(Err(FlushError::Commit(CommitError::Busy | CommitError::Full))) => {
                    return Ok(Built { bytes, expired });
                }
                Some(Err(FlushError::Outgrown)) => {}
                Some(Err(FlushError::NoSpace { needed, largest })) => return Err(no_space(needed, largest)),
                _ => return Err(Some("a flush could not finish".into())),
            }
        }
        // Pages gathered for the old extent are moot (nothing names it): the flush moves to a larger one.
        batch.n = 0;
        let restarted = cell.with(|l| {
            if headroom { without_headroom(&mut l.engine, |e| flush.restart(e)) } else { flush.restart(&mut l.engine) }
        });
        match restarted {
            Some(Ok(())) => {
                cell.with(|l| l.stats.flush_restarts += 1);
                info!(
                    "kv: CPU {}: table {} outgrew its extent: the flush starts over in {} pages",
                    get_cpu_id(),
                    flush.table_id(),
                    flush.extent().pages
                );
            }
            Some(Err(FlushError::NoSpace { needed, largest })) => return Err(no_space(needed, largest)),
            _ => return Err(Some("a flush could not move to a larger extent".into())),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The compactor

/// What the compactor's poll found.
enum Look {
    /// The engine stopped: the task ends.
    Stop,
    /// A compaction may be due: `compact_one`.
    Go,
    /// Parked (its waker is in `LsmCore::compactor`), with the wall-clock time (Unix ms) of the timer it needs: the
    /// next expiry that can make a cleanup worth it on a full core.
    Park(Option<u64>),
}

/// The parked compactor's look at the expiries (module docs, "Compaction"), inside the poll's borrow: `None` when
/// one passed that makes a cleanup worth it (the compactor goes), else the time its timer is for (`Some(None)`: no
/// timer). Only while the core is full and may compact (`able`); else one branch.
#[inline]
fn expiry_look(l: &mut LsmCore, able: bool) -> Option<Option<u64>> {
    if !(able && l.disk_full) {
        return Some(None);
    }
    let now = reactor::now_ms();
    let due = l.engine.cleanup_next_expiry(l.looked_at);
    if !due.is_some_and(|t| t <= now) {
        return Some(due);
    }
    // An expiry passed since the last look: judged once, here.
    l.looked_at = now;
    // The deletes `compact_one` could freeze count too: the active store's, when no store waits (the store is
    // borrowed inside the engine's borrow: the allowed order).
    let more = if l.ncps == 0 { super::with_store(|m| m.active().entries() as u64).unwrap_or(0) } else { 0 };
    if deletes_worth(l, more) {
        l.compact_stuck = None;
        l.compact_want = true;
        l.stats.expiry_wakes += 1;
        return None;
    }
    Some(l.engine.cleanup_next_expiry(now))
}

/// The compactor task of one core (module docs, "Compaction").
async fn compactor(cell: &'static LsmCell) {
    let mut buf = ReadBuf::keeping(COMPACT_READ_PAGES);
    let mut pages = Pages::new(IO_PAGES);
    // The timer of a full core: armed for the next expiry that can make a cleanup worth it. Dropped (its heap entry
    // cancelled, on this core) whenever the parked state asks for none.
    let mut timer: Option<Sleep> = None;
    loop {
        let go = poll_fn(|cx| {
            #[cfg(test)]
            COMPACT_POLLS[get_cpu_id()].fetch_add(1, Ordering::Relaxed);
            let look = cell.with(|l| {
                if l.stop {
                    return Look::Stop;
                }
                #[cfg(test)]
                let held = COMPACT_HOLD[get_cpu_id()].load(Ordering::Relaxed);
                #[cfg(not(test))]
                let held = false;
                // A pending removal goes first (a compaction begun now would be stale); a refused one waits for a
                // change.
                let able = !held && !l.broken && !l.drop_tables && !l.engine.is_poisoned();
                let stuck = l.compact_stuck.is_some_and(|(at, _)| at == l.changes);
                if able && !stuck && (l.compact_want || l.compact_force) {
                    return Look::Go;
                }
                match expiry_look(l, able) {
                    None => Look::Go,
                    Some(due) => {
                        l.compactor = Some(cx.waker().clone());
                        Look::Park(due)
                    }
                }
            });
            let due = match look {
                Some(Look::Park(due)) => due,
                Some(Look::Go) | Some(Look::Stop) | None => {
                    timer = None;
                    #[cfg(test)]
                    note_timer(&timer);
                    return Poll::Ready(matches!(look, Some(Look::Go)));
                }
            };
            // The timer is keyed by its deadline on the monotonic clock: another expiry, or the same one after the
            // clock was set (the tests' advance), replaces it.
            let deadline = due.and_then(time::wall::instant_of_ms);
            let Some(deadline) = deadline else {
                timer = None;
                #[cfg(test)]
                note_timer(&timer);
                return Poll::Pending;
            };
            let sleep = match &mut timer {
                Some(s) if s.deadline() == deadline => s,
                slot => {
                    #[cfg(test)]
                    COMPACT_ARMS[get_cpu_id()].fetch_add(1, Ordering::Relaxed);
                    slot.insert(reactor::sleep_until(deadline))
                }
            };
            if Pin::new(sleep).poll(cx).is_ready() {
                // The clock is past the deadline, this pass's cached time (which the look judges by) not yet: the
                // next pass's is. Not a self-wake: that is polled again in this pass, with the same cached time and
                // a walk over the tables each time.
                timer = None;
                if Pin::new(&mut reactor::next_turn()).poll(cx).is_ready() {
                    // No reactor (never on a core that runs tasks): poll again.
                    cx.waker().wake_by_ref();
                }
            }
            #[cfg(test)]
            note_timer(&timer);
            Poll::Pending
        })
        .await;
        if !go {
            break;
        }
        compact_one(cell, &mut buf, &mut pages).await;
    }
    cell.tasks.set(cell.tasks.get() - 1);
}

/// Begins the compaction the picker gives (forced if a flush was refused for room) and runs it to its end.
async fn compact_one(cell: &LsmCell, buf: &mut ReadBuf, pages: &mut Pages) {
    let active = super::with_store(|m| m.active().entries() as u64).unwrap_or(0);
    let begun = cell.with(|l| {
        let force = core::mem::take(&mut l.compact_force);
        l.compact_want = false;
        // What follows judges a cleanup's worth at this pass's cached time: the expiries up to it are looked at.
        l.looked_at = reactor::now_ms();
        #[cfg(test)]
        COMPACT_RUNS[get_cpu_id()].fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        let hooked = COMPACT_NOSPACE[get_cpu_id()].load(Ordering::Relaxed);
        #[cfg(not(test))]
        let hooked = false;
        // While full a cleanup goes first: picks rewrite tables without dropping what the deletes free in the bottom
        // level, and in a nearly full area their outputs fragment (`lsm` compaction docs, "Cleanup").
        // The retry of a pick that ran out of room (`compact_cleanup`): a second refusal waives the flush stall.
        let retried = !hooked && core::mem::take(&mut l.compact_cleanup);
        let first = retried || (!hooked && l.disk_full);
        let r = match first.then(|| begin_cleanup(l)) {
            Some(Ok(Some(c))) => Ok(Some(c)),
            _ if hooked => Err(CompactError::NoSpace { needed: 0, free: 0 }),
            _ => l.engine.begin_compaction(force),
        };
        // No pick fits while one is needed: the fallback, a cleanup (unless it was just tried).
        let r = match r {
            Err(CompactError::NoSpace { .. }) if !hooked && !first && (force || flush_waits_now(l)) => {
                match begin_cleanup(l) {
                    Ok(Some(c)) => Ok(Some(c)),
                    _ => r,
                }
            }
            r => r,
        };
        // Full, no compaction running and no store waiting: the deletes in the active store must reach the tables
        // for a cleanup to drop what they free, once they are worth one (it freezes under its freeze size; the flush
        // may go into the headroom).
        let freeze_deletes =
            !matches!(r, Ok(Some(_))) && l.disk_full && l.ncps == 0 && !l.drop_tables && deletes_wait(l, active);
        match &r {
            Ok(None) if force && l.flush_blocked.is_some() => {
                no_room(l, format_args!("a flush was refused and nothing can be compacted"));
            }
            Ok(None) | Ok(Some(_)) => {}
            Err(CompactError::NoSpace { needed, free }) => {
                l.stats.compactions_refused += 1;
                stuck(l, format_args!("no compaction fits: {needed} pages wanted, {free} free"));
            }
            Err(_) => l.compact_stuck = Some((l.changes, false)),
        }
        (r, force, l.generation, freeze_deletes, retried)
    });
    let Some((r, force, generation, freeze_deletes, retried)) = begun else { return };
    if freeze_deletes && freeze(cell) {
        info!(
            "kv: CPU {}: the table area is full: the active store froze so its deletes reach the tables",
            get_cpu_id()
        );
    }
    let mut c = match r {
        Ok(Some(c)) => c,
        Ok(None) | Err(CompactError::NoSpace { .. }) => return,
        Err(CompactError::Commit(CommitError::Poisoned)) => {
            broke(cell, "a compaction found the manifest poisoned");
            return;
        }
        Err(e) => {
            warn!("kv: CPU {}: a compaction could not start ({e:?})", get_cpu_id());
            return;
        }
    };
    let (level, out_level) = c.levels();
    let cleanup = c.cleanup();
    let (inputs, in_pages) = cell
        .with(|l| {
            let v = l.engine.version();
            let ids: Vec<u64> = c.inputs().collect();
            let pages: u64 = v.tables().iter().filter(|t| ids.contains(&t.id())).map(|t| t.extent().pages).sum();
            (ids.len(), pages)
        })
        .unwrap_or((0, 0));
    // Xtask's crash loop tells a kill inside a compaction (its commit included) by this line and `compacted`.
    match cleanup {
        Some(p) => {
            info!(
                "kv: CPU {}: compaction of L{level} into L{out_level} begins (cleanup of {} bottom tables, {} to \
                 rewrite first, {in_pages} pages{})",
                get_cpu_id(),
                p.ranges,
                inputs,
                if force { ", forced" } else { "" }
            );
        }
        None => {
            info!(
                "kv: CPU {}: compaction of L{level} into L{out_level} begins ({inputs} tables, {in_pages} pages{})",
                get_cpu_id(),
                if force { ", forced" } else { "" }
            );
        }
    }
    let t0 = time::now();
    #[cfg(test)]
    while COMPACT_PAUSE[get_cpu_id()].load(Ordering::Relaxed) && !cell.with(|l| l.stop).unwrap_or(true) {
        COMPACT_PAUSED[get_cpu_id()].store(true, Ordering::Relaxed);
        yield_once().await;
    }
    #[cfg(test)]
    COMPACT_PAUSED[get_cpu_id()].store(false, Ordering::Relaxed);
    let r = run_compaction(cell, &mut c, buf, pages, generation).await;
    buf.many.trim();
    pages.trim();
    let done = match r {
        Ok(done) => done,
        Err(stop) => {
            cell.with(|l| {
                // A shadow-mode cleanup abandoned partway resumes where it stopped if the tables above and the bottom
                // level stay (`begin_cleanup`); a merge-mode one leaves no resume point.
                if cleanup.is_some() {
                    l.cleanup_resume = c.cleanup_resume().and_then(|key| Some((upper_tables(l)?, key)));
                }
                c.abandon(&mut l.engine);
            });
            let why = match stop {
                Stop::Stale => {
                    cell.with(|l| l.stats.compactions_stale += 1);
                    alloc::string::String::from("an input was removed")
                }
                Stop::Stopped => "the engine stopped".into(),
                // Its outputs freed; the next attempt waits for a change (a flush, a removal, a reclaim), and with
                // a flush waiting the core is full (module docs, "Disk full").
                // A compaction of a pick that was needed (forced, or a flush waits) tries a cleanup next.
                Stop::NoRoom(why) => {
                    cell.with(|l| {
                        l.stats.compactions_refused += 1;
                        let needed = force || flush_waits_now(l);
                        if cleanup.is_none() && needed && !retried && deletes_worth(l, 0) {
                            l.compact_cleanup = true;
                            l.compact_want = true;
                        } else {
                            // No cleanup can make the room (none worth one, or it was just tried): a flush stalled
                            // behind this compaction goes ahead (its deletes may be what a cleanup needs), and the
                            // compactor waits for a change instead of retrying the same pick.
                            if needed && l.flush_blocked.is_none() && l.ncps > 0 && l.flush_stalled() {
                                l.stall_waived = true;
                                l.stats.stall_waivers += 1;
                                l.wake_flusher();
                            }
                            stuck(l, format_args!("{why}"));
                        }
                    });
                    why
                }
                // The manifest had no room for the commit: the next compaction is forced (it removes tables); a
                // forced one refused so is like no room at all.
                Stop::Full => {
                    cell.with(|l| {
                        l.stats.compactions_refused += 1;
                        if force {
                            stuck(l, format_args!("the manifest has no room for a forced compaction's commit"));
                        } else {
                            l.compact_force = true;
                            l.compact_want = true;
                        }
                    });
                    "the manifest has no room for its commit".into()
                }
                Stop::Broken(why) => {
                    broke(cell, &why);
                    why
                }
            };
            // Tables removed while it ran (a FLUSHALL) that only its inputs held come free now: nothing else may
            // reclaim them (no read runs), and the core would stay full over pages no table uses.
            cell.with(LsmCore::reclaim);
            info!("kv: CPU {}: compaction of L{level} into L{out_level} abandoned ({why})", get_cpu_id());
            return;
        }
    };
    drop(c);
    let took = time::now().saturating_duration_since(t0).as_nanos() as u64;
    if done.cleanup.is_some() {
        // What it ran against the engine noted at its end (`lsm` compaction docs, "Baseline").
        cell.with(|l| l.cleanup_resume = None);
    }
    committed(cell, &done, took, false);
}

/// A compaction (or a cleanup's step) committed: counts it, lets refused flushes and compactions try again, and
/// logs it.
fn committed(cell: &LsmCell, done: &::lsm::CompactDone, took: u64, step: bool) {
    let read = done.stats.bytes_read;
    let written = done.stats.pages_written * PAGE as u64;
    let report = cell.with(|l| {
        let s = &mut l.stats;
        match done.cleanup {
            Some(_) if step => s.cleanup_steps += 1,
            Some(_) => {
                s.cleanups_done += 1;
                s.compactions += 1;
            }
            None => s.compactions += 1,
        }
        s.compact_read_bytes += read;
        s.compact_written_bytes += written;
        s.compact_expired += done.stats.expired;
        s.compact_ns += took;
        s.compact_max_ns = s.compact_max_ns.max(took);
        // More may be due; a refused flush tries again (and forces the next one if still refused: forced
        // compactions move data down a level each, so they end with nothing left to compact).
        l.compact_want = true;
        l.compact_stuck = None;
        l.stall_waived = false;
        l.end_full_if_room();
        l.full_if_low();
        l.changed();
        let sizes = l.engine.level_sizes();
        (
            l.engine.extents().used_pages(),
            l.engine.extents().total(),
            sizes.pages[1..].iter().sum::<u64>(),
            sizes.tables[0],
        )
    });
    let (used, total, levels, l0) = report.unwrap_or_default();
    let what = match done.cleanup {
        Some(p) if step => alloc::format!(" (cleanup step {}, range {} of {})", p.steps, p.range, p.ranges),
        Some(p) => alloc::format!(
            " (cleanup done, {} mode: {} steps, {} ranges skipped, {} resumed)",
            if p.merge { "merge" } else { "shadow" },
            p.steps,
            p.skipped,
            p.resumed
        ),
        None => alloc::string::String::new(),
    };
    let (level, out_level) = (done.level, done.out_level);
    // Xtask's e2e checks the space bound on this line and the crash loop anchors on it.
    if done.cleanup.is_some_and(|p| !step && !p.dropped) {
        // A shadow-mode cleanup's end commits nothing (its steps did).
        info!(
            "kv: CPU {}: compacted L{level} into L{out_level}: nothing more, in {} us; table area {used}/{total} \
             pages, levels {levels} pages, L0 {l0} tables{what}",
            get_cpu_id(),
            took / 1000
        );
        return;
    }
    info!(
        "kv: CPU {}: compacted L{level} into L{out_level}: {} tables ({} KiB) into {} tables ({} KiB), {} older copies \
         and {} tombstones dropped, in {} us; table area {used}/{total} pages, levels {levels} pages, L0 {l0} \
         tables{what}",
        get_cpu_id(),
        done.inputs,
        read >> 10,
        done.outputs.len(),
        written >> 10,
        done.stats.shadowed,
        done.stats.tombstones_dropped,
        took / 1000
    );
}

/// The tables above the deepest level holding tables (what a cleanup merges or drops against) and that level:
/// largest id, count, sum of ids (ids are never reused, so equal values mean the same tables), the level (a
/// compaction that moves the bottom level's tables one down leaves the tables above as they are).
type Upper = (u64, usize, u64, usize);

/// The [`Upper`] of the current version (`None`: no level below L0 holds tables).
fn upper_tables(l: &LsmCore) -> Option<Upper> {
    let v = l.engine.version();
    let bottom = v.bottom()?;
    let above = v.tables().iter().filter(|t| usize::from(t.meta().level) < bottom);
    let max = above.clone().map(|t| t.id()).max().unwrap_or(0);
    Some((max, above.clone().count(), above.map(|t| t.id()).fold(0u64, u64::wrapping_add), bottom))
}

/// Whether the deletes above the bottom level that no shadow-mode cleanup ran against yet, with `more` deletes yet
/// to reach the tables, are worth a cleanup (`Engine::cleanup_new`, `Engine::cleanup_worth`). Deletes are the
/// tombstones and the entries of tables whose every expiry has passed by this core's cached time: the time the
/// commands judge by and the one the drop rule uses (`Drops`), so the count promises no drop the rule would refuse
/// for the time. It runs per DEL on a full core (`admit`): one walk over the tables.
fn deletes_worth(l: &LsmCore, more: u64) -> bool {
    let (new, entries) = l.engine.cleanup_new(reactor::now_ms());
    worth(new.saturating_add(more), entries)
}

/// The rule of `Engine::cleanup_worth`: `new` deletes for a bottom level of `entries`.
fn worth(new: u64, entries: u64) -> bool {
    new > 0 && new.saturating_mul(::lsm::CLEANUP_DELETES) >= entries
}

/// Whether the active store's `entries` (deletes, while full) should freeze now to reach the tables: with them a
/// cleanup is worth it and without them not yet (else one runs or is due already, and freezing would only add small
/// tables). One walk over the tables (per DEL on a full core).
fn deletes_wait(l: &LsmCore, entries: u64) -> bool {
    if entries == 0 {
        return false;
    }
    let (new, bottom) = l.engine.cleanup_new(reactor::now_ms());
    worth(new.saturating_add(entries), bottom) && !worth(new, bottom)
}

/// Whether a store waits for a flush that cannot happen now: refused for room, or stalled.
fn flush_waits_now(l: &LsmCore) -> bool {
    l.flush_blocked.is_some() || (l.ncps > 0 && l.flush_stalled())
}

/// Begins a cleanup that leaves a flush's room free, if one is worth it (`Ok(None)`: it does not apply).
fn begin_cleanup(l: &mut LsmCore) -> Result<Option<Compaction>, CompactError> {
    // What a cleanup frees comes from deletes: without enough new ones (the tables a shadow-mode pass ran against
    // stay above and count no more) it would only rewrite.
    if !deletes_worth(l, 0) {
        return Ok(None);
    }
    // A shadow-mode one abandoned over the same tables above the same bottom level resumes where it stopped (the
    // ranges done are not rewritten).
    let upper = upper_tables(l);
    let after = l.cleanup_resume.take().filter(|(u, _)| Some(*u) == upper).map(|(_, key)| key);
    let r = l.engine.begin_cleanup(l.flush_pages(), after.as_deref());
    if matches!(r, Ok(Some(_))) {
        l.stats.cleanups += 1;
    }
    r
}

/// No compaction can go on now (none fits, or one ran out of room or memory mid-way): the compactor waits for a
/// change; if a flush waits for it, the core is full (module docs, "Disk full").
fn stuck(l: &mut LsmCore, why: core::fmt::Arguments<'_>) {
    // Full only if a store waits for a flush that cannot happen: refused for room, or stalled.
    let waits = flush_waits_now(l);
    if waits {
        no_room(l, why);
    }
    l.compact_stuck = Some((l.changes, waits));
}

/// Why [`run_compaction`] stopped a compaction (the caller abandons it).
enum Stop {
    /// A FLUSHALL removed an input (`CompactError::Stale`, or seen at a yield).
    Stale,
    /// The engine is stopping (tests: a restart).
    Stopped,
    /// An output found no room (pages a flush took meanwhile) or memory ran out: the compactor waits for a change.
    NoRoom(alloc::string::String),
    /// The manifest has no room for the commit (`CommitError::Full`).
    Full,
    /// A read or write failed or a block did not decode: no more flushes or compactions until a restart.
    Broken(alloc::string::String),
}

impl Stop {
    /// How a compaction error ends the compaction: only damage and failed I/O break the engine.
    fn of(e: CompactError) -> Stop {
        match e {
            CompactError::Stale => Stop::Stale,
            CompactError::NoSpace { needed, free } => {
                Stop::NoRoom(alloc::format!("an output found no room: {needed} pages wanted, {free} free"))
            }
            CompactError::OutOfMemory | CompactError::Commit(CommitError::OutOfMemory) => {
                Stop::NoRoom("out of memory".into())
            }
            CompactError::Commit(CommitError::Full) => Stop::Full,
            e => Stop::Broken(alloc::format!("a compaction failed ({e:?})")),
        }
    }
}

/// When a compaction step may turn an expired value into a tombstone (module docs, "Expiry"; `lsm::ExpiryRule`):
/// built for one step, inside that step's borrow of the engine, from this core's cached time and `drop_tables` at
/// that moment. It asks the store, which nobody holds during a step (the compactor is a task of its own, and a step
/// is synchronous); never the engine.
struct Drops {
    now: u64,
    /// A FLUSHALL waits for its table removal: nothing goes.
    hold: bool,
    /// Questions refused because a memtable has the key, and because of `hold` (`LsmStats::expiry_kept`,
    /// `expiry_held`).
    kept: Cell<u64>,
    held: Cell<u64>,
}

impl Drops {
    fn new(l: &LsmCore) -> Drops {
        Drops { now: reactor::now_ms(), hold: l.drop_tables, kept: Cell::new(0), held: Cell::new(0) }
    }

    /// Adds the step's refusals to the counters.
    fn count(&self, s: &mut LsmStats) {
        s.expiry_kept += self.kept.get();
        s.expiry_held += self.held.get();
    }
}

impl ExpiryRule for Drops {
    fn now(&self) -> u64 {
        self.now
    }

    fn may_drop(&self, key: &[u8]) -> bool {
        if self.hold {
            self.held.set(self.held.get() + 1);
            return false;
        }
        // No store (it cannot be): keep.
        let free = super::with_store(|m| !m.has_entry(super::hasher().hash(key), key)) == Some(true);
        if !free {
            self.kept.set(self.kept.get() + 1);
        }
        free
    }
}

/// Steps compaction `c` to its end (module docs, "Compaction"): reads into `buf`, writes gathered from `pages`.
async fn run_compaction(
    cell: &LsmCell,
    c: &mut Compaction,
    buf: &mut ReadBuf,
    pages: &mut Pages,
    generation: u64,
) -> Result<::lsm::CompactDone, Stop> {
    let mut batch = Batch { lba: 0, n: 0 };
    let mut committing = false;
    let mut t0 = time::now();
    let r = loop {
        let step = cell
            .with(|l| {
                let rule = Drops::new(l);
                let step = c.step(&mut l.engine, COMPACT_STEP, &rule);
                rule.count(&mut l.stats);
                step
            })
            .ok_or(Stop::Stopped)?;
        match step {
            Ok(CompactStep::Read { lba, blocks }) => {
                #[cfg(test)]
                if COMPACT_NOROOM[get_cpu_id()].load(Ordering::Relaxed) {
                    break Err(Stop::of(CompactError::NoSpace { needed: 1, free: 0 }));
                }
                #[cfg(test)]
                match COMPACT_FAULT[get_cpu_id()].swap(FAULT_NONE, Ordering::Relaxed) {
                    FAULT_READ => break Err(Stop::Broken("a compaction's table read failed (test hook)".into())),
                    FAULT_NOSPACE => break Err(Stop::of(CompactError::NoSpace { needed: 1, free: 0 })),
                    FAULT_OOM => break Err(Stop::of(CompactError::OutOfMemory)),
                    _ => {}
                }
                let bytes = buf
                    .read(lba, blocks)
                    .await
                    .map_err(|e| Stop::Broken(alloc::format!("a compaction's table read failed ({e:?})")))?;
                c.feed(bytes).map_err(Stop::of)?;
            }
            Ok(CompactStep::Io) => {
                let req = cell.with(|l| req_of(c.io(&l.engine))).flatten();
                let layout = cell.with(|l| l.engine.config().layout).ok_or(Stop::Stopped)?;
                let in_tables =
                    |lba: u64| lba >= layout.tables.start && lba < layout.tables.start + layout.tables.blocks;
                let table_write = matches!(req, Some(IoReq::Write { lba, .. }) if in_tables(lba));
                if !committing && req.is_some() && !table_write {
                    // Merged: the last pages, the device flush and the manifest commit follow.
                    committing = true;
                    let (level, out_level) = c.levels();
                    info!("kv: CPU {}: compaction of L{level} into L{out_level} commits", get_cpu_id());
                }
                #[cfg(test)]
                if table_write && COMPACT_FAIL[get_cpu_id()].swap(false, Ordering::Relaxed) {
                    break Err(Stop::Broken("a compaction's table write failed (test hook)".into()));
                }
                table_io(
                    cell,
                    |l| req_of(c.io(&l.engine)),
                    |l, at, ps| copy_into(c.io(&l.engine), at, ps),
                    &mut batch,
                    pages,
                )
                .await
                .map_err(Stop::Broken)?;
                cell.with(|l| c.io_done(&mut l.engine)).ok_or(Stop::Stopped)?.map_err(Stop::of)?;
            }
            Ok(CompactStep::Yield) => {
                yield_once().await;
                let (stop, stale) = cell.with(|l| (l.stop, l.generation != generation)).unwrap_or((true, false));
                if stop {
                    break Err(Stop::Stopped);
                }
                // Before the commit is staged: a FLUSHALL meanwhile makes it moot.
                if stale && !committing {
                    break Err(Stop::Stale);
                }
            }
            // A cleanup's step committed: its pages count now (a refused flush may fit), then the next step.
            Ok(CompactStep::Committed(done)) => {
                committing = false;
                let now = time::now();
                committed(cell, &done, now.saturating_duration_since(t0).as_nanos() as u64, true);
                t0 = now;
                #[cfg(test)]
                {
                    let after = &CLEANUP_STOP_AFTER[get_cpu_id()];
                    let left = after.load(Ordering::Relaxed);
                    if left > 0 {
                        after.store(left - 1, Ordering::Relaxed);
                        if left == 1 {
                            break Err(Stop::of(CompactError::NoSpace { needed: 1, free: 0 }));
                        }
                    }
                }
            }
            Ok(CompactStep::Done(done)) => break Ok(done),
            Err(e) => break Err(Stop::of(e)),
        }
    };
    // On an error the pages gathered in `batch` are moot: the outputs are never named.
    r
}

// ---------------------------------------------------------------------------------------------------------------------
// Readers

/// A reader task (module docs, "Reads that miss memory"): a general one, or one for short jobs only (from slot
/// [`READERS`] on).
async fn reader(cell: &'static LsmCell, slot: usize) {
    let general = slot < READERS;
    let mut buf = ReadBuf::new();
    #[cfg(test)]
    {
        buf.general = general;
    }
    // A general reader begins with a short job if both kinds wait.
    let mut last_long = true;
    loop {
        let next = poll_fn(|cx| {
            let r = cell.with(|l| {
                #[cfg(test)]
                READER_LOOKS[get_cpu_id()][usize::from(general)].fetch_add(1, Ordering::Relaxed);
                // Not parked while it looks and works, whoever woke it: a wake meant for a parked reader must not be
                // spent on this one.
                l.readers[slot] = None;
                if l.stop {
                    return Some(None);
                }
                #[cfg(test)]
                if READ_HOLD[get_cpu_id()].load(Ordering::Relaxed) {
                    l.readers[slot] = Some(cx.waker().clone());
                    return None;
                }
                if let Some(job) = l.next_job(general, last_long) {
                    #[cfg(test)]
                    {
                        BUSY[get_cpu_id()][usize::from(general)].fetch_add(1, Ordering::Relaxed);
                        STRANDED[get_cpu_id()].fetch_add(l.readers_info().stranded().into(), Ordering::Relaxed);
                    }
                    return Some(Some(job));
                }
                l.readers[slot] = Some(cx.waker().clone());
                #[cfg(test)]
                STRANDED[get_cpu_id()].fetch_add(l.readers_info().stranded().into(), Ordering::Relaxed);
                None
            });
            match r {
                None => Poll::Ready(None),
                Some(Some(next)) => Poll::Ready(next),
                Some(None) => Poll::Pending,
            }
        })
        .await;
        let Some((id, long)) = next else { break };
        last_long = long;
        match jobs::state(id) {
            JobState::Scanning => scan_job(cell, id, &mut buf).await,
            JobState::Reading => read_job(cell, id, &mut buf).await,
            _ => {}
        }
        // The job's `Version` (a `Get`'s or a scan's) is gone: tables removed meanwhile that only it held give their
        // pages back now (a change a refused flush or compaction waits for).
        cell.with(LsmCore::reclaim);
        buf.trim();
        jobs::drain_ready();
        #[cfg(test)]
        BUSY[get_cpu_id()][usize::from(general)].fetch_sub(1, Ordering::Relaxed);
    }
    cell.tasks.set(cell.tasks.get() - 1);
}

/// Test hook: a general reader's device read waits here (`GENERAL_PAUSE`).
#[cfg(test)]
async fn general_pause(buf: &ReadBuf) {
    let me = get_cpu_id();
    if buf.general && GENERAL_PAUSE[me].load(Ordering::Relaxed) {
        GENERAL_PAUSED[me].fetch_add(1, Ordering::Relaxed);
        while GENERAL_PAUSE[me].load(Ordering::Relaxed) {
            reactor::next_turn().await;
        }
        GENERAL_PAUSED[me].fetch_sub(1, Ordering::Relaxed);
    }
}

/// What a look into the block cache found (module docs, "Block cache").
enum Cached {
    Read {
        lba: u64,
        blocks: u64,
    },
    Absent,
    Deleted,
    /// The value's expiry (0: none); its bytes are in the reader's `hit` buffer, unless it has expired (then none
    /// are: `table_state`).
    Value {
        expiry: u64,
    },
}

/// The answer to a command whose table read failed: out of memory (a buffer or a DMA page; the table is fine and the
/// command may be sent again), or the table is unreadable.
fn read_fail(e: IoError) -> Fail {
    match e {
        IoError::Dma(_) => Fail::Oom,
        IoError::OutOfRange { .. } | IoError::Buffers | IoError::Status { .. } | IoError::NoQueue | IoError::Broken => {
            Fail::TableIo
        }
    }
}

/// The state of `key` in the tables, through the block cache and `buf`; `f` gets it (with the bytes of a value and
/// its expiry, not judged: `f` judges it by the cached time of the stretch it runs in, ADR 0013) synchronously,
/// outside the engine's borrow.
async fn table_state<R>(
    cell: &LsmCell,
    key: &[u8],
    buf: &mut ReadBuf,
    f: impl FnOnce(TableState<'_>) -> R,
) -> Result<R, Fail> {
    let Some(mut get) = cell.with(|l| l.engine.get(key)) else { return Err(Fail::TableIo) };
    loop {
        // Cached blocks first, inside the borrow (no allocation; a value found is copied out, since `f` may borrow
        // this core's state again). A value that has expired by this core's cached time is not copied (no memory
        // asked for a reply that is nil): `f` gets its true expiry and no bytes. `f` runs below in this same
        // synchronous stretch, so it judges by the same time, finds the value expired and never looks at its bytes
        // (`exec` treats it as absent, the multi-key readers only count its length). Keep it so: no `await` between
        // this check and `f`.
        let now = reactor::now_ms();
        let hit = &mut buf.hit;
        let step = cell
            .with(|l| match get.step_cached(l.engine.cache()) {
                Ok(CachedStep::Read { lba, blocks }) => Ok(Cached::Read { lba, blocks }),
                Ok(CachedStep::Absent) => Ok(Cached::Absent),
                Ok(CachedStep::Found(Found::Deleted)) => Ok(Cached::Deleted),
                Ok(CachedStep::Found(Found::Value { data: v, expiry })) => {
                    hit.clear();
                    if !expired(expiry, now) {
                        hit.try_reserve(v.len()).map_err(|_| (Fail::Oom, "no memory for a cached value"))?;
                        hit.extend_from_slice(v);
                        #[cfg(test)]
                        CACHE_COPIED[get_cpu_id()].fetch_add(v.len() as u64, Ordering::Relaxed);
                    }
                    Ok(Cached::Value { expiry })
                }
                Err(_) => Err((Fail::TableIo, "a cached block does not decode")),
            })
            .ok_or(Fail::TableIo)?
            .map_err(|(fail, why)| {
                error!("kv: CPU {}: {why}", get_cpu_id());
                fail
            })?;
        let (lba, blocks) = match step {
            Cached::Absent => return Ok(f(TableState::Absent)),
            Cached::Deleted => return Ok(f(TableState::Deleted)),
            Cached::Value { expiry } => return Ok(f(TableState::Value { data: &buf.hit, expiry })),
            Cached::Read { lba, blocks } => (lba, blocks),
        };
        #[cfg(test)]
        {
            while READ_PAUSE[get_cpu_id()].load(Ordering::Relaxed) {
                READ_PAUSED[get_cpu_id()].store(true, Ordering::Relaxed);
                yield_once().await;
            }
            READ_PAUSED[get_cpu_id()].store(false, Ordering::Relaxed);
            general_pause(buf).await;
        }
        let t0 = time::now();
        let bytes = buf.read(lba, blocks).await.map_err(|e| {
            error!("kv: CPU {}: a table read failed ({e:?})", get_cpu_id());
            read_fail(e)
        })?;
        let took = time::now().saturating_duration_since(t0).as_nanos() as u64;
        // Only reads that succeeded are counted (and timed); the block goes into the cache (CRC checked).
        let fed = cell
            .with(|l| {
                l.stats.blocks_read += 1;
                l.stats.read_ns += took;
                l.stats.read_max_ns = l.stats.read_max_ns.max(took);
                // A compaction or a removal installed while the block was read: a table no longer in the engine's
                // version must not come back into the cache (its blocks were dropped at the install).
                let live =
                    get.pending_table().is_some_and(|id| l.engine.version().tables().iter().any(|t| t.id() == id));
                if live { get.feed_cached(l.engine.cache_mut(), bytes) } else { get.feed(bytes) }
            })
            .ok_or(Fail::TableIo)?;
        match fed {
            Ok(None) => {}
            Ok(Some(Found::Deleted)) => return Ok(f(TableState::Deleted)),
            Ok(Some(Found::Value { data, expiry })) => return Ok(f(TableState::Value { data, expiry })),
            Err(e) => {
                error!("kv: CPU {}: a table block does not decode ({e:?})", get_cpu_id());
                return Err(Fail::TableIo);
            }
        }
    }
}

/// Reads what job `id` needs from the tables and runs it again.
async fn read_job(cell: &LsmCell, id: u16, buf: &mut ReadBuf) {
    let Some(msg) = jobs::job_msg(id) else { return };
    match super::request_keys(&msg) {
        super::ReqKeys::One { key } => {
            let key = key.as_slice();
            let r = table_state(cell, key, buf, |state| super::run_job(id, &state)).await;
            match r {
                Ok(super::JobRun::Busy) => jobs::retry(id),
                Ok(super::JobRun::Read) => jobs::to_read(id),
                Ok(super::JobRun::Done) => {}
                Err(f) => jobs::complete(id, Outcome::Err(f)),
            }
        }
        super::ReqKeys::Many { keys, n, cores } => {
            // SAFETY: the key list is lent by the requester until this job is answered (`kv` module docs).
            let keys = unsafe { core::slice::from_raw_parts(keys, n) };
            if super::op_from_flags(msg.flags) == Some(super::Op::GetMany) {
                let state = async |key: &[u8], f: &mut dyn FnMut(TableState<'_>)| table_state(cell, key, buf, f).await;
                return super::gather::read(id, keys, cores, state).await;
            }
            let me = get_cpu_id();
            let mut pace = super::gather::Pace::new();
            loop {
                // Every key of this core that no memtable has and whose state is not known yet. (If a value noted as
                // existing has expired, `bits` forgot the notes of existing values: those keys are read again.)
                let known = jobs::bits(id);
                for (i, k) in keys.iter().enumerate() {
                    if shard::owner(k.hash, cores) != me || known.state(i).is_some() {
                        continue;
                    }
                    pace.key().await;
                    // SAFETY: the key list and its keys are lent by the requester until this job is answered.
                    let key = unsafe { core::slice::from_raw_parts(k.ptr, k.len) };
                    let missing = super::with_store(|m| memtables_miss(m, k.hash, key)).unwrap_or(false);
                    if !missing {
                        continue;
                    }
                    // The value's expiry, if the tables have a value.
                    let state = table_state(cell, key, buf, |s| match s {
                        TableState::Value { data: v, expiry } => {
                            pace.read(v.len());
                            Some(expiry)
                        }
                        TableState::Absent | TableState::Deleted => None,
                    });
                    match state.await {
                        // Judged at the note, in the stretch the read ended in: no `await` since the closure ran.
                        Ok(value) => jobs::note_known(id, i, value),
                        Err(f) => {
                            jobs::complete(id, Outcome::Err(f));
                            return;
                        }
                    }
                }
                // The bits and the run in one synchronous stretch: the run judges at the time `bits` checked the
                // notes at. Notes that ran out come back as not known, the run answers `Read`, and the loop reads
                // those keys again.
                match super::run_job(id, &jobs::bits(id)) {
                    super::JobRun::Busy => {
                        jobs::retry(id);
                        return;
                    }
                    super::JobRun::Read => continue,
                    super::JobRun::Done => return,
                }
            }
        }
        super::ReqKeys::None => jobs::complete(id, Outcome::Err(Fail::Internal)),
    }
}

/// Whether no memtable has an entry for `key`.
pub(super) fn memtables_miss(m: &Memtables, hash: u64, key: &[u8]) -> bool {
    matches!(m.active().lookup(hash, key), kvstore::Found::Missing)
        && m.frozen().iter().all(|f| matches!(f.lookup(hash, key), kvstore::Found::Missing))
}

/// The answer to a scan that failed (as [`read_fail`]).
fn scan_fail(e: ScanError) -> Fail {
    match e {
        ScanError::OutOfMemory => Fail::Oom,
        ScanError::Get(_) | ScanError::Busy => Fail::TableIo,
    }
}

/// Steps job `id`'s scan through the tables and answers it.
async fn scan_job(cell: &LsmCell, id: u16, buf: &mut ReadBuf) {
    let Some(mut scan) = cell
        .with(|l| l.scans.iter_mut().find(|s| s.as_ref().is_some_and(|(j, _)| *j == id)).and_then(Option::take))
        .flatten()
        .map(|(_, s)| s)
    else {
        jobs::complete(id, Outcome::Err(Fail::Internal));
        return;
    };
    // A scan slot came free: a scan refused for want of one may begin.
    jobs::want_retry();
    let hasher = super::hasher();
    let outcome = loop {
        match scan.step(|k| hasher.hash(k), SCAN_STEP) {
            Ok(ScanStep::Read { lba, blocks }) => {
                #[cfg(test)]
                general_pause(buf).await;
                let fed = match buf.read(lba, blocks).await {
                    Ok(bytes) => {
                        cell.with(|l| l.stats.blocks_read += 1);
                        scan.feed(bytes).map_err(scan_fail)
                    }
                    Err(e) => Err(read_fail(e)),
                };
                if let Err(f) = fed {
                    break Outcome::Err(f);
                }
            }
            Ok(ScanStep::Yield) => reactor::next_turn().await,
            Ok(ScanStep::Done) => {
                let result = scan.finish();
                let keys = jobs::job_msg(id).is_some_and(|m| super::op_from_flags(m.flags) == Some(super::Op::Keys));
                break if keys {
                    super::keys_outcome(result.count, result.keys())
                } else {
                    Outcome::Int(result.count as i64)
                };
            }
            Err(e) => break Outcome::Err(scan_fail(e)),
        }
    };
    jobs::complete(id, outcome);
}

// ---------------------------------------------------------------------------------------------------------------------
// Boot

/// Recovers this core's engine from its range and replays its log from the checkpoint into `mem` (`set_tables`,
/// `set_replay_stores(1 + MAX_FROZEN)`; APPEND bases from the tables): the engine and the log's state.
pub(crate) fn recover(
    sb: &Superblock,
    d: Disk,
    batch: u32,
    mem: &mut Memtables,
) -> Result<(Engine, wal::RecoveredLog), RecoverFailure> {
    let cfg = ::lsm::Config::from_superblock(sb, wal::crc());
    let mut rd = DiskRead::new(d);
    let rec = ::lsm::recover(cfg, batch, &mut rd).map_err(RecoverFailure::Lsm)?;
    mem.set_tables(!rec.engine.version().tables().is_empty());
    mem.set_replay_stores(1 + MAX_FROZEN);
    let hasher = super::hasher();
    let mut copy: Vec<u8> = Vec::new();
    let mut failed: Option<RecoverFailure> = None;
    let replayed = ::lsm::replay(&rec, &mut rd, |res, r| {
        let data = match r.as_contiguous() {
            Some(d) => d,
            None => {
                copy.clear();
                if copy.try_reserve(r.len()).is_err() {
                    return Err(::lsm::RecoverError::OutOfMemory);
                }
                copy.resize(r.len(), 0);
                r.copy_to(&mut copy);
                &copy
            }
        };
        mem.replay(r.lsn(), data, |k| hasher.hash(k), res).map_err(|e| match e {
            kvstore::redo::ReplayError::Tables(t) => t,
            kvstore::redo::ReplayError::Decode(d) => {
                failed = Some(RecoverFailure::Replay { lsn: r.lsn(), error: kvstore::redo::ReplayError::Decode(d) });
                ::lsm::RecoverError::OutOfMemory
            }
            kvstore::redo::ReplayError::Kv(k) => {
                failed = Some(RecoverFailure::Replay { lsn: r.lsn(), error: kvstore::redo::ReplayError::Kv(k) });
                ::lsm::RecoverError::OutOfMemory
            }
        })
    });
    if let Some(f) = failed {
        return Err(f);
    }
    let replayed = replayed.map_err(RecoverFailure::Lsm)?;
    let log = wal::RecoveredLog {
        wal: replayed.wal,
        replayed: replayed.replayed,
        skipped: replayed.skipped,
        tables: rec.engine.version().tables().len(),
        generation: rec.generation,
    };
    Ok((rec.engine, log))
}

/// Why recovery refused a core's range.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RecoverFailure {
    Lsm(::lsm::RecoverError<IoError>),
    Replay { lsn: u64, error: kvstore::redo::ReplayError<core::convert::Infallible> },
}

/// Removes every table synchronously (boot: a replayed FLUSHALL dropped them).
pub(crate) fn remove_tables_now(engine: &mut Engine, d: Disk) -> Result<usize, &'static str> {
    let ids: Vec<u64> = engine.version().tables().iter().map(|t| t.id()).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    // The FLUSHALL was read back, but may still be only in the device's volatile cache (a guest reset between the log's
    // write and its flush): it must be durable before the removal is written (`drop_tables`).
    block_on(flush_disk()).map_err(|_| "the device flush failed")?;
    let mut commit = engine.begin_remove(&ids).map_err(|_| "the manifest refused the removal")?;
    let mut pages = Pages::new(IO_PAGES);
    loop {
        let req = req_of(commit.io(engine));
        let r = match req {
            None => Ok(()),
            Some(IoReq::Flush) => block_on(flush_disk()),
            Some(IoReq::Write { lba, .. }) => {
                let Some(::lsm::Io::Write { bytes, .. }) = commit.io(engine) else { return Err("no write") };
                let bytes: Vec<u8> = bytes.to_vec();
                block_on(write_bytes(&d, lba, &bytes, &mut pages))
            }
        };
        if r.is_err() {
            commit.abandon(engine);
            return Err("a manifest write failed");
        }
        if commit.io_done(engine) {
            return Ok(ids.len());
        }
    }
}

/// Installs this core's engine after its log started (`wal::start_core`) and starts its flusher and readers; freezes
/// an active store that recovery left over its freeze size (`set_replay_stores`). `Err`: could not spawn.
pub(crate) fn install(mut engine: Engine, sb: Superblock) -> Result<(), &'static str> {
    let cell = cell_here().ok_or("kv: no LSM cell")?;
    // Compactions run here: flushes keep their headroom free (module docs, "Compaction").
    engine.set_level_config(LevelConfig { headroom: true, ..*engine.level_config() });
    match BlockCache::new(cache_budget(), Some(block_footprint)) {
        Ok(cache) => engine.set_cache(cache),
        Err(_) => {
            let budget = cache_budget();
            warn!("kv: CPU {}: no memory for a block cache of {budget} bytes: reads go to the disk", get_cpu_id());
        }
    }
    let log_bytes = sb.wal_sectors() * u64::from(wal::SECTOR_BYTES);
    let active_seq = wal::freeze_point().map_or(0, |(p, _)| p.seq);
    cell.set(Some(LsmCore {
        engine,
        freeze_at: freeze_size(log_bytes),
        log_third: sb.wal_sectors() / 3,
        active_seq,
        cps: [Checkpoint::GENESIS; MAX_FROZEN],
        ncps: 0,
        frozen_charged: 0,
        generation: 0,
        drop_tables: false,
        drop_lsn: 0,
        disk_full: false,
        changes: 0,
        flush_blocked: None,
        compact_stuck: None,
        stalled: false,
        compact_want: true,
        compact_force: false,
        compact_cleanup: false,
        stall_waived: false,
        cleanup_resume: None,
        looked_at: 0,
        compactor: None,
        broken: false,
        short_q: Ring::new(jobs::total()),
        long_q: Ring::new(jobs::total()),
        scans: [const { None }; SCANS],
        readers: [const { None }; ALL_READERS],
        flusher: None,
        fast_mem: 0,
        fast_sectors: 0,
        stop: false,
        stats: LsmStats::default(),
        jobs_base: jobs::stats(),
    }));
    // Boxed once each: their state (I/O futures included) is larger than a task slot.
    cell.tasks.set(1);
    if reactor::spawn(Box::pin(flusher(cell))).is_err() {
        cell.tasks.set(0);
        return Err("kv: could not spawn the flusher");
    }
    for slot in 0..ALL_READERS {
        cell.tasks.set(cell.tasks.get() + 1);
        if reactor::spawn(Box::pin(reader(cell, slot))).is_err() {
            cell.tasks.set(cell.tasks.get() - 1);
            return Err("kv: could not spawn a reader");
        }
    }
    cell.tasks.set(cell.tasks.get() + 1);
    if reactor::spawn(Box::pin(compactor(cell))).is_err() {
        cell.tasks.set(cell.tasks.get() - 1);
        return Err("kv: could not spawn the compactor");
    }
    // After an over-cap replay: frozen now, flushed by the flusher.
    let (used, has) = super::with_store(|m| (m.active().used(), m.active().entries() > 0)).unwrap_or((0, false));
    let (freeze_at, third) = cell.with(|l| (l.freeze_at, l.log_third)).unwrap_or((usize::MAX, u64::MAX));
    let log_used = wal::log_room(0).map_or(0, |r| r.used);
    if has && (used >= freeze_at || log_used >= log_share(freeze_at, third)) {
        freeze(cell);
    }
    Ok(())
}

#[cfg(test)]
/// Stops this core's flusher, compactor and readers (when idle), drops the engine and empties the store (tests: a
/// restart; a flush or compaction in progress is abandoned at its next step, as a crash would leave it).
pub(crate) fn stop_here() {
    let Some(cell) = here() else { return };
    cell.with(|l| {
        l.stop = true;
        l.wake_flusher();
        for w in l.readers.iter_mut().filter_map(Option::take) {
            w.wake();
        }
        l.wake_compactor();
    });
    if cell.tasks.get() > 0 {
        let deadline = time::now() + time::Duration::from_secs(10);
        block_on(poll_fn(|cx| {
            if cell.tasks.get() == 0 || time::now() >= deadline {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }));
    }
    assert_eq!(cell.tasks.get(), 0, "kv: CPU {}'s LSM tasks did not stop", get_cpu_id());
    cell.set(None);
    // The store is memory-only again (no frozen stores, nothing older), as with the log off.
    super::with_store(|m| *m = Memtables::new(m.active().cap()));
}

/// Test hook: freezes this core's active store now if it holds records (the flusher flushes it); whether it froze.
#[cfg(test)]
pub(crate) fn freeze_now_here() -> bool {
    let has = super::with_store(|m| m.active().entries() > 0 || m.active().lsn_range().is_some()).unwrap_or(false);
    has && here().is_some_and(freeze)
}

/// Test hook: wakes this core's readers (after `READ_HOLD` was cleared).
#[cfg(test)]
pub(crate) fn wake_readers_here() {
    with_core(|l| {
        for w in l.readers.iter_mut().filter_map(Option::take) {
            w.wake();
        }
    });
}

/// Test hook: a core's readers (short-only ones, general ones) that are parked and that have a job, and the jobs in
/// the rings (short, long). A reader that is neither was woken and has not looked yet.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReadersInfo {
    pub parked: [u8; 2],
    pub busy: [u8; 2],
    pub queued: [u8; 2],
}

#[cfg(test)]
impl ReadersInfo {
    /// Whether a job waits in a ring while a reader that serves it is parked and none that does is about to look.
    pub(crate) fn stranded(&self) -> bool {
        let all = [SHORT_READERS as u8, READERS as u8];
        let woken = |i: usize| all[i] - self.parked[i] - self.busy[i];
        let general = self.parked[1] > 0 && woken(1) == 0;
        let long = self.queued[1] > 0 && general;
        let short = self.queued[0] > 0 && self.parked != [0, 0] && woken(0) == 0 && woken(1) == 0;
        long || short
    }
}

/// Test hook: this core's readers and rings.
#[cfg(test)]
pub(crate) fn readers_here() -> Option<ReadersInfo> {
    with_core(|l| l.readers_info())
}

/// Test hook: sets this core's freeze size.
#[cfg(test)]
pub(crate) fn set_freeze_at(bytes: usize) {
    with_core(|l| {
        l.freeze_at = bytes;
        l.close_window();
    });
}

/// Test hook: wakes this core's flusher (after `FLUSH_HOLD` or `TABLE_LIMIT` changed); clears a full disk.
#[cfg(test)]
pub(crate) fn kick_flusher_here() {
    with_core(|l| {
        l.disk_full = false;
        l.flush_blocked = None;
        l.changed();
    });
}

/// Test hook: wakes this core's compactor (after `COMPACT_HOLD` or `COMPACT_PAUSE` changed), forcing a compaction
/// if `force`.
#[cfg(test)]
pub(crate) fn kick_compactor_here(force: bool) {
    with_core(|l| {
        l.compact_want = true;
        l.compact_force |= force;
        l.compact_stuck = None;
        l.wake_compactor();
    });
}

/// Test hook: wakes this core's compactor and nothing else (no flag set, `compact_stuck` kept): it looks at what
/// its parked state is now (after `COMPACT_HOLD` changed or the tests moved the clock) and arms its timer again.
#[cfg(test)]
pub(crate) fn wake_compactor_here() {
    with_core(LsmCore::wake_compactor);
}

/// Test hook: replaces this core's block cache with one of `bytes` (0: none).
#[cfg(test)]
pub(crate) fn set_cache_here(bytes: usize) {
    with_core(|l| match BlockCache::new(bytes, Some(block_footprint)) {
        Ok(c) => l.engine.set_cache(c),
        Err(_) => panic!("kv: no memory for a block cache of {bytes} bytes"),
    });
}

/// Test hook: this core's engine state.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct LsmInfo {
    pub tables: usize,
    pub frozen: usize,
    pub jobs: usize,
    pub held: usize,
    pub disk_full: bool,
    pub drop_tables: bool,
    pub broken: bool,
    pub stats: LsmStats,
    pub checkpoint: Checkpoint,
    pub generation: u64,
    /// A flush or a manifest commit is running (between `begin_flush` and its commit or abandon).
    pub flushing: bool,
    /// A compaction is running; L0's tables; pages of the levels below L0; used and total pages of the table area;
    /// the target table size; the pages the headroom keeps free now; blocks in the cache.
    pub compacting: bool,
    pub l0: usize,
    pub levels_pages: u64,
    pub used_pages: u64,
    pub area_pages: u64,
    pub target_pages: u64,
    pub headroom: u64,
    pub cached_blocks: usize,
    /// Pages of removed tables reads still hold.
    pub reclaiming: u64,
    /// The entries of every table, and those that are tombstones.
    pub entries: u64,
    pub tombstones: u64,
    /// Pages a flush of a full store takes (`LsmCore::flush_pages`): what a cleanup leaves free.
    pub flush_pages: u64,
    /// What the engine keeps about cleanups (`Engine::cleanup_baseline`): the bottom level its flags refer to and
    /// the credit; the tables flagged (a shadow-mode cleanup ran to its end against them).
    pub baseline: (Option<usize>, u64),
    pub cleaned: usize,
    /// At this core's cached time: the deletes above the bottom level a cleanup would count as new and the bottom
    /// level's entries (`Engine::cleanup_new`), and all of them (`Engine::cleanup_counts`).
    pub new_deletes: (u64, u64),
    pub all_deletes: (u64, u64),
    /// What decides the mode of a cleanup begun now from its first range (`Engine::begin_cleanup`): the pages the
    /// merge mode needs free (`room_for` of the tables above the bottom level and its largest table), and the free
    /// pages less a flush's. `None`: no level below L0 holds tables.
    pub merge_room: Option<(u64, u64)>,
    /// The compactor's timer: the wall-clock time (Unix ms) it is armed for (`None`: no timer); the cached time of
    /// its last look at the expiries (`LsmCore::looked_at`); the next expiry after that look that changes what a
    /// cleanup counts (`Engine::cleanup_next_expiry`), whether or not the core is full.
    pub timer: Option<u64>,
    pub looked_at: u64,
    pub next_expiry: Option<u64>,
}

#[cfg(test)]
pub(crate) fn inspect() -> Option<LsmInfo> {
    let frozen = super::with_store(|m| m.frozen().len()).unwrap_or(0);
    let j = jobs::inspect();
    with_core(|l| LsmInfo {
        tables: l.engine.version().tables().len(),
        frozen,
        jobs: j.jobs,
        held: j.answers,
        disk_full: l.disk_full,
        drop_tables: l.drop_tables,
        broken: l.broken,
        stats: l.stats(&j.stats),
        checkpoint: l.engine.checkpoint(),
        generation: l.engine.manifest().commits().0,
        flushing: l.engine.is_busy(),
        compacting: l.engine.is_compacting(),
        l0: l.engine.version().level(0).len(),
        levels_pages: l.engine.level_sizes().pages[1..].iter().sum(),
        used_pages: l.engine.extents().used_pages(),
        area_pages: l.engine.extents().total(),
        target_pages: l.engine.level_config().target_table_pages,
        headroom: l.engine.headroom(0),
        cached_blocks: l.engine.cache().len(),
        reclaiming: l.engine.reclaiming().map(|e| e.pages).sum(),
        entries: l.engine.version().tables().iter().map(|t| t.meta().entries).sum(),
        tombstones: l.engine.version().tables().iter().map(|t| t.meta().tombstones).sum(),
        flush_pages: l.flush_pages(),
        baseline: l.engine.cleanup_baseline(),
        cleaned: l.engine.version().tables().iter().filter(|t| t.is_cleaned()).count(),
        new_deletes: l.engine.cleanup_new(reactor::now_ms()),
        all_deletes: l.engine.cleanup_counts(reactor::now_ms()),
        merge_room: {
            let v = l.engine.version();
            v.bottom().map(|bottom| {
                let above = v.tables().iter().filter(|t| usize::from(t.meta().level) < bottom);
                let upper: u64 = above.map(|t| t.extent().pages).sum();
                let largest = v.level(bottom).iter().map(|t| t.extent().pages).max().unwrap_or(0);
                let free = l.engine.extents().free_pages().saturating_sub(l.flush_pages());
                (l.engine.level_config().room_for(upper + largest), free)
            })
        },
        timer: Some(COMPACT_TIMER[get_cpu_id()].load(Ordering::Relaxed)).filter(|&t| t != 0),
        looked_at: l.looked_at,
        next_expiry: l.engine.cleanup_next_expiry(l.looked_at),
    })
}
