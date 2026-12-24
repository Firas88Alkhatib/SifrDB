//! The bloom filter: cache-line blocks of 512 bits, `k` probes inside one block per key (crate docs).

use alloc::vec::Vec;

use shard::KeyHasher;

use crate::{Crc32c, Error, Footer, PAGE, check_crc, seeded_crc};

/// Bytes per filter block (one cache line).
pub(crate) const BLOCK_BYTES: usize = 64;

/// Largest bits per key the builder accepts.
pub const MAX_BITS_PER_KEY: u8 = 24;

/// Multiplier that moves on to the next probe (`FastLocalBloom`'s golden-ratio constant).
const PROBE_MUL: u32 = 0x9E37_79B9;

/// Probes per key for `bits_per_key` (1..=[`MAX_BITS_PER_KEY`]), RocksDB's choice for cache-local filters (lower than
/// the `ln 2 * bits` of a classic bloom filter, as a block's fill varies). 0 for 0 or above the maximum.
pub const fn bloom_k(bits_per_key: u8) -> u8 {
    // RocksDB `FastLocalBloomImpl::ChooseNumProbes` thresholds in millibits per key.
    let m = bits_per_key as u32 * 1000;
    match bits_per_key {
        0 => 0,
        b if b > MAX_BITS_PER_KEY => 0,
        _ if m <= 2080 => 1,
        _ if m <= 3580 => 2,
        _ if m <= 5100 => 3,
        _ if m <= 6640 => 4,
        _ if m <= 8300 => 5,
        _ if m <= 10070 => 6,
        _ if m <= 11720 => 7,
        _ if m <= 14001 => 8,
        _ if m <= 16050 => 9,
        _ if m <= 18300 => 10,
        _ if m <= 22001 => 11,
        _ => 12,
    }
}

/// Filter blocks for `keys` keys at `bits_per_key` (at least one); `None` above `u32::MAX` blocks.
pub(crate) fn blocks_for(keys: u64, bits_per_key: u8) -> Option<u32> {
    let bits = keys.checked_mul(u64::from(bits_per_key))?;
    u32::try_from(bits.div_ceil(512).max(1)).ok()
}

/// Pages of a filter of `blocks` blocks (its CRC included).
pub(crate) fn pages_for(blocks: u32) -> u64 {
    (u64::from(blocks) * BLOCK_BYTES as u64 + 4).div_ceil(PAGE as u64)
}

/// Calls `f(byte, mask)` for each of the `k` probes of hash `h` in a filter of `blocks` blocks until it returns
/// `false`; returns whether all returned `true`. Byte offsets are below `blocks * 64`.
#[inline(always)]
fn probes(h: u64, blocks: u32, k: u8, mut f: impl FnMut(usize, u8) -> bool) -> bool {
    let base = ((((h >> 32) * u64::from(blocks)) >> 32) as usize) * BLOCK_BYTES;
    let mut x = h as u32;
    for _ in 0..k {
        let bit = (x >> 23) as usize;
        if !f(base + (bit >> 3), 1 << (bit & 7)) {
            return false;
        }
        x = x.wrapping_mul(PROBE_MUL);
    }
    true
}

/// A decoded filter borrowing its pages.
#[derive(Clone, Copy, Debug)]
pub struct Filter<'a> {
    /// Exactly `blocks * 64` bytes.
    bits: &'a [u8],
    blocks: u32,
    k: u8,
    hasher: KeyHasher,
}

impl<'a> Filter<'a> {
    /// Checks the filter's CRC (seeded with the table id and its first page), then [`Filter::parse`]s it.
    pub fn decode(crc: Crc32c, footer: &Footer, bytes: &'a [u8]) -> Result<Self, Error> {
        check_crc(crc, footer.table_id, footer.filter.page, bytes)?;
        Self::parse(footer, bytes)
    }

    /// Takes the filter's layout from `footer` (its block count, probes and seed) without the CRC check: `bytes` must
    /// be its `footer.filter.pages` pages, and those must hold the blocks and the CRC.
    pub fn parse(footer: &Footer, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() as u64 != u64::from(footer.filter.pages) * PAGE as u64 {
            return Err(Error::Length);
        }
        if footer.bloom_k == 0 || footer.bloom_k > MAX_BITS_PER_KEY || footer.bloom_blocks == 0 {
            return Err(Error::Malformed("bloom parameters"));
        }
        let len = footer.bloom_blocks as usize * BLOCK_BYTES;
        if len + 4 > bytes.len() {
            return Err(Error::Malformed("bloom blocks larger than the filter pages"));
        }
        Ok(Filter { bits: &bytes[..len], blocks: footer.bloom_blocks, k: footer.bloom_k, hasher: footer.hasher() })
    }

    /// The hash [`may_contain_hash`](Self::may_contain_hash) takes, for probing several filters with one seed.
    #[inline]
    pub fn hash(&self, key: &[u8]) -> u64 {
        self.hasher.hash(key)
    }

    /// `false` only if `key` is certainly not in the table.
    #[inline]
    pub fn may_contain(&self, key: &[u8]) -> bool {
        self.may_contain_hash(self.hash(key))
    }

    /// [`may_contain`](Self::may_contain) for a hash from [`hash`](Self::hash) (or a filter with the same seed).
    #[inline]
    pub fn may_contain_hash(&self, h: u64) -> bool {
        let bits = self.bits;
        // `probes` keeps offsets below `blocks * 64 == bits.len()`; `get` keeps the decoder panic-free regardless.
        probes(h, self.blocks, self.k, |i, m| bits.get(i).is_some_and(|b| b & m != 0))
    }
}

/// The filter under construction: its finished pages, sized up front, with bits set as keys come.
#[derive(Debug)]
pub(crate) struct FilterWriter {
    /// `pages_for(blocks) * PAGE` bytes: blocks, zero padding, the CRC slot.
    buf: Vec<u8>,
    blocks: u32,
    k: u8,
    hasher: KeyHasher,
}

impl FilterWriter {
    /// Allocates the zeroed pages; `None` if the allocation fails.
    pub(crate) fn new(blocks: u32, k: u8, seed: u64) -> Option<Self> {
        let len = usize::try_from(pages_for(blocks)).ok()?.checked_mul(PAGE)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).ok()?;
        buf.resize(len, 0);
        Some(FilterWriter { buf, blocks, k, hasher: KeyHasher::new(seed) })
    }

    #[inline]
    pub(crate) fn add(&mut self, key: &[u8]) {
        let h = self.hasher.hash(key);
        let buf = &mut self.buf;
        probes(h, self.blocks, self.k, |i, m| {
            buf[i] |= m;
            true
        });
    }

    pub(crate) fn blocks(&self) -> u32 {
        self.blocks
    }

    pub(crate) fn pages(&self) -> u32 {
        (self.buf.len() / PAGE) as u32
    }

    /// Writes the CRC for a filter whose first page is `page` and returns the pages.
    pub(crate) fn finish(&mut self, crc: Crc32c, table_id: u64, page: u32) -> &[u8] {
        let body = self.buf.len() - 4;
        let c = seeded_crc(crc, table_id, page, &self.buf[..body]);
        self.buf[body..].copy_from_slice(&c.to_le_bytes());
        &self.buf
    }
}
