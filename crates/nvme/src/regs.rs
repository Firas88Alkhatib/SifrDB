//! Controller properties (NVMe Base 2.0, 3.1.3): offsets into BAR0 and the fields of CAP, VS, CC, CSTS and AQA, and
//! the doorbell addresses (3.1.3.x "SQyTDBL"/"CQyHDBL"). Offsets and bit positions match QEMU's
//! `include/block/nvme.h` (`NvmeBar`, `NvmeCapShift`, `NvmeCcShift`, `NvmeCstsShift`, `NvmeAqaShift`).

/// Controller Capabilities (64-bit, read-only).
pub const CAP: u32 = 0x00;
/// Version (32-bit).
pub const VS: u32 = 0x08;
/// Interrupt Mask Set (unused: the driver polls).
pub const INTMS: u32 = 0x0C;
/// Interrupt Mask Clear.
pub const INTMC: u32 = 0x10;
/// Controller Configuration (32-bit).
pub const CC: u32 = 0x14;
/// Controller Status (32-bit).
pub const CSTS: u32 = 0x1C;
/// Admin Queue Attributes (32-bit).
pub const AQA: u32 = 0x24;
/// Admin Submission Queue Base Address (64-bit).
pub const ASQ: u32 = 0x28;
/// Admin Completion Queue Base Address (64-bit).
pub const ACQ: u32 = 0x30;
/// Offset of the first doorbell (admin submission queue tail).
pub const DOORBELL_BASE: u64 = 0x1000;

/// Memory page size the driver uses (CC.MPS = 0: 2^(12+0) bytes): queues and PRP entries are 4 KiB pages.
pub const PAGE_SIZE: u64 = 4096;

/// CAP (3.1.3.1). QEMU sets MQES 0x7ff, CQR 1, TO 0xf, CSS NCSS | IOCSS, MPSMIN 0, MPSMAX 4, DSTRD 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap(pub u64);

impl Cap {
    /// Maximum Queue Entries Supported, 0-based (bits 15:0): an I/O queue holds at most `mqes() + 1` entries.
    pub const fn mqes(self) -> u16 {
        self.0 as u16
    }

    /// Entries an I/O queue may hold (`MQES + 1`, 1-based; 2..=65536 on a valid controller).
    pub const fn max_queue_entries(self) -> u32 {
        self.mqes() as u32 + 1
    }

    /// Contiguous Queues Required (bit 16).
    pub const fn cqr(self) -> bool {
        self.0 >> 16 & 1 == 1
    }

    /// Arbitration Mechanism Supported (bits 18:17; round robin is always supported).
    pub const fn ams(self) -> u8 {
        (self.0 >> 17 & 0x3) as u8
    }

    /// Timeout (bits 31:24) in 500 ms units: the worst case for CSTS.RDY to follow CC.EN.
    pub const fn to(self) -> u8 {
        (self.0 >> 24) as u8
    }

    /// CAP.TO in milliseconds (0 to 127.5 s).
    pub const fn ready_timeout_ms(self) -> u64 {
        self.to() as u64 * 500
    }

    /// Doorbell Stride (bits 35:32): doorbells are `4 << DSTRD` bytes apart.
    pub const fn dstrd(self) -> u8 {
        (self.0 >> 32 & 0xF) as u8
    }

    /// NVM Subsystem Reset Supported (bit 36).
    pub const fn nssrs(self) -> bool {
        self.0 >> 36 & 1 == 1
    }

    /// Command Sets Supported (bits 44:37): bit 0 the NVM command set, bit 6 "one or more I/O command sets", bit 7
    /// "no I/O command set" (admin only).
    pub const fn css(self) -> u8 {
        (self.0 >> 37) as u8
    }

    /// CC.CSS = 000b (the NVM command set) is allowed (CAP.CSS bit 0).
    pub const fn supports_nvm(self) -> bool {
        self.css() & 1 == 1
    }

    /// Memory Page Size Minimum (bits 51:48): 2^(12 + MPSMIN) bytes.
    pub const fn mpsmin(self) -> u8 {
        (self.0 >> 48 & 0xF) as u8
    }

    /// Memory Page Size Maximum (bits 55:52).
    pub const fn mpsmax(self) -> u8 {
        (self.0 >> 52 & 0xF) as u8
    }

    /// Byte offset in BAR0 of submission queue `qid`'s tail doorbell: `0x1000 + (2 · qid) · (4 << DSTRD)`.
    pub const fn sq_tail_doorbell(self, qid: u16) -> u64 {
        DOORBELL_BASE + (2 * qid as u64) * (4 << self.dstrd())
    }

    /// Byte offset in BAR0 of completion queue `qid`'s head doorbell: `0x1000 + (2 · qid + 1) · (4 << DSTRD)`.
    pub const fn cq_head_doorbell(self, qid: u16) -> u64 {
        DOORBELL_BASE + (2 * qid as u64 + 1) * (4 << self.dstrd())
    }
}

/// VS (3.1.3.2): major (31:16), minor (15:8), tertiary (7:0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version(pub u32);

impl Version {
    pub const fn major(self) -> u16 {
        (self.0 >> 16) as u16
    }

    pub const fn minor(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub const fn tertiary(self) -> u8 {
        self.0 as u8
    }
}

impl core::fmt::Display for Version {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}.{}", self.major(), self.minor(), self.tertiary())
    }
}

/// CC (3.1.3.5): EN (0), CSS (6:4), MPS (10:7), AMS (13:11), SHN (15:14), IOSQES (19:16), IOCQES (23:20).
pub mod cc {
    pub const EN: u32 = 1 << 0;
    pub const CSS_SHIFT: u32 = 4;
    pub const MPS_SHIFT: u32 = 7;
    pub const AMS_SHIFT: u32 = 11;
    pub const SHN_SHIFT: u32 = 14;
    pub const SHN_MASK: u32 = 0x3 << SHN_SHIFT;
    pub const IOSQES_SHIFT: u32 = 16;
    pub const IOCQES_SHIFT: u32 = 20;
    /// CC.CSS: the NVM command set.
    pub const CSS_NVM: u8 = 0b000;
    /// CC.AMS: round robin.
    pub const AMS_ROUND_ROBIN: u8 = 0b000;
    /// CC.SHN: normal shutdown notification.
    pub const SHN_NORMAL: u8 = 0b01;
    /// CC.SHN: abrupt shutdown notification.
    pub const SHN_ABRUPT: u8 = 0b10;
}

/// The fields of CC the driver sets. `encode` masks every field to its width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cc {
    pub enable: bool,
    /// I/O Command Set Selected (3 bits).
    pub css: u8,
    /// Memory Page Size: 2^(12 + mps) bytes (4 bits).
    pub mps: u8,
    /// Arbitration Mechanism Selected (3 bits).
    pub ams: u8,
    /// Shutdown Notification (2 bits).
    pub shn: u8,
    /// I/O Submission Queue Entry Size, log2 bytes (4 bits; 6 = 64 B).
    pub iosqes: u8,
    /// I/O Completion Queue Entry Size, log2 bytes (4 bits; 4 = 16 B).
    pub iocqes: u8,
}

impl Cc {
    /// What the driver enables with: NVM command set, 4 KiB pages, round robin, 64-byte submission and 16-byte
    /// completion entries for the I/O queues (CC.IOSQES/IOCQES must be set before any I/O queue is created).
    pub const DRIVER: Cc = Cc {
        enable: true,
        css: cc::CSS_NVM,
        mps: 0,
        ams: cc::AMS_ROUND_ROBIN,
        shn: 0,
        iosqes: crate::cmd::SQE_SIZE_LOG2,
        iocqes: crate::cqe::CQE_SIZE_LOG2,
    };

    pub const fn encode(self) -> u32 {
        (self.enable as u32)
            | (self.css as u32 & 0x7) << cc::CSS_SHIFT
            | (self.mps as u32 & 0xF) << cc::MPS_SHIFT
            | (self.ams as u32 & 0x7) << cc::AMS_SHIFT
            | (self.shn as u32 & 0x3) << cc::SHN_SHIFT
            | (self.iosqes as u32 & 0xF) << cc::IOSQES_SHIFT
            | (self.iocqes as u32 & 0xF) << cc::IOCQES_SHIFT
    }

    pub const fn decode(value: u32) -> Cc {
        Cc {
            enable: value & cc::EN != 0,
            css: (value >> cc::CSS_SHIFT & 0x7) as u8,
            mps: (value >> cc::MPS_SHIFT & 0xF) as u8,
            ams: (value >> cc::AMS_SHIFT & 0x7) as u8,
            shn: (value >> cc::SHN_SHIFT & 0x3) as u8,
            iosqes: (value >> cc::IOSQES_SHIFT & 0xF) as u8,
            iocqes: (value >> cc::IOCQES_SHIFT & 0xF) as u8,
        }
    }
}

/// CSTS (3.1.3.6): RDY (0), CFS (1), SHST (3:2), NSSRO (4), PP (5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Csts(pub u32);

impl Csts {
    /// CSTS.SHST: normal operation, no shutdown requested.
    pub const SHST_NORMAL: u8 = 0b00;
    /// CSTS.SHST: shutdown processing occurring.
    pub const SHST_OCCURRING: u8 = 0b01;
    /// CSTS.SHST: shutdown processing complete.
    pub const SHST_COMPLETE: u8 = 0b10;

    /// Ready: the controller processes commands (follows CC.EN).
    pub const fn ready(self) -> bool {
        self.0 & 1 == 1
    }

    /// Controller Fatal Status: the controller hit an error it cannot report through a completion; a reset is needed.
    /// QEMU also sets it when CC.EN = 1 finds an invalid admin queue or CC configuration (`nvme_start_ctrl`).
    pub const fn fatal(self) -> bool {
        self.0 >> 1 & 1 == 1
    }

    /// Shutdown Status (bits 3:2).
    pub const fn shst(self) -> u8 {
        (self.0 >> 2 & 0x3) as u8
    }

    /// The register reads all ones: the device is gone (surprise removal) or not decoding its BAR.
    pub const fn is_all_ones(self) -> bool {
        self.0 == u32::MAX
    }
}

/// Fewest entries of a queue (a queue with one entry is always full and always empty: 0-based size 0 is invalid).
pub const MIN_QUEUE_ENTRIES: u32 = 2;
/// Most entries of an admin queue (AQA.ASQS/ACQS are 12 bits, 0-based).
pub const MAX_ADMIN_ENTRIES: u32 = 4096;

/// AQA (3.1.3.7) for admin queues of `sq_entries` and `cq_entries` (1-based counts, 2..=4096 each): ASQS (11:0) and
/// ACQS (27:16), both 0-based. `None` for a count out of range.
pub const fn aqa(sq_entries: u32, cq_entries: u32) -> Option<u32> {
    if sq_entries < MIN_QUEUE_ENTRIES
        || sq_entries > MAX_ADMIN_ENTRIES
        || cq_entries < MIN_QUEUE_ENTRIES
        || cq_entries > MAX_ADMIN_ENTRIES
    {
        return None;
    }
    Some((sq_entries - 1) | (cq_entries - 1) << 16)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// QEMU's CAP for `-device nvme` (hw/nvme/ctrl.c `nvme_init_ctrl`): MQES 0x7ff, CQR, TO 0xf, CSS NCSS | IOCSS,
    /// MPSMAX 4.
    const QEMU_CAP: u64 = 0x7ff | 1 << 16 | 0xf << 24 | (1 | 1 << 6) << 37 | 4 << 52;

    #[test]
    fn qemu_cap_decodes() {
        let cap = Cap(QEMU_CAP);
        assert_eq!(cap.mqes(), 0x7ff);
        assert_eq!(cap.max_queue_entries(), 0x800);
        assert!(cap.cqr());
        assert_eq!(cap.ams(), 0);
        assert_eq!(cap.to(), 0xf);
        assert_eq!(cap.ready_timeout_ms(), 7500);
        assert_eq!(cap.dstrd(), 0);
        assert!(!cap.nssrs());
        assert_eq!(cap.css(), 0x41);
        assert!(cap.supports_nvm());
        assert_eq!((cap.mpsmin(), cap.mpsmax()), (0, 4));
    }

    #[test]
    fn every_cap_field_is_isolated() {
        // One field all ones, the rest zero: no other accessor sees a bit of it.
        let all = Cap(u64::MAX);
        assert_eq!(
            (all.mqes(), all.ams(), all.to(), all.dstrd(), all.css(), all.mpsmin(), all.mpsmax()),
            (0xffff, 3, 0xff, 0xf, 0xff, 0xf, 0xf)
        );
        let fields: [(u64, u32); 9] =
            [(0xffff, 0), (1, 16), (3, 17), (0xff, 24), (0xf, 32), (1, 36), (0xff, 37), (0xf, 48), (0xf, 52)];
        for (i, &(mask, shift)) in fields.iter().enumerate() {
            let cap = Cap(mask << shift);
            let seen = [
                u64::from(cap.mqes()),
                u64::from(cap.cqr()),
                u64::from(cap.ams()),
                u64::from(cap.to()),
                u64::from(cap.dstrd()),
                u64::from(cap.nssrs()),
                u64::from(cap.css()),
                u64::from(cap.mpsmin()),
                u64::from(cap.mpsmax()),
            ];
            for (j, &v) in seen.iter().enumerate() {
                assert_eq!(v, if i == j { mask } else { 0 }, "field {i} leaks into accessor {j}");
            }
        }
    }

    #[test]
    fn doorbells_follow_linux() {
        // Linux `nvme_dev_map`/`nvme_init_queue`: `dbs = bar + 4096`, the SQ tail of queue q at `dbs[q * 2 *
        // db_stride]` and the CQ head at `dbs[(q * 2 + 1) * db_stride]`, where `db_stride = 1 << DSTRD` u32s.
        for dstrd in 0..=15u64 {
            let cap = Cap(dstrd << 32);
            for q in [0u16, 1, 2, 7, 255, u16::MAX] {
                let stride = 1u64 << dstrd;
                assert_eq!(cap.sq_tail_doorbell(q), 4096 + 4 * (u64::from(q) * 2 * stride));
                assert_eq!(cap.cq_head_doorbell(q), 4096 + 4 * ((u64::from(q) * 2 + 1) * stride));
            }
        }
        // DSTRD 0: the admin doorbells at 0x1000 and 0x1004, queue 1's at 0x1008 and 0x100c (QEMU `nvme_process_db`).
        let cap = Cap(0);
        assert_eq!([cap.sq_tail_doorbell(0), cap.cq_head_doorbell(0)], [0x1000, 0x1004]);
        assert_eq!([cap.sq_tail_doorbell(1), cap.cq_head_doorbell(1)], [0x1008, 0x100c]);
    }

    #[test]
    fn cc_driver_value() {
        // EN, CSS 0, MPS 0, AMS 0, SHN 0, IOSQES 6, IOCQES 4.
        assert_eq!(Cc::DRIVER.encode(), 0x0046_0001);
        assert_eq!(Cc::decode(0x0046_0001), Cc::DRIVER);
        let shutdown = Cc { shn: cc::SHN_NORMAL, ..Cc::DRIVER };
        assert_eq!(shutdown.encode(), 0x0046_4001);
    }

    #[test]
    fn cc_fields_are_masked() {
        let cc = Cc { enable: false, css: 0xff, mps: 0xff, ams: 0xff, shn: 0xff, iosqes: 0xff, iocqes: 0xff };
        assert_eq!(cc.encode(), 0x00ff_fff0);
        let back = Cc::decode(cc.encode());
        assert_eq!((back.css, back.mps, back.ams, back.shn, back.iosqes, back.iocqes), (7, 15, 7, 3, 15, 15));
    }

    #[test]
    fn csts_fields() {
        assert!(Csts(1).ready() && !Csts(1).fatal());
        assert!(Csts(2).fatal() && !Csts(2).ready());
        assert_eq!(Csts(0b1000).shst(), Csts::SHST_COMPLETE);
        assert_eq!(Csts(0b0100).shst(), Csts::SHST_OCCURRING);
        assert_eq!(Csts(0b10000).shst(), 0, "NSSRO is not SHST");
        assert!(Csts(u32::MAX).is_all_ones());
    }

    #[test]
    fn aqa_limits() {
        assert_eq!(aqa(2, 2), Some(0x0001_0001));
        assert_eq!(aqa(32, 32), Some(0x001f_001f));
        assert_eq!(aqa(4096, 4096), Some(0x0fff_0fff));
        assert_eq!(aqa(64, 16), Some(0x000f_003f));
        for (s, c) in [(1, 2), (2, 1), (0, 2), (4097, 2), (2, 4097)] {
            assert_eq!(aqa(s, c), None, "{s}/{c}");
        }
    }

    #[test]
    fn version_display() {
        assert_eq!(std::format!("{}", Version(0x0001_0400)), "1.4.0");
        assert_eq!(Version(0x0002_0103).minor(), 1);
        assert_eq!(Version(0x0002_0103).tertiary(), 3);
    }
}
