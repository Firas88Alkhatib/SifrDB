//! Identify data structures (NVMe Base 2.0, 5.17.2.1 "Identify Controller Data Structure", 5.17.2.2 active namespace
//! ID list; NVM Command Set 1.0, 4.1.5.1 "Identify Namespace Data Structure"). Each is 4096 bytes, little-endian;
//! only the fields the driver uses are decoded, at the offsets of QEMU's `NvmeIdCtrl` and `NvmeIdNs`, and checked for
//! what the driver relies on.

use crate::{
    cmd::{IDENTIFY_LEN, SQE_SIZE_LOG2},
    cqe::CQE_SIZE_LOG2,
};

/// Why an Identify data structure is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentifyError {
    /// The buffer is shorter than 4096 bytes.
    Short(usize),
    /// Identify Controller: SQES does not allow 64-byte submission entries (required (3:0) > 6 or maximum (7:4) < 6).
    SqEntrySize(u8),
    /// Identify Controller: CQES does not allow 16-byte completion entries.
    CqEntrySize(u8),
    /// Identify Controller: NN = 0, no namespace can exist.
    NoNamespaces,
    /// Identify Namespace: NSZE = 0 (the namespace is not active: QEMU and the spec return zeros for it).
    Inactive,
    /// Identify Namespace: the formatted LBA format index exceeds NLBAF.
    BadFormatIndex { index: u8, nlbaf: u8 },
    /// Identify Namespace: the LBA data size (2^LBADS) is outside 512..=4096 bytes.
    LbaSize(u8),
    /// Identify Namespace: the format carries metadata (MS ≠ 0), which the driver does not handle.
    Metadata(u16),
    /// Identify Namespace: NCAP > NSZE or NUSE > NCAP.
    Capacity,
    /// Identify Namespace: NSZE blocks of the formatted size exceed 2^64 bytes.
    TooLarge,
    /// Active namespace list: an NSID that is not greater than the one before it (the list is ascending).
    Unordered,
}

/// A fixed-width ASCII field padded with spaces (serial number, model, firmware revision).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Text<const N: usize>(pub [u8; N]);

impl<const N: usize> Text<N> {
    /// The bytes without the trailing spaces (and NULs: some devices pad with them).
    pub fn trimmed(&self) -> &[u8] {
        let end = self.0.iter().rposition(|&b| b != b' ' && b != 0).map_or(0, |i| i + 1);
        &self.0[..end]
    }

    /// The trimmed field as text, or `None` if it is not ASCII.
    pub fn as_str(&self) -> Option<&str> {
        let t = self.trimmed();
        if t.is_ascii() { core::str::from_utf8(t).ok() } else { None }
    }
}

impl<const N: usize> core::fmt::Display for Text<N> {
    /// The trimmed text; non-printable or non-ASCII bytes as `?`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for &b in self.trimmed() {
            let c = if b.is_ascii_graphic() || b == b' ' { b as char } else { '?' };
            core::fmt::Write::write_char(f, c)?;
        }
        Ok(())
    }
}

impl<const N: usize> core::fmt::Debug for Text<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "\"{self}\"")
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}

fn text<const N: usize>(b: &[u8], at: usize) -> Text<N> {
    let mut t = [0; N];
    t.copy_from_slice(&b[at..at + N]);
    Text(t)
}

/// The Identify Controller fields the driver uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdController {
    /// PCI Vendor ID (bytes 1:0).
    pub vid: u16,
    /// PCI Subsystem Vendor ID (3:2).
    pub ssvid: u16,
    /// Serial Number (23:4).
    pub serial: Text<20>,
    /// Model Number (63:24).
    pub model: Text<40>,
    /// Firmware Revision (71:64).
    pub firmware: Text<8>,
    /// Maximum Data Transfer Size (77): 2^MDTS minimum pages, 0 = no limit.
    pub mdts: u8,
    /// Controller ID (79:78).
    pub cntlid: u16,
    /// Version (83:80), as VS.
    pub ver: u32,
    /// RTD3 Entry Latency (91:88) in microseconds: the expected worst case for a normal shutdown (0 = not reported).
    pub rtd3e: u32,
    /// Submission Queue Entry Size (512): required (3:0) and maximum (7:4), log2 bytes.
    pub sqes: u8,
    /// Completion Queue Entry Size (513).
    pub cqes: u8,
    /// Number of Namespaces (519:516): the largest valid NSID.
    pub nn: u32,
    /// Optional NVM Command Support (521:520).
    pub oncs: u16,
    /// Volatile Write Cache (525).
    pub vwc: u8,
}

impl IdController {
    /// Decodes and checks an Identify Controller data structure (CNS 01h): the entry sizes the driver uses must be
    /// allowed, and NN must be at least 1.
    pub fn parse(b: &[u8]) -> Result<IdController, IdentifyError> {
        if b.len() < IDENTIFY_LEN {
            return Err(IdentifyError::Short(b.len()));
        }
        let id = IdController {
            vid: u16_at(b, 0),
            ssvid: u16_at(b, 2),
            serial: text(b, 4),
            model: text(b, 24),
            firmware: text(b, 64),
            mdts: b[77],
            cntlid: u16_at(b, 78),
            ver: u32_at(b, 80),
            rtd3e: u32_at(b, 88),
            sqes: b[512],
            cqes: b[513],
            nn: u32_at(b, 516),
            oncs: u16_at(b, 520),
            vwc: b[525],
        };
        if !allows(id.sqes, SQE_SIZE_LOG2) {
            return Err(IdentifyError::SqEntrySize(id.sqes));
        }
        if !allows(id.cqes, CQE_SIZE_LOG2) {
            return Err(IdentifyError::CqEntrySize(id.cqes));
        }
        if id.nn == 0 {
            return Err(IdentifyError::NoNamespaces);
        }
        Ok(id)
    }

    /// Largest data transfer in bytes for a memory page size of `page` bytes, or `None` if unlimited.
    pub fn max_transfer(&self, page: u64) -> Option<u64> {
        // Saturates: `checked_shl` alone only catches shifts of 64 or more, not bits shifted out.
        (self.mdts != 0)
            .then(|| 2u64.checked_pow(u32::from(self.mdts)).and_then(|m| page.checked_mul(m)).unwrap_or(u64::MAX))
    }
}

/// An entry size field (required in 3:0, maximum in 7:4) allows 2^`log2` bytes.
const fn allows(field: u8, log2: u8) -> bool {
    field & 0xF <= log2 && field >> 4 >= log2
}

/// The Identify Namespace fields the driver uses, for the formatted LBA format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdNamespace {
    /// Namespace Size (7:0) in logical blocks.
    pub nsze: u64,
    /// Namespace Capacity (15:8).
    pub ncap: u64,
    /// Namespace Utilization (23:16).
    pub nuse: u64,
    /// Number of LBA Formats (25), 0-based.
    pub nlbaf: u8,
    /// The index of the formatted LBA format (FLBAS 3:0, with 6:5 as its high bits when NLBAF > 16).
    pub format: u8,
    /// LBA Data Size of that format, log2 bytes (9..=12).
    pub lbads: u8,
}

impl IdNamespace {
    /// Decodes and checks an Identify Namespace data structure (CNS 00h): active (NSZE ≥ 1), the formatted LBA format
    /// exists, its blocks are 512..=4096 bytes with no metadata, NUSE ≤ NCAP ≤ NSZE, and the size in bytes fits a
    /// `u64`.
    pub fn parse(b: &[u8]) -> Result<IdNamespace, IdentifyError> {
        if b.len() < IDENTIFY_LEN {
            return Err(IdentifyError::Short(b.len()));
        }
        let (nsze, ncap, nuse) = (u64_at(b, 0), u64_at(b, 8), u64_at(b, 16));
        let nlbaf = b[25];
        let flbas = b[26];
        if nsze == 0 {
            return Err(IdentifyError::Inactive);
        }
        if ncap > nsze || nuse > ncap {
            return Err(IdentifyError::Capacity);
        }
        // NVM Command Set 1.0 4.1.5.1: FLBAS bits 3:0 are the low bits of the index; bits 6:5 its high bits (up to 64
        // formats, QEMU `NVME_MAX_NLBAF`), which "the host should ignore" when NLBAF ≤ 16 (Linux `nvme_lbaf_index`
        // always uses them; they are 0 on such a controller anyway).
        let low = flbas & 0xF;
        let format = if nlbaf > 16 { low | (flbas >> 5 & 0x3) << 4 } else { low };
        if format > nlbaf {
            return Err(IdentifyError::BadFormatIndex { index: format, nlbaf });
        }
        // LBA Format n at 128 + 4n: MS (15:0), LBADS (23:16), RP (25:24).
        let lbaf = 128 + 4 * usize::from(format);
        let ms = u16_at(b, lbaf);
        let lbads = b[lbaf + 2];
        if !(9..=12).contains(&lbads) {
            return Err(IdentifyError::LbaSize(lbads));
        }
        if ms != 0 {
            return Err(IdentifyError::Metadata(ms));
        }
        if nsze.checked_mul(1 << lbads).is_none() {
            return Err(IdentifyError::TooLarge);
        }
        Ok(IdNamespace { nsze, ncap, nuse, nlbaf, format, lbads })
    }

    /// Bytes per logical block.
    pub const fn block_size(&self) -> u32 {
        1 << self.lbads
    }

    /// Bytes of the namespace (`parse` refused sizes that do not fit a `u64`).
    pub const fn bytes(&self) -> u64 {
        self.nsze << self.lbads
    }
}

/// The NSIDs of an active namespace ID list (CNS 02h): up to 1024, ascending, ending at the first 0. `Unordered` if
/// an NSID is not greater than the one before it.
pub fn active_namespaces(b: &[u8]) -> Result<impl Iterator<Item = u32> + '_, IdentifyError> {
    if b.len() < IDENTIFY_LEN {
        return Err(IdentifyError::Short(b.len()));
    }
    let ids = b[..IDENTIFY_LEN].as_chunks::<4>().0.iter().map(|&c| u32::from_le_bytes(c)).take_while(|&id| id != 0);
    let mut last = 0;
    for id in ids.clone() {
        if id <= last {
            return Err(IdentifyError::Unordered);
        }
        last = id;
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// QEMU's Identify Controller (hw/nvme/ctrl.c `nvme_init_ctrl`) for `-device nvme,serial=sifr0`.
    pub(crate) fn qemu_controller() -> [u8; 4096] {
        let mut b = [0u8; 4096];
        b[0..2].copy_from_slice(&0x1b36u16.to_le_bytes());
        b[2..4].copy_from_slice(&0x1af4u16.to_le_bytes());
        b[4..24].copy_from_slice(b"sifr0               ");
        b[24..64].copy_from_slice(b"QEMU NVMe Ctrl                          ");
        b[64..72].copy_from_slice(b"10.2.1  ");
        b[77] = 7;
        b[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes());
        b[512] = 0x66;
        b[513] = 0x44;
        b[516..520].copy_from_slice(&256u32.to_le_bytes());
        b
    }

    pub(crate) fn namespace(nsze: u64, lbads: u8) -> [u8; 4096] {
        let mut b = [0u8; 4096];
        for at in [0, 8, 16] {
            b[at..at + 8].copy_from_slice(&nsze.to_le_bytes());
        }
        b[25] = 7; // 8 formats
        b[128 + 2] = lbads;
        b
    }

    #[test]
    fn qemu_controller_parses() {
        let id = IdController::parse(&qemu_controller()).unwrap();
        assert_eq!((id.vid, id.ssvid, id.mdts, id.ver, id.nn), (0x1b36, 0x1af4, 7, 0x0001_0400, 256));
        assert_eq!(id.serial.as_str(), Some("sifr0"));
        assert_eq!(id.model.as_str(), Some("QEMU NVMe Ctrl"));
        assert_eq!(id.firmware.as_str(), Some("10.2.1"));
        assert_eq!(id.max_transfer(4096), Some(4096 << 7));
        assert_eq!(IdController { mdts: 0, ..id }.max_transfer(4096), None);
        assert_eq!(IdController { mdts: 200, ..id }.max_transfer(4096), Some(u64::MAX));
    }

    #[test]
    fn controller_checks() {
        let mut b = qemu_controller();
        assert_eq!(IdController::parse(&b[..4095]), Err(IdentifyError::Short(4095)));
        b[512] = 0x77; // requires 128-byte entries
        assert_eq!(IdController::parse(&b), Err(IdentifyError::SqEntrySize(0x77)));
        b[512] = 0x55; // at most 32-byte entries
        assert_eq!(IdController::parse(&b), Err(IdentifyError::SqEntrySize(0x55)));
        b[512] = 0x76;
        b[513] = 0x45;
        assert_eq!(IdController::parse(&b), Err(IdentifyError::CqEntrySize(0x45)));
        b[513] = 0x34;
        assert_eq!(IdController::parse(&b), Err(IdentifyError::CqEntrySize(0x34)));
        b[513] = 0x44;
        b[516] = 0;
        b[517] = 0;
        assert_eq!(IdController::parse(&b), Err(IdentifyError::NoNamespaces));
    }

    #[test]
    fn namespace_parses_each_lba_size() {
        for lbads in 9..=12 {
            let ns = IdNamespace::parse(&namespace(131072, lbads)).unwrap();
            assert_eq!((ns.nsze, ns.format, ns.lbads, ns.nlbaf), (131072, 0, lbads, 7));
            assert_eq!(ns.block_size(), 1 << lbads);
            assert_eq!(ns.bytes(), 131072 << lbads);
        }
    }

    #[test]
    fn namespace_checks() {
        assert_eq!(IdNamespace::parse(&[0; 4096]), Err(IdentifyError::Inactive));
        for lbads in [0, 8, 13, 255] {
            assert_eq!(IdNamespace::parse(&namespace(8, lbads)), Err(IdentifyError::LbaSize(lbads)));
        }
        let mut b = namespace(8, 9);
        b[128] = 8; // 8 bytes of metadata
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Metadata(8)));
        let mut b = namespace(8, 9);
        b[26] = 8; // format 8 of 0..=7
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::BadFormatIndex { index: 8, nlbaf: 7 }));
        let mut b = namespace(8, 9);
        b[8] = 9; // NCAP > NSZE
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Capacity));
        let mut b = namespace(8, 9);
        b[16] = 9; // NUSE > NCAP
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Capacity));
    }

    #[test]
    fn format_index_high_bits_only_with_more_than_16_formats() {
        // FLBAS = 0x21: low 1, bits 6:5 = 01 → format 17 when NLBAF > 16, format 1 otherwise.
        let mut b = namespace(8, 9);
        b[25] = 20;
        b[26] = 0x21;
        b[128 + 4 * 17 + 2] = 12;
        assert_eq!(IdNamespace::parse(&b).map(|n| (n.format, n.lbads)), Ok((17, 12)));
        b[25] = 16;
        b[128 + 4 + 2] = 10;
        assert_eq!(IdNamespace::parse(&b).map(|n| (n.format, n.lbads)), Ok((1, 10)));
        // Bit 4 (metadata at the end of the block) is not part of the index.
        b[26] = 0x10;
        b[128 + 2] = 9;
        assert_eq!(IdNamespace::parse(&b).map(|n| n.format), Ok(0));
    }

    #[test]
    fn active_list() {
        let mut b = [0u8; 4096];
        assert_eq!(active_namespaces(&b).unwrap().count(), 0);
        for (i, id) in [1u32, 2, 9].iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&id.to_le_bytes());
        }
        // An id after the terminating zero is ignored.
        b[20..24].copy_from_slice(&5u32.to_le_bytes());
        assert_eq!(active_namespaces(&b).unwrap().collect::<std::vec::Vec<_>>(), [1, 2, 9]);
        b[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(active_namespaces(&b), Err(IdentifyError::Unordered)));
        let mut full = [0u8; 4096];
        for i in 0..1024 {
            full[4 * i..4 * i + 4].copy_from_slice(&(i as u32 + 1).to_le_bytes());
        }
        assert_eq!(active_namespaces(&full).unwrap().count(), 1024, "a full list has no terminator");
        assert!(matches!(active_namespaces(&full[..100]), Err(IdentifyError::Short(100))));
    }

    #[test]
    fn namespace_truncated_and_longer_buffers() {
        let b = namespace(8, 9);
        for len in [0, 1, 25, 131, 4095] {
            assert_eq!(IdNamespace::parse(&b[..len]), Err(IdentifyError::Short(len)), "{len} bytes");
        }
        assert_eq!(IdController::parse(&[]), Err(IdentifyError::Short(0)));
        // Bytes past 4096 are ignored (a larger DMA buffer).
        let mut long = [0xFFu8; 8192];
        long[..4096].copy_from_slice(&b);
        assert_eq!(IdNamespace::parse(&long), IdNamespace::parse(&b));
        let mut long = [0xFFu8; 8192];
        long[..4096].copy_from_slice(&qemu_controller());
        assert_eq!(IdController::parse(&long), IdController::parse(&qemu_controller()));
    }

    #[test]
    fn namespace_boundaries() {
        // NSZE 1 is the smallest active namespace; NCAP and NUSE may be 0.
        let mut b = namespace(1, 12);
        b[8..24].fill(0);
        assert_eq!(IdNamespace::parse(&b).map(|n| (n.nsze, n.ncap, n.nuse, n.bytes())), Ok((1, 0, 0, 4096)));
        // NSZE 0 with a non-zero NCAP is still inactive (the spec's zeroed structure), not a capacity error.
        let mut b = namespace(0, 9);
        b[8] = 1;
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Inactive));
        // LBADS just inside and outside 9..=12, in a non-zero format.
        for (lbads, ok) in [(8, false), (9, true), (12, true), (13, false)] {
            let mut b = namespace(8, 9);
            b[26] = 3;
            b[128 + 4 * 3 + 2] = lbads;
            let got = IdNamespace::parse(&b);
            assert_eq!(got.is_ok(), ok, "LBADS {lbads}: {got:?}");
            if !ok {
                assert_eq!(got, Err(IdentifyError::LbaSize(lbads)));
            }
        }
    }

    #[test]
    fn format_index_against_nlbaf() {
        // NLBAF 0 (one format): only index 0.
        let mut b = namespace(8, 9);
        b[25] = 0;
        assert!(IdNamespace::parse(&b).is_ok());
        b[26] = 1;
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::BadFormatIndex { index: 1, nlbaf: 0 }));
        // Index equal to NLBAF is the last valid one.
        let mut b = namespace(8, 9);
        b[25] = 15;
        b[26] = 15;
        b[128 + 4 * 15 + 2] = 11;
        assert_eq!(IdNamespace::parse(&b).map(|n| (n.format, n.lbads)), Ok((15, 11)));
        // NLBAF 16: bits 6:5 still ignored (index 0x20 → 0).
        let mut b = namespace(8, 9);
        b[25] = 16;
        b[26] = 0x60;
        assert_eq!(IdNamespace::parse(&b).map(|n| n.format), Ok(0));
        // NLBAF 17: bits 6:5 count; index 0x6F → 63 > 17.
        b[25] = 17;
        b[26] = 0x6F;
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::BadFormatIndex { index: 63, nlbaf: 17 }));
        // Index 63 with NLBAF 63 (QEMU's maximum): the last LBA format, at bytes 380..384.
        b[25] = 63;
        b[128 + 4 * 63 + 2] = 12;
        assert_eq!(IdNamespace::parse(&b).map(|n| (n.format, n.lbads)), Ok((63, 12)));
        // Bit 7 is reserved, never part of the index.
        let mut b = namespace(8, 9);
        b[25] = 63;
        b[26] = 0x80;
        assert_eq!(IdNamespace::parse(&b).map(|n| n.format), Ok(0));
        // A garbage NLBAF (255) with a small index: the index alone decides.
        b[25] = 255;
        b[26] = 0x01;
        b[128 + 4 + 2] = 9;
        assert_eq!(IdNamespace::parse(&b).map(|n| n.format), Ok(1));
    }

    #[test]
    fn metadata_of_the_formatted_format_only() {
        // MS high byte only.
        let mut b = namespace(8, 9);
        b[129] = 1;
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Metadata(256)));
        // Another format's metadata does not matter.
        let mut b = namespace(8, 9);
        b[128 + 4] = 16;
        b[128 + 4 + 2] = 12;
        assert!(IdNamespace::parse(&b).is_ok());
        b[26] = 1;
        assert_eq!(IdNamespace::parse(&b), Err(IdentifyError::Metadata(16)));
        // Relative performance bits (25:24) are not metadata.
        let mut b = namespace(8, 9);
        b[128 + 3] = 0x3;
        assert!(IdNamespace::parse(&b).is_ok());
    }

    #[test]
    fn namespace_size_in_bytes_never_wraps() {
        // A garbage NSZE (up to 2^64 − 1 blocks): either refused or a byte count that does not wrap.
        for nsze in [1u64 << 54, 1 << 55, 1 << 60, u64::MAX] {
            for lbads in 9..=12 {
                if let Ok(ns) = IdNamespace::parse(&namespace(nsze, lbads)) {
                    assert_eq!(
                        u128::from(ns.bytes()),
                        u128::from(nsze) << lbads,
                        "NSZE {nsze:#x} LBADS {lbads}: bytes() wrapped"
                    );
                }
            }
        }
    }

    #[test]
    fn controller_entry_size_boundaries() {
        let mut b = qemu_controller();
        for (sqes, ok) in [(0x60, true), (0x66, true), (0xF0, true), (0x06, false), (0x57, false), (0x67, false)] {
            b[512] = sqes;
            assert_eq!(IdController::parse(&b).is_ok(), ok, "SQES {sqes:#x}");
        }
        b[512] = 0x66;
        for (cqes, ok) in [(0x40, true), (0x44, true), (0xF4, true), (0x04, false), (0x35, false), (0x45, false)] {
            b[513] = cqes;
            assert_eq!(IdController::parse(&b).is_ok(), ok, "CQES {cqes:#x}");
        }
        b[513] = 0x44;
        // NN 1 and u32::MAX are both fine; only 0 is refused.
        b[516..520].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(IdController::parse(&b).map(|i| i.nn), Ok(1));
        b[516..520].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(IdController::parse(&b).map(|i| i.nn), Ok(u32::MAX));
        // Garbage text (non-ASCII serial) still parses; it just has no `as_str`.
        b[4] = 0xFF;
        let id = IdController::parse(&b).unwrap();
        assert_eq!(id.serial.as_str(), None);
        assert_eq!(std::format!("{}", id.serial), "?ifr0");
    }

    #[test]
    fn text_trims_and_escapes() {
        assert_eq!(Text(*b"ab  \0\0").trimmed(), b"ab");
        assert_eq!(Text(*b"    ").trimmed(), b"");
        assert_eq!(Text(*b" a b ").as_str(), Some(" a b"));
        assert_eq!(Text([b'a', 0xFF, b' ']).as_str(), None);
        assert_eq!(std::format!("{}", Text([b'a', 0x07, b'b', b' '])), "a?b");
        assert_eq!(std::format!("{:?}", Text(*b"x ")), "\"x\"");
    }
}
