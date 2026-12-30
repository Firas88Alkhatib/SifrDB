//! Blocks: the entry and trailer format (crate docs), the decoder with point lookups and a cursor, and the encoder
//! the builder uses for data and index blocks.

use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::{
    BlockHandle, Crc32c, EXPIRY_BYTES, Error, Lookup, PAGE, TRAILER, check_crc, get_varint, put_varint, read_u32,
    read_u64, seeded_crc, varint_len,
};

/// A decoded entry: what it takes from the previous key, its own key bytes, its value, and where the next starts.
pub(crate) struct RawEntry<'a> {
    pub(crate) shared: usize,
    pub(crate) suffix: &'a [u8],
    pub(crate) value: Lookup<'a>,
    pub(crate) next: usize,
}

/// The tag of a value of `len` bytes (at most [`MAX_ENTRY`](crate::MAX_ENTRY): no overflow); 0 is a tombstone's.
#[inline]
fn value_tag(len: usize, expiry: u64) -> u32 {
    ((len as u32) << 1 | u32::from(expiry != 0)) + 1
}

/// The expiry stored at `at`: never 0, which stands for none.
#[inline]
fn decode_expiry(data: &[u8], at: usize) -> Result<u64, Error> {
    match read_u64(data, at) {
        Some(0) => Err(Error::Malformed("entry with an expiry of 0")),
        Some(e) => Ok(e),
        None => Err(Error::Malformed("entry runs past the block's entries")),
    }
}

/// Decodes the entry at `pos` of the entry area `data`; every length is checked against `data`.
#[inline(always)]
pub(crate) fn decode_entry(data: &[u8], pos: usize) -> Result<RawEntry<'_>, Error> {
    const BAD: Error = Error::Malformed("entry runs past the block's entries");
    let mut p = pos;
    let shared = get_varint(data, &mut p).ok_or(BAD)? as usize;
    let unshared = get_varint(data, &mut p).ok_or(BAD)? as usize;
    let tag = get_varint(data, &mut p).ok_or(BAD)? as usize;
    let key_end = p.checked_add(unshared).ok_or(BAD)?;
    let suffix = data.get(p..key_end).ok_or(BAD)?;
    let (value, next) = if tag == 0 {
        (Lookup::Deleted, key_end)
    } else {
        let len = (tag - 1) >> 1;
        let (expiry, start) =
            if (tag - 1) & 1 == 0 { (0, key_end) } else { (decode_expiry(data, key_end)?, key_end + EXPIRY_BYTES) };
        let end = start.checked_add(len).ok_or(BAD)?;
        (Lookup::Value { data: data.get(start..end).ok_or(BAD)?, expiry }, end)
    };
    Ok(RawEntry { shared, suffix, value, next })
}

/// Length of the longest common prefix.
#[inline]
pub(crate) fn lcp(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// A decoded block borrowing its bytes. [`Block::decode`] checks the CRC and the trailer (O(restarts)); entries are
/// checked as lookups and cursors reach them.
#[derive(Clone, Copy, Debug)]
pub struct Block<'a> {
    /// The entry area, `bytes[..end]`.
    data: &'a [u8],
    /// The restart array, `4 * count` bytes.
    restarts: &'a [u8],
    count: usize,
}

impl<'a> Block<'a> {
    /// Checks the CRC of the block at `handle` of table `table_id`, then [`Block::parse`]s it. `bytes` is the whole
    /// block (`handle.pages` pages).
    pub fn decode(crc: Crc32c, table_id: u64, handle: BlockHandle, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 != u64::from(handle.pages) * PAGE as u64 {
            return Err(Error::Length);
        }
        check_crc(crc, table_id, handle.page, bytes)?;
        Self::parse(bytes)
    }

    /// Decodes the trailer without the CRC check (bytes already checked, or fuzzing): whole pages, a restart array
    /// that fits, `r >= 1`, `end >= 1`, restarts strictly ascending from 0 and below `end`.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let len = bytes.len();
        if len == 0 || !len.is_multiple_of(PAGE) {
            return Err(Error::Length);
        }
        let tail = len - TRAILER;
        let count = read_u32(bytes, tail).ok_or(Error::Length)? as usize;
        let end = read_u32(bytes, tail + 4).ok_or(Error::Length)? as usize;
        let start = count
            .checked_mul(4)
            .and_then(|n| tail.checked_sub(n))
            .ok_or(Error::Malformed("restart array larger than the block"))?;
        if count == 0 || end == 0 {
            return Err(Error::Malformed("empty block"));
        }
        if end > start {
            return Err(Error::Malformed("entries overlap the restart array"));
        }
        let restarts = &bytes[start..tail];
        let mut prev = None;
        for c in restarts.as_chunks::<4>().0 {
            let r = u32::from_le_bytes(*c) as usize;
            let ok = match prev {
                None => r == 0,
                Some(p) => r > p,
            };
            if !ok || r >= end {
                return Err(Error::Malformed("restart offsets not ascending from 0 within the entries"));
            }
            prev = Some(r);
        }
        Ok(Block { data: &bytes[..end], restarts, count })
    }

    /// Number of restart points.
    pub fn restarts(&self) -> usize {
        self.count
    }

    /// Byte offset of restart `i` (`i < restarts()`; validated by `parse`).
    #[inline]
    pub(crate) fn restart(&self, i: usize) -> usize {
        let c = &self.restarts[4 * i..4 * i + 4];
        u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize
    }

    /// End of restart interval `i`: the next restart, or the end of the entries.
    #[inline]
    pub(crate) fn interval_end(&self, i: usize) -> usize {
        if i + 1 < self.count { self.restart(i + 1) } else { self.data.len() }
    }

    /// The entry area.
    #[inline]
    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }

    /// The entry at restart `i`, which must have `shared = 0`.
    #[inline]
    pub(crate) fn restart_entry(&self, i: usize) -> Result<RawEntry<'a>, Error> {
        let e = decode_entry(self.data, self.restart(i))?;
        if e.shared != 0 {
            return Err(Error::Malformed("restart entry shares a prefix"));
        }
        Ok(e)
    }

    /// The block's first key.
    pub fn first_key(&self) -> Result<&'a [u8], Error> {
        Ok(self.restart_entry(0)?.suffix)
    }

    /// The number of restarts whose key is `<= target` (binary search): the scan for `target` starts at the restart
    /// before that count, and 0 means `target` sorts before the block.
    #[inline]
    pub(crate) fn restarts_at_or_below(&self, target: &[u8]) -> Result<usize, Error> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.restart_entry(mid)?.suffix <= target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// The state of `key` in this block: `None` if absent. Binary search over the restarts, then a scan of one
    /// restart interval that compares keys as it decodes them (no key buffer, no allocation).
    pub fn get(&self, key: &[u8]) -> Result<Option<Lookup<'a>>, Error> {
        let n = self.restarts_at_or_below(key)?;
        if n == 0 {
            return Ok(None);
        }
        let limit = self.interval_end(n - 1);
        let first = self.restart_entry(n - 1)?;
        match first.suffix.cmp(key) {
            Ordering::Equal => return Ok(Some(first.value)),
            Ordering::Greater => return Ok(None),
            Ordering::Less => {}
        }
        // Invariant: the current key is below `key` and shares exactly `l` bytes with it, `cur_len` long.
        let mut l = lcp(first.suffix, key);
        let mut cur_len = first.suffix.len();
        let mut pos = first.next;
        while pos < limit {
            let e = decode_entry(self.data, pos)?;
            if e.shared > cur_len {
                return Err(Error::Malformed("entry shares more than the previous key"));
            }
            cur_len = e.shared + e.suffix.len();
            // `shared > l`: the new key still differs from `key` at byte `l`, as the previous did: still below.
            if e.shared <= l {
                let rest = &key[e.shared..];
                match e.suffix.cmp(rest) {
                    Ordering::Equal => return Ok(Some(e.value)),
                    Ordering::Greater => return Ok(None),
                    Ordering::Less => l = e.shared + lcp(e.suffix, rest),
                }
            }
            pos = e.next;
        }
        if pos != limit {
            return Err(Error::Malformed("entry crosses a restart point"));
        }
        Ok(None)
    }

    /// A cursor over the block, before its first entry (call [`BlockIter::seek_to_first`] or [`BlockIter::seek`]).
    pub fn iter(&self) -> BlockIter<'a> {
        BlockIter::new(*self)
    }

    /// Walks every entry: restarts land on entry boundaries with whole keys, entries tile the entry area, keys are
    /// strictly ascending. Lookups don't need this (they check what they read); compaction and tests do.
    pub fn validate(&self) -> Result<usize, Error> {
        let mut it = self.iter();
        it.seek_to_first()?;
        let mut n = 0;
        let mut prev: Vec<u8> = Vec::new();
        while it.valid() {
            if n > 0 && it.key() <= prev.as_slice() {
                return Err(Error::Malformed("keys not strictly ascending"));
            }
            prev.clear();
            prev.try_reserve(it.key().len()).map_err(|_| Error::OutOfMemory)?;
            prev.extend_from_slice(it.key());
            n += 1;
            it.next()?;
        }
        Ok(n)
    }
}

/// A cursor over one block: [`seek`](Self::seek) to the first key `>=` a target, then [`next`](Self::next). Keeps the
/// current key in a buffer it reuses (prefix compression means keys are not contiguous in the block).
#[derive(Debug)]
pub struct BlockIter<'a> {
    block: Block<'a>,
    /// Offset of the next entry to decode.
    pos: usize,
    /// Index of the next restart point not yet passed.
    next_restart: usize,
    key: Vec<u8>,
    value: Option<Lookup<'a>>,
}

impl<'a> BlockIter<'a> {
    fn new(block: Block<'a>) -> Self {
        BlockIter { block, pos: 0, next_restart: 0, key: Vec::new(), value: None }
    }

    /// Moves the cursor to another block, keeping the key buffer; not positioned.
    pub fn reset(&mut self, block: Block<'a>) {
        self.block = block;
        self.pos = 0;
        self.next_restart = 0;
        self.key.clear();
        self.value = None;
    }

    /// Whether the cursor is at an entry.
    pub fn valid(&self) -> bool {
        self.value.is_some()
    }

    /// The current key (empty when not [`valid`](Self::valid)).
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// The current value, `None` when not [`valid`](Self::valid).
    pub fn value(&self) -> Option<Lookup<'a>> {
        self.value
    }

    /// Positions at the first entry.
    pub fn seek_to_first(&mut self) -> Result<(), Error> {
        self.at_restart(0);
        self.next()
    }

    /// Positions at the first entry whose key is `>= target` (not valid if there is none, or after an error).
    pub fn seek(&mut self, target: &[u8]) -> Result<(), Error> {
        let n = match self.block.restarts_at_or_below(target) {
            Ok(n) => n,
            Err(e) => {
                self.seek_to_end();
                return Err(e);
            }
        };
        self.at_restart(n.saturating_sub(1));
        self.next()?;
        while self.valid() && self.key.as_slice() < target {
            self.next()?;
        }
        Ok(())
    }

    /// Positions past the last entry (`next` keeps it there).
    pub(crate) fn seek_to_end(&mut self) {
        self.pos = self.block.data.len();
        self.next_restart = self.block.count;
        self.key.clear();
        self.value = None;
    }

    fn at_restart(&mut self, i: usize) {
        self.pos = self.block.restart(i);
        self.next_restart = i;
        self.key.clear();
        self.value = None;
    }

    /// Steps to the next entry (not valid past the last). After an error the cursor is not valid.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<(), Error> {
        self.value = None;
        let r = self.step();
        if r.is_err() {
            self.seek_to_end();
        }
        r
    }

    fn step(&mut self) -> Result<(), Error> {
        let data = self.block.data;
        if self.pos >= data.len() {
            // A restart not yet passed lies inside the last entry (found by `cargo xtask fuzz`, roadmap 7.2b).
            if self.next_restart < self.block.count {
                return Err(Error::Malformed("entry crosses a restart point"));
            }
            return Ok(());
        }
        let e = decode_entry(data, self.pos)?;
        if self.next_restart < self.block.count {
            let r = self.block.restart(self.next_restart);
            if self.pos == r {
                if e.shared != 0 {
                    return Err(Error::Malformed("restart entry shares a prefix"));
                }
                self.next_restart += 1;
            } else if self.pos > r {
                return Err(Error::Malformed("entry crosses a restart point"));
            }
        }
        if e.shared > self.key.len() {
            return Err(Error::Malformed("entry shares more than the previous key"));
        }
        self.key.truncate(e.shared);
        self.key.try_reserve(e.suffix.len()).map_err(|_| Error::OutOfMemory)?;
        self.key.extend_from_slice(e.suffix);
        self.value = Some(e.value);
        self.pos = e.next;
        Ok(())
    }
}

/// Encodes one block in a reused buffer: entries as they come, then [`finish`](Self::finish) pads to whole pages and
/// writes the trailer. Callers reserve room first ([`reserve`](Self::reserve)), so `add` never allocates.
#[derive(Debug, Default)]
pub(crate) struct BlockWriter {
    buf: Vec<u8>,
    restarts: Vec<u32>,
    /// Entries since the last restart.
    since_restart: u32,
}

impl BlockWriter {
    /// Entry bytes so far.
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.restarts.is_empty()
    }

    /// Whether the next entry is a restart point.
    pub(crate) fn next_is_restart(&self, interval: u16) -> bool {
        self.restarts.is_empty() || self.since_restart >= u32::from(interval)
    }

    /// Encoded length of an entry.
    #[inline(always)]
    pub(crate) fn entry_len(shared: usize, key: &[u8], value: Lookup<'_>) -> usize {
        let unshared = key.len() - shared;
        let tag = match value {
            Lookup::Deleted => 0,
            Lookup::Value { data, expiry } => value_tag(data.len(), expiry),
        };
        varint_len(shared as u32) + varint_len(unshared as u32) + varint_len(tag) + unshared + value.stored_len()
    }

    /// Finished length (whole pages) of this block with `extra` more entry bytes and `extra_restarts` more restarts.
    pub(crate) fn pages_with(&self, extra: usize, extra_restarts: usize) -> usize {
        (self.buf.len() + extra + 4 * (self.restarts.len() + extra_restarts) + TRAILER).div_ceil(PAGE)
    }

    /// Bytes left in the block's last page.
    pub(crate) fn slack(&self) -> usize {
        self.pages_with(0, 0) * PAGE - (self.buf.len() + 4 * self.restarts.len() + TRAILER)
    }

    /// Lowers the buffer's capacity towards `bytes` (the restart array is small).
    pub(crate) fn shrink_to(&mut self, bytes: usize) {
        self.buf.shrink_to(bytes);
    }

    /// Makes room for a finished block of `bytes` and `restarts` more restart entries.
    pub(crate) fn reserve(&mut self, bytes: usize, restarts: usize) -> Result<(), ()> {
        self.buf.try_reserve(bytes.saturating_sub(self.buf.len())).map_err(|_| ())?;
        self.restarts.try_reserve(restarts).map_err(|_| ())
    }

    /// Appends an entry whose key shares `shared` bytes with the previous one (0 at a restart).
    pub(crate) fn add(&mut self, shared: usize, key: &[u8], value: Lookup<'_>, restart: bool) {
        debug_assert!(!restart || shared == 0);
        if restart {
            self.restarts.push(self.buf.len() as u32);
            self.since_restart = 0;
        }
        self.since_restart += 1;
        put_varint(&mut self.buf, shared as u32);
        put_varint(&mut self.buf, (key.len() - shared) as u32);
        match value {
            Lookup::Deleted => put_varint(&mut self.buf, 0),
            Lookup::Value { data, expiry } => put_varint(&mut self.buf, value_tag(data.len(), expiry)),
        }
        self.buf.extend_from_slice(&key[shared..]);
        if let Lookup::Value { data, expiry } = value {
            if expiry != 0 {
                self.buf.extend_from_slice(&expiry.to_le_bytes());
            }
            self.buf.extend_from_slice(data);
        }
    }

    /// Pads to whole pages, writes the trailer and the CRC (for a block whose first page is `page`), and returns the
    /// finished bytes and their page count; [`clear`](Self::clear) before the next block.
    pub(crate) fn finish(&mut self, crc: Crc32c, table_id: u64, page: u32) -> (&[u8], u32) {
        let pages = self.pages_with(0, 0);
        let end = self.buf.len();
        let total = pages * PAGE;
        let restarts_at = total - TRAILER - 4 * self.restarts.len();
        self.buf.resize(restarts_at, 0);
        for &r in &self.restarts {
            self.buf.extend_from_slice(&r.to_le_bytes());
        }
        self.buf.extend_from_slice(&(self.restarts.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(&(end as u32).to_le_bytes());
        let c = seeded_crc(crc, table_id, page, &self.buf);
        self.buf.extend_from_slice(&c.to_le_bytes());
        debug_assert_eq!(self.buf.len(), total);
        (&self.buf, pages as u32)
    }

    pub(crate) fn clear(&mut self) {
        self.buf.clear();
        self.restarts.clear();
        self.since_restart = 0;
    }
}
