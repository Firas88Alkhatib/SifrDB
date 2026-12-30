//! Flush: a frozen memtable's entries, sorted by the caller, become an SSTable in a fresh extent, then a manifest
//! commit adds the table and moves the checkpoint. A step machine with no I/O of its own (crate docs: the steps).
//!
//! Split flushes: when no free run outside the compaction headroom holds the table but the free pages there do (a
//! fragmented area), the flush takes the largest run and cuts the table into parts, each ending where its extent may
//! not hold the next entry (the compaction's conservative count: data, index, filter, footer), the next part in the
//! next largest run. The parts are L0 tables with disjoint key ranges and the plan's LSN range; one commit adds them
//! all (so recovery sees all or none).

use alloc::{rc::Rc, vec::Vec};

use sstable::{BuildError, Builder, EXPIRY_BYTES, Footer, Lookup, Options, PAGE, Sink};

use crate::{
    Bound, Checkpoint, Edit, Engine, Extent, Io, OwnedBound, TableEdit, TableMeta,
    manifest::CommitError,
    table::{OpenError, OpenTable, Version},
};

/// What a flush will write: the entries' count and sizes (to size the extent and the bloom filter), their LSN range,
/// and the checkpoint the commit records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushPlan {
    pub entries: u64,
    /// Bytes of all keys, and of all values (tombstones count 0; expiries not included).
    pub key_bytes: u64,
    pub value_bytes: u64,
    /// Entries with an expiry (8 more bytes each).
    pub expiring: u64,
    /// The entries' LSN range (stored in the footer; `min_lsn <= max_lsn <= checkpoint.lsn` when there are entries).
    pub min_lsn: u64,
    pub max_lsn: u64,
    /// Where recovery replays the log from once the table is in: a durable batch boundary of the log at or before
    /// the first record not in the frozen memtable (or an older table), with `lsn` the frozen memtable's last LSN.
    pub checkpoint: Checkpoint,
}

impl FlushPlan {
    /// Pages the table needs at least and at most: the extent asked for is the upper bound (data blocks of small
    /// entries are at least a third full, a large entry's block at least half; plus index, filter and footer); the
    /// unused tail goes back when the table is finished. With less room the largest free run is tried if it holds
    /// the lower bound.
    pub fn page_bounds(&self, bits_per_key: u8) -> (u64, u64) {
        let page = PAGE as u64;
        let expiry_bytes = self.expiring.saturating_mul(EXPIRY_BYTES as u64);
        let entry_bytes = self.key_bytes.saturating_add(self.value_bytes).saturating_add(expiry_bytes);
        let data_max = entry_bytes.saturating_add(24 * self.entries).div_ceil(page).saturating_mul(3).saturating_add(2);
        // One index entry per block: a separator at most the block's last key plus a byte, a handle, varints.
        let index_max = self.key_bytes.saturating_add(data_max.saturating_mul(32)).saturating_add(16).div_ceil(page);
        let blocks = self.entries.max(1).saturating_mul(u64::from(bits_per_key)).div_ceil(512).max(1);
        let filter = blocks.saturating_mul(64).saturating_add(4).div_ceil(page);
        let max = data_max.saturating_add(index_max).saturating_add(filter).saturating_add(1);
        let min = entry_bytes.div_ceil(page).max(1).saturating_add(filter).saturating_add(2);
        (min, max)
    }
}

/// Why a flush stopped. After an error the flush can only be [`abandon`](Flush::abandon)ed, except for the ones
/// that say nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushError {
    /// Another flush or commit is running (nothing changed).
    Busy,
    /// The plan is inconsistent: LSNs, or a checkpoint before the current one (nothing changed).
    Plan,
    /// The table area has no free run large enough outside the compaction headroom (`levels` module docs;
    /// nothing changed), or no larger extent for a [`restart`](Flush::restart).
    NoSpace {
        needed: u64,
        largest: u64,
    },
    /// The table outgrew its extent (the estimate was too small): call [`restart`](Flush::restart), which moves the
    /// flush to a larger extent, then add every entry again from the first.
    Outgrown,
    /// A key not above the previous one (nothing changed: add the right one).
    OutOfOrder,
    /// An entry larger than SSTables take (nothing changed).
    TooLarge,
    /// `add` while pages are staged: write them ([`io`](Flush::io)) first (nothing changed).
    Pending,
    /// The call does not fit the flush's state (e.g. `add` after `finish`).
    State,
    /// The manifest refused the commit. [`CommitError::Busy`] (a compaction's commit is in flight) and
    /// [`CommitError::Full`] (the snapshot does not fit a half: compact first) change nothing: call
    /// [`io_done`](Flush::io_done) again later to retry the commit.
    Commit(CommitError),
    /// The finished table did not decode (a bug).
    Table(OpenError),
    OutOfMemory,
}

/// The pages the builder hands over, waiting to be written.
#[derive(Debug)]
pub(crate) struct Staging {
    pub(crate) buf: Vec<u8>,
    /// Table page of `buf`'s first byte (pages before it are written).
    pub(crate) first: u64,
    /// Pages of the extent.
    pub(crate) limit: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SinkError {
    NoRoom,
    OutOfMemory,
}

impl Sink for Staging {
    type Error = SinkError;

    fn write(&mut self, pages: &[u8]) -> Result<(), SinkError> {
        let staged = (self.buf.len() + pages.len()) / PAGE;
        if self.first + staged as u64 > self.limit {
            return Err(SinkError::NoRoom);
        }
        self.buf.try_reserve(pages.len()).map_err(|_| SinkError::OutOfMemory)?;
        self.buf.extend_from_slice(pages);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Taking entries; staged pages go out as they fill.
    Building,
    /// A split flush finished a part: its last pages are staged; once written the next part starts (`io_done`).
    Cut,
    /// Writing the last staged pages (the last data block, index, filter, footer).
    Writing,
    /// The table's pages are written: flush the device's cache.
    TableFlush,
    /// The manifest commit (add table, checkpoint) is staged: its writes, then a flush.
    Commit,
    /// The manifest refused the commit for now (`Busy`, `Full`): `io_done` tries again.
    CommitWait,
    /// The table outgrew its extent: only `restart` or `abandon`.
    Outgrown,
    Done,
    /// An error after which only `abandon` is left.
    Failed,
}

/// The result of a finished flush: the table it added (`None` for an empty memtable) and the checkpoint now
/// durable. The log may reuse every sector before `checkpoint.position` (`wal::Writer::release`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushDone {
    /// The (last part's) table id.
    pub table: Option<u64>,
    /// Tables the flush added: 0 for an empty memtable, more than 1 for a split flush (module docs).
    pub tables: u32,
    pub checkpoint: Checkpoint,
}

/// A running flush ([`Engine::begin_flush`]). Feed the sorted entries with [`add`](Self::add), writing what
/// [`io`](Self::io) hands out (and calling [`io_done`](Self::io_done)) between adds; then [`finish`](Self::finish),
/// and go on with `io` and `io_done` until `io_done` returns the [`FlushDone`]. Any step may be the last before a
/// crash: until the commit is durable the manifest does not name the extent, so recovery frees it.
///
/// [`FlushError::Outgrown`] from `add` or `finish`: [`restart`](Self::restart), then add every entry again.
/// [`FlushError::Commit`] with `Busy` or `Full` from `finish` or `io_done`: call `io_done` again later (while `io`
/// gives `None`).
///
/// A flush ends with `io_done`'s [`FlushDone`] or with [`abandon`](Self::abandon); dropped any other way it leaves
/// the engine busy and its extent allocated until a restart. Debug builds assert this on drop.
#[derive(Debug)]
pub struct Flush {
    id: u64,
    plan: FlushPlan,
    /// The extent (empty when the memtable is: nothing is written).
    extent: Extent,
    builder: Option<Builder>,
    sink: Staging,
    phase: Phase,
    /// The bound of the first key (cut to `MAX_BOUND`), set by the first `add`; the last key's comes from the
    /// table's index at `finish`.
    smallest: OwnedBound,
    table: Option<Rc<OpenTable>>,
    /// The table list with the table in, built before the commit so installing it cannot fail.
    next: Option<Version>,
    /// Restarts into a larger extent so far.
    restarts: u32,
    /// A split flush (module docs): its finished parts (written, not committed), and what `fits` needs of the
    /// current one.
    split: Option<Split>,
    /// The footer of the part a split flush just finished (`Phase::Cut`).
    cut_footer: Option<Footer>,
    /// The flush began with the compaction headroom off (the caller let it into the headroom): its later parts
    /// may use it too.
    in_headroom: bool,
}

/// A split flush's state (module docs).
#[derive(Debug)]
struct Split {
    parts: Vec<Rc<OpenTable>>,
    /// Entries added so far (the next part's filter is sized for the rest).
    added: u64,
    /// The longest key, the pages a block of the last entry may still take, the filter's pages (as `Output::fits`).
    max_key: usize,
    open_block: u64,
    filter_pages: u64,
}

/// Pages of an entry's block if it is alone in one: three varints (a tag is at most 5 bytes), `key` bytes, `stored`
/// bytes ([`Lookup::stored_len`]: the value and its expiry), a restart, the trailer. Never less than `sstable`
/// writes.
pub(crate) fn entry_pages(key: usize, stored: usize) -> u64 {
    (15 + key + stored + 4 + 12).div_ceil(PAGE) as u64
}

/// Pages of a filter for `keys` keys at `bits` bits per key (as `sstable` sizes it).
pub(crate) fn filter_pages(keys: u64, bits: u8) -> u64 {
    let blocks = keys.saturating_mul(u64::from(bits)).div_ceil(512).max(1);
    blocks.saturating_mul(64).saturating_add(4).div_ceil(PAGE as u64)
}

/// Pages of an index over at most `data` data pages whose keys are at most `max_key` bytes.
pub(crate) fn index_pages(data: u64, max_key: usize) -> u64 {
    // One entry per block (a block is at least a page): separator of at most the key plus a byte, three varints, a
    // handle of two varints (never an expiry), a restart; then the trailer.
    data.saturating_mul(max_key as u64 + 1 + 15 + 10 + 4).saturating_add(12).div_ceil(PAGE as u64).max(1)
}

/// The fewest pages a split part needs: one small entry's block and an open one, an index, a filter, a footer.
const MIN_PART: u64 = 8;

/// Copies the bound of `key` into `b` (its buffer reserved for `MAX_BOUND` bytes).
pub(crate) fn set_bound(b: &mut OwnedBound, key: &[u8]) {
    let bound = Bound::of(key);
    b.key.clear();
    b.key.extend_from_slice(bound.key);
    b.truncated = bound.truncated;
}

impl Engine {
    /// Starts a flush of `plan.entries` entries: allocates its extent and the table's builder.
    pub fn begin_flush(&mut self, plan: FlushPlan) -> Result<Flush, FlushError> {
        if self.manifest.is_poisoned() {
            return Err(FlushError::Commit(CommitError::Poisoned));
        }
        if self.busy {
            return Err(FlushError::Busy);
        }
        let cur = self.checkpoint();
        let cp = plan.checkpoint;
        let lsns_ok = plan.entries == 0 || (plan.min_lsn <= plan.max_lsn && plan.max_lsn <= cp.lsn);
        if !cp.is_consistent() || cp.position.seq < cur.position.seq || cp.lsn < cur.lsn || !lsns_ok {
            return Err(FlushError::Plan);
        }
        self.reclaim();
        let id = self.next_id.max(self.manifest.state().next_table_id);
        let mut smallest = OwnedBound::default();
        smallest.key.try_reserve_exact(crate::MAX_BOUND).map_err(|_| FlushError::OutOfMemory)?;
        let mut split = None;
        let (extent, builder) = if plan.entries == 0 {
            (Extent { page: 0, pages: 0 }, None)
        } else {
            let c = self.cfg;
            let opts = Options {
                table_id: id,
                hash_seed: c.hash_seed,
                expected_keys: plan.entries,
                bits_per_key: c.bits_per_key,
                restart_interval: c.restart_interval,
                crc: c.crc,
            };
            let (min, max) = plan.page_bounds(c.bits_per_key);
            match self.flush_extent(min, max, max) {
                Ok(e) => {
                    let Ok(builder) = Builder::new(opts) else {
                        let _ = self.extents.free(e);
                        return Err(FlushError::OutOfMemory);
                    };
                    (e, Some(builder))
                }
                // A fragmented area: split the table over several runs (module docs).
                Err(FlushError::NoSpace { needed, largest }) => {
                    let room = self.room_outside_headroom(min);
                    if room < min || largest < MIN_PART {
                        return Err(FlushError::NoSpace { needed, largest });
                    }
                    let mut parts = Vec::new();
                    parts.try_reserve(4).map_err(|_| FlushError::OutOfMemory)?;
                    let e = self.extents.alloc(largest).ok_or(FlushError::State)?;
                    let expected = part_keys(plan.entries, e.pages, min);
                    let opts = Options { expected_keys: expected, ..opts };
                    let Ok(builder) = Builder::new(opts) else {
                        let _ = self.extents.free(e);
                        return Err(FlushError::OutOfMemory);
                    };
                    let filter_pages = filter_pages(expected, c.bits_per_key);
                    split = Some(Split { parts, added: 0, max_key: 0, open_block: 0, filter_pages });
                    (e, Some(builder))
                }
                Err(e) => return Err(e),
            }
        };
        self.next_id = id + 1;
        self.busy = true;
        let sink = Staging { buf: Vec::new(), first: 0, limit: extent.pages };
        let phase = Phase::Building;
        Ok(Flush {
            id,
            plan,
            extent,
            builder,
            sink,
            phase,
            smallest,
            table: None,
            next: None,
            restarts: 0,
            split,
            cut_footer: None,
            in_headroom: !self.levels.headroom,
        })
    }

    /// Free pages outside the compaction headroom (for a flush of at least `min` pages).
    fn room_outside_headroom(&self, min: u64) -> u64 {
        let reserve = crate::levels::reserve(&self.levels, &self.version, self.cfg.layout.table_pages(), min);
        self.extents.free_pages().saturating_sub(reserve)
    }

    /// Allocates a flush's extent of `want` pages (at least `min`, at most `max`), outside the compaction headroom:
    /// `want` if a run holds it, else the largest run if it holds `min`.
    fn flush_extent(&mut self, min: u64, want: u64, max: u64) -> Result<Extent, FlushError> {
        let room = self.room_outside_headroom(min);
        let largest = self.extents.largest_free().min(room);
        if largest < min {
            return Err(FlushError::NoSpace { needed: min, largest });
        }
        let want = want.clamp(min, max.max(min)).min(room);
        match self.extents.alloc(want) {
            Some(e) => Ok(e),
            None => self.extents.alloc(largest).ok_or(FlushError::State),
        }
    }
}

/// Keys a part in an extent of `pages` is sized for, of a flush of `entries` entries needing at least `min` pages
/// in one table (its share, and a little more: a filter too small only raises the false-positive rate).
fn part_keys(entries: u64, pages: u64, min: u64) -> u64 {
    (entries.saturating_mul(pages) / min.max(1)).saturating_mul(5).div_ceil(4).clamp(1, entries.max(1))
}

impl Flush {
    /// Whether this flush is split into parts (module docs), and the parts finished so far.
    pub fn parts(&self) -> Option<usize> {
        self.split.as_ref().map(|s| s.parts.len())
    }

    /// The id the table gets.
    pub fn table_id(&self) -> u64 {
        self.id
    }

    /// The extent the table is written into (its tail is given back at `finish`); a split flush's current part's.
    pub fn extent(&self) -> Extent {
        self.extent
    }

    /// Pages of every extent the flush holds: the table's, or a split flush's parts and current part.
    pub fn pages(&self) -> u64 {
        let parts = self.split.as_ref().map_or(0, |s| s.parts.iter().map(|t| t.meta.extent.pages).sum());
        parts + self.extent.pages
    }

    /// Adds the next entry (keys strictly ascending). May stage pages: write them before the next `add`.
    pub fn add(&mut self, key: &[u8], value: Lookup<'_>) -> Result<(), FlushError> {
        if self.phase != Phase::Building {
            return Err(FlushError::State);
        }
        if !self.sink.buf.is_empty() {
            return Err(FlushError::Pending);
        }
        let stored = value.stored_len();
        if let (Some(sp), Some(b)) = (self.split.as_ref(), self.builder.as_ref())
            && b.entries() == 0
        {
            // A part's first entry: its run must hold it alone.
            let data = entry_pages(key.len(), stored) + sstable::MAX_SMALL_PAGES as u64;
            let needed = data + index_pages(data, key.len()) + sp.filter_pages + 1;
            if needed >= self.extent.pages {
                self.phase = Phase::Failed;
                return Err(FlushError::NoSpace { needed: needed + 1, largest: self.extent.pages });
            }
        }
        if let (Some(sp), Some(b)) = (self.split.as_ref(), self.builder.as_ref())
            && b.entries() > 0
        {
            let data = u64::from(b.pages_written()) + sp.open_block + entry_pages(key.len(), stored);
            let index = index_pages(data, sp.max_key.max(key.len()));
            if data + index + sp.filter_pages >= self.extent.pages {
                // The part ends here: its last pages are staged, and once written (`io_done`) the next part
                // starts; then this entry is added again.
                let Some(b) = self.builder.as_mut() else { return Err(FlushError::State) };
                match b.finish(&mut self.sink, self.plan.min_lsn, self.plan.max_lsn) {
                    Ok(f) => {
                        self.builder = None;
                        self.cut_footer = Some(f);
                        self.phase = Phase::Cut;
                        return Err(FlushError::Pending);
                    }
                    Err(BuildError::Sink(SinkError::OutOfMemory) | BuildError::OutOfMemory) => {
                        self.phase = Phase::Failed;
                        return Err(FlushError::OutOfMemory);
                    }
                    // The count above said it fits: anything else is a bug.
                    Err(_) => {
                        self.phase = Phase::Failed;
                        return Err(FlushError::State);
                    }
                }
            }
        }
        let Some(b) = self.builder.as_mut() else { return Err(FlushError::State) };
        let first = b.entries() == 0;
        match b.add(&mut self.sink, key, value) {
            Ok(()) => {}
            Err(BuildError::OutOfOrder) => return Err(FlushError::OutOfOrder),
            Err(BuildError::TooLarge) => return Err(FlushError::TooLarge),
            Err(BuildError::OutOfMemory) => return Err(FlushError::OutOfMemory),
            Err(BuildError::Sink(SinkError::NoRoom)) => {
                self.phase = Phase::Outgrown;
                return Err(FlushError::Outgrown);
            }
            Err(BuildError::TableFull) => {
                self.phase = Phase::Failed;
                return Err(FlushError::TooLarge);
            }
            Err(_) => {
                self.phase = Phase::Failed;
                return Err(FlushError::OutOfMemory);
            }
        }
        if first {
            set_bound(&mut self.smallest, key);
        }
        if let Some(sp) = self.split.as_mut() {
            sp.added += 1;
            sp.max_key = sp.max_key.max(key.len());
            let pages = entry_pages(key.len(), stored);
            sp.open_block = if pages > 1 { pages } else { sstable::MAX_SMALL_PAGES as u64 };
        }
        Ok(())
    }

    /// After [`FlushError::Outgrown`]: gives the extent back (nothing on disk names it) and starts over in one at
    /// least twice as large (at least the plan's upper bound), with a fresh builder; add every entry again from the
    /// first. [`FlushError::NoSpace`] if no run outside the headroom holds it (the flush can then only be abandoned).
    pub fn restart(&mut self, engine: &mut Engine) -> Result<(), FlushError> {
        if self.phase != Phase::Outgrown {
            return Err(FlushError::State);
        }
        // A split flush cuts its parts before they outgrow their extents (never here): no larger run is left.
        if self.split.is_some() {
            self.phase = Phase::Failed;
            return Err(FlushError::NoSpace { needed: self.extent.pages + 1, largest: self.extent.pages });
        }
        let c = engine.cfg;
        let mut opts = Options {
            table_id: self.id,
            hash_seed: c.hash_seed,
            expected_keys: self.plan.entries,
            bits_per_key: c.bits_per_key,
            restart_interval: c.restart_interval,
            crc: c.crc,
        };
        self.in_headroom |= !engine.levels.headroom;
        let old = self.extent;
        let _ = engine.extents.free(old);
        self.extent.pages = 0;
        let (_, max) = self.plan.page_bounds(c.bits_per_key);
        let want = old.pages.saturating_mul(2).max(max);
        let extent = match engine.flush_extent(old.pages + 1, want, want) {
            Ok(e) => e,
            // No run holds it, the free pages do: split it (module docs), from the first entry again.
            Err(FlushError::NoSpace { needed, largest })
                if largest >= MIN_PART && engine.room_outside_headroom(needed) >= needed =>
            {
                let e = engine.extents.alloc(largest).ok_or(FlushError::State)?;
                let expected = part_keys(self.plan.entries, e.pages, needed);
                opts.expected_keys = expected;
                let mut parts = Vec::new();
                if parts.try_reserve(4).is_err() {
                    let _ = engine.extents.free(e);
                    self.phase = Phase::Failed;
                    return Err(FlushError::OutOfMemory);
                }
                let filter_pages = filter_pages(expected, c.bits_per_key);
                self.split = Some(Split { parts, added: 0, max_key: 0, open_block: 0, filter_pages });
                e
            }
            Err(e) => {
                self.phase = Phase::Failed;
                return Err(e);
            }
        };
        let Ok(builder) = Builder::new(opts) else {
            let _ = engine.extents.free(extent);
            self.phase = Phase::Failed;
            return Err(FlushError::OutOfMemory);
        };
        self.extent = extent;
        self.builder = Some(builder);
        self.sink = Staging { buf: Vec::new(), first: 0, limit: extent.pages };
        self.smallest.key.clear();
        self.restarts += 1;
        self.phase = Phase::Building;
        Ok(())
    }

    /// Restarts into a larger extent so far.
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// No more entries: writes the table's last pages (stage), gives the extent's unused tail back, and prepares
    /// the commit. With no entries added nothing is written and the commit only moves the checkpoint.
    pub fn finish(&mut self, engine: &mut Engine) -> Result<(), FlushError> {
        if self.phase != Phase::Building || !self.sink.buf.is_empty() {
            return Err(if self.phase == Phase::Building { FlushError::Pending } else { FlushError::State });
        }
        let empty = self.builder.as_ref().is_none_or(|b| b.entries() == 0);
        if empty {
            self.builder = None;
            if self.extent.pages > 0 {
                let _ = engine.extents.free(self.extent);
                self.extent.pages = 0;
            }
            return self.stage_commit(engine);
        }
        let Some(b) = self.builder.as_mut() else { return Err(FlushError::State) };
        let footer = match b.finish(&mut self.sink, self.plan.min_lsn, self.plan.max_lsn) {
            Ok(f) => f,
            Err(BuildError::Sink(SinkError::NoRoom)) => {
                self.phase = Phase::Outgrown;
                return Err(FlushError::Outgrown);
            }
            Err(BuildError::TableFull) => {
                self.phase = Phase::Failed;
                return Err(FlushError::TooLarge);
            }
            Err(_) => {
                self.phase = Phase::Failed;
                return Err(FlushError::OutOfMemory);
            }
        };
        self.builder = None;
        let table = self.open(engine, &footer).inspect_err(|_| self.phase = Phase::Failed)?;
        // The pages past the table were never written to: give them back now.
        let pages = u64::from(footer.total_pages);
        self.extent = engine.extents.shrink(self.extent, pages).map_err(|_| FlushError::State)?;
        self.sink.limit = pages;
        self.table = Some(Rc::new(table));
        self.phase = Phase::Writing;
        Ok(())
    }

    /// Opens the finished table from its staged pages.
    fn open(&self, engine: &Engine, footer: &Footer) -> Result<OpenTable, FlushError> {
        open_staged(engine, &self.sink, footer, self.id, 0, self.extent.page, &self.smallest)
    }

    fn stage_commit(&mut self, engine: &mut Engine) -> Result<(), FlushError> {
        let cp = Edit::Checkpoint(self.plan.checkpoint);
        let parts: &[Rc<OpenTable>] = self.split.as_ref().map_or(&[], |s| &s.parts);
        let r = if self.table.is_none() && parts.is_empty() {
            engine.stage(&[cp])
        } else {
            // Every table of the flush (a split flush's parts first) in one commit.
            let tables = || parts.iter().chain(self.table.iter());
            let mut next = None;
            for t in tables() {
                next = next.as_ref().unwrap_or(&*engine.version).with(t.clone());
                if next.is_none() {
                    break;
                }
            }
            let mut edits = Vec::new();
            match next {
                Some(v) if edits.try_reserve_exact(parts.len() + 3).is_ok() => {
                    self.next = Some(v);
                    edits.push(Edit::NextTableId((self.id + 1).max(engine.manifest.state().next_table_id)));
                    edits.extend(tables().map(|t| Edit::AddTable(t.meta().as_edit())));
                    edits.push(cp);
                    engine.stage(&edits)
                }
                _ => Err(CommitError::OutOfMemory),
            }
        };
        match r {
            Ok(()) => {
                self.phase = Phase::Commit;
                Ok(())
            }
            Err(e @ (CommitError::Busy | CommitError::Full)) => {
                // Nothing changed: `io_done` tries again.
                self.next = None;
                self.phase = Phase::CommitWait;
                Err(FlushError::Commit(e))
            }
            Err(e) => {
                // Nothing of the commit was written: abandoning frees the extent.
                self.phase = Phase::Failed;
                Err(FlushError::Commit(e))
            }
        }
    }

    /// The next I/O to do, `None` when there is none now (while building: add the next entry or finish; after the
    /// end: done).
    pub fn io<'a>(&'a self, engine: &'a Engine) -> Option<Io<'a>> {
        match self.phase {
            Phase::Building | Phase::Writing | Phase::Cut if !self.sink.buf.is_empty() => {
                let page = self.extent.page + self.sink.first;
                let l = &engine.cfg.layout;
                Some(Io::Write { lba: l.tables.start + page * l.blocks_per_page(), bytes: &self.sink.buf })
            }
            Phase::TableFlush => Some(Io::Flush),
            Phase::Commit => engine.manifest.io(),
            _ => None,
        }
    }

    /// The I/O [`io`](Self::io) gave is done. Returns the result once the commit is durable.
    pub fn io_done(&mut self, engine: &mut Engine) -> Result<Option<FlushDone>, FlushError> {
        match self.phase {
            Phase::Cut if !self.sink.buf.is_empty() => {
                let r = self.next_part(engine);
                if r.is_err() {
                    self.phase = Phase::Failed;
                }
                r.map(|()| None)
            }
            Phase::Building | Phase::Writing if !self.sink.buf.is_empty() => {
                self.sink.first += (self.sink.buf.len() / PAGE) as u64;
                self.sink.buf.clear();
                if self.phase == Phase::Writing {
                    self.sink.buf.shrink_to_fit();
                    self.phase = Phase::TableFlush;
                }
                Ok(None)
            }
            Phase::TableFlush | Phase::CommitWait => self.stage_commit(engine).map(|()| None),
            Phase::Commit => {
                if !engine.manifest.io_done() {
                    return Ok(None);
                }
                self.phase = Phase::Done;
                engine.busy = false;
                self.table = None;
                if let Some(v) = self.next.take() {
                    engine.version = Rc::new(v);
                }
                let parts = self.split.take().map_or(Vec::new(), |s| s.parts);
                let table = (self.extent.pages > 0).then_some(self.id).or(parts.last().map(|t| t.meta.id));
                let tables = parts.len() as u32 + u32::from(self.extent.pages > 0);
                Ok(Some(FlushDone { table, tables, checkpoint: self.plan.checkpoint }))
            }
            _ => Err(FlushError::State),
        }
    }

    /// Gives up the flush. Before its commit is staged the extent goes back (the manifest never named it). Once the
    /// commit is staged its writes may have reached the disk: the engine refuses further commits until a restart
    /// recovers the manifest, and the extent stays in use.
    pub fn abandon(mut self, engine: &mut Engine) {
        match self.phase {
            Phase::Done => {}
            Phase::Commit => {
                engine.manifest.fail();
                engine.busy = false;
            }
            _ => {
                if self.extent.pages > 0 {
                    let _ = engine.extents.free(self.extent);
                }
                // A split flush's finished parts: written, never named.
                for t in self.split.take().iter().flat_map(|s| s.parts.iter()) {
                    let _ = engine.extents.free(t.meta.extent);
                }
                engine.busy = false;
            }
        }
        self.phase = Phase::Done;
    }

    /// A split flush's part is written (`Phase::Cut`): opens it from its staged pages, gives its extent's tail back,
    /// and starts the next part in the largest free run outside the headroom (module docs).
    fn next_part(&mut self, engine: &mut Engine) -> Result<(), FlushError> {
        let footer = self.cut_footer.take().ok_or(FlushError::State)?;
        let table = open_staged(engine, &self.sink, &footer, self.id, 0, self.extent.page, &self.smallest)?;
        let Some(sp) = self.split.as_mut() else { return Err(FlushError::State) };
        sp.parts.try_reserve(1).map_err(|_| FlushError::OutOfMemory)?;
        let pages = u64::from(footer.total_pages);
        let kept = engine.extents.shrink(self.extent, pages).map_err(|_| FlushError::State)?;
        sp.parts.push(Rc::new(table));
        debug_assert_eq!(kept.pages, pages);
        self.extent.pages = 0;
        // The next part: the largest run outside the headroom.
        let c = engine.cfg;
        let (min, _) = self.plan.page_bounds(c.bits_per_key);
        let rest = self.plan.entries.saturating_sub(sp.added).max(1);
        let room = if self.in_headroom { engine.extents.free_pages() } else { engine.room_outside_headroom(MIN_PART) };
        let largest = engine.extents.largest_free().min(room);
        if largest < MIN_PART {
            return Err(FlushError::NoSpace { needed: MIN_PART, largest });
        }
        let rest_min = (min.saturating_mul(rest) / self.plan.entries.max(1)).max(1);
        // The whole run (its unused tail goes back when the part ends): the next entry's size is not known here.
        let extent = engine.extents.alloc(largest).ok_or(FlushError::State)?;
        let expected = part_keys(rest, extent.pages, rest_min);
        let id = engine.next_id.max(engine.manifest.state().next_table_id);
        let opts = Options {
            table_id: id,
            hash_seed: c.hash_seed,
            expected_keys: expected,
            bits_per_key: c.bits_per_key,
            restart_interval: c.restart_interval,
            crc: c.crc,
        };
        let Ok(builder) = Builder::new(opts) else {
            let _ = engine.extents.free(extent);
            return Err(FlushError::OutOfMemory);
        };
        engine.next_id = id + 1;
        self.id = id;
        self.extent = extent;
        self.builder = Some(builder);
        self.smallest.key.clear();
        let mut buf = core::mem::take(&mut self.sink.buf);
        buf.clear();
        self.sink = Staging { buf, first: 0, limit: extent.pages };
        sp.max_key = 0;
        sp.open_block = 0;
        sp.filter_pages = filter_pages(expected, c.bits_per_key);
        self.phase = Phase::Building;
        Ok(())
    }
}

/// Opens a table just built from its staged index, filter and footer pages (a check of what was built, and the
/// in-memory index and filter reads use): table `id` of `level` at `page` of the table area, its first key's bound
/// `smallest`.
pub(crate) fn open_staged(
    engine: &Engine,
    sink: &Staging,
    footer: &Footer,
    id: u64,
    level: u8,
    page: u64,
    smallest: &OwnedBound,
) -> Result<OpenTable, FlushError> {
    let buf = &sink.buf;
    let part = |h: sstable::BlockHandle| {
        let start = (u64::from(h.page).checked_sub(sink.first)? as usize).checked_mul(PAGE)?;
        buf.get(start..start + h.pages as usize * PAGE)
    };
    let (index, filter, foot) = match (part(footer.index), part(footer.filter), part(footer.handle())) {
        (Some(i), Some(f), Some(p)) => (i, f, p),
        _ => return Err(FlushError::State),
    };
    let crc = u32::from_le_bytes([foot[PAGE - 4], foot[PAGE - 3], foot[PAGE - 2], foot[PAGE - 1]]);
    // The index's last separator is exactly the table's last key.
    let last = sstable::Index::parse(footer, index).and_then(|i| i.largest()).map_err(|_| FlushError::State)?;
    let mut largest = OwnedBound::default();
    largest.key.try_reserve_exact(crate::MAX_BOUND).map_err(|_| FlushError::OutOfMemory)?;
    set_bound(&mut largest, last);
    let edit = TableEdit {
        id,
        level,
        extent: Extent { page, pages: u64::from(footer.total_pages) },
        entries: footer.entries,
        tombstones: footer.tombstones,
        min_lsn: footer.min_lsn,
        max_lsn: footer.max_lsn,
        expiring: footer.expiring,
        min_expiry: footer.min_expiry,
        max_expiry: footer.max_expiry,
        footer_crc: crc,
        smallest: smallest.as_bound(),
        largest: largest.as_bound(),
    };
    let meta = TableMeta::from_edit(&edit).ok_or(FlushError::OutOfMemory)?;
    OpenTable::open(engine.cfg.crc, meta, foot, index, filter).map_err(FlushError::Table)
}

impl Drop for Flush {
    fn drop(&mut self) {
        debug_assert!(self.phase == Phase::Done, "a Flush dropped without `abandon` or its end ({:?})", self.phase);
    }
}
