//! Open tables (their index and filter decoded in memory), the table list a read sees, and the I/O-free [`Get`].

use alloc::{rc::Rc, vec::Vec};
use core::mem::size_of;

use crc32c::Crc32c;
use sstable::{Block, BlockHandle, Filter, Footer, Index, Lookup, PAGE};

use crate::{TableMeta, edit::Extent};

/// A table's index held in memory: separators back to back, their ends, and the block handles. Built once from
/// [`sstable::Index`] (which checked it), searched with no decoding.
#[derive(Debug)]
pub(crate) struct OwnedIndex {
    keys: Vec<u8>,
    ends: Vec<u32>,
    handles: Vec<BlockHandle>,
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

    /// The handle of the only block that can hold `key`: the first whose separator is `>= key`.
    fn locate(&self, key: &[u8]) -> Option<BlockHandle> {
        let (mut lo, mut hi) = (0, self.handles.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.key(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.handles.get(lo).copied()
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
    /// The footer on disk is not the table the manifest names (id, size, counts, LSNs or footer CRC differ).
    Mismatch,
    OutOfMemory,
}

/// A table a read can use: its manifest entry, footer, decoded index and filter bytes.
#[derive(Debug)]
pub struct OpenTable {
    meta: TableMeta,
    footer: Footer,
    index: OwnedIndex,
    /// The filter's pages (CRC checked at open).
    filter: Vec<u8>,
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
        Ok(OpenTable { meta, footer: f, index, filter: bits })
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

    fn filter(&self) -> Option<Filter<'_>> {
        Filter::parse(&self.footer, &self.filter).ok()
    }

    /// Bytes of memory it holds (index, filter, the struct).
    pub fn memory(&self) -> usize {
        self.index.memory() + self.filter.capacity() + size_of::<Self>()
    }
}

/// The tables a read sees, newest first (L0 by descending id; compaction's levels, 7.4, after it). Immutable: a
/// flush or a removal installs a new one, and a [`Get`] keeps the one it started with.
#[derive(Debug)]
pub struct Version {
    pub(crate) crc: Crc32c,
    /// First block of the table area and blocks per page.
    pub(crate) area: u64,
    pub(crate) bpp: u64,
    pub(crate) tables: Vec<Rc<OpenTable>>,
}

impl Version {
    pub fn tables(&self) -> &[Rc<OpenTable>] {
        &self.tables
    }

    /// Bytes of memory the open tables hold (their indexes and filters).
    pub fn memory(&self) -> usize {
        self.tables.iter().map(|t| t.memory()).sum::<usize>() + self.tables.capacity() * size_of::<Rc<OpenTable>>()
    }

    /// The same tables plus `t`, in read order (level, then newest id first). A copy of the list of `Rc`s (reads
    /// in flight keep the old one): `O(n)`, a flush's new table goes first.
    pub(crate) fn with(&self, t: Rc<OpenTable>) -> Option<Version> {
        let key = |m: &TableMeta| (m.level, core::cmp::Reverse(m.id));
        let at = self.tables.partition_point(|x| key(&x.meta) < key(&t.meta));
        let mut tables = Vec::new();
        tables.try_reserve_exact(self.tables.len() + 1).ok()?;
        tables.extend(self.tables[..at].iter().cloned());
        tables.push(t);
        tables.extend(self.tables[at..].iter().cloned());
        Some(Version { tables, ..*self })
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

    /// The same tables without those `drop` names.
    pub(crate) fn without(&self, drop: &[u64]) -> Option<Version> {
        let mut tables = Vec::new();
        tables.try_reserve_exact(self.tables.len()).ok()?;
        tables.extend(self.tables.iter().filter(|t| !drop.contains(&t.id())).cloned());
        Some(Version { tables, ..*self })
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
    /// The value, a slice of the bytes fed.
    Value(&'b [u8]),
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
    /// Blocks read.
    pub reads: u32,
}

/// A point lookup over a [`Version`], newest table first: per table its key range, its bloom filter, its index,
/// then one data block read ([`GetStep::Read`]), fed back with [`feed`](Self::feed). No I/O and no allocation.
#[derive(Debug)]
pub struct Get<'k> {
    version: Rc<Version>,
    key: &'k [u8],
    /// The next table to look at.
    next: usize,
    /// The block asked for: its table and handle.
    pending: Option<(usize, BlockHandle)>,
    /// The key's hash under the last seed asked for.
    hash: Option<(u64, u64)>,
    stats: GetStats,
}

impl<'k> Get<'k> {
    pub fn new(version: Rc<Version>, key: &'k [u8]) -> Self {
        Get { version, key, next: 0, pending: None, hash: None, stats: GetStats::default() }
    }

    pub fn stats(&self) -> GetStats {
        self.stats
    }

    /// Moves to the next table that may hold the key and asks for its block, or answers [`GetStep::Absent`].
    pub fn step(&mut self) -> GetStep {
        while let Some(t) = self.version.tables.get(self.next) {
            let i = self.next;
            self.next += 1;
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
            self.pending = Some((i, handle));
            self.stats.reads += 1;
            let v = &self.version;
            let page = t.meta.extent.page + u64::from(handle.page);
            return GetStep::Read { lba: v.area + page * v.bpp, blocks: u64::from(handle.pages) * v.bpp };
        }
        GetStep::Absent
    }

    /// The block [`GetStep::Read`] asked for: `Some` with the key's state if this table has the key, `None` to go on
    /// with [`step`](Self::step).
    pub fn feed<'b>(&mut self, block: &'b [u8]) -> Result<Option<Found<'b>>, GetError> {
        let (i, handle) = self.pending.take().ok_or(GetError::State)?;
        let t = self.version.tables.get(i).ok_or(GetError::State)?;
        let id = t.meta.id;
        let b = Block::decode(self.version.crc, id, handle, block).map_err(|err| match err {
            sstable::Error::Length => GetError::State,
            err => GetError::Corrupt { table: id, err },
        })?;
        match b.get(self.key).map_err(|err| GetError::Corrupt { table: id, err })? {
            Some(Lookup::Value(v)) => Ok(Some(Found::Value(v))),
            Some(Lookup::Deleted) => Ok(Some(Found::Deleted)),
            None => Ok(None),
        }
    }
}
