//! Completion queue entries (NVMe Base 2.0, 4.2 "Completion Queue Entry"): 16 bytes, as 4 little-endian dwords.
//!
//! - DW0: command specific. DW1: command specific (reserved for most admin commands).
//! - DW2: SQ head pointer (15:0), SQ identifier (31:16).
//! - DW3: command identifier (15:0), phase tag (16), status field (31:17).
//!
//! The status field (4.2.3): SC (7:0), SCT (10:8), CRD (12:11), M (13), DNR (14), counted from bit 17 of DW3; this
//! is the value QEMU keeps in `req->status` (`NVME_DNR` = 0x4000, `NVME_MORE` = 0x2000) and posts as
//! `status << 1 | phase` in the upper half of DW3.

/// Bytes of a completion queue entry.
pub const CQE_SIZE: usize = 16;
/// log2 of [`CQE_SIZE`] (CC.IOCQES, Identify Controller CQES).
pub const CQE_SIZE_LOG2: u8 = 4;

/// The phase tag of an entry whose DW3 is `dw3`: the driver reads DW3 alone first and the rest only once the phase
/// shows the entry is new ([`crate::ring::CqRing::is_new`]).
pub const fn phase_of(dw3: u32) -> bool {
    dw3 >> 16 & 1 == 1
}

/// The 15-bit status field (without the phase tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u16);

/// Status code types (SCT).
pub mod sct {
    pub const GENERIC: u8 = 0;
    pub const COMMAND_SPECIFIC: u8 = 1;
    pub const MEDIA: u8 = 2;
    pub const PATH: u8 = 3;
    pub const VENDOR: u8 = 7;
}

impl Status {
    pub const SUCCESS: Status = Status(0);
    /// Generic: Invalid Command Opcode (SC 01h), with DNR as QEMU sets it.
    pub const INVALID_OPCODE_DNR: Status = Status(0x4001);
    /// Generic: Invalid Field in Command (SC 02h), with DNR.
    pub const INVALID_FIELD_DNR: Status = Status(0x4002);
    /// Generic: Invalid Namespace or Format (SC 0Bh), with DNR.
    pub const INVALID_NAMESPACE_DNR: Status = Status(0x400B);
    /// Generic: Command Aborted due to SQ Deletion (SC 08h; QEMU `NVME_CMD_ABORT_SQ_DEL`).
    pub const ABORTED_SQ_DELETION: Status = Status(0x0008);
    /// Generic (NVM command set): LBA Out of Range (SC 80h), with DNR (QEMU `nvme_check_bounds`).
    pub const LBA_OUT_OF_RANGE_DNR: Status = Status(0x4080);

    /// The status field of DW3.
    pub const fn from_dw3(dw3: u32) -> Status {
        Status((dw3 >> 17) as u16)
    }

    /// Status Code.
    pub const fn sc(self) -> u8 {
        self.0 as u8
    }

    /// Status Code Type.
    pub const fn sct(self) -> u8 {
        (self.0 >> 8 & 0x7) as u8
    }

    /// Command Retry Delay index.
    pub const fn crd(self) -> u8 {
        (self.0 >> 11 & 0x3) as u8
    }

    /// More: Get Log Page has more information.
    pub const fn more(self) -> bool {
        self.0 >> 13 & 1 == 1
    }

    /// Do Not Retry: the same command would fail again.
    pub const fn dnr(self) -> bool {
        self.0 >> 14 & 1 == 1
    }

    /// SCT 0 and SC 0 (CRD, M and DNR may still be set: they are not failures by themselves).
    pub const fn is_success(self) -> bool {
        self.sc() == 0 && self.sct() == sct::GENERIC
    }
}

impl core::fmt::Display for Status {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SCT {:#x} SC {:#04x}", self.sct(), self.sc())?;
        if self.dnr() {
            write!(f, " DNR")?;
        }
        if self.more() {
            write!(f, " M")?;
        }
        Ok(())
    }
}

/// A decoded completion queue entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    /// DW0 (command specific).
    pub result: u32,
    /// DW1 (command specific).
    pub dw1: u32,
    /// The submission queue's head as the controller saw it when it posted the entry.
    pub sq_head: u16,
    pub sq_id: u16,
    pub cid: u16,
    pub phase: bool,
    pub status: Status,
}

impl Completion {
    pub const fn from_dwords(dw: [u32; 4]) -> Completion {
        Completion {
            result: dw[0],
            dw1: dw[1],
            sq_head: dw[2] as u16,
            sq_id: (dw[2] >> 16) as u16,
            cid: dw[3] as u16,
            phase: phase_of(dw[3]),
            status: Status::from_dw3(dw[3]),
        }
    }

    /// The entry's dwords (what a device writes; the inverse of [`from_dwords`](Self::from_dwords)).
    pub const fn to_dwords(&self) -> [u32; 4] {
        [
            self.result,
            self.dw1,
            self.sq_head as u32 | (self.sq_id as u32) << 16,
            self.cid as u32 | (self.phase as u32) << 16 | ((self.status.0 & 0x7FFF) as u32) << 17,
        ]
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn qemu_encoding() {
        // QEMU `nvme_post_cqes`: `status = cpu_to_le16((req->status << 1) | cq->phase)` in the upper half of DW3.
        let qemu_status: u16 = 0x0001 | 0x4000; // NVME_INVALID_OPCODE | NVME_DNR
        let dw3 = u32::from((qemu_status << 1) | 1) << 16 | 0x002A;
        let c = Completion::from_dwords([0, 0, 0x0000_0005, dw3]);
        assert_eq!((c.cid, c.phase, c.sq_head, c.sq_id), (0x2A, true, 5, 0));
        assert_eq!(c.status, Status::INVALID_OPCODE_DNR);
        assert_eq!((c.status.sct(), c.status.sc(), c.status.dnr(), c.status.more()), (0, 1, true, false));
        assert!(!c.status.is_success());
        assert_eq!(Completion::from_dwords(c.to_dwords()), c);
    }

    #[test]
    fn status_fields() {
        let s = Status(0x7FFF);
        assert_eq!((s.sc(), s.sct(), s.crd(), s.more(), s.dnr()), (0xFF, 7, 3, true, true));
        assert!(Status(0x4000).is_success(), "DNR alone is not a failure");
        assert!(!Status(0x100).is_success(), "SCT 1 SC 0 is a command-specific status");
        assert_eq!(std::format!("{}", Status::INVALID_FIELD_DNR), "SCT 0x0 SC 0x02 DNR");
        assert_eq!(std::format!("{}", Status(0x2185)), "SCT 0x1 SC 0x85 M");
    }

    #[test]
    fn phase_is_bit_16_only() {
        assert!(phase_of(1 << 16));
        assert!(!phase_of(!(1 << 16)));
    }
}
