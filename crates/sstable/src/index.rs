//! The index block: one entry per data block, every entry a restart (so entry `i` is at restart `i`).

use core::cmp::Ordering;

use crate::{
    Block, BlockHandle, Crc32c, Error, Footer, Lookup,
    block::{RawEntry, decode_entry},
    check_crc, get_varint,
};

/// A decoded index borrowing its pages. [`Index::decode`] checks every entry once, so lookups only re-read them.
#[derive(Clone, Copy, Debug)]
pub struct Index<'a> {
    block: Block<'a>,
}

/// Decodes an index value: `page`, `pages` as varints, nothing else (no expiry either).
fn handle_of(e: &RawEntry<'_>) -> Result<BlockHandle, Error> {
    const BAD: Error = Error::Malformed("index entry is not a block handle");
    let Lookup::Value { data: v, expiry: 0 } = e.value else { return Err(BAD) };
    let mut p = 0;
    let page = get_varint(v, &mut p).ok_or(BAD)?;
    let pages = get_varint(v, &mut p).ok_or(BAD)?;
    if p != v.len() || pages == 0 {
        return Err(BAD);
    }
    Ok(BlockHandle { page, pages })
}

impl<'a> Index<'a> {
    /// Checks the CRC (seeded with the table id and the index's first page), then [`Index::parse`]s it.
    pub fn decode(crc: Crc32c, footer: &Footer, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 != u64::from(footer.index.pages) * crate::PAGE as u64 {
            return Err(Error::Length);
        }
        check_crc(crc, footer.table_id, footer.index.page, bytes)?;
        Self::parse(footer, bytes)
    }

    /// Decodes without the CRC check and validates every entry against `footer`: `data_blocks` entries, each a
    /// restart with a whole key spanning exactly to the next restart, separators strictly ascending, handles tiling
    /// `0..data_pages` in order.
    pub fn parse(footer: &Footer, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 != u64::from(footer.index.pages) * crate::PAGE as u64 {
            return Err(Error::Length);
        }
        let block = Block::parse(bytes)?;
        if block.restarts() as u64 != u64::from(footer.data_blocks) {
            return Err(Error::Malformed("index entry count differs from the footer's block count"));
        }
        let mut next_page = 0u64;
        let mut prev: Option<&[u8]> = None;
        for i in 0..block.restarts() {
            let e = block.restart_entry(i)?;
            if e.next != block.interval_end(i) {
                return Err(Error::Malformed("index entry does not end at the next restart"));
            }
            if prev.is_some_and(|p| p >= e.suffix) {
                return Err(Error::Malformed("index separators not strictly ascending"));
            }
            let h = handle_of(&e)?;
            if u64::from(h.page) != next_page {
                return Err(Error::Malformed("data blocks do not tile the data pages"));
            }
            next_page += u64::from(h.pages);
            prev = Some(e.suffix);
        }
        if next_page != u64::from(footer.data_pages) {
            return Err(Error::Malformed("data blocks do not tile the data pages"));
        }
        Ok(Index { block })
    }

    /// Number of data blocks.
    pub fn len(&self) -> usize {
        self.block.restarts()
    }

    /// Always `false` for a decoded index (a table has at least one block).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Data block `i`'s handle and separator (`i < len()`).
    pub fn entry(&self, i: usize) -> Result<(&'a [u8], BlockHandle), Error> {
        if i >= self.len() {
            return Err(Error::Malformed("index position out of range"));
        }
        let e = self.block.restart_entry(i)?;
        Ok((e.suffix, handle_of(&e)?))
    }

    /// The table's largest key: the last separator, which is exactly the last key.
    pub fn largest(&self) -> Result<&'a [u8], Error> {
        Ok(self.entry(self.len() - 1)?.0)
    }

    /// Position of the only data block that can hold `key`: the first whose separator is `>= key`; `None` when `key`
    /// is above the table's largest key.
    pub fn find(&self, key: &[u8]) -> Result<Option<usize>, Error> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = decode_entry(self.block.data(), self.block.restart(mid))?;
            if e.suffix.cmp(key) == Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok((lo < self.len()).then_some(lo))
    }

    /// The handle of the only data block that can hold `key` ([`find`](Self::find)).
    pub fn locate(&self, key: &[u8]) -> Result<Option<BlockHandle>, Error> {
        match self.find(key)? {
            Some(i) => Ok(Some(self.entry(i)?.1)),
            None => Ok(None),
        }
    }
}
