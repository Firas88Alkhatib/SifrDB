//! The header of a core's share of the disk (roadmap 6.2, layout of roadmap 7.3a, ADR 0010): what a core finds at the
//! start of its LBA range, where the parts of the range lie, and the boot decision over every core's.
//!
//! # Layout of a core's range
//!
//! Each core owns an equal, 1 MiB-aligned range of the namespace (roadmap 5.2). [`layout`] splits it, by the range's
//! size `R` in whole MiB, into parts that each start on a MiB boundary (so on a page and on any device block):
//!
//! | part | size | at 256 MiB | at 1 TiB |
//! |---|---|---|---|
//! | header | 1 MiB: the superblock in its first [`SUPER_BYTES`], the rest zero | 1 MiB | 1 MiB |
//! | manifest | `clamp(R / 1024, 1 MiB, 64 MiB)`: two halves (`crates/lsm`) | 1 MiB | 64 MiB |
//! | write-ahead log | `clamp(R / 4, 4 MiB, 2 GiB)`, circular (`crates/wal`, [`WAL_SECTOR`]s) | 64 MiB | 2 GiB |
//! | tables | the rest, cut to whole pages: SSTable extents (`crates/lsm`), at least 4 MiB | 190 MiB | ~1022 GiB |
//!
//! The log only has to hold what is not yet in tables: the active memtable, the frozen one being flushed, and the
//! slack a flush needs to finish; recovery replays at most that much. The manifest's half holds a snapshot of every
//! live table (at most ~600 B each with keys cut to 256 B): 1 MiB holds ~850 tables, 64 MiB ~55k.
//!
//! The log's sectors are 4 KiB whatever the device's block size (512..=4096): a sector is one DMA page, a batch's
//! runs always start on a page, and the 32-byte sector header costs 0.8 % instead of 6 %. A device block is the unit
//! the device writes atomically; a sector torn between its blocks fails its CRC, which the log treats as a torn write.
//!
//! # Superblock
//!
//! [`SUPER_BYTES`] bytes, little-endian; bytes past the fields are zero (checked) and covered by the CRC. Every
//! region field is in device blocks from the range's start, and must equal what [`layout`] gives the geometry:
//!
//! | offset | bytes | field |
//! |---|---|---|
//! | 0 | 8 | magic `"SIFRSUPR"` |
//! | 8 | 4 | version (3; older ones are refused) |
//! | 12 | 4 | this range's core |
//! | 16 | 4 | cores (ranges) of the layout |
//! | 20 | 4 | device block size |
//! | 24 | 8 | blocks of the range |
//! | 32 | 8 | the key-hash seed (the same on every core: keys route to the same owner after a reboot) |
//! | 40 | 4 | the log id (`wal::Config`; the manifest derives its own ids from it) |
//! | 44 | 4 | the log's sector size |
//! | 48 | 8 | the log region's first block |
//! | 56 | 8 | the log region's blocks |
//! | 64 | 12 | zero |
//! | 76 | 4 | CRC32C of bytes `0..76` and `80..SUPER_BYTES` |
//! | 80 | 8 | the manifest region's first block |
//! | 88 | 8 | the manifest region's blocks |
//!
//! Older versions (development images only): 1, the whole range after the header as the log; 2, tables and manifest
//! edits without expiries (ADR 0013).
//! | 96 | 8 | the table area's first block |
//! | 104 | 8 | the table area's blocks |
//! | 112 | 3984 | zero |
//!
//! # Boot
//!
//! [`decide`] over every core's superblock: all blank (zeros) is a fresh disk, to be formatted; all valid, each for
//! its own core and the current geometry, with one seed, is a formatted disk to recover; some valid that way and the
//! rest blank is a format that stopped part way, to be finished with that seed ([`Decision::Resume`]); anything else
//! (a bad CRC, an unknown version, a different core count or range size, two seeds) is refused, and the caller must
//! neither overwrite anything nor serve writes it cannot make durable.

use crate::{Crc32c, MAX_SECTOR};

/// Bytes of the header area at the start of every core's range.
pub const HEADER_BYTES: u64 = 1 << 20;
/// Bytes of the superblock (one page).
pub const SUPER_BYTES: usize = 4096;
/// The write-ahead log's sector size.
pub const WAL_SECTOR: u32 = MAX_SECTOR;
/// `"SIFRSUPR"`.
pub const SUPER_MAGIC: [u8; 8] = *b"SIFRSUPR";
/// The layout version this crate writes and reads (1 was roadmap 6.2's: header and log only; 2 had the
/// same regions, with tables and manifest edits without expiries, ADR 0013).
pub const SUPER_VERSION: u32 = 3;

const CRC_OFF: usize = 76;
const CRC_END: usize = 80;
/// End of the fields; zero from here to the end of the page.
const FIELDS_END: usize = 112;

const MIB: u64 = 1 << 20;
/// Bytes of a page (the table area's unit, an SSTable page).
const PAGE: u64 = 4096;
/// Smallest and largest manifest region; the range's 1/1024 in between.
const MANIFEST_MIN: u64 = MIB;
const MANIFEST_MAX: u64 = 64 * MIB;
/// Smallest and largest log region; the range's 1/4 in between.
const WAL_MIN: u64 = 4 * MIB;
const WAL_MAX: u64 = 2048 * MIB;
/// Smallest table area.
const TABLES_MIN: u64 = 4 * MIB;

/// One core's superblock (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub core: u32,
    pub cores: u32,
    pub block_size: u32,
    pub range_blocks: u64,
    pub seed: u64,
    pub log_id: u32,
    pub wal_sector: u32,
    pub wal_start: u64,
    pub wal_blocks: u64,
    pub manifest_start: u64,
    pub manifest_blocks: u64,
    pub table_start: u64,
    pub table_blocks: u64,
}

/// A part of a core's range, in device blocks from the range's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub blocks: u64,
}

impl Region {
    /// The first block past it.
    pub const fn end(&self) -> u64 {
        self.start + self.blocks
    }
}

/// Where the parts of a core's range lie (module docs), in device blocks from the range's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The device's block size.
    pub block_size: u32,
    pub manifest: Region,
    pub wal: Region,
    pub tables: Region,
}

impl Layout {
    /// Device blocks per 4 KiB page.
    pub const fn blocks_per_page(&self) -> u64 {
        PAGE / self.block_size as u64
    }

    /// Pages of the table area.
    pub const fn table_pages(&self) -> u64 {
        self.tables.blocks / self.blocks_per_page()
    }

    /// Pages of the manifest region.
    pub const fn manifest_pages(&self) -> u64 {
        self.manifest.blocks / self.blocks_per_page()
    }

    /// Sectors ([`WAL_SECTOR`]) of the log region.
    pub const fn wal_sectors(&self) -> u64 {
        self.wal.blocks / (WAL_SECTOR as u64 / self.block_size as u64)
    }
}

/// What a core's range is: its core, the layout's core count, the device's block size and the range's blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub core: u32,
    pub cores: u32,
    pub block_size: u32,
    pub range_blocks: u64,
}

/// The layout of a range of this geometry (module docs). `None` if the block size is not a power of two in
/// `512..=4096`, or the range is smaller than the parts' minimums (10 MiB).
pub fn layout(g: Geometry) -> Option<Layout> {
    let bs = u64::from(g.block_size);
    if !g.block_size.is_power_of_two() || !(512..=u64::from(WAL_SECTOR)).contains(&bs) {
        return None;
    }
    // Every size below is computed in bytes; a range of `u64::MAX` blocks of 4 KiB would overflow, so cap it (far
    // above any namespace) before multiplying.
    let bytes = g.range_blocks.min(u64::MAX / 4096) * bs;
    let mib = bytes / MIB;
    let manifest = (mib / 1024).clamp(MANIFEST_MIN / MIB, MANIFEST_MAX / MIB) * MIB;
    let wal = (mib / 4).clamp(WAL_MIN / MIB, WAL_MAX / MIB) * MIB;
    let tables_at = HEADER_BYTES + manifest + wal;
    let tables = (bytes / PAGE * PAGE).checked_sub(tables_at)?;
    if tables < TABLES_MIN {
        return None;
    }
    let r = |start: u64, len: u64| Region { start: start / bs, blocks: len / bs };
    Some(Layout {
        block_size: g.block_size,
        manifest: r(HEADER_BYTES, manifest),
        wal: r(HEADER_BYTES + manifest, wal),
        tables: r(tables_at, tables),
    })
}

/// Where the log region lies in a range of this geometry: `(first block, blocks)` ([`layout`]'s `wal`).
pub fn wal_region(g: Geometry) -> Option<(u64, u64)> {
    layout(g).map(|l| (l.wal.start, l.wal.blocks))
}

impl Superblock {
    /// A new superblock for a range of geometry `g` (`None`: [`layout`] has none).
    pub fn new(g: Geometry, seed: u64, log_id: u32) -> Option<Superblock> {
        let l = layout(g)?;
        Some(Superblock {
            core: g.core,
            cores: g.cores,
            block_size: g.block_size,
            range_blocks: g.range_blocks,
            seed,
            log_id,
            wal_sector: WAL_SECTOR,
            wal_start: l.wal.start,
            wal_blocks: l.wal.blocks,
            manifest_start: l.manifest.start,
            manifest_blocks: l.manifest.blocks,
            table_start: l.tables.start,
            table_blocks: l.tables.blocks,
        })
    }

    /// The layout it records.
    pub fn layout(&self) -> Layout {
        Layout {
            block_size: self.block_size,
            manifest: Region { start: self.manifest_start, blocks: self.manifest_blocks },
            wal: Region { start: self.wal_start, blocks: self.wal_blocks },
            tables: Region { start: self.table_start, blocks: self.table_blocks },
        }
    }

    /// The geometry it was written for.
    pub fn geometry(&self) -> Geometry {
        Geometry { core: self.core, cores: self.cores, block_size: self.block_size, range_blocks: self.range_blocks }
    }

    /// Sectors of the log region.
    pub fn wal_sectors(&self) -> u64 {
        self.wal_blocks / (u64::from(self.wal_sector) / u64::from(self.block_size))
    }

    /// Writes it into `out` (at least [`SUPER_BYTES`]; the first `SUPER_BYTES` bytes are all written).
    pub fn encode(&self, crc: Crc32c, out: &mut [u8]) {
        let b = &mut out[..SUPER_BYTES];
        b.fill(0);
        b[0..8].copy_from_slice(&SUPER_MAGIC);
        b[8..12].copy_from_slice(&SUPER_VERSION.to_le_bytes());
        b[12..16].copy_from_slice(&self.core.to_le_bytes());
        b[16..20].copy_from_slice(&self.cores.to_le_bytes());
        b[20..24].copy_from_slice(&self.block_size.to_le_bytes());
        b[24..32].copy_from_slice(&self.range_blocks.to_le_bytes());
        b[32..40].copy_from_slice(&self.seed.to_le_bytes());
        b[40..44].copy_from_slice(&self.log_id.to_le_bytes());
        b[44..48].copy_from_slice(&self.wal_sector.to_le_bytes());
        b[48..56].copy_from_slice(&self.wal_start.to_le_bytes());
        b[56..64].copy_from_slice(&self.wal_blocks.to_le_bytes());
        b[80..88].copy_from_slice(&self.manifest_start.to_le_bytes());
        b[88..96].copy_from_slice(&self.manifest_blocks.to_le_bytes());
        b[96..104].copy_from_slice(&self.table_start.to_le_bytes());
        b[104..112].copy_from_slice(&self.table_blocks.to_le_bytes());
        let c = checksum(crc, b);
        b[CRC_OFF..CRC_END].copy_from_slice(&c.to_le_bytes());
    }
}

fn checksum(crc: Crc32c, b: &[u8]) -> u32 {
    crc.extend(crc.checksum(&b[..CRC_OFF]), &b[CRC_END..SUPER_BYTES])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

/// What a core's first [`SUPER_BYTES`] hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// All zeros: never formatted.
    Blank,
    Valid(Superblock),
    Invalid(Invalid),
}

/// Why a superblock is not valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Not a SifrDB superblock (another magic, or bytes that are not zero).
    Magic,
    Version(u32),
    Crc,
    /// The CRC matches, but the fields contradict each other (a region other than [`layout`] gives, a sector size
    /// other than [`WAL_SECTOR`], a log id of 0, bytes past the fields that are not zero).
    Fields,
}

/// Reads a superblock from `b` (at least [`SUPER_BYTES`]).
pub fn decode(crc: Crc32c, b: &[u8]) -> Found {
    let b = &b[..SUPER_BYTES];
    if b.iter().all(|&x| x == 0) {
        return Found::Blank;
    }
    if b[0..8] != SUPER_MAGIC {
        return Found::Invalid(Invalid::Magic);
    }
    let version = le32(b, 8);
    if version != SUPER_VERSION {
        return Found::Invalid(Invalid::Version(version));
    }
    if le32(b, CRC_OFF) != checksum(crc, b) {
        return Found::Invalid(Invalid::Crc);
    }
    let sb = Superblock {
        core: le32(b, 12),
        cores: le32(b, 16),
        block_size: le32(b, 20),
        range_blocks: le64(b, 24),
        seed: le64(b, 32),
        log_id: le32(b, 40),
        wal_sector: le32(b, 44),
        wal_start: le64(b, 48),
        wal_blocks: le64(b, 56),
        manifest_start: le64(b, 80),
        manifest_blocks: le64(b, 88),
        table_start: le64(b, 96),
        table_blocks: le64(b, 104),
    };
    // Every position is checked before any arithmetic on it: the regions must be exactly what this geometry gives.
    let fields_ok = sb.wal_sector == WAL_SECTOR
        && sb.log_id != 0
        && sb.core < sb.cores
        && b[64..CRC_OFF].iter().all(|&x| x == 0)
        && b[FIELDS_END..].iter().all(|&x| x == 0)
        && layout(sb.geometry()) == Some(sb.layout());
    if fields_ok { Found::Valid(sb) } else { Found::Invalid(Invalid::Fields) }
}

/// What to do with the disk at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Every range is blank: format each (a new seed, a new log per core).
    Format,
    /// Every range is formatted for this geometry with this seed: recover each core's log.
    Recover { seed: u64 },
    /// A format that stopped part way (a crash, or a core that failed to start): every non-blank range is formatted
    /// for this geometry with this seed, the others are blank. Finish it: format the blank ones with `seed`, and check
    /// that the formatted ones hold empty logs (no write is accepted before every core's log started).
    Resume { seed: u64 },
    /// Neither: touch nothing and do not serve.
    Refuse { core: u32, why: Refusal },
}

/// Why [`decide`] refused, for the first core found wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Invalid(Invalid),
    /// Formatted for another geometry: `found` (another core count, block size or range size, or another core's).
    Geometry {
        found: Geometry,
        expected: Geometry,
    },
    /// Another seed than core 0's (the ranges come from different formats).
    Seed,
    /// No cores at all.
    NoCores,
}

/// The boot decision (module docs) over each core's `(found, expected geometry)`, in core order.
pub fn decide(cores: &[(Found, Geometry)]) -> Decision {
    if cores.is_empty() {
        return Decision::Refuse { core: 0, why: Refusal::NoCores };
    }
    let mut seed = None;
    let mut blanks = 0;
    for (i, &(found, expected)) in cores.iter().enumerate() {
        let core = i as u32;
        match found {
            Found::Invalid(e) => return Decision::Refuse { core, why: Refusal::Invalid(e) },
            Found::Blank => blanks += 1,
            Found::Valid(sb) => {
                if sb.geometry() != expected {
                    return Decision::Refuse { core, why: Refusal::Geometry { found: sb.geometry(), expected } };
                }
                if *seed.get_or_insert(sb.seed) != sb.seed {
                    return Decision::Refuse { core, why: Refusal::Seed };
                }
            }
        }
    }
    match seed {
        None => Decision::Format,
        Some(seed) if blanks == 0 => Decision::Recover { seed },
        Some(seed) => Decision::Resume { seed },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const C: Crc32c = Crc32c::SOFTWARE;

    fn geo(core: u32) -> Geometry {
        Geometry { core, cores: 4, block_size: 512, range_blocks: 256 << 11 }
    }

    fn sb(core: u32, seed: u64) -> Superblock {
        Superblock::new(geo(core), seed, 0x1234_0000 + core).unwrap()
    }

    fn bytes(s: &Superblock) -> [u8; SUPER_BYTES] {
        let mut b = [0xA5; SUPER_BYTES];
        s.encode(C, &mut b);
        b
    }

    const MB: u64 = 1 << 20;

    /// The layout of a range of `mib` MiB in blocks of `bs` bytes, as byte offsets: `(manifest, wal, tables)` each
    /// `(start, len)`.
    fn bytes_of(bs: u32, range: u64) -> Option<[(u64, u64); 3]> {
        let l = layout(Geometry { block_size: bs, range_blocks: range / u64::from(bs), ..geo(0) })?;
        let b = |r: Region| (r.start * u64::from(bs), r.blocks * u64::from(bs));
        Some([b(l.manifest), b(l.wal), b(l.tables)])
    }

    #[test]
    fn layout_by_range_size() {
        // The test image's 256 MiB per core: 1 MiB header, 1 MiB manifest, 64 MiB log, 190 MiB of tables.
        for bs in [512, 4096] {
            assert_eq!(bytes_of(bs, 256 * MB), Some([(MB, MB), (2 * MB, 64 * MB), (66 * MB, 190 * MB)]), "{bs}");
        }
        // 1 GiB, 16 GiB, 1 TiB, 64 TiB: the manifest grows with the range up to 64 MiB, the log up to 2 GiB.
        assert_eq!(bytes_of(512, 1024 * MB), Some([(MB, MB), (2 * MB, 256 * MB), (258 * MB, 766 * MB)]));
        let gib = 1024 * MB;
        assert_eq!(
            bytes_of(4096, 16 * gib),
            Some([(MB, 16 * MB), (17 * MB, 2048 * MB), (2065 * MB, 16 * gib - 2065 * MB)])
        );
        let tib = 1024 * gib;
        assert_eq!(bytes_of(4096, tib), Some([(MB, 64 * MB), (65 * MB, 2048 * MB), (2113 * MB, tib - 2113 * MB)]));
        assert_eq!(
            bytes_of(4096, 64 * tib),
            Some([(MB, 64 * MB), (65 * MB, 2048 * MB), (2113 * MB, 64 * tib - 2113 * MB)])
        );
        // The smallest range: 1 + 1 + 4 + 4 MiB; one page less has no room for tables.
        assert_eq!(bytes_of(512, 10 * MB), Some([(MB, MB), (2 * MB, 4 * MB), (6 * MB, 4 * MB)]));
        assert_eq!(bytes_of(512, 10 * MB - 4096), None);
        // A range end that is not a whole page is cut from the tables.
        let l = layout(Geometry { block_size: 512, range_blocks: (256 << 11) + 7, ..geo(0) }).unwrap();
        assert_eq!(l.tables.blocks, 190 << 11);
        for bs in [0, 256, 1000, 8192] {
            assert_eq!(layout(Geometry { block_size: bs, ..geo(0) }), None, "block size {bs}");
        }
        // Huge block counts neither overflow nor panic.
        let l = layout(Geometry { range_blocks: u64::MAX, ..geo(0) }).unwrap();
        assert_eq!((l.manifest.start, l.wal.start), (2048, 2048 + 64 * 2048));
        let s = sb(1, 7);
        assert_eq!(s.wal_sectors(), 64 * 256);
        assert_eq!(s.layout().wal_sectors(), s.wal_sectors());
        assert_eq!(wal_region(geo(1)), Some((s.wal_start, s.wal_blocks)));
        assert_eq!(
            (s.layout().table_pages(), s.layout().manifest_pages(), s.layout().blocks_per_page()),
            (190 * 256, 256, 8)
        );
    }

    /// Every part starts on a MiB boundary, they tile the range in order without overlap, and stay within it, for
    /// every range size from the smallest to a few GiB and both block sizes.
    #[test]
    fn layout_parts_tile_the_range() {
        for bs in [512u32, 1024, 4096] {
            for mib in (10..5000).step_by(7).chain([u64::from(u32::MAX), 1 << 30]) {
                let range = mib * MB / u64::from(bs) + 3;
                let l = layout(Geometry { block_size: bs, range_blocks: range, ..geo(0) }).unwrap();
                let mb = MB / u64::from(bs);
                assert_eq!(l.manifest.start, mb);
                assert_eq!(l.wal.start, l.manifest.end());
                assert_eq!(l.tables.start, l.wal.end());
                assert!(l.tables.end() <= range);
                for r in [l.manifest, l.wal, l.tables] {
                    assert_eq!(r.start % mb, 0);
                    assert_eq!(r.blocks % l.blocks_per_page(), 0);
                }
                assert!(l.manifest.blocks.is_multiple_of(2 * l.blocks_per_page()), "two halves of whole pages");
                assert!(l.wal.blocks.is_multiple_of(u64::from(WAL_SECTOR) / u64::from(bs)));
            }
        }
    }

    #[test]
    fn round_trip_and_every_bit_flip_is_caught() {
        let s = sb(2, 0xDEAD_BEEF_0123_4567);
        let b = bytes(&s);
        assert_eq!(&b[..8], b"SIFRSUPR");
        assert_eq!(decode(C, &b), Found::Valid(s));
        for byte in 0..SUPER_BYTES {
            for bit in 0..8 {
                let mut t = b;
                t[byte] ^= 1 << bit;
                assert!(matches!(decode(C, &t), Found::Invalid(_)), "flip {byte}.{bit}");
            }
        }
        assert_eq!(decode(C, &[0; SUPER_BYTES]), Found::Blank);
        let mut t = [0; SUPER_BYTES];
        t[4095] = 1;
        assert_eq!(decode(C, &t), Found::Invalid(Invalid::Magic));
        let mut t = b;
        t[8] = 4;
        assert_eq!(decode(C, &t), Found::Invalid(Invalid::Version(4)));
    }

    /// A version 1 superblock (roadmap 6.2: the whole range after the header was the log) and a version 2 one (the same
    /// fields as now, tables without expiries) are refused by their version, before their CRC; nonzero bytes past the
    /// fields are refused even with a matching CRC.
    #[test]
    fn older_versions_and_nonzero_padding_are_refused() {
        let mut v1 = bytes(&sb(0, 1));
        v1[8..12].copy_from_slice(&1u32.to_le_bytes());
        v1[80..112].fill(0);
        let c = checksum(C, &v1);
        v1[76..80].copy_from_slice(&c.to_le_bytes());
        assert_eq!(decode(C, &v1), Found::Invalid(Invalid::Version(1)));
        let fresh = [(Found::Blank, geo(0)), (decode(C, &v1), geo(1))];
        assert_eq!(decide(&fresh), Decision::Refuse { core: 1, why: Refusal::Invalid(Invalid::Version(1)) });
        let mut v2 = bytes(&sb(0, 1));
        v2[8..12].copy_from_slice(&2u32.to_le_bytes());
        let c = checksum(C, &v2);
        v2[76..80].copy_from_slice(&c.to_le_bytes());
        assert_eq!(decode(C, &v2), Found::Invalid(Invalid::Version(2)));
        let old = [(decode(C, &v2), geo(0)), (decode(C, &v2), geo(1))];
        assert_eq!(decide(&old), Decision::Refuse { core: 0, why: Refusal::Invalid(Invalid::Version(2)) });
        for at in [64, 75, 112, 2000, 4095] {
            let mut t = bytes(&sb(0, 1));
            t[at] = 1;
            let c = checksum(C, &t);
            t[76..80].copy_from_slice(&c.to_le_bytes());
            assert_eq!(decode(C, &t), Found::Invalid(Invalid::Fields), "byte {at}");
        }
    }

    /// Fields that contradict each other are refused even with a matching CRC (a writer bug or another tool).
    #[test]
    fn inconsistent_fields_with_a_good_crc() {
        let bad = [
            Superblock { wal_sector: 512, ..sb(0, 1) },
            Superblock { log_id: 0, ..sb(0, 1) },
            Superblock { core: 4, ..sb(0, 1) },
            Superblock { wal_start: 0, ..sb(0, 1) },
            Superblock { wal_blocks: sb(0, 1).wal_blocks + 8, ..sb(0, 1) },
            Superblock { wal_blocks: u64::MAX, ..sb(0, 1) },
            Superblock { block_size: 3, ..sb(0, 1) },
            Superblock { range_blocks: 0, ..sb(0, 1) },
            Superblock { manifest_start: 0, ..sb(0, 1) },
            Superblock { manifest_blocks: sb(0, 1).manifest_blocks * 2, ..sb(0, 1) },
            Superblock { table_start: sb(0, 1).table_start + 8, ..sb(0, 1) },
            Superblock { table_blocks: sb(0, 1).table_blocks + 8, ..sb(0, 1) },
            Superblock { table_blocks: u64::MAX, ..sb(0, 1) },
            Superblock { wal_start: sb(0, 1).wal_start - 8, wal_blocks: sb(0, 1).wal_blocks + 8, ..sb(0, 1) },
        ];
        for s in bad {
            assert_eq!(decode(C, &bytes(&s)), Found::Invalid(Invalid::Fields), "{s:?}");
        }
    }

    #[test]
    fn decisions() {
        let blank: Vec<_> = (0..4).map(|c| (Found::Blank, geo(c))).collect();
        assert_eq!(decide(&blank), Decision::Format);
        let ok: Vec<_> = (0..4).map(|c| (Found::Valid(sb(c, 9)), geo(c))).collect();
        assert_eq!(decide(&ok), Decision::Recover { seed: 9 });
        assert_eq!(decide(&[]), Decision::Refuse { core: 0, why: Refusal::NoCores });

        // A format interrupted after some cores (any of them): resumed with their seed.
        let mut partial = ok.clone();
        partial[2].0 = Found::Blank;
        assert_eq!(decide(&partial), Decision::Resume { seed: 9 });
        let mut partial = blank.clone();
        partial[3].0 = Found::Valid(sb(3, 9));
        assert_eq!(decide(&partial), Decision::Resume { seed: 9 });
        partial[0].0 = Found::Valid(sb(0, 9));
        assert_eq!(decide(&partial), Decision::Resume { seed: 9 });
        // ... but not with two seeds, another geometry or an invalid range among them.
        partial[0].0 = Found::Valid(sb(0, 8));
        assert_eq!(decide(&partial), Decision::Refuse { core: 3, why: Refusal::Seed });
        partial[0].0 = Found::Valid(Superblock::new(geo(1), 9, 5).unwrap());
        assert!(matches!(decide(&partial), Decision::Refuse { core: 0, why: Refusal::Geometry { .. } }));
        partial[0].0 = Found::Invalid(Invalid::Crc);
        assert_eq!(decide(&partial), Decision::Refuse { core: 0, why: Refusal::Invalid(Invalid::Crc) });

        let mut bad = ok.clone();
        bad[1].0 = Found::Invalid(Invalid::Crc);
        assert_eq!(decide(&bad), Decision::Refuse { core: 1, why: Refusal::Invalid(Invalid::Crc) });
        let mut bad = blank.clone();
        bad[0].0 = Found::Invalid(Invalid::Magic);
        assert_eq!(decide(&bad), Decision::Refuse { core: 0, why: Refusal::Invalid(Invalid::Magic) });

        let mut seeds = ok.clone();
        seeds[3].0 = Found::Valid(sb(3, 10));
        assert_eq!(decide(&seeds), Decision::Refuse { core: 3, why: Refusal::Seed });

        // Formatted for 2 cores, booted with 4 (another range size too); two ranges swapped.
        let two = Geometry { cores: 2, range_blocks: 512 << 11, ..geo(1) };
        let mut other = ok.clone();
        other[1].0 = Found::Valid(Superblock::new(two, 9, 5).unwrap());
        assert_eq!(
            decide(&other),
            Decision::Refuse { core: 1, why: Refusal::Geometry { found: two, expected: geo(1) } }
        );
        let mut swapped = ok;
        swapped.swap(0, 1);
        swapped[0].1 = geo(0);
        swapped[1].1 = geo(1);
        assert_eq!(
            decide(&swapped),
            Decision::Refuse { core: 0, why: Refusal::Geometry { found: geo(1), expected: geo(0) } }
        );
    }
}
