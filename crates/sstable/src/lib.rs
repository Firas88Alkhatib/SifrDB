//! SifrDB's sorted string table (roadmap 7.2, ADR 0002): the immutable on-disk run of the LSM engine. A memtable
//! (`crates/memtable`) is flushed into one, and compaction (7.4) merges them. This crate has no I/O: the [`Builder`]
//! hands finished pages to a [`Sink`], and the decoders read pages the caller has fetched.
//!
//! # Format
//!
//! A table is a sequence of 4 KiB pages ([`PAGE`]); every part starts on a page boundary, so a data block is one
//! NVMe read into one DMA page. All integers are little-endian; varints are LEB128 of at most 5 bytes (`u32`).
//!
//! | pages | part |
//! |---|---|
//! | `0..data_pages` | data blocks, in key order |
//! | `index.page..+index.pages` | the index block |
//! | `filter.page..+filter.pages` | the bloom filter |
//! | last | the footer |
//!
//! **Block** (data and index): one or more pages; entries from offset 0, zero padding, then the trailer at the
//! block's end:
//!
//! | bytes | field |
//! |---|---|
//! | `end` | entries |
//! | ... | zero padding |
//! | `4 * r` | restart offsets (`u32`), strictly ascending, the first is 0, all `< end` |
//! | 4 | `r`: restart count, at least 1 |
//! | 4 | `end`: bytes of entries, at least 1 |
//! | 4 | CRC32C of the table id (8 bytes), the block's first page number (4 bytes), then every byte before this field |
//!
//! Seeding the CRC with the table id and the page number makes a block read from the wrong place (another table, a
//! stale table at the same LBAs, another block of this table) fail its check instead of answering for the wrong keys.
//!
//! **Entry**: `shared` (varint: bytes taken from the previous key), `unshared` (varint), `tag` (varint: 0 for a
//! tombstone, else `((len << 1) | has_expiry) + 1` for a value of `len` bytes), the `unshared` key bytes, with
//! `has_expiry` the value's expiry (`u64`, milliseconds since the Unix epoch, never 0: ADR 0013), the value bytes. An
//! entry at a restart offset has `shared = 0`, so binary search over the restarts reads whole keys; every
//! [`DEFAULT_RESTART_INTERVAL`]th entry of a data block is a restart (the index uses 1: every entry). Keys are
//! strictly ascending in a table (byte order, shorter first on a common prefix), one version per key; no per-entry LSN
//! (the footer holds the range).
//!
//! **Data blocks**: a reader accepts any block of whole pages with entries in order; how entries are packed is the
//! writer's policy ([`Builder`]): small entries fill a page, and spill into a second one when the first still has
//! more than [`SPILL_SLACK`] bytes free ([`MAX_SMALL_PAGES`]); an entry too large for a page by itself gets a block
//! of its own of `ceil((entry + 16) / 4096)` pages (large values live in the table, no value log).
//!
//! **Index block**: one entry per data block, in order: key = a separator `s` with `last key of block i <= s < first
//! key of block i + 1` (shortened: usually a few bytes), and exactly the table's last key for the last block; value =
//! `page` and `pages` as varints, never with an expiry. Data blocks tile `0..data_pages` in order. The index may span
//! several pages. The table's smallest key is the first key of block 0, its largest the last separator
//! ([`Index::largest`]).
//!
//! **Filter**: `blocks` cache-line blocks of 512 bits, then zero padding, then a CRC32C (seeded as a block's) in the
//! last 4 bytes of its last page. A key's 64-bit hash `h` ([`shard::KeyHasher`] with the footer's seed) selects block
//! `((h >> 32) * blocks) >> 32`; `k` probes take the top 9 bits of `x`, starting from `x = h as u32` and multiplying
//! `x` by `0x9E3779B9` after each (RocksDB's `FastLocalBloom`): one cache line per lookup. The builder sizes it from
//! an expected key count; more keys raise the false-positive rate, never cause false negatives.
//!
//! **Footer** (the last page; [`Footer`] has the field table): magic, version, the table id, the page layout, entry
//! and tombstone counts, the LSN range, the hash seed and bloom parameters, the count of entries with an expiry and
//! their smallest and largest expiry, and a CRC32C of the page.
//!
//! # Decoding
//!
//! Every decoder takes bytes and returns an [`Error`] on malformed input: it never panics, never reads out of bounds,
//! and its work is bounded by the input's size. `decode` functions check the CRC first; `parse` functions skip it
//! (for bytes already checked, and for fuzzing the structure checks: a fuzzer can't forge CRCs). Values are returned
//! as slices of the block ([`Lookup`]). No `unsafe`.
//!
//! Sources: the LevelDB table format (prefix compression, restarts, separators, index block, footer), RocksDB's
//! cache-local bloom filter (`util/bloom_impl.h`: `FastLocalBloomImpl`, the choice of `k` per bits per key).

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod block;
mod builder;
mod filter;
mod footer;
mod index;
mod table;
#[cfg(test)]
mod tests;

pub use block::{Block, BlockIter};
pub use builder::{BuildError, Builder, MAX_SMALL_PAGES, Options, OptionsError, SPILL_SLACK, Sink};
pub use crc32c::Crc32c;
pub use filter::{Filter, MAX_BITS_PER_KEY, bloom_k};
pub use footer::{FORMAT_VERSION, Footer, MAGIC, expiry_counts_ok};
pub use index::Index;
pub use table::{Table, TableIter};

/// The page size: every block starts on a page boundary and is a whole number of pages.
pub const PAGE: usize = 4096;

/// Restart interval of data blocks unless [`Options::restart_interval`] says otherwise.
pub const DEFAULT_RESTART_INTERVAL: u16 = 16;

/// Bloom filter bits per key unless [`Options::bits_per_key`] says otherwise (about 1 % false positives).
pub const DEFAULT_BITS_PER_KEY: u8 = 10;

/// Largest key plus value of one entry (1 GiB): keeps every block offset and entry tag within `u32`.
pub const MAX_ENTRY: usize = 1 << 30;

/// Bytes an entry's expiry takes, when it has one.
pub const EXPIRY_BYTES: usize = 8;

/// Bytes of a block trailer besides the restart array: `r`, `end`, CRC.
pub(crate) const TRAILER: usize = 12;

/// One key's state in a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// The key's value (a slice of the block) and when it expires: milliseconds since the Unix epoch, 0 for never.
    /// This crate only stores the expiry; whether it has passed is the caller's to judge
    /// ([`is_expired`](Self::is_expired)).
    Value { data: &'a [u8], expiry: u64 },
    /// The key was deleted: the tombstone shadows older tables.
    Deleted,
}

impl<'a> Lookup<'a> {
    /// A value without an expiry.
    pub const fn plain(data: &'a [u8]) -> Self {
        Lookup::Value { data, expiry: 0 }
    }

    /// Bytes an entry holds for it after its key: the value and, with one, the expiry.
    pub const fn stored_len(&self) -> usize {
        match *self {
            Lookup::Value { data, expiry: 0 } => data.len(),
            Lookup::Value { data, .. } => data.len() + EXPIRY_BYTES,
            Lookup::Deleted => 0,
        }
    }

    /// Whether it is a value whose expiry is at or before `now` (ADR 0013: expired when `now >= expiry`).
    pub const fn is_expired(&self, now: u64) -> bool {
        matches!(*self, Lookup::Value { expiry, .. } if expiry != 0 && expiry <= now)
    }
}

/// Where a block lives in its table, in pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BlockHandle {
    /// The block's first page.
    pub page: u32,
    /// Its length in pages (at least 1).
    pub pages: u32,
}

impl BlockHandle {
    /// The block's byte range in the table.
    pub fn range(self) -> core::ops::Range<usize> {
        let start = self.page as usize * PAGE;
        start..start + self.pages as usize * PAGE
    }
}

/// Why a decoder refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The stored CRC does not match the bytes (damage, or a read from the wrong place).
    Checksum,
    /// The footer's magic is not [`MAGIC`]: not a table.
    Magic,
    /// The footer's version is not one this code reads.
    Version(u32),
    /// The input's length does not fit what it describes (not whole pages, or not the page count the footer says).
    Length,
    /// A field is out of range or inconsistent with another; the text names the check.
    Malformed(&'static str),
    /// The iterator's key buffer could not grow.
    OutOfMemory,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Checksum => f.write_str("checksum mismatch"),
            Error::Magic => f.write_str("not an SSTable (bad magic)"),
            Error::Version(v) => write!(f, "unsupported SSTable version {v}"),
            Error::Length => f.write_str("input length does not match"),
            Error::Malformed(what) => write!(f, "malformed SSTable: {what}"),
            Error::OutOfMemory => f.write_str("out of memory"),
        }
    }
}

/// The CRC32C of a block, filter or footer whose first page is `page` in table `table_id`, over `bytes` (the part
/// before the CRC field).
pub(crate) fn seeded_crc(crc: Crc32c, table_id: u64, page: u32, bytes: &[u8]) -> u32 {
    let mut seed = [0u8; 12];
    seed[..8].copy_from_slice(&table_id.to_le_bytes());
    seed[8..].copy_from_slice(&page.to_le_bytes());
    crc.extend(crc.checksum(&seed), bytes)
}

/// Checks the CRC in the last 4 bytes of `bytes` (seeded as [`seeded_crc`]).
pub(crate) fn check_crc(crc: Crc32c, table_id: u64, page: u32, bytes: &[u8]) -> Result<(), Error> {
    let body = bytes.len().checked_sub(4).ok_or(Error::Length)?;
    let stored = read_u32(bytes, body).ok_or(Error::Length)?;
    if seeded_crc(crc, table_id, page, &bytes[..body]) == stored { Ok(()) } else { Err(Error::Checksum) }
}

/// The little-endian `u32` at `at`, if it is in bounds.
#[inline]
pub(crate) fn read_u32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The little-endian `u64` at `at`, if it is in bounds.
#[inline]
pub(crate) fn read_u64(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at.checked_add(8)?)?;
    let mut w = [0u8; 8];
    w.copy_from_slice(s);
    Some(u64::from_le_bytes(w))
}

/// Encoded length of a varint.
#[inline]
pub(crate) const fn varint_len(v: u32) -> usize {
    match v {
        0..=0x7F => 1,
        0x80..=0x3FFF => 2,
        0x4000..=0x1F_FFFF => 3,
        0x20_0000..=0xFFF_FFFF => 4,
        _ => 5,
    }
}

/// Appends a varint (the caller reserved room: no reallocation on the hot path).
#[inline]
pub(crate) fn put_varint(buf: &mut alloc::vec::Vec<u8>, mut v: u32) {
    if v < 0x80 {
        return buf.push(v as u8);
    }
    if v < 0x4000 {
        return buf.extend_from_slice(&[v as u8 | 0x80, (v >> 7) as u8]);
    }
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

/// Reads a varint at `*pos`, advancing it; `None` if it runs past `b` or overflows `u32`. Lengths up to `0x3FFF` (one
/// or two bytes: nearly all) take the straight path.
#[inline(always)]
pub(crate) fn get_varint(b: &[u8], pos: &mut usize) -> Option<u32> {
    let first = u32::from(*b.get(*pos)?);
    if first < 0x80 {
        *pos += 1;
        return Some(first);
    }
    let second = u32::from(*b.get(*pos + 1)?);
    if second < 0x80 {
        *pos += 2;
        return Some(first & 0x7F | second << 7);
    }
    let (v, n) = long_varint(b.get(*pos..)?)?;
    *pos += n;
    Some(v)
}

/// A varint of three bytes or more at the start of `b`, and its length.
#[cold]
fn long_varint(b: &[u8]) -> Option<(u32, usize)> {
    let mut v = 0u32;
    for (i, &byte) in b.iter().take(5).enumerate() {
        if i == 4 && byte > 0x0F {
            return None;
        }
        v |= u32::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}
