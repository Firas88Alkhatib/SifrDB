//! The streaming builder: entries in key order in, finished pages out to a [`Sink`].

use alloc::{collections::TryReserveError, vec::Vec};

use crate::{
    Crc32c, DEFAULT_BITS_PER_KEY, DEFAULT_RESTART_INTERVAL, Footer, Lookup, MAX_ENTRY, PAGE, TRAILER,
    block::{BlockWriter, lcp},
    filter::{FilterWriter, MAX_BITS_PER_KEY, blocks_for, bloom_k},
};

/// Where the builder's pages go, in order: the first call gets page 0, each later one the pages right after the
/// previous call's. Every call is a whole number of pages (a finished block, the filter, the footer).
pub trait Sink {
    type Error;

    fn write(&mut self, pages: &[u8]) -> Result<(), Self::Error>;
}

/// Collects the table in memory (tests, and tables built for the in-memory [`Table`](crate::Table)).
impl Sink for Vec<u8> {
    type Error = TryReserveError;

    fn write(&mut self, pages: &[u8]) -> Result<(), TryReserveError> {
        self.try_reserve(pages.len())?;
        self.extend_from_slice(pages);
        Ok(())
    }
}

/// A table's parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The table's id (the manifest's name for it): seeds every block CRC and is stored in the footer.
    pub table_id: u64,
    /// Seed of the bloom filter's hash ([`shard::KeyHasher`]), stored in the footer.
    pub hash_seed: u64,
    /// Keys the filter is sized for; more are fine (more false positives, never false negatives).
    pub expected_keys: u64,
    /// Bloom filter bits per expected key, 1..=[`MAX_BITS_PER_KEY`].
    pub bits_per_key: u8,
    /// Entries per restart interval of a data block, at least 1.
    pub restart_interval: u16,
    pub crc: Crc32c,
}

impl Options {
    /// The defaults: hash seed 0, [`DEFAULT_BITS_PER_KEY`], [`DEFAULT_RESTART_INTERVAL`].
    pub const fn new(table_id: u64, expected_keys: u64, crc: Crc32c) -> Self {
        Options {
            table_id,
            hash_seed: 0,
            expected_keys,
            bits_per_key: DEFAULT_BITS_PER_KEY,
            restart_interval: DEFAULT_RESTART_INTERVAL,
            crc,
        }
    }
}

/// Why [`Builder::new`] refused its options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsError {
    /// `bits_per_key` is 0 or above [`MAX_BITS_PER_KEY`].
    BitsPerKey,
    /// `restart_interval` is 0.
    RestartInterval,
    /// The filter for `expected_keys` would exceed the format's limits.
    FilterTooLarge,
    /// The filter could not be allocated.
    OutOfMemory,
}

/// Why a [`Builder`] call failed. Every error but [`Sink`](BuildError::Sink) leaves the builder as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError<E> {
    /// The key is not above the previous one (a caller bug).
    OutOfOrder,
    /// Key plus value exceed [`MAX_ENTRY`].
    TooLarge,
    /// The table would pass `u32::MAX` pages.
    TableFull,
    /// A buffer could not grow.
    OutOfMemory,
    /// [`Builder::finish`] without any entry: a table has at least one.
    Empty,
    /// [`Builder::finish`] with `min_lsn > max_lsn`.
    LsnRange,
    /// The sink failed. The table is incomplete and the builder refuses further calls ([`Poisoned`]).
    ///
    /// [`Poisoned`]: BuildError::Poisoned
    Sink(E),
    /// An earlier call failed in the sink, or `finish` failed after it began writing.
    Poisoned,
    /// [`Builder::finish`] already succeeded.
    Finished,
}

/// Most pages a block of small entries grows to by spilling ([`Builder`]); measured against 4 in roadmap 7.2.
pub const MAX_SMALL_PAGES: usize = 2;

/// A block of small entries spills into one more page only when its last page has more than this much room left
/// (less is cheaper to waste than an extra page per read).
pub const SPILL_SLACK: usize = 512;

/// Builds one table from entries in strictly ascending key order. Data blocks go to the sink as they fill, the
/// index, filter and footer at [`finish`](Self::finish). Buffers are reused: after warm-up an entry allocates nothing
/// (the index grows by one entry per data block; the filter is allocated by [`new`](Self::new)).
///
/// Packing (writer policy; readers accept any block of whole pages): an entry that fits a page by itself (a *small*
/// entry) joins the current block if the block keeps its page count; else, if the block's last page has more than
/// [`SPILL_SLACK`] bytes left and the block is below [`MAX_SMALL_PAGES`] pages, it joins anyway and the block grows a
/// page (later entries fill that page); else it starts a new block. An entry too large for a page by itself gets a
/// block of its own.
#[derive(Debug)]
pub struct Builder {
    opts: Options,
    block: BlockWriter,
    index: BlockWriter,
    filter: FilterWriter,
    /// The previous key (for ordering and prefix compression).
    last_key: Vec<u8>,
    /// Scratch for the separator of the block being flushed.
    sep: Vec<u8>,
    /// The current block holds one entry too large for a page (it gets no more).
    large: bool,
    /// `finish` succeeded.
    finished: bool,
    /// First page of the current block.
    next_page: u32,
    data_blocks: u32,
    entries: u64,
    tombstones: u64,
    /// Entries with an expiry, and their smallest and largest (0 without any).
    expiring: u64,
    min_expiry: u64,
    max_expiry: u64,
    poisoned: bool,
}

/// Writes into `out` the shortest-ish `s` with `a <= s < b` (`a < b`; LevelDB's `FindShortestSeparator`, extended to
/// cut `b` when `a` is its prefix).
pub(crate) fn separator(a: &[u8], b: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let p = lcp(a, b);
    if b.len() > p + 1 {
        // `b[..=p]`: above `a` (longer with `a` as prefix, or larger at byte `p`), below `b` (a proper prefix).
        out.extend_from_slice(&b[..=p]);
    } else if p < a.len() && a[p] < 0xFF && a[p] + 1 < b[p] {
        out.extend_from_slice(&a[..p]);
        out.push(a[p] + 1);
    } else {
        out.extend_from_slice(a);
    }
}

/// Page count limit for data blocks, keeping room for the filter, at least one index page and the footer.
fn pages_fit(pages: u64, filter_pages: u32) -> bool {
    pages + u64::from(filter_pages) + 2 <= u64::from(u32::MAX)
}

impl Builder {
    /// Checks the options and allocates the filter.
    pub fn new(opts: Options) -> Result<Self, OptionsError> {
        if opts.bits_per_key == 0 || opts.bits_per_key > MAX_BITS_PER_KEY {
            return Err(OptionsError::BitsPerKey);
        }
        if opts.restart_interval == 0 {
            return Err(OptionsError::RestartInterval);
        }
        let blocks = blocks_for(opts.expected_keys, opts.bits_per_key).ok_or(OptionsError::FilterTooLarge)?;
        if !pages_fit(0, crate::filter::pages_for(blocks).try_into().map_err(|_| OptionsError::FilterTooLarge)?) {
            return Err(OptionsError::FilterTooLarge);
        }
        let filter =
            FilterWriter::new(blocks, bloom_k(opts.bits_per_key), opts.hash_seed).ok_or(OptionsError::OutOfMemory)?;
        Ok(Builder {
            opts,
            block: BlockWriter::default(),
            index: BlockWriter::default(),
            filter,
            last_key: Vec::new(),
            sep: Vec::new(),
            large: false,
            finished: false,
            next_page: 0,
            data_blocks: 0,
            entries: 0,
            tombstones: 0,
            expiring: 0,
            min_expiry: 0,
            max_expiry: 0,
            poisoned: false,
        })
    }

    /// Entries added so far.
    pub fn entries(&self) -> u64 {
        self.entries
    }

    /// Pages handed to the sink so far.
    pub fn pages_written(&self) -> u32 {
        self.next_page
    }

    /// Adds `key` with its value (and expiry, 0 for none) or tombstone. `key` must be above every key added before. May
    /// write the previous data block to `sink` (when this entry starts a new one).
    pub fn add<S: Sink>(&mut self, sink: &mut S, key: &[u8], value: Lookup<'_>) -> Result<(), BuildError<S::Error>> {
        self.usable()?;
        if self.entries > 0 && key <= self.last_key.as_slice() {
            return Err(BuildError::OutOfOrder);
        }
        let vlen = match value {
            Lookup::Value { data, .. } => data.len(),
            Lookup::Deleted => 0,
        };
        if key.len().checked_add(vlen).is_none_or(|n| n > MAX_ENTRY) {
            return Err(BuildError::TooLarge);
        }
        let interval = self.opts.restart_interval;
        let oom = |()| BuildError::OutOfMemory;
        // Room for the new last key first: every failure below changes nothing.
        self.last_key
            .try_reserve(key.len().saturating_sub(self.last_key.len()))
            .map_err(|_| BuildError::OutOfMemory)?;
        let new_pages = (BlockWriter::entry_len(0, key, value) + 4 + TRAILER).div_ceil(PAGE);
        if !self.block.is_empty() && !self.large && new_pages == 1 {
            let restart = self.block.next_is_restart(interval);
            let shared = if restart { 0 } else { lcp(&self.last_key, key) };
            let len = BlockWriter::entry_len(shared, key, value);
            let cur = self.block.pages_with(0, 0);
            let need = self.block.pages_with(len, restart as usize);
            let spill = need == cur + 1 && cur < MAX_SMALL_PAGES && self.block.slack() > SPILL_SLACK;
            if need <= cur || spill {
                if !pages_fit(u64::from(self.next_page) + need as u64, self.filter.pages()) {
                    return Err(BuildError::TableFull);
                }
                self.block.reserve(need * PAGE, 1).map_err(oom)?;
                self.block.add(shared, key, value, restart);
                self.added(key, value);
                return Ok(());
            }
        }
        // A new block, starting with this entry.
        let cur_pages = if self.block.is_empty() { 0 } else { self.block.pages_with(0, 0) };
        if !pages_fit(u64::from(self.next_page) + cur_pages as u64 + new_pages as u64, self.filter.pages()) {
            return Err(BuildError::TableFull);
        }
        self.block.reserve(cur_pages.max(new_pages) * PAGE, 1).map_err(oom)?;
        if !self.block.is_empty() {
            self.reserve_index_entry().map_err(oom)?;
            let was_large = self.large;
            self.flush(sink, Some(key))?;
            if was_large && new_pages <= MAX_SMALL_PAGES {
                // Give back a large entry's buffer (still room for this entry: `shrink_to` keeps the minimum).
                self.block.shrink_to(MAX_SMALL_PAGES * PAGE);
            }
        }
        self.block.add(0, key, value, true);
        self.large = new_pages > 1;
        self.added(key, value);
        Ok(())
    }

    fn usable<E>(&self) -> Result<(), BuildError<E>> {
        if self.finished {
            Err(BuildError::Finished)
        } else if self.poisoned {
            Err(BuildError::Poisoned)
        } else {
            Ok(())
        }
    }

    fn added(&mut self, key: &[u8], value: Lookup<'_>) {
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.filter.add(key);
        self.entries += 1;
        match value {
            Lookup::Deleted => self.tombstones += 1,
            Lookup::Value { expiry: 0, .. } => {}
            Lookup::Value { expiry, .. } => {
                self.min_expiry = if self.expiring == 0 { expiry } else { self.min_expiry.min(expiry) };
                self.max_expiry = self.max_expiry.max(expiry);
                self.expiring += 1;
            }
        }
    }

    /// Room for one index entry (separator at most the last key plus one byte, a handle of two varints).
    fn reserve_index_entry(&mut self) -> Result<(), ()> {
        let max = self.last_key.len() + 1;
        self.sep.try_reserve(max.saturating_sub(self.sep.len())).map_err(|_| ())?;
        let entry = 3 * 5 + max + 10;
        self.index.reserve(self.index.len() + entry, 1)
    }

    /// Finishes the current data block: its index entry (separator against `next`, or the last key itself for the
    /// last block), then its pages to the sink.
    fn flush<S: Sink>(&mut self, sink: &mut S, next: Option<&[u8]>) -> Result<(), BuildError<S::Error>> {
        match next {
            Some(n) => separator(&self.last_key, n, &mut self.sep),
            None => {
                self.sep.clear();
                self.sep.extend_from_slice(&self.last_key);
            }
        }
        let (bytes, pages) = self.block.finish(self.opts.crc, self.opts.table_id, self.next_page);
        let mut h = [0u8; 10];
        let hlen = {
            let mut tmp = HandleBuf { buf: &mut h, len: 0 };
            tmp.put(self.next_page);
            tmp.put(pages);
            tmp.len
        };
        self.index.add(0, &self.sep, Lookup::plain(&h[..hlen]), true);
        if let Err(e) = sink.write(bytes) {
            self.poisoned = true;
            return Err(BuildError::Sink(e));
        }
        self.next_page += pages;
        self.data_blocks += 1;
        self.block.clear();
        self.large = false;
        Ok(())
    }

    /// Writes the last data block, the index, the filter and the footer, and returns the footer. `min_lsn` and
    /// `max_lsn` are the range of the entries' LSNs, as the caller knows it (stored, not checked). `Empty`, `LsnRange`
    /// and an allocation failure before the last block goes out change nothing (add entries or fix the range, then
    /// retry); any error after that poisons the builder. After success every call returns `Finished`.
    pub fn finish<S: Sink>(
        &mut self,
        sink: &mut S,
        min_lsn: u64,
        max_lsn: u64,
    ) -> Result<Footer, BuildError<S::Error>> {
        self.usable()?;
        if self.entries == 0 {
            return Err(BuildError::Empty);
        }
        if min_lsn > max_lsn {
            return Err(BuildError::LsnRange);
        }
        self.reserve_index_entry().map_err(|_| BuildError::OutOfMemory)?;
        let r = self.finish_writes(sink, min_lsn, max_lsn);
        match r {
            Ok(_) => self.finished = true,
            Err(_) => self.poisoned = true,
        }
        r
    }

    fn finish_writes<S: Sink>(
        &mut self,
        sink: &mut S,
        min_lsn: u64,
        max_lsn: u64,
    ) -> Result<Footer, BuildError<S::Error>> {
        self.flush(sink, None)?;
        let index_total = self.index.pages_with(0, 0) * PAGE;
        self.index.reserve(index_total, 0).map_err(|_| BuildError::OutOfMemory)?;
        let index_page = self.next_page;
        let filter_pages = self.filter.pages();
        let total = u64::from(index_page) + (index_total / PAGE) as u64 + u64::from(filter_pages) + 1;
        if total > u64::from(u32::MAX) {
            return Err(BuildError::TableFull);
        }
        let (bytes, index_pages) = self.index.finish(self.opts.crc, self.opts.table_id, index_page);
        sink.write(bytes).map_err(BuildError::Sink)?;
        let filter_page = index_page + index_pages;
        sink.write(self.filter.finish(self.opts.crc, self.opts.table_id, filter_page)).map_err(BuildError::Sink)?;
        let footer = Footer {
            table_id: self.opts.table_id,
            total_pages: filter_page + filter_pages + 1,
            data_pages: index_page,
            data_blocks: self.data_blocks,
            index: crate::BlockHandle { page: index_page, pages: index_pages },
            filter: crate::BlockHandle { page: filter_page, pages: filter_pages },
            bloom_blocks: self.filter.blocks(),
            bloom_k: bloom_k(self.opts.bits_per_key),
            bits_per_key: self.opts.bits_per_key,
            restart_interval: self.opts.restart_interval,
            entries: self.entries,
            tombstones: self.tombstones,
            min_lsn,
            max_lsn,
            hash_seed: self.opts.hash_seed,
            expiring: self.expiring,
            min_expiry: self.min_expiry,
            max_expiry: self.max_expiry,
        };
        debug_assert_eq!(footer.validate(), Ok(()));
        let mut page = [0u8; PAGE];
        footer.encode(self.opts.crc, &mut page);
        sink.write(&page).map_err(BuildError::Sink)?;
        Ok(footer)
    }
}

/// Varint encoder into a fixed array (a block handle: two varints, at most 10 bytes).
struct HandleBuf<'a> {
    buf: &'a mut [u8; 10],
    len: usize,
}

impl HandleBuf<'_> {
    fn put(&mut self, mut v: u32) {
        while v >= 0x80 {
            self.buf[self.len] = v as u8 | 0x80;
            self.len += 1;
            v >>= 7;
        }
        self.buf[self.len] = v as u8;
        self.len += 1;
    }
}
