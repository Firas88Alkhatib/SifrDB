//! The header of a core's share of the disk (roadmap 6.2): what a core finds at the start of its LBA range, and the
//! boot decision over every core's.
//!
//! # Layout of a core's range
//!
//! Each core owns an equal, 1 MiB-aligned range of the namespace (roadmap 5.2). Inside it:
//!
//! | blocks | what |
//! |---|---|
//! | the first [`HEADER_BYTES`] (1 MiB) | the header area: the superblock in its first [`SUPER_BYTES`], the rest unused (room for M7's checkpoints and manifest) |
//! | the rest, cut to whole [`WAL_SECTOR`]s | the core's write-ahead log region (`crates/wal`, sector size [`WAL_SECTOR`]) |
//!
//! The log's sectors are 4 KiB whatever the device's block size (512..=4096): a sector is one DMA page, a batch's
//! runs always start on a page, and the 32-byte sector header costs 0.8 % instead of 6 %. A device block is the unit
//! the device writes atomically; a sector torn between its blocks fails its CRC, which the log treats as a torn write.
//!
//! # Superblock
//!
//! [`SUPER_BYTES`] bytes, little-endian; bytes past the fields are zero and covered by the CRC:
//!
//! | offset | bytes | field |
//! |---|---|---|
//! | 0 | 8 | magic `"SIFRSUPR"` |
//! | 8 | 4 | version (1) |
//! | 12 | 4 | this range's core |
//! | 16 | 4 | cores (ranges) of the layout |
//! | 20 | 4 | device block size |
//! | 24 | 8 | blocks of the range |
//! | 32 | 8 | the key-hash seed (the same on every core: keys route to the same owner after a reboot) |
//! | 40 | 4 | the log id (`wal::Config`) |
//! | 44 | 4 | the log's sector size |
//! | 48 | 8 | the log region's first block (from the range's start) |
//! | 56 | 8 | the log region's blocks |
//! | 64 | 12 | zero |
//! | 76 | 4 | CRC32C of bytes `0..76` and `80..SUPER_BYTES` |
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
/// The layout version this crate writes and reads.
pub const SUPER_VERSION: u32 = 1;

const CRC_OFF: usize = 76;
const FIELDS_END: usize = 80;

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
}

/// What a core's range is: its core, the layout's core count, the device's block size and the range's blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub core: u32,
    pub cores: u32,
    pub block_size: u32,
    pub range_blocks: u64,
}

/// Where the log region lies in a range of this geometry: `(first block, blocks)`, a whole number of sectors after the
/// header area. `None` if the block size is not a power of two in `512..=4096` or the range leaves no room for a log.
pub fn wal_region(g: Geometry) -> Option<(u64, u64)> {
    let bs = u64::from(g.block_size);
    if !g.block_size.is_power_of_two() || !(512..=u64::from(WAL_SECTOR)).contains(&bs) {
        return None;
    }
    let start = HEADER_BYTES / bs;
    let per_sector = u64::from(WAL_SECTOR) / bs;
    let blocks = g.range_blocks.checked_sub(start)? / per_sector * per_sector;
    (blocks > 0).then_some((start, blocks))
}

impl Superblock {
    /// A new superblock for a range of geometry `g` (`None`: `wal_region` has none).
    pub fn new(g: Geometry, seed: u64, log_id: u32) -> Option<Superblock> {
        let (wal_start, wal_blocks) = wal_region(g)?;
        Some(Superblock {
            core: g.core,
            cores: g.cores,
            block_size: g.block_size,
            range_blocks: g.range_blocks,
            seed,
            log_id,
            wal_sector: WAL_SECTOR,
            wal_start,
            wal_blocks,
        })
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
        let c = checksum(crc, b);
        b[CRC_OFF..FIELDS_END].copy_from_slice(&c.to_le_bytes());
    }
}

fn checksum(crc: Crc32c, b: &[u8]) -> u32 {
    crc.extend(crc.checksum(&b[..CRC_OFF]), &b[FIELDS_END..SUPER_BYTES])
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
    /// The CRC matches, but the fields contradict each other (log region outside the range, a sector size other than
    /// [`WAL_SECTOR`], a log id of 0).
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
    };
    // Every position is checked before any arithmetic on it: the region must be exactly what this geometry gives.
    let fields_ok = sb.wal_sector == WAL_SECTOR
        && sb.log_id != 0
        && sb.core < sb.cores
        && b[64..CRC_OFF].iter().all(|&x| x == 0)
        && wal_region(sb.geometry()) == Some((sb.wal_start, sb.wal_blocks));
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

    #[test]
    fn region_layout() {
        // 256 MiB of 512 B blocks: 1 MiB header, the rest in 4 KiB sectors.
        assert_eq!(wal_region(geo(0)), Some((2048, (256 << 11) - 2048)));
        let g = Geometry { block_size: 4096, range_blocks: 256 + 10, ..geo(0) };
        assert_eq!(wal_region(g), Some((256, 10)));
        // A range end that is not a whole sector is cut.
        let g = Geometry { block_size: 512, range_blocks: 2048 + 17, ..geo(0) };
        assert_eq!(wal_region(g), Some((2048, 16)));
        assert_eq!(wal_region(Geometry { range_blocks: 2048 + 7, ..geo(0) }), None, "no whole sector");
        assert_eq!(wal_region(Geometry { range_blocks: 100, ..geo(0) }), None, "smaller than the header");
        for bs in [0, 256, 1000, 8192] {
            assert_eq!(wal_region(Geometry { block_size: bs, ..geo(0) }), None, "block size {bs}");
        }
        assert_eq!(wal_region(Geometry { range_blocks: u64::MAX, ..geo(0) }).map(|r| r.0), Some(2048));
        let s = sb(1, 7);
        assert_eq!(s.wal_sectors(), ((256 << 11) - 2048) / 8);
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
        t[8] = 2;
        assert_eq!(decode(C, &t), Found::Invalid(Invalid::Version(2)));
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
