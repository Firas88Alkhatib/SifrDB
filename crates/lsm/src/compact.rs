//! Compaction (roadmap 7.4a): the picker's choice ([`Engine::pick_compaction`], policy in the `levels` module) merged
//! into new tables of the output level by an I/O-free step machine, like [`Flush`](crate::Flush) and
//! [`Get`](crate::Get).
//!
//! # Steps
//!
//! The inputs form *runs*, newest first: each L0 table on its own (L0 tables overlap), then the level-`n` table, then
//! the output level's overlapping tables as one run (they do not overlap: read one after the other). Each run reads up
//! to [`LevelConfig::read_pages`](crate::LevelConfig) pages of whole blocks at once ([`CompactStep::Read`], fed back
//! with [`Compaction::feed`]; CRCs checked), and its entries are copied into the run's buffer. The merge takes the
//! smallest key; for a key in several runs the newest wins and the others are dropped (shadowed); a tombstone is
//! dropped too when no level below the output level may hold the key (its bounds, conservatively), so it shadows
//! nothing any more. A value whose expiry has passed may count as a tombstone here ("Expiry" below). Entries go to an
//! [`sstable::Builder`] per output table, each in its own extent; an output ends at the target table size, at the key
//! count its bloom filter is sized for, where it would overlap more than `ratio` target tables' pages of the level
//! below the output level (the grandparents), or earlier when its extent may not hold the next entry (an extent is
//! sized for the target, or for the one entry that starts it if larger: a table never outgrows it). Pages go out as
//! blocks fill ([`CompactStep::Io`]: [`Compaction::io`] and [`Compaction::io_done`]), then a device flush, then one
//! manifest commit: the next table id, every output added, every input removed (a snapshot into the other half when it
//! does not fit; [`CommitError::Full`] if even that does not), then a device flush. Once durable the outputs replace
//! the inputs in the [`Version`]; an input's extent is reused once no read holds it ([`Engine::reclaim`]), and its
//! cached blocks are dropped.
//!
//! A compaction runs alongside a flush (only one of each): the merge needs no lock on the engine, and the two
//! commits take turns ([`CompactStep::Yield`] while a flush's commit is staged; a flush's commit while a
//! compaction's is staged gets `CommitError::Busy`, which it retries). A crash at any step before the commit is
//! durable leaves the outputs unnamed by the manifest: recovery frees their extents, the inputs stay.
//!
//! # Expiry
//!
//! An expired value reads as absent but still hides older copies, so a merge may turn it into a tombstone (ADR 0013).
//! Only the caller knows when: it passes an [`ExpiryRule`] to every [`Compaction::step`], its clock and, per key,
//! whether the entry may go now (log records not yet in a table may build on it).
//!
//! - The rule is asked about the *winning* copy of a key only, once the older ones are skipped, and only when its
//!   expiry is at or before the clock ([`sstable::Lookup::is_expired`]). An older copy is dropped because it is
//!   shadowed, never because of its expiry, and never comes back because the newer one expired: the winner becomes a
//!   tombstone, kept like any other while a deeper level may hold the key.
//! - The decision holds for the one step that writes or drops the entry. When the current output must be finished
//!   first, nothing of the entry was written, the decision is forgotten, and the step that takes the entry up again
//!   judges it again, with the clock and the rule of that moment (either answer is right then; the sizes are computed
//!   from the same answer that is written).
//! - A step reads the clock once.
//!
//! # Cleanup
//!
//! A compaction writes its outputs before its inputs go, so it needs free pages about the size of what it reads. When
//! the bottom level holds most of the area and newer tables above it delete keys spread over all of it, the only pick
//! that frees space (all of L0 and every bottom table it overlaps) needs about the whole area free: no pick fits, yet
//! most of the data is dead. A *cleanup* ([`Engine::begin_cleanup`]) frees that space one bottom table at a time. The
//! caller starts one only as the fallback, when no compaction of a pick fits (refused [`CompactError::NoSpace`] at its
//! begin or mid-way) or none can drop what the deletes free, and only when it is worth it ([`Engine::cleanup_worth`]:
//! the tables above hold new tombstones, or tables of expired entries, for at least one in [`CLEANUP_DELETES`] of the
//! bottom level's entries; without deletes a cleanup only rewrites; "Baseline" below says which are new). It does not
//! apply when no level below L0 holds tables or no table lies above the deepest one that does (the *bottom* level
//! here).
//!
//! - **Snapshot** (in memory only): the set `S` of every table above the bottom level, and a partition of the key
//!   space by the bottom tables `T_0..T_n` in key order: `T_i` owns the keys above `T_{i-1}`'s largest key up to its
//!   own largest key (exact: the last index separator is the last key); the first range starts at the smallest key,
//!   the last runs to the largest. So every key of `S`, in a gap between bottom tables or beyond them, lies in
//!   exactly one range.
//! - **Step `i`**: reads `S`'s entries inside range `i` (each run starts at the first block that may hold one and
//!   leaves the range by key) and `T_i`, newest first by the usual rules, and writes the bottom level's new tables
//!   for the range (split as usual); one commit replaces `T_i` with them ([`CompactStep::Committed`]); `S` stays.
//!   `T_i`'s extent comes back once no read holds it, for the next step. A range no table of `S` may hold a key of
//!   (by its bounds) is skipped: nothing to drop there. Two modes, chosen at the begin:
//!   - *merge*: the outputs take the newest version of every key of the range, `S`'s included, and drop tombstones and
//!     expired values the rule lets go (nothing lies below the bottom level); once every range is done, a final commit
//!     removes all of `S`, writing nothing. It may add up to `S`'s live entries before that drop, so it is taken only
//!     when the free pages (less the caller's `keep`) hold [`room_for`](crate::LevelConfig::room_for)`(pages(S) +
//!     largest T_i)`.
//!   - *shadow*: the outputs keep only `T_i`'s entries whose key no table of `S` holds (newer values, expired or not,
//!     and tombstones shadow alike), less the expired ones the rule lets go; `S` stays for good (later compactions move
//!     it down as usual). A step never writes more than `T_i`, so it frees what the deletes free and needs room for
//!     that much only.
//! - **Resume**: one abandoned partway (out of room) leaves its done ranges committed. After a shadow-mode one the
//!   caller may start the next one over the same `S` and the same bottom level after the last done range
//!   ([`Compaction::cleanup_resume`], `after`), which skips them and takes the shadow mode (a done shadow range lacks
//!   `S`'s keys, which a merge mode's final drop would lose). A merge-mode one leaves no resume point: its done
//!   ranges hold copies of `S`'s entries, which a resumed (shadow-mode) pass would skip and leave there under `S`; the
//!   next cleanup starts over (merge again if it fits, else shadow over every range, which drops those copies). A
//!   resumed pass runs over the tables above as they are then: those flushed since the pass first began are in its
//!   snapshot, but the ranges done before never ran against them.
//! - **Baseline** (in memory only; after a restart everything counts as new): what [`Engine::cleanup_new`] counts.
//!   A shadow-mode cleanup that ran to its end against `S` left no bottom copy that an entry of `S` shadows
//!   (tombstones, values and expired values alike), so nothing in a table of `S` is a new delete for the next
//!   cleanup, whenever its entries expire: each table of `S` is *flagged* ([`OpenTable::is_cleaned`]) and counts
//!   nothing while the bottom level stays the one the pass ran over ([`Engine::cleanup_baseline`]). The engine keeps
//!   this up where commits are installed:
//!   - a shadow-mode cleanup's end (also a resumed one that finds nothing left to do) flags `S` if its output level
//!     still is the deepest one holding tables (not when the pass emptied it). Of a resumed pass's `S`, only the
//!     tables that were above the bottom level when the pass began from its first range: the others came in after
//!     some ranges were done, which may still hold copies they shadow (the begin marks its tables; a table flushed
//!     later is a new one without the mark, whatever its id: ids are taken when a flush begins, not when it
//!     commits);
//!   - a compaction of a pick above the bottom level whose inputs are all flagged flags its outputs (they hold the
//!     inputs' newest entries and nothing else); with only some flagged the outputs are not, and the flagged inputs'
//!     tombstones (at most the outputs') are remembered as a *credit* taken off the unflagged tombstones, so only the
//!     new ones count (entries of a flagged input that expire later inside such an output do count once the output's
//!     last expiry passed: a wasted pass at most);
//!   - a compaction of a pick into the bottom level moves data from above under the newer flagged tables, whose
//!     deletes never ran against it. The flags stay, and those deletes still count nothing: forgetting the flags
//!     would begin a pass over every bottom table the flagged ones overlap each time L0's oldest table goes down on
//!     a full core, and counting them up to what moved begins passes that free nothing. So the baseline may hide
//!     bottom copies, at most as many as the entries of such inputs from above, which are counted as *moved*
//!     ([`Engine::cleanup_moved`]): a flagged table can shadow no more bottom copies than came in under it. They
//!     go when the flagged table itself is compacted down, or with the next cleanup that new deletes are worth;
//!   - everything is forgotten (no flag, no credit, nothing moved) by a merge-mode cleanup's step (copies of `S`'s
//!     entries go into the bottom level) and its final drop, by any commit after which another level is the deepest
//!     one holding tables, and by a removal; a shadow-mode end starts the credit and the count of moved entries at 0;
//!   - every commit lowers the credit to the tombstones the unflagged tables above the bottom level still hold.
//!
//! Why it is right:
//! - Between steps a read sees `S` above the bottom level unchanged; in range `i` the outputs hold, for a key `S`
//!   holds, its version in `S` (merge) or nothing (shadow), and for the others what `T_i` held: `S` answers first, so
//!   answers do not change (a dropped expired value read as absent already). After the merge mode's final drop the
//!   outputs answer alone, with the same versions (or none for one that expired: its older copies went with it).
//! - A crash or restart leaves some ranges rewritten and `S` in place; nothing of a cleanup is persisted, so the next
//!   one starts over from a new snapshot, and redoing a range gives the same result (merging `S` into an output that
//!   already holds its versions, or dropping keys already gone: idempotent, but for values that expired since). A
//!   compaction of a pick that later merges a table of `S` with such an output is right too: `S` is newer, and its
//!   versions equal the output's or the output lacks the key.
//! - Flushes during a cleanup add L0 tables that are not in `S`: they stay above everything it writes or drops.
//!   Only one compaction runs at a time: the engine stays `compacting` from the begin to the end (or an abandon). A
//!   FLUSHALL that removes a table of `S` or the next bottom table makes the cleanup stale: the next step or commit
//!   fails [`CompactError::Stale`] and the caller abandons it (done steps stay; they are right alone).
//!
//! Room: the outputs leave the caller's `keep` pages free (room for a flush, so deletes can still land); one that
//! would take them fails [`CompactError::NoSpace`]. A merge-mode step writes at most `T_i` plus the entries of `S` in
//! its range, a shadow-mode step at most `T_i` (less what it drops), plus each output's slack; with `S`'s deletes
//! spread over the key space (random keys) a step's outputs are about `T_i` times the share of keys left, under the
//! reserve's deep term [`room_for`](crate::LevelConfig::room_for)`((ratio + 2) T)`. An output takes the largest free
//! run when its target extent does not fit (down to one entry's table), and after the first step the extent of the
//! table it replaced is free for the next.

use alloc::{rc::Rc, vec::Vec};

use sstable::{Block, BuildError, Builder, EXPIRY_BYTES, Footer, Lookup, Options, PAGE};

use crate::{
    Edit, Engine, Extent, Io, OwnedBound,
    flush::{FlushError, SinkError, Staging, entry_pages, filter_pages, index_pages, open_staged, set_bound},
    levels::{LevelSizes, MAX_LEVEL, overlaps},
    manifest::CommitError,
    table::{OpenError, OpenTable, Version},
};

/// What the picker chose: compact `inputs` (table ids, newest first) of `level` (and the overlapping tables of
/// `out_level`) into `out_level`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub level: usize,
    pub out_level: usize,
    /// The level's score when picked (per mille; at least 1000 unless forced).
    pub score: u64,
    /// Every input table: the level's, then the output level's.
    pub inputs: Vec<u64>,
    /// Their pages.
    pub pages: u64,
}

/// Why a compaction stopped. After any error but those that say nothing changed, only [`Compaction::abandon`] is
/// left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactError {
    /// A compaction is running already (nothing changed).
    Busy,
    /// Not enough free pages for the outputs (nothing changed when starting; mid-way, abandon).
    NoSpace {
        needed: u64,
        free: u64,
    },
    /// An input block does not decode (bad CRC: damage, or a read from the wrong place).
    Corrupt {
        table: u64,
        err: sstable::Error,
    },
    /// An input table was removed meanwhile (FLUSHALL): the compaction is moot.
    Stale,
    /// The call does not fit the compaction's state (e.g. `feed` without a read asked for, or of the wrong length).
    State,
    /// The manifest refused the commit (`Busy` is never returned: the compaction yields instead).
    Commit(CommitError),
    /// An output table did not decode after it was built (a bug).
    Table(OpenError),
    OutOfMemory,
}

/// What a compaction asks for next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactStep {
    /// Read `blocks` device blocks from `lba` (from the range's start) and [`feed`](Compaction::feed) them.
    Read { lba: u64, blocks: u64 },
    /// An I/O is pending: carry out [`io`](Compaction::io), then call [`io_done`](Compaction::io_done).
    Io,
    /// The step budget is used up, or a flush's commit is in flight: call `step` again later.
    Yield,
    /// A cleanup step's commit is durable (its outputs replaced one bottom table; module docs, "Cleanup"): call
    /// `step` again for the next one.
    Committed(CompactDone),
    /// The commit is durable: the outputs replaced the inputs.
    Done(CompactDone),
}

/// When a compaction may turn an expired value into a tombstone (ADR 0013; module docs, "Expiry").
pub trait ExpiryRule {
    /// The time, in milliseconds since the Unix epoch: the clock the owning core's commands judge by, which never
    /// goes back while running. Read once per step.
    fn now(&self) -> u64;

    /// Whether the value of `key`, expired by [`now`](Self::now), may go now: no memtable has an entry for the key
    /// (a log record not yet in a table may be relative to this value; one logged but not yet applied counts too), and
    /// no FLUSHALL waits for its table removal to be durable. Asked only about expired values, while
    /// [`Compaction::step`] borrows the engine: it must not reach for the engine again.
    fn may_drop(&self, key: &[u8]) -> bool;
}

/// Nothing expires: every value stays.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeepAll;

impl ExpiryRule for KeepAll {
    fn now(&self) -> u64 {
        0
    }

    fn may_drop(&self, _: &[u8]) -> bool {
        false
    }
}

/// Counters of one compaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactStats {
    pub reads: u64,
    pub bytes_read: u64,
    pub entries_read: u64,
    pub entries_written: u64,
    /// Older copies of a key a newer run has.
    pub shadowed: u64,
    /// Tombstones dropped: nothing below the output level may hold their key. Those made of expired values included.
    pub tombstones_dropped: u64,
    /// Expired values turned into tombstones (written as such, or dropped).
    pub expired: u64,
    pub pages_written: u64,
}

/// The result of a compaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactDone {
    pub level: usize,
    pub out_level: usize,
    pub inputs: usize,
    /// The new tables' ids.
    pub outputs: Vec<u64>,
    pub stats: CompactStats,
    /// Of a cleanup: where it stands after this commit.
    pub cleanup: Option<CleanupProgress>,
}

/// How far a cleanup got (module docs, "Cleanup").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanupProgress {
    /// Ranges done or skipped (the next one to do); `ranges` once only the final drop is left or done.
    pub range: usize,
    /// Bottom tables in the snapshot: one range each.
    pub ranges: usize,
    /// Ranges skipped: no table above the bottom level may hold a key there.
    pub skipped: usize,
    /// Steps committed (ranges rewritten).
    pub steps: usize,
    /// Whether the final drop of the tables above the bottom level is durable.
    pub dropped: bool,
    /// Ranges a resumed cleanup took as done ([`Engine::begin_cleanup`]'s `after`).
    pub resumed: usize,
    /// The mode (module docs, "Cleanup"): merging the tables above into the bottom level and dropping them, or only
    /// dropping the bottom entries they shadow.
    pub merge: bool,
}

/// A cleanup's snapshot (module docs, "Cleanup"): the tables above the bottom level and the bottom tables in key
/// order, each owning the range up to its largest key (kept apart: a done range lets go of its table so its extent
/// can be reclaimed).
#[derive(Debug)]
struct Cleanup {
    upper: Vec<Rc<OpenTable>>,
    bottom: Vec<Option<Rc<OpenTable>>>,
    /// The bottom tables' largest keys, back to back, and their ends.
    keys: Vec<u8>,
    ends: Vec<usize>,
    /// Free pages its outputs leave (room for a flush: a cleanup must not take what deletes need to land).
    keep: u64,
    progress: CleanupProgress,
}

impl Cleanup {
    fn key(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.keys[start..self.ends[i]]
    }

    /// Range `i`: keys above `lo` and at most `hi` (`None`: unbounded); the first range starts at the smallest key,
    /// the last runs to the largest.
    fn bounds(&self, i: usize) -> (Option<&[u8]>, Option<&[u8]>) {
        let lo = i.checked_sub(1).filter(|&p| p < self.ends.len()).map(|p| self.key(p));
        let hi = if i + 1 < self.ends.len() { Some(self.key(i)) } else { None };
        (lo, hi)
    }

    /// Whether every range is done (in the merge mode, the final drop is next).
    fn finishing(&self) -> bool {
        self.progress.range >= self.bottom.len()
    }
}

/// What a run's buffer holds after an entry's key.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Tombstone,
    Value,
    /// The expiry (8 bytes, little-endian), then the value.
    Expiring,
}

/// One entry of a run's buffer: the key is `arena[start..key_end]` (start: the previous entry's `end`), what `kind`
/// says `arena[key_end..end]`.
#[derive(Clone, Copy, Debug)]
struct Entry {
    key_end: u32,
    end: u32,
    kind: Kind,
}

/// Inputs read one after the other, keys ascending (one L0 table, or tables of a level `>= 1` in key order).
#[derive(Debug)]
struct Run {
    tables: Vec<Rc<OpenTable>>,
    /// The table being read, and its next block to read.
    t: usize,
    block: usize,
    /// Blocks of the read in flight.
    want: usize,
    arena: Vec<u8>,
    entries: Vec<Entry>,
    pos: usize,
}

impl Run {
    fn new(tables: Vec<Rc<OpenTable>>) -> Run {
        Run { tables, t: 0, block: 0, want: 0, arena: Vec::new(), entries: Vec::new(), pos: 0 }
    }

    fn needs_read(&self) -> bool {
        self.pos >= self.entries.len() && self.t < self.tables.len()
    }

    fn key_of(&self, i: usize, e: &Entry) -> &[u8] {
        let start = if i == 0 { 0 } else { self.entries[i - 1].end as usize };
        &self.arena[start..e.key_end as usize]
    }

    fn entry(&self, i: usize) -> Option<(&[u8], Lookup<'_>)> {
        let e = self.entries.get(i)?;
        let key = self.key_of(i, e);
        let body = &self.arena[e.key_end as usize..e.end as usize];
        let value = match e.kind {
            Kind::Tombstone => Lookup::Deleted,
            Kind::Value => Lookup::plain(body),
            Kind::Expiring => {
                let (expiry, data) = body.split_first_chunk::<EXPIRY_BYTES>()?;
                Lookup::Value { data, expiry: u64::from_le_bytes(*expiry) }
            }
        };
        Some((key, value))
    }

    fn key(&self) -> Option<&[u8]> {
        self.entries.get(self.pos).map(|e| self.key_of(self.pos, e))
    }

    /// The next read: whole blocks of the current table from `block`, up to `read_pages` (at least one block).
    fn read(&mut self, v: &Version, read_pages: u64) -> (u64, u64) {
        let t = &self.tables[self.t];
        let handles = &t.index.handles;
        let first = handles[self.block];
        let mut pages = u64::from(first.pages);
        let mut n = 1;
        while self.block + n < handles.len() && pages + u64::from(handles[self.block + n].pages) <= read_pages {
            pages += u64::from(handles[self.block + n].pages);
            n += 1;
        }
        self.want = n;
        let page = t.meta.extent.page + u64::from(first.page);
        (v.area + page * v.bpp, pages * v.bpp)
    }

    /// Takes the read's bytes: decodes each block (CRC checked) into the buffer.
    fn feed(&mut self, v: &Version, bytes: &[u8], stats: &mut CompactStats) -> Result<(), CompactError> {
        let t = self.tables[self.t].clone();
        let handles = &t.index.handles[self.block..self.block + self.want];
        let total: usize = handles.iter().map(|h| h.pages as usize * PAGE).sum();
        if bytes.len() != total {
            return Err(CompactError::State);
        }
        self.arena.clear();
        self.entries.clear();
        self.pos = 0;
        let id = t.meta.id;
        let corrupt = |err| CompactError::Corrupt { table: id, err };
        let mut at = 0;
        for &h in handles {
            let len = h.pages as usize * PAGE;
            let b = Block::decode(v.crc, id, h, &bytes[at..at + len]).map_err(corrupt)?;
            at += len;
            let mut it = b.iter();
            it.seek_to_first().map_err(corrupt)?;
            while let Some(val) = it.value() {
                let need = it.key().len() + val.stored_len();
                self.arena.try_reserve(need).map_err(|_| CompactError::OutOfMemory)?;
                self.entries.try_reserve(1).map_err(|_| CompactError::OutOfMemory)?;
                self.arena.extend_from_slice(it.key());
                let key_end = u32::try_from(self.arena.len()).map_err(|_| CompactError::OutOfMemory)?;
                let kind = match val {
                    Lookup::Deleted => Kind::Tombstone,
                    Lookup::Value { data, expiry: 0 } => {
                        self.arena.extend_from_slice(data);
                        Kind::Value
                    }
                    Lookup::Value { data, expiry } => {
                        self.arena.extend_from_slice(&expiry.to_le_bytes());
                        self.arena.extend_from_slice(data);
                        Kind::Expiring
                    }
                };
                let end = u32::try_from(self.arena.len()).map_err(|_| CompactError::OutOfMemory)?;
                self.entries.push(Entry { key_end, end, kind });
                it.next().map_err(corrupt)?;
            }
        }
        stats.reads += 1;
        stats.bytes_read += total as u64;
        stats.entries_read += self.entries.len() as u64;
        self.block += self.want;
        self.want = 0;
        if self.block >= t.index.handles.len() {
            self.t += 1;
            self.block = 0;
        }
        Ok(())
    }
}

/// The output table being built.
#[derive(Debug)]
struct Output {
    id: u64,
    extent: Extent,
    builder: Builder,
    smallest: OwnedBound,
    /// Longest key added (for the index bound).
    max_key: usize,
    /// Pages the block being built may still take (2 for small entries, a large entry's own pages).
    open_block: u64,
    filter_pages: u64,
    /// Keys its filter is sized for: the output ends there (more would raise its false-positive rate).
    expected: u64,
}

impl Output {
    /// Whether the extent holds the table if the entry (`stored`: [`Lookup::stored_len`]) is added now and the table
    /// finished right after (data, index, filter and the footer page).
    fn fits(&self, key: usize, stored: usize) -> bool {
        let data = u64::from(self.builder.pages_written()) + self.open_block + entry_pages(key, stored);
        let index = index_pages(data, self.max_key.max(key));
        data + index + self.filter_pages < self.extent.pages
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Merging,
    /// The last output's pages are staged.
    Writing,
    TableFlush,
    /// Staging the commit (yields while another commit is staged).
    Stage,
    Commit,
    Installed,
    /// A cleanup in the shadow mode did its last range (module docs, "Cleanup"): only the end is left.
    Ended,
    Done,
    Failed,
}

/// A running compaction ([`Engine::begin_compaction`]; module docs). Drive it with [`step`](Self::step) until
/// [`CompactStep::Done`]. It ends there or with [`abandon`](Self::abandon); dropped any other way it leaves its
/// outputs' extents allocated until a restart (debug builds assert this on drop).
#[derive(Debug)]
pub struct Compaction {
    level: usize,
    out_level: usize,
    /// Every input table (removed by the commit).
    inputs: Vec<Rc<OpenTable>>,
    runs: Vec<Run>,
    /// The version when it began: the levels below the output level, for dropping tombstones.
    version: Rc<Version>,
    /// The run whose read is asked for.
    pending: Option<usize>,
    /// The key being merged (a copy: runs move on while it is compared).
    cur: Vec<u8>,
    out: Option<Output>,
    sink: Staging,
    /// Table-area page of the extent the staged pages belong to.
    sink_extent: u64,
    /// Finished outputs (written or being written), and every extent outputs took (freed on abandon).
    outputs: Vec<Rc<OpenTable>>,
    taken: Vec<Extent>,
    min_lsn: u64,
    max_lsn: u64,
    /// Input entries not yet merged (bounds the next output's filter), and the expected keys per output.
    remaining: u64,
    per_output: u64,
    next: Option<Version>,
    /// The grandparents (the tables of the level below the output level, in the begin's version): the next one the
    /// merge has not passed yet, the pages of those it passed since the current output began, and whether a key was
    /// emitted at all (LevelDB's `ShouldStopBefore`).
    gp: usize,
    gp_pages: u64,
    gp_seen: bool,
    phase: Phase,
    stats: CompactStats,
    /// A cleanup's snapshot and progress; `None` for a compaction of a pick.
    cleanup: Option<Cleanup>,
}

/// [`Engine::cleanup_worth`]: new deletes (tombstones, and expired entries as counted there) above the bottom level
/// for at least one in `CLEANUP_DELETES` of its entries.
pub const CLEANUP_DELETES: u64 = 16;

/// The new tables' sizing and LSNs from the tables a merge reads: the entries (bounds the filters), the expected keys
/// per output, the inputs' LSN range.
fn sizing<'a>(target_pages: u64, tables: impl Iterator<Item = &'a Rc<OpenTable>> + Clone) -> (u64, u64, u64, u64) {
    let entries: u64 = tables.clone().map(|t| t.meta.entries).sum();
    let data: u64 = tables.clone().map(|t| u64::from(t.footer().data_pages)).sum();
    let avg = (data * PAGE as u64 / entries.max(1)).max(1);
    let per_output = (target_pages * PAGE as u64 / avg).saturating_mul(5) / 4 + 16;
    let min_lsn = tables.clone().map(|t| t.meta.min_lsn).min().unwrap_or(0);
    let max_lsn = tables.map(|t| t.meta.max_lsn).max().unwrap_or(0);
    (entries, per_output, min_lsn, max_lsn)
}

impl Engine {
    /// What a compaction would take now: the level with the highest score at or above 1000 (module docs of
    /// `levels`), or with `force` the highest positive score (to reclaim space or manifest room: a flush refused
    /// `NoSpace` or `CommitError::Full`). `None` if there is nothing to do.
    pub fn pick_compaction(&self, force: bool) -> Option<Pick> {
        let sizes = LevelSizes::of(&self.levels, &self.version);
        let (level, score) = sizes.best(&self.levels);
        if score == 0 || (score < 1000 && !force) {
            return None;
        }
        Some(self.pick_of(&sizes, level, score, false))
    }

    /// The cheapest compaction that fits `free` pages, among the levels that may compact (score at or above 1000,
    /// or positive with `force`), highest score first: of L0 its oldest table, of a level its table with the fewest
    /// pages of its own and of overlapping tables below (`levels` module docs, "Progress").
    pub fn pick_fitting(&self, force: bool, free: u64) -> Option<Pick> {
        let sizes = LevelSizes::of(&self.levels, &self.version);
        let mut levels: [(usize, u64); MAX_LEVEL] = core::array::from_fn(|l| (l, sizes.score(&self.levels, l)));
        // Highest score first; ties: the lower level (the sort is stable).
        levels.sort_by_key(|&(_, score)| core::cmp::Reverse(score));
        levels
            .iter()
            .filter(|&&(_, score)| score > 0 && (score >= 1000 || force))
            .map(|&(level, score)| self.pick_of(&sizes, level, score, true))
            .find(|p| self.levels.room_for(p.pages) <= free)
    }

    /// The pick of `level`: all of L0 or the level's next table round-robin, or with `cheapest` L0's oldest table or
    /// the level's table with the fewest pages of its own and overlapping below; plus the output level's tables that
    /// overlap them.
    fn pick_of(&self, sizes: &LevelSizes, level: usize, score: u64, cheapest: bool) -> Pick {
        let v = &self.version;
        let out_level = if level == 0 { sizes.l0_output() } else { level + 1 };
        let below = v.level(out_level);
        let overlap = |t: &OpenTable| {
            below.iter().filter(|b| overlaps(&t.meta, &b.meta)).map(|b| b.meta.extent.pages).sum::<u64>()
        };
        let mut inputs: Vec<&Rc<OpenTable>> = match (level, cheapest) {
            (0, false) => v.level(0).iter().collect(),
            // L0 is newest first: its oldest table may go alone (the newer ones stay above it).
            (0, true) => Vec::from_iter(v.level(0).last()),
            (_, false) => {
                let tables = v.level(level);
                // The first table after the last one compacted, in the level's order (ties of cut bounds included).
                let next = self.compact_ptr.get(level).and_then(Option::as_ref).and_then(|ptr| {
                    tables.iter().find(|t| crate::table::read_order(&t.meta, ptr) == core::cmp::Ordering::Greater)
                });
                Vec::from_iter(next.or(tables.first()))
            }
            (_, true) => {
                let cost = |t: &&Rc<OpenTable>| t.meta.extent.pages + overlap(t);
                Vec::from_iter(v.level(level).iter().min_by_key(cost))
            }
        };
        // The output level's tables that overlap the inputs' whole key range, not only one input each: the outputs
        // span that range, so a table lying in a gap between two inputs (e.g. two L0 tables) would end up overlapping
        // them in its level.
        let upper = inputs.len();
        let Some(lo) = inputs.iter().map(|i| i.meta.smallest.key.as_slice()).min() else {
            return Pick { level, out_level, score, inputs: Vec::new(), pages: 0 };
        };
        for t in below {
            let after_lo = !t.meta.largest.as_bound().is_below(lo);
            let before_hi = !inputs[..upper].iter().all(|i| i.meta.largest.as_bound().is_below(&t.meta.smallest.key));
            if after_lo && before_hi {
                inputs.push(t);
            }
        }
        let pages = inputs.iter().map(|t| t.meta.extent.pages).sum();
        Pick { level, out_level, score, inputs: inputs.iter().map(|t| t.id()).collect(), pages }
    }

    /// Starts the compaction [`pick_compaction`](Self::pick_compaction) gives (`Ok(None)`: nothing to do), or when
    /// the free pages do not hold its outputs ([`LevelConfig::room_for`](crate::LevelConfig::room_for)) the one
    /// [`pick_fitting`](Self::pick_fitting) gives. Refused [`CompactError::NoSpace`] (with the first pick's needs)
    /// when none fits.
    pub fn begin_compaction(&mut self, force: bool) -> Result<Option<Compaction>, CompactError> {
        if self.manifest.is_poisoned() {
            return Err(CompactError::Commit(CommitError::Poisoned));
        }
        if self.compacting {
            return Err(CompactError::Busy);
        }
        // Tables no read holds any more give their pages back first.
        self.reclaim();
        let Some(best) = self.pick_compaction(force) else { return Ok(None) };
        let free = self.extents.free_pages();
        let needed = self.levels.room_for(best.pages);
        let pick = if needed <= free {
            best
        } else {
            self.pick_fitting(force, free).ok_or(CompactError::NoSpace { needed, free })?
        };
        let v = self.version.clone();
        let find = |id: u64| v.tables.iter().find(|t| t.id() == id).cloned();
        let mut inputs = Vec::new();
        inputs.try_reserve_exact(pick.inputs.len()).map_err(|_| CompactError::OutOfMemory)?;
        inputs.extend(pick.inputs.iter().filter_map(|&id| find(id)));
        // Runs: each L0 input alone (newest first), then the level's table, then the output level's tables in key
        // order. Tables whose cut bounds tie may lie in any order in the version: one whose bounds overlap the
        // previous one's starts a run of its own (tables of one level never share a key, so their runs' order does
        // not matter).
        let upper = inputs.iter().filter(|t| usize::from(t.meta.level) == pick.level).count();
        let mut runs: Vec<Run> = Vec::new();
        runs.try_reserve_exact(inputs.len()).map_err(|_| CompactError::OutOfMemory)?;
        for (i, t) in inputs.iter().enumerate() {
            let joins = i > upper && !overlaps(&inputs[i - 1].meta, &t.meta);
            if !joins {
                runs.push(Run::new(Vec::new()));
            }
            let Some(r) = runs.last_mut() else { return Err(CompactError::State) };
            r.tables.try_reserve(1).map_err(|_| CompactError::OutOfMemory)?;
            r.tables.push(t.clone());
        }
        let (entries, per_output, min_lsn, max_lsn) = sizing(self.levels.target_table_pages, inputs.iter());
        let mut cur = Vec::new();
        cur.try_reserve(256).map_err(|_| CompactError::OutOfMemory)?;
        self.compacting = true;
        Ok(Some(Compaction {
            level: pick.level,
            out_level: pick.out_level,
            inputs,
            runs,
            version: v,
            pending: None,
            cur,
            out: None,
            sink: Staging { buf: Vec::new(), first: 0, limit: 0 },
            sink_extent: 0,
            outputs: Vec::new(),
            taken: Vec::new(),
            min_lsn,
            max_lsn,
            remaining: entries,
            per_output,
            next: None,
            gp: 0,
            gp_pages: 0,
            gp_seen: false,
            phase: Phase::Merging,
            stats: CompactStats::default(),
            cleanup: None,
        }))
    }

    /// The deletes in the tables above the deepest level holding tables, and that level's entries (0, 0 when no
    /// level below L0 holds tables). Deletes are the tombstones and, of a table whose every expiry is at or before
    /// `now` ([`ExpiryRule::now`]; 0: count none), the entries with one (a table with later expiries counts none of
    /// them: how many passed is not known).
    pub fn cleanup_counts(&self, now: u64) -> (u64, u64) {
        let v = &self.version;
        let Some(bottom) = v.bottom() else { return (0, 0) };
        // No overflow per table: `tombstones + expiring <= entries` (`sstable::expiry_counts_ok`).
        let expired = |t: &crate::TableMeta| if t.max_expiry <= now { t.expiring } else { 0 };
        let deletes: u64 = v.tables[..v.starts[bottom]].iter().map(|t| t.meta.tombstones + expired(&t.meta)).sum();
        (deletes, v.level(bottom).iter().map(|t| t.meta.entries).sum())
    }

    /// The deletes above the deepest level holding tables that no shadow-mode cleanup ran against yet, and that
    /// level's entries (0, 0 when no level below L0 holds tables): [`cleanup_counts`](Self::cleanup_counts) at `now`
    /// over the tables that are not flagged, their tombstones less the credit (module docs, "Baseline"). The same
    /// walk over the tables, one more branch each.
    pub fn cleanup_new(&self, now: u64) -> (u64, u64) {
        let v = &self.version;
        let Some(bottom) = v.bottom() else { return (0, 0) };
        // No overflow: per table `tombstones + expiring <= entries` (`cleanup_counts`).
        let (mut tombstones, mut expired) = (0u64, 0u64);
        for t in v.tables[..v.starts[bottom]].iter().filter(|t| !t.cleaned.get()) {
            tombstones += t.meta.tombstones;
            expired += if t.meta.max_expiry <= now { t.meta.expiring } else { 0 };
        }
        let new = tombstones.saturating_sub(self.credit).saturating_add(expired);
        (new, v.level(bottom).iter().map(|t| t.meta.entries).sum())
    }

    /// The next time after `after` at which [`cleanup_new`](Self::cleanup_new) changes by time alone: the smallest
    /// last expiry later than `after` among the tables it counts (above the deepest level holding tables, not
    /// flagged) that hold entries with one. While the tables stay as they are, `cleanup_new(t)` is the same for
    /// every `t` in `after..next` and differs at `next`; `None`: it never changes by time again. For the timer of a
    /// full core's compactor (a cleanup may become worth it with no change event). The same walk over the tables.
    pub fn cleanup_next_expiry(&self, after: u64) -> Option<u64> {
        let v = &self.version;
        let bottom = v.bottom()?;
        v.tables[..v.starts[bottom]]
            .iter()
            .filter(|t| !t.cleaned.get() && t.meta.expiring > 0 && t.meta.max_expiry > after)
            .map(|t| t.meta.max_expiry)
            .min()
    }

    /// Whether a cleanup is worth it (module docs, "Cleanup"): the tables above the deepest level holding tables hold
    /// new deletes ([`cleanup_new`](Self::cleanup_new) at `now`: those no shadow-mode cleanup ran against yet), for
    /// at least one in [`CLEANUP_DELETES`] of its entries (what a cleanup frees comes from deletes: while full only
    /// deletes come in).
    pub fn cleanup_worth(&self, now: u64) -> bool {
        let (new, entries) = self.cleanup_new(now);
        new > 0 && new.saturating_mul(CLEANUP_DELETES) >= entries
    }

    /// The bottom level the tables' flags refer to (module docs, "Baseline"; `None`: no table is flagged), and the
    /// credit: tombstones in unflagged tables that a cleanup already ran against (tests and diagnostics).
    pub fn cleanup_baseline(&self) -> (Option<usize>, u64) {
        (self.baseline, self.credit)
    }

    /// The entries compactions of picks moved into the baseline's bottom level, under the flagged tables, since the
    /// flags were set: the most bottom copies the baseline may hide (module docs, "Baseline"; tests and
    /// diagnostics).
    pub fn cleanup_moved(&self) -> u64 {
        self.moved
    }

    /// Forgets what cleanups ran against (module docs, "Baseline"): no table of the version is flagged, no credit,
    /// nothing moved.
    pub(crate) fn clear_baseline(&mut self) {
        if self.baseline.take().is_some() {
            for t in &self.version.tables {
                t.cleaned.set(false);
            }
        }
        self.credit = 0;
        self.moved = 0;
    }

    /// A shadow-mode cleanup into `out_level` ran to its end over `upper` (its `S`): the tables of `S` that were
    /// above the bottom level when the pass began from its first range are flagged (all of `S`, unless the pass was
    /// resumed: the tables flushed before a resume are in `S`, but the ranges done before it never ran against
    /// them), unless the pass (or a removal) left another level as the deepest one holding tables. The tables
    /// flushed meanwhile stay unflagged; no credit is left (every table it stood for was there at the first begin)
    /// and nothing counts as moved.
    fn cleanup_ended(&mut self, out_level: usize, upper: &[Rc<OpenTable>]) {
        if self.version.bottom() != Some(out_level) {
            return self.clear_baseline();
        }
        // One a removal took meanwhile is in no version any more: its flag is never read.
        for t in upper.iter().filter(|t| t.in_pass.get()) {
            t.cleaned.set(true);
        }
        self.baseline = Some(out_level);
        self.credit = 0;
        self.moved = 0;
    }

    /// A compaction of a pick replaced `inputs` with `outputs` in `out_level` (module docs, "Baseline"). Judged here,
    /// at the install: a flag set or cleared while the compaction ran counts.
    fn picked(&mut self, out_level: usize, inputs: &[Rc<OpenTable>], outputs: &[Rc<OpenTable>]) {
        let Some(bottom) = self.baseline else { return };
        if out_level >= bottom {
            // Data from above went under the newer flagged tables, whose deletes never ran against it: they may
            // shadow that many bottom copies more, which the baseline hides (module docs). (Into a deeper level:
            // `settle_baseline` forgets everything.)
            let from_above = inputs.iter().filter(|t| usize::from(t.meta.level) < bottom).map(|t| t.meta.entries);
            self.moved = from_above.fold(self.moved, u64::saturating_add);
            return;
        }
        let flagged = inputs.iter().filter(|t| t.cleaned.get());
        match flagged.clone().count() {
            0 => {}
            // The outputs hold exactly the inputs' newest entries.
            n if n == inputs.len() => outputs.iter().for_each(|t| t.cleaned.set(true)),
            _ => {
                let old: u64 = flagged.map(|t| t.meta.tombstones).sum();
                let out: u64 = outputs.iter().map(|t| t.meta.tombstones).sum();
                self.credit = self.credit.saturating_add(old.min(out));
            }
        }
    }

    /// After every installed commit of a compaction: the flags hold only while their bottom level is the deepest one
    /// holding tables, and the credit never exceeds the tombstones of the unflagged tables above it.
    fn settle_baseline(&mut self) {
        let bottom = self.version.bottom();
        if self.baseline.is_some() && self.baseline != bottom {
            self.clear_baseline();
        }
        if self.credit > 0 {
            let v = &self.version;
            let above = &v.tables[..bottom.map_or(0, |b| v.starts[b])];
            let unflagged: u64 = above.iter().filter(|t| !t.cleaned.get()).map(|t| t.meta.tombstones).sum();
            self.credit = self.credit.min(unflagged);
        }
    }

    /// Starts a cleanup (module docs, "Cleanup"): the fallback when no compaction of a pick fits; its outputs leave
    /// `keep` pages free (an output that would take them fails [`CompactError::NoSpace`]). With `after`, it resumes a
    /// shadow-mode one abandoned over the same tables above the same bottom level ([`Compaction::cleanup_resume`]:
    /// the caller checks they are the same): ranges ending at or below that key are done, and it takes the shadow
    /// mode. `Ok(None)` when it does not apply: no level below L0 holds tables, no table lies above the deepest one
    /// that does, or nothing is left to do (a resumed one: the pass is at its end then, and the tables it first began
    /// with are flagged as at any shadow-mode end; module docs, "Baseline").
    pub fn begin_cleanup(&mut self, keep: u64, after: Option<&[u8]>) -> Result<Option<Compaction>, CompactError> {
        if self.manifest.is_poisoned() {
            return Err(CompactError::Commit(CommitError::Poisoned));
        }
        if self.compacting {
            return Err(CompactError::Busy);
        }
        self.reclaim();
        let v = self.version.clone();
        let Some(bottom) = v.bottom() else { return Ok(None) };
        let above = v.starts[bottom];
        if above == 0 || v.level(bottom).iter().any(|t| t.index.largest().is_none()) {
            return Ok(None);
        }
        let mut upper = Vec::new();
        upper.try_reserve_exact(above).map_err(|_| CompactError::OutOfMemory)?;
        upper.extend(v.tables[..above].iter().cloned());
        let mut lower = Vec::new();
        lower.try_reserve_exact(v.level(bottom).len()).map_err(|_| CompactError::OutOfMemory)?;
        lower.extend(v.level(bottom).iter().cloned());
        // Key order by the actual largest keys: tables whose cut bounds tie may lie in any order in the version.
        lower.sort_by(|a, b| a.index.largest().cmp(&b.index.largest()));
        let mut keys = Vec::new();
        let mut ends = Vec::new();
        let bytes = lower.iter().map(|t| t.index.largest().map_or(0, <[u8]>::len)).sum();
        keys.try_reserve_exact(bytes).map_err(|_| CompactError::OutOfMemory)?;
        ends.try_reserve_exact(lower.len()).map_err(|_| CompactError::OutOfMemory)?;
        for t in &lower {
            keys.extend_from_slice(t.index.largest().unwrap_or_default());
            ends.push(keys.len());
        }
        let mut bottom_tables = Vec::new();
        bottom_tables.try_reserve_exact(lower.len()).map_err(|_| CompactError::OutOfMemory)?;
        bottom_tables.extend(lower.into_iter().map(Some));
        // The merge mode when the free pages (less `keep`) hold everything above the bottom level and its largest
        // table: it may add that much before its final drop. Else the shadow mode, whose steps never grow.
        let upper_pages: u64 = upper.iter().map(|t| t.meta.extent.pages).sum();
        let largest = bottom_tables.iter().flatten().map(|t| t.meta.extent.pages).max().unwrap_or(0);
        // A resumed one stays in the shadow mode: ranges an abandoned shadow-mode pass did lack the keys of `S`,
        // which a merge mode's final drop would lose.
        let merge = after.is_none()
            && self.levels.room_for(upper_pages + largest) <= self.extents.free_pages().saturating_sub(keep);
        let mut cur = Vec::new();
        cur.try_reserve(256).map_err(|_| CompactError::OutOfMemory)?;
        let ranges = bottom_tables.len();
        self.compacting = true;
        let mut c = Compaction {
            level: usize::from(upper[0].meta.level),
            out_level: bottom,
            inputs: Vec::new(),
            runs: Vec::new(),
            version: v,
            pending: None,
            cur,
            out: None,
            sink: Staging { buf: Vec::new(), first: 0, limit: 0 },
            sink_extent: 0,
            outputs: Vec::new(),
            taken: Vec::new(),
            min_lsn: 0,
            max_lsn: 0,
            remaining: 0,
            per_output: 0,
            next: None,
            gp: 0,
            gp_pages: 0,
            gp_seen: false,
            phase: Phase::Merging,
            stats: CompactStats::default(),
            cleanup: Some(Cleanup {
                upper,
                bottom: bottom_tables,
                keys,
                ends,
                keep,
                progress: CleanupProgress { ranges, merge, ..CleanupProgress::default() },
            }),
        };
        if let (Some(after), Some(cl)) = (after, c.cleanup.as_mut()) {
            // Ranges wholly at or below `after` were done against these tables (their keys of `S` with them).
            let done = (0..ranges).take_while(|&i| i + 1 < ranges && cl.key(i) <= after).count();
            cl.progress.range = done;
            cl.progress.resumed = done;
            for t in &mut cl.bottom[..done] {
                *t = None;
            }
        }
        // A pass from its first range: its end may flag these tables, and no others (`cleanup_ended`). A resumed one
        // keeps the marks of the pass it resumes; a merge-mode one flags nothing.
        if let (None, Some(cl)) = (after, &c.cleanup) {
            for t in &cl.upper {
                t.in_pass.set(!merge);
            }
        }
        match c.start_range(self) {
            // Nothing (more) to drop anywhere (the shadow mode): the pass ran to its end.
            Ok(()) if c.phase == Phase::Ended => {
                if let Some(cl) = &c.cleanup {
                    self.cleanup_ended(c.out_level, &cl.upper);
                }
                c.abandon(self);
                Ok(None)
            }
            Ok(()) => Ok(Some(c)),
            Err(e) => {
                c.abandon(self);
                Err(e)
            }
        }
    }
}

/// What adding one entry did.
enum Emitted {
    Added,
    /// The current output was finished first (its pages are staged): add the entry again after writing them.
    Split,
}

fn flush_err(e: FlushError) -> CompactError {
    match e {
        FlushError::Table(e) => CompactError::Table(e),
        FlushError::OutOfMemory => CompactError::OutOfMemory,
        _ => CompactError::State,
    }
}

impl Compaction {
    /// The level compacted, and the level its outputs go to.
    pub fn levels(&self) -> (usize, usize) {
        (self.level, self.out_level)
    }

    /// The input tables' ids.
    pub fn inputs(&self) -> impl Iterator<Item = u64> + '_ {
        self.inputs.iter().map(|t| t.id())
    }

    pub fn stats(&self) -> CompactStats {
        self.stats
    }

    /// Of a cleanup ([`Engine::begin_cleanup`]): how far it got; `None` for a compaction of a pick.
    pub fn cleanup(&self) -> Option<CleanupProgress> {
        self.cleanup.as_ref().map(|c| c.progress)
    }

    /// Of a shadow-mode cleanup about to be abandoned: the largest key of the last range done or skipped (`None`
    /// before any), for [`Engine::begin_cleanup`]'s `after` when the next one runs over the same tables above the same
    /// bottom level. `None` for a merge-mode one: its done ranges hold copies of the tables above, which a resumed
    /// pass would leave there (module docs, "Resume").
    pub fn cleanup_resume(&self) -> Option<Vec<u8>> {
        let cl = self.cleanup.as_ref().filter(|c| !c.progress.merge)?;
        let last = cl.progress.range.checked_sub(1)?;
        // The last range runs to the largest key: a resume does it again.
        (last < cl.ends.len()).then(|| cl.key(last).to_vec())
    }

    /// Sets up the cleanup's next range that needs work (skipping those no table above the bottom level overlaps),
    /// or the final drop once every range is done.
    fn start_range(&mut self, engine: &Engine) -> Result<(), CompactError> {
        let Some(mut cl) = self.cleanup.take() else { return Err(CompactError::State) };
        let r = self.start_range_of(&mut cl, engine);
        self.cleanup = Some(cl);
        r
    }

    fn start_range_of(&mut self, cl: &mut Cleanup, engine: &Engine) -> Result<(), CompactError> {
        self.inputs.clear();
        self.runs.clear();
        self.outputs.clear();
        self.taken.clear();
        self.out = None;
        self.pending = None;
        self.next = None;
        self.gp = 0;
        self.gp_pages = 0;
        self.gp_seen = false;
        self.stats = CompactStats::default();
        self.version = engine.version.clone();
        self.phase = Phase::Merging;
        let live = |t: &Rc<OpenTable>| engine.version.tables.iter().any(|x| Rc::ptr_eq(x, t));
        // A table of `S` or the next bottom table gone (a FLUSHALL removed it): `Stale`. The caller (`step` marks the
        // compaction failed, or `begin_cleanup` itself) abandons it: it frees the extents this range took (none yet)
        // and lets the engine go; the ranges done stay, right alone.
        if !cl.upper.iter().all(live) {
            return Err(CompactError::Stale);
        }
        loop {
            let i = cl.progress.range;
            if i >= cl.bottom.len() && !cl.progress.merge {
                // Every range is done; in the shadow mode nothing is left to commit.
                self.phase = Phase::Ended;
                return Ok(());
            }
            if i >= cl.bottom.len() {
                // Every range is done: the final commit removes the tables above the bottom level, writing nothing.
                self.inputs.try_reserve_exact(cl.upper.len()).map_err(|_| CompactError::OutOfMemory)?;
                self.inputs.extend(cl.upper.iter().cloned());
                self.remaining = 0;
                return Ok(());
            }
            let (lo, hi) = cl.bounds(i);
            let in_range = |t: &&Rc<OpenTable>| {
                lo.is_none_or(|lo| !t.meta.largest.as_bound().is_below(lo))
                    && hi.is_none_or(|hi| !t.meta.smallest.as_bound().is_above(hi))
            };
            let n = cl.upper.iter().filter(in_range).count();
            if n == 0 {
                cl.progress.skipped += 1;
                cl.progress.range += 1;
                continue;
            }
            let Some(t) = cl.bottom[i].as_ref().filter(|t| live(t)) else { return Err(CompactError::Stale) };
            self.inputs.try_reserve_exact(1).map_err(|_| CompactError::OutOfMemory)?;
            self.inputs.push(t.clone());
            // Runs newest first, as a read sees them: each L0 table alone, a level's tables in key order as one (one
            // whose cut bounds overlap the previous one's starts its own), the bottom table last. Each run starts at
            // the first block that may hold a key of the range.
            self.runs.try_reserve_exact(n + 1).map_err(|_| CompactError::OutOfMemory)?;
            let mut prev: Option<&Rc<OpenTable>> = None;
            for u in cl.upper.iter().filter(in_range).chain(core::iter::once(t)) {
                let joins = prev.is_some_and(|p| {
                    p.meta.level == u.meta.level
                        && p.meta.level >= 1
                        && !Rc::ptr_eq(u, t)
                        && !overlaps(&p.meta, &u.meta)
                });
                if !joins {
                    let mut run = Run::new(Vec::new());
                    run.block = lo.map_or(0, |lo| u.index.find(lo));
                    self.runs.push(run);
                }
                let Some(r) = self.runs.last_mut() else { return Err(CompactError::State) };
                r.tables.try_reserve(1).map_err(|_| CompactError::OutOfMemory)?;
                r.tables.push(u.clone());
                prev = Some(u);
            }
            for run in &mut self.runs {
                // A first table with no block from the range: the run starts at its next table.
                while run.t < run.tables.len() && run.block >= run.tables[run.t].index.handles.len() {
                    run.t += 1;
                    run.block = 0;
                }
            }
            let tables = self.runs.iter().flat_map(|r| r.tables.iter());
            let (entries, per_output, min_lsn, max_lsn) = sizing(engine.levels.target_table_pages, tables);
            self.remaining = entries;
            self.per_output = per_output;
            self.min_lsn = min_lsn;
            self.max_lsn = max_lsn;
            return Ok(());
        }
    }

    /// In a cleanup, moves every run past the keys outside the current range (module docs, "Cleanup").
    fn clip(&mut self) {
        let Some(cl) = &self.cleanup else { return };
        let (lo, hi) = cl.bounds(cl.progress.range);
        for run in &mut self.runs {
            while let Some(k) = run.key() {
                if lo.is_some_and(|lo| k <= lo) {
                    run.pos += 1;
                    continue;
                }
                if hi.is_some_and(|hi| k > hi) {
                    run.pos = run.entries.len();
                    run.t = run.tables.len();
                }
                break;
            }
        }
    }

    /// The extents its outputs took so far (allocated, not yet named by the manifest; freed by
    /// [`abandon`](Self::abandon) before the commit, live tables after it).
    pub fn extents(&self) -> &[Extent] {
        &self.taken
    }

    /// The next thing to do, merging up to `budget` entries (at least one) first; `expiry` says which expired values
    /// go (module docs, "Expiry").
    pub fn step(
        &mut self,
        engine: &mut Engine,
        budget: usize,
        expiry: &dyn ExpiryRule,
    ) -> Result<CompactStep, CompactError> {
        let r = self.step_inner(engine, budget.max(1), expiry);
        if r.is_err() {
            self.phase = Phase::Failed;
        }
        r
    }

    fn step_inner(
        &mut self,
        engine: &mut Engine,
        budget: usize,
        expiry: &dyn ExpiryRule,
    ) -> Result<CompactStep, CompactError> {
        match self.phase {
            Phase::Merging => self.merge(engine, budget, expiry),
            Phase::Writing | Phase::TableFlush | Phase::Commit => Ok(CompactStep::Io),
            Phase::Stage => self.stage(engine),
            Phase::Installed => {
                let outputs = self.outputs.iter().map(|t| t.id()).collect();
                let mut done = CompactDone {
                    level: self.level,
                    out_level: self.out_level,
                    inputs: self.inputs.len(),
                    outputs,
                    stats: self.stats,
                    cleanup: None,
                };
                if let Some(cl) = &mut self.cleanup {
                    if !cl.finishing() {
                        // A range is done: its bottom table's extent comes back once no read holds it, then the
                        // next range (the engine stays `compacting`).
                        if let Some(t) = cl.bottom.get_mut(cl.progress.range) {
                            *t = None;
                        }
                        cl.progress.steps += 1;
                        cl.progress.range += 1;
                        done.cleanup = Some(cl.progress);
                        self.inputs.clear();
                        self.runs.clear();
                        self.outputs.clear();
                        self.version = engine.version.clone();
                        engine.reclaim();
                        self.start_range(engine)?;
                        return Ok(CompactStep::Committed(done));
                    }
                    cl.progress.dropped = true;
                    done.cleanup = Some(cl.progress);
                }
                self.phase = Phase::Done;
                // Let go of the inputs (the old version holds them too) so their extents can be reclaimed now.
                self.inputs.clear();
                self.runs.clear();
                self.outputs.clear();
                self.version = engine.version.clone();
                engine.reclaim();
                Ok(CompactStep::Done(done))
            }
            Phase::Ended => {
                self.phase = Phase::Done;
                engine.compacting = false;
                if let Some(cl) = &self.cleanup {
                    engine.cleanup_ended(self.out_level, &cl.upper);
                }
                let progress = self.cleanup.as_ref().map(|c| c.progress);
                Ok(CompactStep::Done(CompactDone {
                    level: self.level,
                    out_level: self.out_level,
                    inputs: 0,
                    outputs: Vec::new(),
                    stats: CompactStats::default(),
                    cleanup: progress,
                }))
            }
            Phase::Done | Phase::Failed => Err(CompactError::State),
        }
    }

    fn merge(
        &mut self,
        engine: &mut Engine,
        budget: usize,
        expiry: &dyn ExpiryRule,
    ) -> Result<CompactStep, CompactError> {
        let now = expiry.now();
        let mut n = 0;
        loop {
            if !self.sink.buf.is_empty() {
                return Ok(CompactStep::Io);
            }
            if self.pending.is_some() {
                return Err(CompactError::State);
            }
            self.clip();
            if let Some(r) = self.runs.iter().position(Run::needs_read) {
                let (lba, blocks) = self.runs[r].read(&self.version, engine.levels.read_pages);
                self.pending = Some(r);
                return Ok(CompactStep::Read { lba, blocks });
            }
            if n >= budget {
                return Ok(CompactStep::Yield);
            }
            // The smallest key; the newest run (lowest index) wins a tie.
            let mut w: Option<usize> = None;
            for r in 0..self.runs.len() {
                if let Some(k) = self.runs[r].key()
                    && w.is_none_or(|w| k < self.runs[w].key().unwrap_or_default())
                {
                    w = Some(r);
                }
            }
            let Some(w) = w else {
                // Every input is merged.
                if self.out.is_some() {
                    self.finish_output(engine)?;
                }
                self.phase = if self.sink.buf.is_empty() { Phase::TableFlush } else { Phase::Writing };
                if self.outputs.is_empty() {
                    // Nothing left to write (every entry dropped): the commit only removes.
                    self.phase = Phase::Stage;
                    return self.stage(engine);
                }
                return Ok(CompactStep::Io);
            };
            let Compaction { runs, cur, version, out_level, stats, remaining, .. } = self;
            cur.clear();
            let key = runs[w].key().unwrap_or_default();
            cur.try_reserve(key.len()).map_err(|_| CompactError::OutOfMemory)?;
            cur.extend_from_slice(key);
            for (r, run) in runs.iter_mut().enumerate() {
                if r != w && run.key() == Some(cur.as_slice()) {
                    run.pos += 1;
                    stats.shadowed += 1;
                    *remaining = remaining.saturating_sub(1);
                }
            }
            // A cleanup in the shadow mode keeps only the bottom table's keys no table above holds (the bottom run is
            // the last one).
            if self.cleanup.as_ref().is_some_and(|c| !c.progress.merge) && w + 1 < runs.len() {
                runs[w].pos += 1;
                *remaining = remaining.saturating_sub(1);
                n += 1;
                continue;
            }
            let Some((_, value)) = runs[w].entry(runs[w].pos) else { return Err(CompactError::State) };
            // The newest copy of the key, its older ones skipped above: an expired one counts as a tombstone if the
            // rule lets it go. Forgotten when `emit` splits: judged again then (module docs, "Expiry").
            let expired = value.is_expired(now) && expiry.may_drop(cur);
            if (expired || value == Lookup::Deleted) && !version.deeper_may_hold(*out_level, cur) {
                runs[w].pos += 1;
                stats.tombstones_dropped += 1;
                stats.expired += u64::from(expired);
                *remaining = remaining.saturating_sub(1);
                n += 1;
                continue;
            }
            match self.emit(engine, w, expired)? {
                Emitted::Added => {
                    self.runs[w].pos += 1;
                    self.remaining = self.remaining.saturating_sub(1);
                    self.stats.expired += u64::from(expired);
                    n += 1;
                }
                Emitted::Split => {}
            }
        }
    }

    /// Adds the head of run `w` (its key is `cur`), or a tombstone in its place if it `expired`, to the current
    /// output, starting one if needed; or finishes the current output first when it reached the target size or its
    /// extent may not hold the entry.
    fn emit(&mut self, engine: &mut Engine, w: usize, expired: bool) -> Result<Emitted, CompactError> {
        let head = |run: &Run| run.entry(run.pos).map(|(_, v)| if expired { 0 } else { v.stored_len() });
        let stored = head(&self.runs[w]).ok_or(CompactError::State)?;
        let klen = self.cur.len();
        let cfg = engine.levels;
        let gp_full = self.passed_grandparents(cfg.ratio.saturating_mul(cfg.target_table_pages));
        if let Some(o) = &self.out
            && o.builder.entries() > 0
            && (u64::from(o.builder.pages_written()) >= cfg.target_table_pages
                || o.builder.entries() >= o.expected
                || gp_full
                || !o.fits(klen, stored))
        {
            self.finish_output(engine)?;
            return Ok(Emitted::Split);
        }
        if self.out.is_none() {
            self.start_output(engine, klen, stored)?;
        }
        let Compaction { runs, out, sink, cur, stats, .. } = self;
        let Some(o) = out.as_mut() else { return Err(CompactError::State) };
        let Some((_, value)) = runs[w].entry(runs[w].pos) else { return Err(CompactError::State) };
        let value = if expired { Lookup::Deleted } else { value };
        let first = o.builder.entries() == 0;
        match o.builder.add(sink, cur, value) {
            Ok(()) => {}
            Err(BuildError::OutOfMemory) => return Err(CompactError::OutOfMemory),
            // `fits` checked the extent holds it: anything else is a bug.
            Err(_) => return Err(CompactError::State),
        }
        if first {
            set_bound(&mut o.smallest, cur);
        }
        o.max_key = o.max_key.max(klen);
        let pages = entry_pages(klen, stored);
        o.open_block = if pages > 1 { pages } else { sstable::MAX_SMALL_PAGES as u64 };
        stats.entries_written += 1;
        Ok(Emitted::Added)
    }

    /// Moves past the grandparents wholly below the key being merged (`cur`) and adds their pages; true (and the
    /// count restarts) once the current output would overlap more than `limit` pages of them, so a later compaction
    /// of one output table into the level below reads at most about `limit` pages there plus the two tables at its
    /// ends (called once per key: a split adds the same key again and passes nothing more).
    fn passed_grandparents(&mut self, limit: u64) -> bool {
        let gp = self.version.level(self.out_level + 1);
        while let Some(t) = gp.get(self.gp)
            && t.meta.largest.as_bound().is_below(&self.cur)
        {
            if self.gp_seen {
                self.gp_pages += t.meta.extent.pages;
            }
            self.gp += 1;
        }
        self.gp_seen = true;
        if self.gp_pages > limit {
            self.gp_pages = 0;
            return true;
        }
        false
    }

    /// A new output for an entry of `klen` and `stored` bytes ([`Lookup::stored_len`]): an id, a builder, an extent
    /// sized for the target table (or for this entry if larger).
    fn start_output(&mut self, engine: &mut Engine, klen: usize, stored: usize) -> Result<(), CompactError> {
        let id = engine.next_id.max(engine.manifest.state().next_table_id);
        let c = engine.cfg;
        let bits = c.bits_per_key;
        let full = self.per_output.min(self.remaining.max(1));
        let entry = entry_pages(klen, stored);
        let data = engine.levels.target_table_pages.max(entry) + 2 * sstable::MAX_SMALL_PAGES as u64;
        let want = data + index_pages(data, klen.max(64)) + filter_pages(full, bits) + 1;
        // The least that holds this entry alone: its block (and an open one), an index, a one-page filter, a footer.
        let alone = |expected: u64| {
            let data = entry + sstable::MAX_SMALL_PAGES as u64;
            data + index_pages(data, klen) + filter_pages(expected, bits) + 1
        };
        let mut smallest = OwnedBound::default();
        smallest.key.try_reserve_exact(crate::MAX_BOUND).map_err(|_| CompactError::OutOfMemory)?;
        self.taken.try_reserve(1).map_err(|_| CompactError::OutOfMemory)?;
        self.outputs.try_reserve(1).map_err(|_| CompactError::OutOfMemory)?;
        // A cleanup's outputs leave its `keep` pages free.
        let avail = self.cleanup.as_ref().map_or(u64::MAX, |c| engine.extents.free_pages().saturating_sub(c.keep));
        // The target's extent; with the free space in smaller runs, the largest run (the output then ends sooner,
        // its filter sized to match).
        let target = if want <= avail { engine.extents.alloc(want) } else { None };
        let (extent, expected) = match target {
            Some(e) => (e, full),
            None => {
                let largest = engine.extents.largest_free().min(avail);
                if largest < alone(1) {
                    return Err(CompactError::NoSpace { needed: alone(1), free: largest });
                }
                let mut expected = (full.saturating_mul(largest) / want).max(1);
                if alone(expected) > largest {
                    expected = 1;
                }
                let e = engine.extents.alloc(largest).ok_or(CompactError::State)?;
                (e, expected)
            }
        };
        let opts = Options {
            table_id: id,
            hash_seed: c.hash_seed,
            expected_keys: expected,
            bits_per_key: bits,
            restart_interval: c.restart_interval,
            crc: c.crc,
        };
        let builder = match Builder::new(opts) {
            Ok(b) => b,
            Err(_) => {
                let _ = engine.extents.free(extent);
                return Err(CompactError::OutOfMemory);
            }
        };
        self.taken.push(extent);
        // Grandparents passed before this output's first key do not overlap it.
        self.gp_pages = 0;
        engine.next_id = id + 1;
        self.sink = Staging { buf: core::mem::take(&mut self.sink.buf), first: 0, limit: extent.pages };
        self.sink_extent = extent.page;
        let filter_pages = filter_pages(expected, bits);
        self.out = Some(Output { id, extent, builder, smallest, max_key: 0, open_block: 0, filter_pages, expected });
        Ok(())
    }

    /// Finishes the current output: stages its last pages, opens it, gives its extent's tail back.
    fn finish_output(&mut self, engine: &mut Engine) -> Result<(), CompactError> {
        let Some(mut o) = self.out.take() else { return Err(CompactError::State) };
        let footer: Footer = match o.builder.finish(&mut self.sink, self.min_lsn, self.max_lsn) {
            Ok(f) => f,
            Err(BuildError::Sink(SinkError::OutOfMemory) | BuildError::OutOfMemory) => {
                return Err(CompactError::OutOfMemory);
            }
            Err(_) => return Err(CompactError::State),
        };
        let level = self.out_level as u8;
        let table =
            open_staged(engine, &self.sink, &footer, o.id, level, o.extent.page, &o.smallest).map_err(flush_err)?;
        let pages = u64::from(footer.total_pages);
        let kept = engine.extents.shrink(o.extent, pages).map_err(|_| CompactError::State)?;
        if let Some(t) = self.taken.iter_mut().find(|e| e.page == kept.page) {
            *t = kept;
        }
        self.sink.limit = pages;
        self.stats.pages_written += pages;
        self.outputs.push(Rc::new(table));
        Ok(())
    }

    /// Stages the combined commit (yields while another commit is staged).
    fn stage(&mut self, engine: &mut Engine) -> Result<CompactStep, CompactError> {
        if engine.manifest.is_busy() {
            return Ok(CompactStep::Yield);
        }
        let live = &engine.version;
        let is_live = |i: &Rc<OpenTable>| live.tables.iter().any(|t| Rc::ptr_eq(t, i));
        if !self.inputs.iter().all(is_live) || self.cleanup.as_ref().is_some_and(|c| !c.upper.iter().all(is_live)) {
            return Err(CompactError::Stale);
        }
        let mut edits = Vec::new();
        edits.try_reserve_exact(1 + self.outputs.len() + self.inputs.len()).map_err(|_| CompactError::OutOfMemory)?;
        let mut ids = Vec::new();
        ids.try_reserve_exact(self.inputs.len()).map_err(|_| CompactError::OutOfMemory)?;
        ids.extend(self.inputs.iter().map(|t| t.id()));
        if let Some(max) = self.outputs.iter().map(|t| t.id()).max() {
            edits.push(Edit::NextTableId((max + 1).max(engine.manifest.state().next_table_id)));
        }
        edits.extend(self.outputs.iter().map(|t| Edit::AddTable(t.meta().as_edit())));
        edits.extend(ids.iter().map(|&id| Edit::RemoveTable(id)));
        let next = live.replace(&ids, &self.outputs).ok_or(CompactError::OutOfMemory)?;
        match engine.stage(&edits) {
            Ok(()) => {
                self.next = Some(next);
                self.phase = Phase::Commit;
                Ok(CompactStep::Io)
            }
            Err(CommitError::Busy) => Ok(CompactStep::Yield),
            Err(e) => Err(CompactError::Commit(e)),
        }
    }

    /// The pending I/O ([`CompactStep::Io`]), `None` if there is none.
    pub fn io<'a>(&'a self, engine: &'a Engine) -> Option<Io<'a>> {
        if !self.sink.buf.is_empty() {
            let l = &engine.cfg.layout;
            let page = self.sink_extent + self.sink.first;
            return Some(Io::Write { lba: l.tables.start + page * l.blocks_per_page(), bytes: &self.sink.buf });
        }
        match self.phase {
            Phase::TableFlush => Some(Io::Flush),
            Phase::Commit => engine.manifest.io(),
            _ => None,
        }
    }

    /// The I/O [`io`](Self::io) gave is done.
    pub fn io_done(&mut self, engine: &mut Engine) -> Result<(), CompactError> {
        if !self.sink.buf.is_empty() {
            self.sink.first += (self.sink.buf.len() / PAGE) as u64;
            self.sink.buf.clear();
            if self.phase == Phase::Writing {
                self.sink.buf.shrink_to_fit();
                self.phase = Phase::TableFlush;
            }
            return Ok(());
        }
        match self.phase {
            Phase::TableFlush => {
                self.phase = Phase::Stage;
                Ok(())
            }
            Phase::Commit => {
                if engine.manifest.io_done() {
                    self.install(engine);
                }
                Ok(())
            }
            _ => {
                self.phase = Phase::Failed;
                Err(CompactError::State)
            }
        }
    }

    /// The commit is durable: the outputs replace the inputs.
    fn install(&mut self, engine: &mut Engine) {
        if let Some(v) = self.next.take() {
            engine.version = Rc::new(v);
        }
        let mut ids: Vec<u64> = Vec::new();
        if ids.try_reserve_exact(self.inputs.len()).is_ok() {
            ids.extend(self.inputs.iter().map(|t| t.id()));
            engine.cache.invalidate(&ids);
        } else {
            engine.cache.clear();
        }
        // Reserved per input: `reclaim` keeps them until no read holds them.
        if engine.reclaim.try_reserve(self.inputs.len()).is_ok() {
            engine.reclaim.extend(self.inputs.iter().cloned());
        }
        if self.level >= 1 {
            let last = self.inputs.iter().rfind(|t| usize::from(t.meta.level) == self.level);
            let ptrs = &mut engine.compact_ptr;
            if ptrs.is_empty() && ptrs.try_reserve_exact(crate::LEVELS).is_ok() {
                ptrs.resize_with(crate::LEVELS, || None);
            }
            if let (Some(t), Some(ptr)) = (last, ptrs.get_mut(self.level)) {
                // No memory for the copy: the level starts over at its first table.
                *ptr = crate::TableMeta::from_edit(&t.meta.as_edit());
            }
        }
        self.taken.clear();
        // What the next cleanup counts as new (module docs, "Baseline").
        match &self.cleanup {
            None => engine.picked(self.out_level, &self.inputs, &self.outputs),
            // A merge-mode step wrote copies of the tables above into the bottom level; its final drop removed them.
            Some(cl) if cl.progress.merge => engine.clear_baseline(),
            // A shadow-mode step only dropped bottom entries the tables above shadow.
            Some(_) => {}
        }
        engine.settle_baseline();
        // A cleanup holds the engine until its final drop.
        if self.cleanup.as_ref().is_none_or(Cleanup::finishing) {
            engine.compacting = false;
        }
        self.phase = Phase::Installed;
    }

    /// The read [`CompactStep::Read`] asked for.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), CompactError> {
        let Some(r) = self.pending.take() else { return Err(CompactError::State) };
        let Compaction { runs, version, stats, .. } = self;
        let res = runs[r].feed(version, bytes, stats);
        if res.is_err() {
            self.phase = Phase::Failed;
        }
        res
    }

    /// Gives up. Before the commit is staged every output extent goes back (the manifest never named them). Once
    /// staged, its writes may have reached the disk: the engine refuses further commits until a restart recovers
    /// the manifest, and the extents stay in use.
    pub fn abandon(mut self, engine: &mut Engine) {
        match self.phase {
            Phase::Installed if self.cleanup.as_ref().is_some_and(|c| !c.finishing()) => engine.compacting = false,
            Phase::Ended => engine.compacting = false,
            Phase::Done | Phase::Installed => {}
            Phase::Commit => {
                engine.manifest.fail();
                engine.compacting = false;
            }
            _ => {
                for e in self.taken.drain(..) {
                    let _ = engine.extents.free(e);
                }
                engine.compacting = false;
            }
        }
        self.phase = Phase::Done;
    }
}

impl Drop for Compaction {
    fn drop(&mut self) {
        debug_assert!(
            matches!(self.phase, Phase::Done | Phase::Installed),
            "a Compaction dropped without `abandon` or its end ({:?})",
            self.phase
        );
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn size_estimates_cover_sstable() {
        // The filter of `sstable` for these keys takes at most what `filter_pages` says.
        for keys in [1u64, 10, 100, 5000, 100_000] {
            let b = sstable::Builder::new(Options::new(1, keys, sstable::Crc32c::SOFTWARE)).unwrap();
            let mut sink = Vec::new();
            let mut b = b;
            b.add(&mut sink, b"k", Lookup::plain(b"v")).unwrap();
            let f = b.finish(&mut sink, 0, 0).unwrap();
            assert_eq!(u64::from(f.filter.pages), filter_pages(keys, sstable::DEFAULT_BITS_PER_KEY), "{keys}");
        }
        assert_eq!(entry_pages(10, 4100), 2);
        assert_eq!(entry_pages(10, 4000), 1);
        assert_eq!(entry_pages(10, 10), 1);
        assert!(index_pages(0, 0) >= 1);
        // An entry alone in its block, with and without an expiry, around every page edge up to three pages and with
        // each tag length: never more pages than `entry_pages` says (and at most the slack of its bound less).
        let data = vec![7u8; 3 * PAGE];
        for klen in [0usize, 1, 100, 127, 128, 300] {
            let key = vec![b'k'; klen];
            let edges = (1..=3).flat_map(|p| (p * PAGE - klen - 60)..=(p * PAGE - klen).min(3 * PAGE));
            for len in (0..200).chain(edges) {
                for expiry in [0, 1, u64::MAX] {
                    let v = Lookup::Value { data: &data[..len], expiry };
                    let mut b = Builder::new(Options::new(1, 1, sstable::Crc32c::SOFTWARE)).unwrap();
                    let mut sink = Vec::new();
                    b.add(&mut sink, &key, v).unwrap();
                    let f = b.finish(&mut sink, 0, 0).unwrap();
                    let (real, bound) = (u64::from(f.data_pages), entry_pages(klen, v.stored_len()));
                    assert!(real <= bound, "key {klen}, value {len}, expiry {expiry}: {real} pages, bound {bound}");
                    assert!(entry_pages(klen, v.stored_len() - v.stored_len().min(12)) <= real, "a loose bound");
                    assert!(u64::from(f.index.pages) <= index_pages(real, klen));
                }
            }
        }
        // Varints of 1, 3 and 4 bytes leave less than the expiry's 8 bytes of slack: a block one byte over a page edge
        // takes the page the bound has only because it counts the expiry.
        let (key, len) = (vec![b'k'; 1 << 14], 261 * PAGE + 1 - 32 - (1 << 14));
        assert!(len >= 1 << 20);
        let big = vec![7u8; len];
        let v = Lookup::Value { data: &big, expiry: 1 };
        let mut b = Builder::new(Options::new(1, 1, sstable::Crc32c::SOFTWARE)).unwrap();
        let mut sink = Vec::new();
        b.add(&mut sink, &key, v).unwrap();
        assert_eq!(b.finish(&mut sink, 0, 0).unwrap().data_pages, 262);
        assert_eq!((entry_pages(key.len(), v.stored_len()), entry_pages(key.len(), len)), (262, 261));
        // The expiry's bytes count in the bound itself, not only in its slack for varints.
        let full = PAGE - 15 - 16 - 10;
        assert_eq!(entry_pages(10, Lookup::plain(&data[..full]).stored_len()), 1);
        assert_eq!(entry_pages(10, Lookup::Value { data: &data[..full], expiry: 1 }.stored_len()), 2);
        assert_eq!(entry_pages(10, Lookup::Value { data: &data[..full - EXPIRY_BYTES], expiry: 1 }.stored_len()), 1);
    }
}
