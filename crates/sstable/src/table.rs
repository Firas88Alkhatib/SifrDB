//! A whole table in one byte slice: for tests, and for tables held in memory. The kernel reads the same parts page by
//! page (footer, then index and filter, then a data block per lookup) with the same decoders.

use crate::{Block, BlockIter, Crc32c, Error, Filter, Footer, Index, Lookup, PAGE};

/// A table held in memory: the footer, index and filter decoded (and their CRCs checked) by [`Table::open`]; each
/// data block is checked when a lookup or cursor decodes it.
#[derive(Clone, Copy, Debug)]
pub struct Table<'a> {
    crc: Crc32c,
    bytes: &'a [u8],
    footer: Footer,
    index: Index<'a>,
    filter: Filter<'a>,
}

impl<'a> Table<'a> {
    /// Decodes the footer from the last page, then the index and the filter; `bytes` must be exactly the table.
    pub fn open(crc: Crc32c, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.is_empty() || !bytes.len().is_multiple_of(PAGE) {
            return Err(Error::Length);
        }
        let footer = Footer::decode(crc, &bytes[bytes.len() - PAGE..])?;
        if footer.total_pages as usize * PAGE != bytes.len() {
            return Err(Error::Length);
        }
        // `Footer::decode` checked that the parts lie inside `total_pages`; `get` keeps this panic-free regardless.
        let index = Index::decode(crc, &footer, bytes.get(footer.index.range()).ok_or(Error::Length)?)?;
        let filter = Filter::decode(crc, &footer, bytes.get(footer.filter.range()).ok_or(Error::Length)?)?;
        Ok(Table { crc, bytes, footer, index, filter })
    }

    pub fn footer(&self) -> &Footer {
        &self.footer
    }

    pub fn index(&self) -> &Index<'a> {
        &self.index
    }

    pub fn filter(&self) -> &Filter<'a> {
        &self.filter
    }

    /// Data block `i` (`i < index().len()`), CRC checked.
    pub fn block(&self, i: usize) -> Result<Block<'a>, Error> {
        let (_, handle) = self.index.entry(i)?;
        let bytes = self.bytes.get(handle.range()).ok_or(Error::Length)?;
        Block::decode(self.crc, self.footer.table_id, handle, bytes)
    }

    /// The table's smallest key (the first key of block 0).
    pub fn smallest(&self) -> Result<&'a [u8], Error> {
        self.block(0)?.first_key()
    }

    /// The table's largest key.
    pub fn largest(&self) -> Result<&'a [u8], Error> {
        self.index.largest()
    }

    /// The state of `key`: filter, index, then the one data block that can hold it.
    pub fn get(&self, key: &[u8]) -> Result<Option<Lookup<'a>>, Error> {
        if !self.filter.may_contain(key) {
            return Ok(None);
        }
        match self.index.find(key)? {
            Some(i) => self.block(i)?.get(key),
            None => Ok(None),
        }
    }

    /// A cursor over every entry in key order, before the first (call [`TableIter::seek_to_first`] or
    /// [`TableIter::seek`]).
    pub fn iter(&self) -> TableIter<'a> {
        TableIter { table: *self, block: 0, it: None, past_end: false }
    }
}

/// A cursor over a [`Table`]: a [`BlockIter`] that moves on to the next block at a block's end.
#[derive(Debug)]
pub struct TableIter<'a> {
    table: Table<'a>,
    /// The block `it` is in.
    block: usize,
    /// `None` until the first seek decodes a block (then reused: it keeps its key buffer).
    it: Option<BlockIter<'a>>,
    /// Past the last entry without a block decoded for it (a seek above the largest key).
    past_end: bool,
}

impl<'a> TableIter<'a> {
    pub fn valid(&self) -> bool {
        !self.past_end && self.it.as_ref().is_some_and(BlockIter::valid)
    }

    pub fn key(&self) -> &[u8] {
        match &self.it {
            Some(it) if !self.past_end => it.key(),
            _ => &[],
        }
    }

    pub fn value(&self) -> Option<Lookup<'a>> {
        if self.past_end { None } else { self.it.as_ref().and_then(BlockIter::value) }
    }

    pub fn seek_to_first(&mut self) -> Result<(), Error> {
        self.past_end = false;
        self.enter(0)?.seek_to_first()?;
        self.skip_empty()
    }

    /// Positions at the first entry whose key is `>= target`.
    pub fn seek(&mut self, target: &[u8]) -> Result<(), Error> {
        self.past_end = false;
        let Some(i) = self.table.index.find(target)? else {
            // Above the largest key: past the end, without decoding a block.
            self.past_end = true;
            return Ok(());
        };
        self.enter(i)?.seek(target)?;
        // The separator may lie above the block's last key: then the answer is the next block's first entry.
        self.skip_empty()
    }

    #[allow(clippy::should_implement_trait)]
    /// Steps to the next entry; before the first seek, to the first entry.
    pub fn next(&mut self) -> Result<(), Error> {
        if self.past_end {
            return Ok(());
        }
        match &mut self.it {
            Some(it) => it.next()?,
            None => return self.seek_to_first(),
        }
        self.skip_empty()
    }

    /// Decodes block `i` into the cursor (unpositioned). After an error the cursor is not valid.
    fn enter(&mut self, i: usize) -> Result<&mut BlockIter<'a>, Error> {
        let b = match self.table.block(i) {
            Ok(b) => b,
            Err(e) => {
                if let Some(it) = &mut self.it {
                    it.seek_to_end();
                }
                return Err(e);
            }
        };
        self.block = i;
        Ok(match &mut self.it {
            Some(it) => {
                it.reset(b);
                it
            }
            None => self.it.insert(b.iter()),
        })
    }

    /// At a block's end, moves to the next block's first entry (until the last block).
    fn skip_empty(&mut self) -> Result<(), Error> {
        while !self.valid() && self.block + 1 < self.table.index.len() {
            self.enter(self.block + 1)?.seek_to_first()?;
        }
        Ok(())
    }
}
