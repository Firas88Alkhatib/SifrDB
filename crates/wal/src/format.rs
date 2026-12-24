//! The on-disk layout (see the crate docs for the table): sector header encode/check, record header, the log
//! configuration and the position a writer resumes at.

use crate::Crc32c;

/// Bytes of the sector header.
pub const SECTOR_HEADER_LEN: usize = 32;
/// Bytes of a record header.
pub const RECORD_HEADER_LEN: usize = 16;
/// `"SWAL"` read as a little-endian `u32`.
pub const MAGIC: u32 = u32::from_le_bytes(*b"SWAL");
/// The format version this crate writes and reads.
pub const VERSION: u8 = 1;
/// The smallest and largest sector sizes (NVMe LBADS 9..=12).
pub const MIN_SECTOR: u32 = 512;
pub const MAX_SECTOR: u32 = 4096;

/// Offset of the sector CRC; the CRC covers `0..CRC_OFF` and `SECTOR_HEADER_LEN..`.
const CRC_OFF: usize = 28;

/// Why a [`Config`] (or a writer's buffers or resume point) was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The sector size is not a power of two in `512..=4096`.
    SectorSize(u32),
    /// The region has fewer sectors than one batch (or the batch has none, or its bytes overflow `usize`).
    BatchSectors { batch: u32, region: u64 },
    /// A writer buffer holds fewer than `batch_sectors` sectors.
    Buffer { needed: usize, got: usize },
    /// The resume point is inconsistent: `oldest_seq` after `at.seq`, more than a region behind it, or past
    /// [`Config::max_seq`]; `pad_through` more than a batch ahead; or `at.next_lsn` is 0.
    Resume,
}

/// The shape of one log: its sector size, the sectors of its region, the largest group commit, the CRC to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    sector_size: u32,
    region_sectors: u64,
    batch_sectors: u32,
    log_id: u32,
    crc: Crc32c,
    /// The CRC32C of the log id: where every sector CRC starts.
    seed: u32,
}

impl Config {
    /// `sector_size`: the device's block size (512..=4096, a power of two). `region_sectors`: slots of the log's
    /// region (sector seq `N` lives in slot `N % region_sectors`). `batch_sectors`: the largest batch (group commit)
    /// in sectors; recovery must use at least the largest value any writer of the log used. `log_id`: seeds every
    /// sector CRC, so sectors of another log (an earlier format of the same region) never pass as this one's; it must
    /// differ from every earlier log's id in that region (e.g. a TSC reading kept in the superblock).
    pub fn new(
        sector_size: u32,
        region_sectors: u64,
        batch_sectors: u32,
        log_id: u32,
        crc: Crc32c,
    ) -> Result<Self, ConfigError> {
        if !sector_size.is_power_of_two() || !(MIN_SECTOR..=MAX_SECTOR).contains(&sector_size) {
            return Err(ConfigError::SectorSize(sector_size));
        }
        // Batch bytes fit a `u32`, so a record length always fits its header's `u32`.
        let bytes = u64::from(batch_sectors) * u64::from(sector_size);
        if batch_sectors == 0 || u64::from(batch_sectors) > region_sectors || bytes > u64::from(u32::MAX) {
            return Err(ConfigError::BatchSectors { batch: batch_sectors, region: region_sectors });
        }
        let seed = crc.checksum(&log_id.to_le_bytes());
        Ok(Self { sector_size, region_sectors, batch_sectors, log_id, crc, seed })
    }

    pub const fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub const fn region_sectors(&self) -> u64 {
        self.region_sectors
    }

    pub const fn batch_sectors(&self) -> u32 {
        self.batch_sectors
    }

    pub const fn log_id(&self) -> u32 {
        self.log_id
    }

    pub const fn crc(&self) -> Crc32c {
        self.crc
    }

    /// The highest sector seq a log may start at (recovery's start, a writer's oldest sector): one lap of the region
    /// and the look-ahead past its end (`2 * batch_sectors`) still fit a `u64`.
    pub const fn max_seq(&self) -> u64 {
        u64::MAX.saturating_sub(self.region_sectors).saturating_sub(2 * self.batch_sectors as u64)
    }

    /// The highest LSN a log may start at: the records of one lap (each takes at least 16 bytes of a sector's
    /// payload) still get LSNs below `u64::MAX`.
    pub const fn max_lsn(&self) -> u64 {
        let per_sector = (self.cap() / RECORD_HEADER_LEN) as u64 + 1;
        u64::MAX.saturating_sub(self.region_sectors.saturating_mul(per_sector))
    }

    /// Whether a log may start at `p`: `p.seq <= max_seq()` and `1 <= p.next_lsn <= max_lsn()`.
    pub const fn start_ok(&self, p: Position) -> bool {
        p.seq <= self.max_seq() && p.next_lsn >= 1 && p.next_lsn <= self.max_lsn()
    }

    /// Bytes of one batch buffer (`batch_sectors * sector_size`).
    pub const fn batch_bytes(&self) -> usize {
        self.batch_sectors as usize * self.sector_size as usize
    }

    /// Payload bytes per sector.
    pub(crate) const fn cap(&self) -> usize {
        self.sector_size as usize - SECTOR_HEADER_LEN
    }

    pub(crate) const fn slot(&self, seq: u64) -> u64 {
        seq % self.region_sectors
    }
}

/// A point in the log at a batch boundary: where the next batch goes, the LSN its first record gets, and the CRC its
/// first sector chains to. A checkpoint (M7) records one; recovery starts from one and returns the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Position {
    /// Sequence number of the next sector.
    pub seq: u64,
    /// LSN of the next record.
    pub next_lsn: u64,
    /// The `prev` field the next sector carries: the CRC of the sector before it (0 for the log's first sector).
    pub chain: u32,
}

impl Position {
    /// The start of a new log: sector 0, LSN 1 (so a durable LSN of 0 means "nothing"), chain 0.
    pub const GENESIS: Self = Self { seq: 0, next_lsn: 1, chain: 0 };
}

/// The fields of a sector header that passed [`check_sector`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub used: usize,
    pub batch_off: u32,
    pub batch_len: u32,
    pub prev: u32,
    pub crc: u32,
}

impl Header {
    /// Sequence number of the first sector of this sector's batch.
    pub fn batch_start(&self, seq: u64) -> u64 {
        seq - u64::from(self.batch_off)
    }
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub(crate) fn le64(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

/// The CRC of a sector: the log id, header bytes `0..28`, then the payload area.
fn sector_crc(cfg: &Config, s: &[u8]) -> u32 {
    let crc = cfg.crc;
    crc.extend(crc.extend(cfg.seed, &s[..CRC_OFF]), &s[SECTOR_HEADER_LEN..])
}

/// Writes the header of sector `s` (whose payload area is already filled) and returns its CRC.
pub(crate) fn seal_sector(
    cfg: &Config,
    s: &mut [u8],
    seq: u64,
    used: usize,
    batch_off: u32,
    batch_len: u32,
    prev: u32,
) -> u32 {
    s[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    s[4] = VERSION;
    s[5] = 0;
    s[6..8].copy_from_slice(&(used as u16).to_le_bytes());
    s[8..16].copy_from_slice(&seq.to_le_bytes());
    s[16..20].copy_from_slice(&batch_off.to_le_bytes());
    s[20..24].copy_from_slice(&batch_len.to_le_bytes());
    s[24..28].copy_from_slice(&prev.to_le_bytes());
    let c = sector_crc(cfg, s);
    s[CRC_OFF..CRC_OFF + 4].copy_from_slice(&c.to_le_bytes());
    c
}

/// The header of sector `s` if it is a well-formed sector of this log with sequence number `seq`: magic, version,
/// flags, `seq`, `used <= cap`, `batch_off < batch_len`, `batch_off <= seq`, and the CRC. Chaining is the caller's.
pub(crate) fn check_sector(cfg: &Config, s: &[u8], seq: u64) -> Option<Header> {
    if le32(s, 0) != MAGIC || s[4] != VERSION || s[5] != 0 || le64(s, 8) != seq {
        return None;
    }
    let used = usize::from(u16::from_le_bytes([s[6], s[7]]));
    let h = Header { used, batch_off: le32(s, 16), batch_len: le32(s, 20), prev: le32(s, 24), crc: le32(s, CRC_OFF) };
    if used > s.len() - SECTOR_HEADER_LEN || h.batch_off >= h.batch_len || u64::from(h.batch_off) > seq {
        return None;
    }
    (sector_crc(cfg, s) == h.crc).then_some(h)
}

/// The sequence number of sector `s` (one sector of `cfg`'s size) if it is a well-formed sector of this log, whatever
/// its lap ([`check_sector`] with the `seq` it carries). Recovery of a log's owner uses it to see whether the log ran
/// past a position (a later lap's sector in its slot).
pub fn sector_seq(cfg: &Config, s: &[u8]) -> Option<u64> {
    if s.len() != cfg.sector_size() as usize {
        return None;
    }
    let seq = le64(s, 8);
    check_sector(cfg, s, seq).map(|_| seq)
}

/// A record header: `lsn`, `len`, and the record CRC over the first 12 header bytes and the data.
pub(crate) fn record_header(crc: Crc32c, lsn: u64, parts: &[&[u8]]) -> [u8; RECORD_HEADER_LEN] {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut h = [0u8; RECORD_HEADER_LEN];
    h[0..8].copy_from_slice(&lsn.to_le_bytes());
    h[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    let mut c = crc.checksum(&h[..12]);
    for p in parts {
        c = crc.extend(c, p);
    }
    h[12..16].copy_from_slice(&c.to_le_bytes());
    h
}

/// `(lsn, len, crc)` of a record header.
pub(crate) fn parse_record_header(h: &[u8; RECORD_HEADER_LEN]) -> (u64, u32, u32) {
    (le64(h, 0), le32(h, 8), le32(h, 12))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_checks() {
        let c = Crc32c::SOFTWARE;
        for s in [512, 1024, 2048, 4096] {
            assert!(Config::new(s, 8, 8, 1, c).is_ok());
        }
        for s in [0, 256, 513, 3000, 8192] {
            assert_eq!(Config::new(s, 8, 8, 1, c), Err(ConfigError::SectorSize(s)));
        }
        assert_eq!(Config::new(512, 8, 0, 1, c), Err(ConfigError::BatchSectors { batch: 0, region: 8 }));
        assert_eq!(Config::new(512, 8, 9, 1, c), Err(ConfigError::BatchSectors { batch: 9, region: 8 }));
        assert_eq!(Config::new(512, 0, 1, 1, c), Err(ConfigError::BatchSectors { batch: 1, region: 0 }));
        // A batch of 4 GiB or more is refused (record lengths are `u32`).
        let big = 1 << 20;
        assert_eq!(
            Config::new(4096, big, big as u32, 1, c),
            Err(ConfigError::BatchSectors { batch: 1 << 20, region: big })
        );
        assert!(Config::new(4096, big, (1 << 20) - 1, 1, c).is_ok());
        let cfg = Config::new(4096, 100, 16, 1, c).unwrap();
        assert_eq!(cfg.max_seq(), u64::MAX - 100 - 32);
        assert_eq!(cfg.max_lsn(), u64::MAX - 100 * 255);
        assert!(cfg.start_ok(Position::GENESIS));
        assert!(cfg.start_ok(Position { seq: cfg.max_seq(), next_lsn: cfg.max_lsn(), chain: 0 }));
        assert!(!cfg.start_ok(Position { seq: cfg.max_seq() + 1, next_lsn: 1, chain: 0 }));
        assert!(!cfg.start_ok(Position { seq: 0, next_lsn: cfg.max_lsn() + 1, chain: 0 }));
        assert!(!cfg.start_ok(Position { seq: 0, next_lsn: 0, chain: 0 }));
        assert_eq!((cfg.batch_bytes(), cfg.cap(), cfg.slot(205)), (65536, 4064, 5));
    }

    #[test]
    fn sector_round_trip_and_every_field_checked() {
        let c = Config::new(512, 100, 8, 0x5EED, Crc32c::SOFTWARE).unwrap();
        let c = &c;
        let mut s = [0u8; 512];
        s[32..40].copy_from_slice(b"payload!");
        let crc = seal_sector(c, &mut s, 77, 8, 2, 5, 0xDEAD_BEEF);
        let h = check_sector(c, &s, 77).unwrap();
        assert_eq!(h, Header { used: 8, batch_off: 2, batch_len: 5, prev: 0xDEAD_BEEF, crc });
        assert_eq!(h.batch_start(77), 75);
        assert_eq!(&s[0..4], b"SWAL");
        assert!(check_sector(c, &s, 78).is_none(), "wrong seq");
        let other = Config::new(512, 100, 8, 0x5EEE, Crc32c::SOFTWARE).unwrap();
        assert!(check_sector(&other, &s, 77).is_none(), "another log's sector");
        // Every single bit flip is caught (CRC, or a field check).
        for byte in 0..s.len() {
            for bit in 0..8 {
                let mut t = s;
                t[byte] ^= 1 << bit;
                assert!(check_sector(c, &t, 77).is_none(), "flip {byte}.{bit}");
            }
        }
        // Field checks hold even with a matching CRC.
        let mut t = [0u8; 512];
        seal_sector(c, &mut t, 3, 481, 0, 1, 0);
        assert!(check_sector(c, &t, 3).is_none(), "used > cap");
        seal_sector(c, &mut t, 3, 0, 1, 1, 0);
        assert!(check_sector(c, &t, 3).is_none(), "batch_off >= batch_len");
        seal_sector(c, &mut t, 3, 0, 4, 9, 0);
        assert!(check_sector(c, &t, 3).is_none(), "batch starts before seq 0");
        seal_sector(c, &mut t, 3, 480, 3, 9, 0);
        assert!(check_sector(c, &t, 3).is_some());
        // `sector_seq`: the seq a valid sector carries, any lap; nothing for a damaged, foreign or short one.
        assert_eq!(sector_seq(c, &s), Some(77));
        seal_sector(c, &mut t, 1_000_003, 0, 0, 1, 7);
        assert_eq!(sector_seq(c, &t), Some(1_000_003));
        let mut u = s;
        u[40] ^= 1;
        assert_eq!(sector_seq(c, &u), None);
        assert_eq!(sector_seq(&other, &s), None);
        assert_eq!(sector_seq(c, &s[..256]), None);
    }

    #[test]
    fn record_header_layout() {
        let c = Crc32c::SOFTWARE;
        let h = record_header(c, 0x0102_0304_0506_0708, &[b"ab", b"", b"c"]);
        assert_eq!(&h[0..12], &[8, 7, 6, 5, 4, 3, 2, 1, 3, 0, 0, 0]);
        let (lsn, len, crc) = parse_record_header(&h);
        assert_eq!((lsn, len), (0x0102_0304_0506_0708, 3));
        assert_eq!(crc, c.extend(c.checksum(&h[..12]), b"abc"));
    }
}
