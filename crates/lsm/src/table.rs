//! Open tables (their index and filter decoded in memory), the table list a read sees, and the I/O-free [`Get`].

use alloc::{rc::Rc, vec::Vec};
use core::{cell::Cell, cmp::Ordering, mem::size_of};

use crc32c::Crc32c;
use sstable::{Block, BlockHandle, Filter, Footer, Index, Lookup, PAGE};

use crate::{BlockCache, TableMeta, edit::Extent};

/// A table's index held in memory: separators back to back, their ends, and the block handles. Built once from
/// [`sstable::Index`] (which checked it), searched with no decoding.
#[derive(Debug)]
pub(crate) struct OwnedIndex {
    keys: Vec<u8>,
    ends: Vec<u32>,
    pub(crate) handles: Vec<BlockHandle>,
}

impl OwnedIndex {
    fn new(index: &Index<'_>) -> Result<Self, OpenError> {
        let n = index.len();
        let (mut keys, mut ends, mut handles) = (Vec::new(), Vec::new(), Vec::new());
        ends.try_reserve_exact(n).map_err(|_| OpenError::OutOfMemory)?;
        handles.try_reserve_exact(n).map_err(|_| OpenError::OutOfMemory)?;
        let mut bytes = 0usize;
        for i in 0..n {
            bytes += index.entry(i).map_err(OpenError::Table)?.0.len();
        }
        keys.try_reserve_exact(bytes).map_err(|_| OpenError::OutOfMemory)?;
        for i in 0..n {
            let (sep, h) = index.entry(i).map_err(OpenError::Table)?;
            keys.extend_from_slice(sep);
            let end = u32::try_from(keys.len()).map_err(|_| OpenError::OutOfMemory)?;
            ends.push(end);
            handles.push(h);
        }
        Ok(OwnedIndex { keys, ends, handles })
    }

    fn key(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.keys[start..self.ends[i] as usize]
    }

    /// The position of the only block that can hold `key`: the first whose separator is `>= key` (the block count
    /// when `key` is above the table's largest key).
    pub(crate) fn find(&self, key: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.handles.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The handle of the only block that can hold `key`: the first whose separator is `>= key`.
    fn locate(&self, key: &[u8]) -> Option<BlockHandle> {
        self.handles.get(self.find(key)).copied()
    }

    /// The table's largest key exactly: the last separator is the last key (`sstable`'s index). `None` for a table
    /// without blocks.
    pub(crate) fn largest(&self) -> Option<&[u8]> {
        self.handles.len().checked_sub(1).map(|i| self.key(i))
    }

    fn memory(&self) -> usize {
        self.keys.capacity() + self.ends.capacity() * 4 + self.handles.capacity() * size_of::<BlockHandle>()
    }
}

/// Why a table could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// A part failed to decode (CRC, structure).
    Table(sstable::Error),
    /// The footer on disk is not the table the manifest names (id, size, counts, LSNs, expiry range or footer CRC
    /// differ).
    Mismatch,
    OutOfMemory,
}

/// A table a read can use: its manifest entry, footer, decoded index and filter bytes.
#[derive(Debug)]
pub struct OpenTable {
    pub(crate) meta: TableMeta,
    footer: Footer,
    pub(crate) index: OwnedIndex,
    /// The filter's pages (CRC checked at open).
    filter: Vec<u8>,
    /// A shadow-mode cleanup ran to its end against this table (`compact` module docs, "Baseline"): none of its
    /// entries is a new delete for the next one, whenever they expire. In memory only, set and cleared by the engine
    /// where commits are installed; it lives and dies with the table (an `Rc<OpenTable>` never leaves its core).
    pub(crate) cleaned: Cell<bool>,
    /// This table was above the bottom level when the shadow-mode cleanup that runs now, or the one abandoned last,
    /// began from its first range: every range the pass (resumed or not) did, it did against this table, so its end
    /// may flag it. A table that came in while the pass ran, or while it lay abandoned, is a new `Rc` without it.
    pub(crate) in_pass: Cell<bool>,
}

impl OpenTable {
    /// Opens a table from its footer page, index pages and filter pages, checking each against `meta` and its CRC.
    pub fn open(crc: Crc32c, meta: TableMeta, footer: &[u8], index: &[u8], filter: &[u8]) -> Result<Self, OpenError> {
        let f = Footer::decode(crc, footer).map_err(OpenError::Table)?;
        let stored = footer.get(PAGE - 4..).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        if f.table_id != meta.id
            || u64::from(f.total_pages) != meta.extent.pages
            || f.entries != meta.entries
            || f.tombstones != meta.tombstones
            || f.min_lsn != meta.min_lsn
            || f.max_lsn != meta.max_lsn
            || (f.expiring, f.min_expiry, f.max_expiry) != (meta.expiring, meta.min_expiry, meta.max_expiry)
            || stored != Some(meta.footer_crc)
        {
            return Err(OpenError::Mismatch);
        }
        let idx = Index::decode(crc, &f, index).map_err(OpenError::Table)?;
        Filter::decode(crc, &f, filter).map_err(OpenError::Table)?;
        let index = OwnedIndex::new(&idx)?;
        let mut bits = Vec::new();
        bits.try_reserve_exact(filter.len()).map_err(|_| OpenError::OutOfMemory)?;
        bits.extend_from_slice(filter);
        Ok(OpenTable { meta, footer: f, index, filter: bits, cleaned: Cell::new(false), in_pass: Cell::new(false) })
    }

    pub fn meta(&self) -> &TableMeta {
        &self.meta
    }

    pub fn footer(&self) -> &Footer {
        &self.footer
    }

    pub fn id(&self) -> u64 {
        self.meta.id
    }

    pub fn extent(&self) -> Extent {
        self.meta.extent
    }

    /// Whether a shadow-mode cleanup ran to its end against this table (`compact` module docs, "Baseline"; tests and
    /// diagnostics).
    pub fn is_cleaned(&self) -> bool {
        self.cleaned.get()
    }

    fn filter(&self) -> Option<Filter<'_>> {
        Filter::parse(&self.footer, &self.filter).ok()
    }

    /// Bytes of memory it holds (index, filter, the struct).
    pub fn memory(&self) -> usize {
        self.index.memory() + self.filter.capacity() + size_of::<Self>()
    }
}

/// Levels: L0 and `1..=MAX_LEVEL`.
pub const LEVELS: usize = crate::MAX_LEVEL as usize + 1;

/// Orders bounds as keys, a cut bound after the uncut one of the same bytes (it stands for longer keys).
fn bound_cmp(a: &crate::OwnedBound, b: &crate::OwnedBound) -> Ordering {
    a.key.cmp(&b.key).then(a.truncated.cmp(&b.truncated))
}

/// Read order: by level; L0 newest (highest id) first; deeper levels by smallest bound, then largest bound, then id.
pub(crate) fn read_order(a: &TableMeta, b: &TableMeta) -> Ordering {
    a.level.cmp(&b.level).then_with(|| {
        if a.level == 0 {
            b.id.cmp(&a.id)
        } else {
            bound_cmp(&a.smallest, &b.smallest).then_with(|| bound_cmp(&a.largest, &b.largest)).then(a.id.cmp(&b.id))
        }
    })
}

/// The tables a read sees, in read order: L0 newest first (flushes overlap), then each deeper level sorted by key
/// (its tables do not overlap: a key is in at most one of them). Immutable: a flush, a compaction or a removal
/// installs a new one, and a [`Get`] keeps the one it started with.
///
/// Bounds are cut to [`MAX_BOUND`](crate::MAX_BOUND) bytes, so neighbours in a level may look as if they overlap (both
/// cut to the same 256 bytes); lookups in a level take every table whose bounds may hold the key.
#[derive(Debug)]
pub struct Version {
    pub(crate) crc: Crc32c,
    /// First block of the table area and blocks per page.
    pub(crate) area: u64,
    pub(crate) bpp: u64,
    pub(crate) tables: Vec<Rc<OpenTable>>,
    /// Level `l`'s tables are `tables[starts[l]..starts[l + 1]]`.
    pub(crate) starts: [usize; LEVELS + 1],
}

impl Version {
    /// A version of `tables` in any order (sorted here).
    pub(crate) fn new(crc: Crc32c, area: u64, bpp: u64, mut tables: Vec<Rc<OpenTable>>) -> Version {
        tables.sort_by(|a, b| read_order(&a.meta, &b.meta));
        let mut v = Version { crc, area, bpp, tables, starts: [0; LEVELS + 1] };
        v.index_levels();
        v
    }

    fn index_levels(&mut self) {
        for l in 0..=LEVELS {
            self.starts[l] = self.tables.partition_point(|t| usize::from(t.meta.level) < l);
        }
    }

    pub fn tables(&self) -> &[Rc<OpenTable>] {
        &self.tables
    }

    /// The tables of level `level` in read order (empty past [`MAX_LEVEL`](crate::MAX_LEVEL)).
    pub fn level(&self, level: usize) -> &[Rc<OpenTable>] {
        if level >= LEVELS { &[] } else { &self.tables[self.starts[level]..self.starts[level + 1]] }
    }

    /// The deepest level below L0 that holds tables (a cleanup's *bottom* level), `None` if none does.
    pub fn bottom(&self) -> Option<usize> {
        (1..LEVELS).rev().find(|&l| self.starts[l] < self.starts[l + 1])
    }

    /// Pages of level `level`'s tables.
    pub fn level_pages(&self, level: usize) -> u64 {
        self.level(level).iter().map(|t| t.meta.extent.pages).sum()
    }

    /// Bytes of memory the open tables hold (their indexes and filters).
    pub fn memory(&self) -> usize {
        self.tables.iter().map(|t| t.memory()).sum::<usize>() + self.tables.capacity() * size_of::<Rc<OpenTable>>()
    }

    /// The same tables plus `t`, in read order. A copy of the list of `Rc`s (reads in flight keep the old one):
    /// `O(n)`, a flush's new table goes first.
    pub(crate) fn with(&self, t: Rc<OpenTable>) -> Option<Version> {
        let at = self.tables.partition_point(|x| read_order(&x.meta, &t.meta) == Ordering::Less);
        let mut tables = Vec::new();
        tables.try_reserve_exact(self.tables.len() + 1).ok()?;
        tables.extend(self.tables[..at].iter().cloned());
        tables.push(t);
        tables.extend(self.tables[at..].iter().cloned());
        let mut v = Version { tables, ..*self };
        v.index_levels();
        Some(v)
    }

    /// The same tables without those `drop` names and with `add` (a compaction's commit). `O(n log n)`.
    pub(crate) fn replace(&self, drop: &[u64], add: &[Rc<OpenTable>]) -> Option<Version> {
        let mut tables = Vec::new();
        tables.try_reserve_exact(self.tables.len() + add.len()).ok()?;
        tables.extend(self.tables.iter().filter(|t| !drop.contains(&t.id())).cloned());
        tables.extend(add.iter().cloned());
        Some(Version::new(self.crc, self.area, self.bpp, tables))
    }

    /// The same tables without those `drop` names.
    pub(crate) fn without(&self, drop: &[u64]) -> Option<Version> {
        self.replace(drop, &[])
    }

    /// Data blocks of table `t` (in read order), 0 if there is no such table. With [`block_read`](Self::block_read)
    /// and [`for_each_entry`](Self::for_each_entry), a full scan of a table (`crates/kv`'s merge scan: DBSIZE, KEYS).
    pub fn blocks(&self, t: usize) -> usize {
        self.tables.get(t).map_or(0, |t| t.index.handles.len())
    }

    /// Where block `b` of table `t` lies: `(lba, blocks)` as in [`GetStep::Read`].
    pub fn block_read(&self, t: usize, b: usize) -> Option<(u64, u64)> {
        let table = self.tables.get(t)?;
        let h = table.index.handles.get(b)?;
        let page = table.meta.extent.page + u64::from(h.page);
        Some((self.area + page * self.bpp, u64::from(h.pages) * self.bpp))
    }

    /// Decodes block `b` of table `t` from `bytes` (what [`block_read`](Self::block_read) named; CRC checked) and
    /// calls `f` with every entry, in key order.
    pub fn for_each_entry(
        &self,
        t: usize,
        b: usize,
        bytes: &[u8],
        mut f: impl FnMut(&[u8], Lookup<'_>),
    ) -> Result<(), GetError> {
        let table = self.tables.get(t).ok_or(GetError::State)?;
        let handle = *table.index.handles.get(b).ok_or(GetError::State)?;
        let id = table.meta.id;
        let block = Block::decode(self.crc, id, handle, bytes).map_err(|err| match err {
            sstable::Error::Length => GetError::State,
            err => GetError::Corrupt { table: id, err },
        })?;
        let mut it = block.iter();
        it.seek_to_first().map_err(|err| GetError::Corrupt { table: id, err })?;
        while let Some(v) = it.value() {
            f(it.key(), v);
            it.next().map_err(|err| GetError::Corrupt { table: id, err })?;
        }
        Ok(())
    }

    /// In level `level` (at least 1), the tables whose bounds may hold `key`, as the range of flat indexes: those
    /// with a smallest bound `<= key`, scanned back from the last while the largest bound is not below `key`
    /// (tables of a level are sorted and apart, so the first whose largest bound is below `key` ends the run).
    pub(crate) fn level_candidates(&self, level: usize, key: &[u8]) -> core::ops::Range<usize> {
        let (s, e) = (self.starts[level], self.starts[level + 1]);
        let end = s + self.tables[s..e].partition_point(|t| !t.meta.smallest.as_bound().is_above(key));
        let mut start = end;
        while start > s && !self.tables[start - 1].meta.largest.as_bound().is_below(key) {
            start -= 1;
        }
        start..end
    }

    /// Whether a table of a level below `level` may hold `key` (its bounds say so): a tombstone compacted into
    /// `level` must stay while one may.
    pub(crate) fn deeper_may_hold(&self, level: usize, key: &[u8]) -> bool {
        (level + 1..LEVELS).any(|l| !self.level_candidates(l, key).is_empty())
    }
}

/// What a [`Get`] asks for next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GetStep {
    /// Read `blocks` device blocks from `lba` (from the range's start; one data block, whole pages) and
    /// [`feed`](Get::feed) them.
    Read { lba: u64, blocks: u64 },
    /// No table holds the key.
    Absent,
}

/// A key's state in the tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found<'b> {
    /// The value, a slice of the bytes fed, and its expiry (0: none), which the caller judges: an expired value reads
    /// as absent (ADR 0013).
    Value { data: &'b [u8], expiry: u64 },
    /// A tombstone: the key was deleted (older tables are not looked at).
    Deleted,
}

/// Why a read failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GetError {
    /// The block read for table `table` does not decode (bad CRC: damage, or a read from the wrong place).
    Corrupt { table: u64, err: sstable::Error },
    /// [`feed`](Get::feed) without a read asked for, or with the wrong length.
    State,
}

/// Counters of one lookup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GetStats {
    /// Tables whose key range holds the key.
    pub in_range: u32,
    /// Of those, tables the bloom filter ruled out.
    pub filtered: u32,
    /// Blocks read (asked for).
    pub reads: u32,
    /// Blocks found in the block cache.
    pub cached: u32,
}

/// What [`Get::step_cached`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedStep<'c> {
    /// The block is not cached: read it as [`GetStep::Read`] says and [`feed_cached`](Get::feed_cached) it.
    Read { lba: u64, blocks: u64 },
    /// No table holds the key.
    Absent,
    /// A cached block has the key (a value borrows the cache).
    Found(Found<'c>),
}

/// Where a [`Get`] is in the version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cursor {
    /// The next L0 table (flat index).
    L0(usize),
    /// In level `level` (at least 1): candidates `at - 1` down to `stop` are left.
    Level {
        level: usize,
        at: usize,
        stop: usize,
    },
    Done,
}

/// A point lookup over a [`Version`], newest first: every L0 table (newest first), then in each deeper level the
/// table whose key range holds the key (binary search; more than one only when cut bounds make neighbours look
/// alike). Per table its key range, its bloom filter, its index, then one data block read ([`GetStep::Read`]), fed
/// back with [`feed`](Self::feed); or, with a [`BlockCache`], looked up there first ([`step_cached`](Self::step_cached))
/// and inserted after the read ([`feed_cached`](Self::feed_cached)). No I/O and no allocation (an insert into the
/// cache allocates the block's copy).
#[derive(Debug)]
pub struct Get<'k> {
    version: Rc<Version>,
    key: &'k [u8],
    cursor: Cursor,
    /// The block asked for: its table and handle.
    pending: Option<(usize, BlockHandle)>,
    /// The key's hash under the last seed asked for.
    hash: Option<(u64, u64)>,
    stats: GetStats,
}

/// A lookup in a decoded block, as offsets (so a cached block's borrow ends before the cache is used again).
enum Hit {
    Value { data: core::ops::Range<usize>, expiry: u64 },
    Deleted,
    Miss,
}

fn lookup(block: &[u8], key: &[u8], id: u64) -> Result<Hit, GetError> {
    let b = Block::parse(block).map_err(|err| GetError::Corrupt { table: id, err })?;
    Ok(match b.get(key).map_err(|err| GetError::Corrupt { table: id, err })? {
        // The value is a slice of `block`: its offset is the distance between the two starts.
        Some(Lookup::Value { data, expiry }) => {
            let at = data.as_ptr() as usize - block.as_ptr() as usize;
            Hit::Value { data: at..at + data.len(), expiry }
        }
        Some(Lookup::Deleted) => Hit::Deleted,
        None => Hit::Miss,
    })
}

impl<'k> Get<'k> {
    pub fn new(version: Rc<Version>, key: &'k [u8]) -> Self {
        Get { version, key, cursor: Cursor::L0(0), pending: None, hash: None, stats: GetStats::default() }
    }

    pub fn stats(&self) -> GetStats {
        self.stats
    }

    /// The next table to look at (flat index), or `None` when there are none left.
    fn next_table(&mut self) -> Option<usize> {
        loop {
            match self.cursor {
                Cursor::L0(i) if i < self.version.starts[1] => {
                    self.cursor = Cursor::L0(i + 1);
                    return Some(i);
                }
                Cursor::L0(_) => self.enter(1),
                Cursor::Level { level, at, stop } if at > stop => {
                    self.cursor = Cursor::Level { level, at: at - 1, stop };
                    return Some(at - 1);
                }
                Cursor::Level { level, .. } => self.enter(level + 1),
                Cursor::Done => return None,
            }
        }
    }

    fn enter(&mut self, level: usize) {
        self.cursor = if level >= LEVELS {
            Cursor::Done
        } else {
            let r = self.version.level_candidates(level, self.key);
            Cursor::Level { level, at: r.end, stop: r.start }
        };
    }

    /// The next table that may hold the key and the block of it to read.
    fn next_block(&mut self) -> Option<(usize, BlockHandle)> {
        while let Some(i) = self.next_table() {
            let t = &self.version.tables[i];
            if !t.meta.may_hold(self.key) {
                continue;
            }
            self.stats.in_range += 1;
            // A filter that does not parse (it decoded at open, so never) says "may contain": the index decides.
            if let Some(filter) = t.filter() {
                let seed = t.footer.hash_seed;
                let h = match self.hash {
                    Some((s, h)) if s == seed => h,
                    _ => {
                        let h = filter.hash(self.key);
                        self.hash = Some((seed, h));
                        h
                    }
                };
                if !filter.may_contain_hash(h) {
                    self.stats.filtered += 1;
                    continue;
                }
            }
            let Some(handle) = t.index.locate(self.key) else { continue };
            return Some((i, handle));
        }
        None
    }

    fn read_of(&self, i: usize, handle: BlockHandle) -> (u64, u64) {
        let v = &self.version;
        let page = v.tables[i].meta.extent.page + u64::from(handle.page);
        (v.area + page * v.bpp, u64::from(handle.pages) * v.bpp)
    }

    /// Moves to the next table that may hold the key and asks for its block, or answers [`GetStep::Absent`].
    pub fn step(&mut self) -> GetStep {
        match self.next_block() {
            Some((i, handle)) => {
                self.pending = Some((i, handle));
                self.stats.reads += 1;
                let (lba, blocks) = self.read_of(i, handle);
                GetStep::Read { lba, blocks }
            }
            None => GetStep::Absent,
        }
    }

    /// The id of the table whose block [`GetStep::Read`] or [`CachedStep::Read`] asked for (`None` when none is
    /// pending): a caller whose read crossed a compaction's install checks it is still live before it caches the
    /// block ([`feed`](Self::feed) instead of [`feed_cached`](Self::feed_cached)), so removed tables' blocks never
    /// come back into the cache.
    pub fn pending_table(&self) -> Option<u64> {
        let (i, _) = self.pending?;
        self.version.tables.get(i).map(|t| t.meta.id)
    }

    /// [`step`](Self::step) through `cache`: blocks found there are searched at once (no read, no CRC), until a
    /// table has the key, none is left, or a block is not cached (then read it and
    /// [`feed_cached`](Self::feed_cached) it). No allocation.
    pub fn step_cached<'c>(&mut self, cache: &'c BlockCache) -> Result<CachedStep<'c>, GetError> {
        while let Some((i, handle)) = self.next_block() {
            let id = self.version.tables[i].meta.id;
            let Some(bytes) = cache.get(id, handle.page) else {
                self.pending = Some((i, handle));
                self.stats.reads += 1;
                let (lba, blocks) = self.read_of(i, handle);
                return Ok(CachedStep::Read { lba, blocks });
            };
            self.stats.cached += 1;
            match lookup(bytes, self.key, id)? {
                Hit::Value { data, expiry } => {
                    return Ok(CachedStep::Found(Found::Value { data: &bytes[data], expiry }));
                }
                Hit::Deleted => return Ok(CachedStep::Found(Found::Deleted)),
                Hit::Miss => {}
            }
        }
        Ok(CachedStep::Absent)
    }

    /// The block [`GetStep::Read`] asked for: `Some` with the key's state if this table has the key, `None` to go on
    /// with [`step`](Self::step).
    pub fn feed<'b>(&mut self, block: &'b [u8]) -> Result<Option<Found<'b>>, GetError> {
        self.feed_inner(block, None)
    }

    /// [`feed`](Self::feed), and the block (CRC checked) goes into `cache`.
    pub fn feed_cached<'b>(&mut self, cache: &mut BlockCache, block: &'b [u8]) -> Result<Option<Found<'b>>, GetError> {
        self.feed_inner(block, Some(cache))
    }

    fn feed_inner<'b>(
        &mut self,
        block: &'b [u8],
        cache: Option<&mut BlockCache>,
    ) -> Result<Option<Found<'b>>, GetError> {
        let (i, handle) = self.pending.take().ok_or(GetError::State)?;
        let t = self.version.tables.get(i).ok_or(GetError::State)?;
        let id = t.meta.id;
        let b = Block::decode(self.version.crc, id, handle, block).map_err(|err| match err {
            sstable::Error::Length => GetError::State,
            err => GetError::Corrupt { table: id, err },
        })?;
        if let Some(c) = cache {
            c.insert(id, handle.page, block);
        }
        match b.get(self.key).map_err(|err| GetError::Corrupt { table: id, err })? {
            Some(Lookup::Value { data, expiry }) => Ok(Some(Found::Value { data, expiry })),
            Some(Lookup::Deleted) => Ok(Some(Found::Deleted)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use sstable::{Builder, Options};

    use super::*;
    use crate::{Bound, OwnedBound, TableEdit};

    /// Table `id` of `level` at `page`, holding `keys` (ascending), opened as the engine opens one.
    fn table(id: u64, level: u8, page: u64, keys: &[Vec<u8>]) -> Rc<OpenTable> {
        let crc = Crc32c::SOFTWARE;
        let mut b = Builder::new(Options::new(id, keys.len() as u64, crc)).unwrap();
        let mut out: Vec<u8> = Vec::new();
        for k in keys {
            b.add(&mut out, k, Lookup::plain(b"v")).unwrap();
        }
        let f = b.finish(&mut out, 1, 1).unwrap();
        let part = |h: BlockHandle| &out[h.page as usize * PAGE..(h.page + h.pages) as usize * PAGE];
        let foot = part(f.handle());
        let owned = |key: &[u8]| {
            let b = Bound::of(key);
            OwnedBound { key: b.key.to_vec(), truncated: b.truncated }
        };
        let (smallest, largest) = (owned(&keys[0]), owned(keys.last().unwrap()));
        let edit = TableEdit {
            id,
            level,
            extent: Extent { page, pages: u64::from(f.total_pages) },
            entries: f.entries,
            tombstones: 0,
            min_lsn: 1,
            max_lsn: 1,
            expiring: 0,
            min_expiry: 0,
            max_expiry: 0,
            footer_crc: u32::from_le_bytes(foot[PAGE - 4..].try_into().unwrap()),
            smallest: smallest.as_bound(),
            largest: largest.as_bound(),
        };
        let meta = TableMeta::from_edit(&edit).unwrap();
        Rc::new(OpenTable::open(crc, meta, foot, part(f.index), part(f.filter)).unwrap())
    }

    /// Adjacent tables of a level whose keys share their first 256 bytes (bounds cut to the same bytes, sorted by
    /// id between them): a key between them, after them, before them, and in each, finds every table that may hold
    /// it (and the one that does), and none whose bounds exclude it.
    #[test]
    fn level_candidates_with_tied_cut_bounds() {
        let p = vec![b'p'; crate::MAX_BOUND];
        let long = |s: &str| [p.as_slice(), s.as_bytes()].concat();
        let low: Vec<Vec<u8>> = vec![b"a".to_vec(), b"c".to_vec()];
        // Ids out of key order: the tie is broken by id, not by the keys.
        let a = vec![long("b1"), long("b2")];
        let b = vec![long("a1"), long("a2")];
        let c = vec![long("d1"), long("d2")];
        let high = vec![b"q".to_vec(), b"r".to_vec()];
        let tables = vec![
            table(1, 1, 0, &low),
            table(5, 1, 10, &a),
            table(4, 1, 20, &b),
            table(6, 1, 30, &c),
            table(2, 1, 40, &high),
            table(9, 0, 50, &a),
        ];
        let v = Version::new(Crc32c::SOFTWARE, 0, 8, tables);
        let ids: Vec<u64> = v.level(1).iter().map(|t| t.id()).collect();
        assert_eq!(ids, [1, 4, 5, 6, 2], "tied bounds in id order");
        let mut probes: Vec<Vec<u8>> = [&low, &a, &b, &c, &high].iter().flat_map(|t| t.iter().cloned()).collect();
        probes.extend([
            b"".to_vec(),
            b"b".to_vec(),
            b"d".to_vec(),
            p.clone(),
            long("a"),
            long("a15"),
            long("b3"),
            long("c"),
            long("z"),
            [&p[..255], b"o"].concat(),
            [&p[..255], b"q"].concat(),
            b"pq".to_vec(),
            b"s".to_vec(),
        ]);
        for key in &probes {
            let r = v.level_candidates(1, key);
            let got: Vec<u64> = v.tables()[r.clone()].iter().map(|t| t.id()).collect();
            let want: Vec<u64> = v.level(1).iter().filter(|t| t.meta().may_hold(key)).map(|t| t.id()).collect();
            assert_eq!(got, want, "key ending {:?} ({} bytes)", &key[key.len().saturating_sub(4)..], key.len());
            for (t, keys) in [(1u64, &low), (5, &a), (4, &b), (6, &c), (2, &high)] {
                if keys.contains(key) {
                    assert!(got.contains(&t), "table {t} holds the key");
                }
            }
            assert_eq!(v.deeper_may_hold(0, key), !want.is_empty());
        }
    }
}
