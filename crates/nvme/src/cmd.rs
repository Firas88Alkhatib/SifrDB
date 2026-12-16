//! Submission queue entries (NVMe Base 2.0, 4.1 "Submission Queue Entry"): 64 bytes, as 16 little-endian dwords.
//!
//! - CDW0: opcode (7:0), FUSE (9:8), PSDT (15:14; 00b = PRPs), command identifier (31:16).
//! - DW1: namespace identifier. DW2–3: reserved for the admin commands used here (CDW2/CDW3). DW4–5: metadata
//!   pointer. DW6–7: PRP entry 1. DW8–9: PRP entry 2. DW10–15: command specific.
//!
//! QEMU `NvmeCmd`: `opcode, flags, cid, nsid, res1, mptr, dptr { prp1, prp2 }, cdw10..cdw15`.

/// Bytes of a submission queue entry.
pub const SQE_SIZE: usize = 64;
/// log2 of [`SQE_SIZE`] (CC.IOSQES, Identify Controller SQES).
pub const SQE_SIZE_LOG2: u8 = 6;

/// Admin command opcodes (NVMe Base 2.0, 5 "Admin Command Set", figure "Opcodes for Admin Commands").
pub mod admin {
    pub const DELETE_IO_SQ: u8 = 0x00;
    pub const CREATE_IO_SQ: u8 = 0x01;
    pub const GET_LOG_PAGE: u8 = 0x02;
    pub const DELETE_IO_CQ: u8 = 0x04;
    pub const CREATE_IO_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const ABORT: u8 = 0x08;
    pub const SET_FEATURES: u8 = 0x09;
    pub const GET_FEATURES: u8 = 0x0A;
}

/// Identify's Controller or Namespace Structure values (CDW10.CNS; NVMe Base 2.0, 5.17.1, figure "CNS Values").
pub mod cns {
    /// Identify Namespace data structure for the NSID (NVM command set).
    pub const NAMESPACE: u8 = 0x00;
    /// Identify Controller data structure.
    pub const CONTROLLER: u8 = 0x01;
    /// Active namespace ID list: up to 1024 NSIDs greater than the command's NSID, ascending, zero-padded.
    pub const ACTIVE_NAMESPACES: u8 = 0x02;
}

/// Bytes every Identify data structure takes (one 4 KiB page: PRP1 alone describes it when page aligned).
pub const IDENTIFY_LEN: usize = 4096;

/// A submission queue entry, as the 16 dwords written to the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub dw: [u32; 16],
}

impl Command {
    /// A command with this opcode and NSID, FUSE 0 (normal), PSDT 00b (PRPs), command identifier 0, everything else 0.
    pub const fn new(opcode: u8, nsid: u32) -> Command {
        let mut dw = [0; 16];
        dw[0] = opcode as u32;
        dw[1] = nsid;
        Command { dw }
    }

    /// Identify (opcode 06h) of `cns` for `nsid` into the 4 KiB page at `prp1` (page aligned; PRP2 unused). CDW10
    /// carries CNS (7:0) and CNTID 0; CDW11 CSI 0 (NVM).
    pub const fn identify(cns: u8, nsid: u32, prp1: u64) -> Command {
        let mut c = Command::new(admin::IDENTIFY, nsid).with_prps(prp1, 0);
        c.dw[10] = cns as u32;
        c
    }

    pub const fn opcode(&self) -> u8 {
        self.dw[0] as u8
    }

    /// Fused operation (CDW0 9:8).
    pub const fn fuse(&self) -> u8 {
        (self.dw[0] >> 8 & 0x3) as u8
    }

    /// PRP or SGL for data transfer (CDW0 15:14).
    pub const fn psdt(&self) -> u8 {
        (self.dw[0] >> 14 & 0x3) as u8
    }

    pub const fn cid(&self) -> u16 {
        (self.dw[0] >> 16) as u16
    }

    pub const fn nsid(&self) -> u32 {
        self.dw[1]
    }

    /// This command with command identifier `cid` (unique among the commands in flight on its queue).
    pub const fn with_cid(mut self, cid: u16) -> Command {
        self.dw[0] = (self.dw[0] & 0xFFFF) | (cid as u32) << 16;
        self
    }

    /// This command with data pointer PRP entries 1 and 2 (DW6–7, DW8–9).
    pub const fn with_prps(mut self, prp1: u64, prp2: u64) -> Command {
        self.dw[6] = prp1 as u32;
        self.dw[7] = (prp1 >> 32) as u32;
        self.dw[8] = prp2 as u32;
        self.dw[9] = (prp2 >> 32) as u32;
        self
    }

    pub const fn prp1(&self) -> u64 {
        self.dw[6] as u64 | (self.dw[7] as u64) << 32
    }

    pub const fn prp2(&self) -> u64 {
        self.dw[8] as u64 | (self.dw[9] as u64) << 32
    }

    /// The entry's 64 bytes in queue order (little-endian dwords).
    pub fn to_bytes(&self) -> [u8; SQE_SIZE] {
        let mut out = [0; SQE_SIZE];
        for (chunk, dw) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.dw) {
            *chunk = dw.to_le_bytes();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_controller_layout() {
        let c = Command::identify(cns::CONTROLLER, 0, 0x1234_5678_9000).with_cid(0xBEEF);
        assert_eq!(c.dw[0], 0xBEEF_0006);
        assert_eq!((c.opcode(), c.cid(), c.fuse(), c.psdt(), c.nsid()), (0x06, 0xBEEF, 0, 0, 0));
        assert_eq!((c.dw[6], c.dw[7]), (0x5678_9000, 0x1234));
        assert_eq!((c.prp1(), c.prp2()), (0x1234_5678_9000, 0));
        assert_eq!(c.dw[10], 1);
        assert!(c.dw[2..6].iter().chain(&c.dw[8..10]).chain(&c.dw[11..]).all(|&d| d == 0));
    }

    #[test]
    fn bytes_are_little_endian_in_dword_order() {
        let c = Command::identify(cns::NAMESPACE, 1, 0xAABB_CC00_0000).with_cid(7);
        let b = c.to_bytes();
        // QEMU `NvmeCmd`: opcode at byte 0, flags 1, cid 2..4, nsid 4..8, mptr 16..24, prp1 24..32, cdw10 40..44.
        assert_eq!(b[0], 0x06);
        assert_eq!(b[1], 0);
        assert_eq!(u16::from_le_bytes([b[2], b[3]]), 7);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(b[24..32].try_into().unwrap()), 0xAABB_CC00_0000);
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), u32::from(cns::NAMESPACE));
    }

    #[test]
    fn with_cid_keeps_opcode_and_flags() {
        let mut c = Command::new(0xC1, 0);
        c.dw[0] |= 0b11 << 8 | 0b10 << 14;
        let c = c.with_cid(0xFFFF).with_cid(3);
        assert_eq!((c.opcode(), c.fuse(), c.psdt(), c.cid()), (0xC1, 3, 2, 3));
    }
}
