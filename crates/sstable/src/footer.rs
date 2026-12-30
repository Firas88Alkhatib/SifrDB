//! The footer: the table's last page, read first.

use shard::KeyHasher;

use crate::{
    BlockHandle, Crc32c, Error, PAGE,
    filter::{MAX_BITS_PER_KEY, pages_for},
    read_u32, read_u64,
};

/// The footer's magic.
pub const MAGIC: [u8; 8] = *b"SIFRSST\x01";

/// The format version this code writes and reads (1, without expiries, is refused: development images only).
pub const FORMAT_VERSION: u32 = 2;

/// Offset of the footer's CRC: CRC32C of bytes `0..CRC_AT` (not seeded: the page names its table).
const CRC_AT: usize = PAGE - 4;

/// Bytes of the footer's fields (the rest up to the CRC is zero).
const FIELDS: usize = 128;

/// A table's footer. Layout (little-endian):
///
/// | offset | bytes | field |
/// |---|---|---|
/// | 0 | 8 | [`MAGIC`] |
/// | 8 | 4 | version ([`FORMAT_VERSION`]) |
/// | 12 | 4 | flags (0) |
/// | 16 | 8 | `table_id` |
/// | 24 | 4 | `total_pages` (the footer included) |
/// | 28 | 4 | `data_pages` (data blocks are pages `0..data_pages`) |
/// | 32 | 4 | `data_blocks` |
/// | 36 | 4 + 4 | `index`: first page, pages |
/// | 44 | 4 + 4 | `filter`: first page, pages |
/// | 52 | 4 | `bloom_blocks` (512-bit blocks) |
/// | 56 | 1 | `bloom_k` (probes) |
/// | 57 | 1 | `bits_per_key` (as configured; informational) |
/// | 58 | 2 | `restart_interval` of the data blocks (informational) |
/// | 60 | 4 | reserved (0) |
/// | 64 | 8 | `entries` |
/// | 72 | 8 | `tombstones` |
/// | 80 | 8 | `min_lsn` |
/// | 88 | 8 | `max_lsn` |
/// | 96 | 8 | `hash_seed` (the bloom filter's [`KeyHasher`] seed) |
/// | 104 | 8 | `expiring`: entries with an expiry |
/// | 112 | 8 | `min_expiry`: the smallest expiry (0 without any) |
/// | 120 | 8 | `max_expiry`: the largest expiry (0 without any) |
/// | 128 | 3964 | zero |
/// | 4092 | 4 | CRC32C of bytes `0..4092` |
///
/// [`Footer::decode`] accepts only a consistent layout: parts in the order data, index, filter, footer, each
/// starting where the previous ends, at least one data block per page run and one entry per block, a filter exactly as
/// long as its blocks need, `min_lsn <= max_lsn`, and counts and expiries as [`expiry_counts_ok`] says. The caller
/// checks `table_id` against its manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footer {
    pub table_id: u64,
    pub total_pages: u32,
    pub data_pages: u32,
    pub data_blocks: u32,
    pub index: BlockHandle,
    pub filter: BlockHandle,
    pub bloom_blocks: u32,
    pub bloom_k: u8,
    pub bits_per_key: u8,
    pub restart_interval: u16,
    pub entries: u64,
    pub tombstones: u64,
    pub min_lsn: u64,
    pub max_lsn: u64,
    pub hash_seed: u64,
    pub expiring: u64,
    pub min_expiry: u64,
    pub max_expiry: u64,
}

/// Whether a table's counts and expiry range agree with each other: `tombstones + expiring <= entries`; without
/// entries that expire both bounds are 0, else `1 <= min_expiry <= max_expiry`.
pub const fn expiry_counts_ok(entries: u64, tombstones: u64, expiring: u64, min_expiry: u64, max_expiry: u64) -> bool {
    let counts = match tombstones.checked_add(expiring) {
        Some(n) => n <= entries,
        None => false,
    };
    let range =
        if expiring == 0 { min_expiry == 0 && max_expiry == 0 } else { min_expiry >= 1 && min_expiry <= max_expiry };
    counts && range
}

impl Footer {
    /// The bloom filter's hasher.
    pub fn hasher(&self) -> KeyHasher {
        KeyHasher::new(self.hash_seed)
    }

    /// Handle of the footer page.
    pub fn handle(&self) -> BlockHandle {
        BlockHandle { page: self.total_pages.saturating_sub(1), pages: 1 }
    }

    /// Encodes into one page.
    pub fn encode(&self, crc: Crc32c, page: &mut [u8; PAGE]) {
        page.fill(0);
        page[0..8].copy_from_slice(&MAGIC);
        page[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        page[16..24].copy_from_slice(&self.table_id.to_le_bytes());
        page[24..28].copy_from_slice(&self.total_pages.to_le_bytes());
        page[28..32].copy_from_slice(&self.data_pages.to_le_bytes());
        page[32..36].copy_from_slice(&self.data_blocks.to_le_bytes());
        page[36..40].copy_from_slice(&self.index.page.to_le_bytes());
        page[40..44].copy_from_slice(&self.index.pages.to_le_bytes());
        page[44..48].copy_from_slice(&self.filter.page.to_le_bytes());
        page[48..52].copy_from_slice(&self.filter.pages.to_le_bytes());
        page[52..56].copy_from_slice(&self.bloom_blocks.to_le_bytes());
        page[56] = self.bloom_k;
        page[57] = self.bits_per_key;
        page[58..60].copy_from_slice(&self.restart_interval.to_le_bytes());
        page[64..72].copy_from_slice(&self.entries.to_le_bytes());
        page[72..80].copy_from_slice(&self.tombstones.to_le_bytes());
        page[80..88].copy_from_slice(&self.min_lsn.to_le_bytes());
        page[88..96].copy_from_slice(&self.max_lsn.to_le_bytes());
        page[96..104].copy_from_slice(&self.hash_seed.to_le_bytes());
        page[104..112].copy_from_slice(&self.expiring.to_le_bytes());
        page[112..120].copy_from_slice(&self.min_expiry.to_le_bytes());
        page[120..128].copy_from_slice(&self.max_expiry.to_le_bytes());
        let c = crc.checksum(&page[..CRC_AT]);
        page[CRC_AT..].copy_from_slice(&c.to_le_bytes());
    }

    /// Decodes the table's last page: CRC, then [`Footer::parse`].
    pub fn decode(crc: Crc32c, page: &[u8]) -> Result<Self, Error> {
        if page.len() != PAGE {
            return Err(Error::Length);
        }
        let stored = read_u32(page, CRC_AT).ok_or(Error::Length)?;
        if crc.checksum(&page[..CRC_AT]) != stored {
            return Err(Error::Checksum);
        }
        Self::parse(page)
    }

    /// Decodes and checks the fields without the CRC check (fuzzing): magic, version, flags and reserved bytes, then
    /// the layout ([`Footer`]).
    pub fn parse(page: &[u8]) -> Result<Self, Error> {
        if page.len() != PAGE {
            return Err(Error::Length);
        }
        if page[..8] != MAGIC {
            return Err(Error::Magic);
        }
        let u32_at = |at| read_u32(page, at).ok_or(Error::Length);
        let u64_at = |at| read_u64(page, at).ok_or(Error::Length);
        let version = u32_at(8)?;
        if version != FORMAT_VERSION {
            return Err(Error::Version(version));
        }
        if u32_at(12)? != 0 || u32_at(60)? != 0 || page[FIELDS..CRC_AT].iter().any(|&b| b != 0) {
            return Err(Error::Malformed("footer flags or reserved bytes set"));
        }
        let f = Footer {
            table_id: u64_at(16)?,
            total_pages: u32_at(24)?,
            data_pages: u32_at(28)?,
            data_blocks: u32_at(32)?,
            index: BlockHandle { page: u32_at(36)?, pages: u32_at(40)? },
            filter: BlockHandle { page: u32_at(44)?, pages: u32_at(48)? },
            bloom_blocks: u32_at(52)?,
            bloom_k: page[56],
            bits_per_key: page[57],
            restart_interval: u16::from_le_bytes([page[58], page[59]]),
            entries: u64_at(64)?,
            tombstones: u64_at(72)?,
            min_lsn: u64_at(80)?,
            max_lsn: u64_at(88)?,
            hash_seed: u64_at(96)?,
            expiring: u64_at(104)?,
            min_expiry: u64_at(112)?,
            max_expiry: u64_at(120)?,
        };
        f.validate()?;
        Ok(f)
    }

    /// The layout checks of [`Footer::decode`] (all arithmetic in `u64`: no overflow).
    pub fn validate(&self) -> Result<(), Error> {
        let malformed = Err(Error::Malformed("footer layout"));
        let end = |h: BlockHandle| u64::from(h.page) + u64::from(h.pages);
        if self.data_blocks == 0
            || self.data_blocks > self.data_pages
            || self.index.page != self.data_pages
            || self.index.pages == 0
            || u64::from(self.filter.page) != end(self.index)
            || self.filter.pages == 0
            || end(self.filter) + 1 != u64::from(self.total_pages)
        {
            return malformed;
        }
        if self.bloom_blocks == 0
            || self.bloom_k == 0
            || self.bloom_k > MAX_BITS_PER_KEY
            || pages_for(self.bloom_blocks) != u64::from(self.filter.pages)
        {
            return Err(Error::Malformed("bloom parameters"));
        }
        if self.entries < u64::from(self.data_blocks) || self.min_lsn > self.max_lsn {
            return Err(Error::Malformed("footer counts or LSN range"));
        }
        if !expiry_counts_ok(self.entries, self.tombstones, self.expiring, self.min_expiry, self.max_expiry) {
            return Err(Error::Malformed("footer tombstone and expiry counts or expiry range"));
        }
        Ok(())
    }
}
