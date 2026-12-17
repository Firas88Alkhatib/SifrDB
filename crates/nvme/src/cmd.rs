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

/// NVM command set I/O opcodes (NVM Command Set 1.0, 3 "I/O Commands for the NVM Command Set", figure "Opcodes
/// for NVM Commands"; QEMU `NvmeIoCommands`).
pub mod nvm {
    pub const FLUSH: u8 = 0x00;
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
}

/// Feature identifiers (NVMe Base 2.0, 5.27.1, figure "Feature Identifiers"; QEMU `NvmeFeatureIds`).
pub mod feature {
    /// Number of Queues (5.27.1.5): CDW11 NSQR (15:0) and NCQR (31:16), 0-based; the completion's DW0 NSQA/NCQA.
    pub const NUMBER_OF_QUEUES: u8 = 0x07;
}

/// Most entries an I/O queue may have (QSIZE is a 0-based 16-bit field).
pub const MAX_QUEUE_ENTRIES: u32 = 1 << 16;
/// Most logical blocks one read or write moves (NLB is a 0-based 16-bit field).
pub const MAX_BLOCKS: u32 = 1 << 16;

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

    /// Set Features (09h) Number of Queues (NVMe Base 2.0, 5.27.1.5): asks for `sq` I/O submission and `cq` I/O
    /// completion queues (1-based counts, encoded 0-based in CDW11: NSQR 15:0, NCQR 31:16). `None` for 0 or 65536
    /// and more (FFFFh is not an allowed 0-based value). CDW10: FID (7:0), SV (31) = 0.
    pub const fn set_queue_count(sq: u32, cq: u32) -> Option<Command> {
        if sq == 0 || cq == 0 || sq > 0xFFFF || cq > 0xFFFF {
            return None;
        }
        let mut c = Command::new(admin::SET_FEATURES, 0);
        c.dw[10] = feature::NUMBER_OF_QUEUES as u32;
        c.dw[11] = (sq - 1) | (cq - 1) << 16;
        Some(c)
    }

    /// Create I/O Completion Queue (05h; NVMe Base 2.0, 5.4): queue `qid` (1..) of `entries` (2..=65536; the caller
    /// also keeps it ≤ CAP.MQES + 1) at the page-aligned `phys`, physically contiguous (PC = 1), interrupts off
    /// (IEN = 0, IV = 0: polled). CDW10: QID (15:0), QSIZE 0-based (31:16); CDW11: PC (0), IEN (1), IV (31:16).
    /// `None` for qid 0, a size out of range or a misaligned address.
    pub const fn create_io_cq(qid: u16, entries: u32, phys: u64) -> Option<Command> {
        if qid == 0 || entries < 2 || entries > MAX_QUEUE_ENTRIES || phys % 4096 != 0 {
            return None;
        }
        let mut c = Command::new(admin::CREATE_IO_CQ, 0).with_prps(phys, 0);
        c.dw[10] = qid as u32 | (entries - 1) << 16;
        c.dw[11] = 1;
        Some(c)
    }

    /// Create I/O Submission Queue (01h; NVMe Base 2.0, 5.5): queue `qid` of `entries` at `phys` (contiguous, PC = 1),
    /// its completions to queue `cqid` (created first), QPRIO 0 (ignored under round robin). CDW10: QID, QSIZE
    /// 0-based; CDW11: PC (0), QPRIO (2:1), CQID (31:16); CDW12: NVM set 0. `None` as for [`create_io_cq`], or cqid 0.
    ///
    /// [`create_io_cq`]: Self::create_io_cq
    pub const fn create_io_sq(qid: u16, entries: u32, phys: u64, cqid: u16) -> Option<Command> {
        if qid == 0 || cqid == 0 || entries < 2 || entries > MAX_QUEUE_ENTRIES || phys % 4096 != 0 {
            return None;
        }
        let mut c = Command::new(admin::CREATE_IO_SQ, 0).with_prps(phys, 0);
        c.dw[10] = qid as u32 | (entries - 1) << 16;
        c.dw[11] = 1 | (cqid as u32) << 16;
        Some(c)
    }

    /// Delete I/O Submission Queue (00h; NVMe Base 2.0, 5.7): CDW10 QID. Delete a submission queue before its
    /// completion queue (5.6: QEMU refuses to delete a completion queue with a submission queue still on it).
    pub const fn delete_io_sq(qid: u16) -> Command {
        let mut c = Command::new(admin::DELETE_IO_SQ, 0);
        c.dw[10] = qid as u32;
        c
    }

    /// Delete I/O Completion Queue (04h; NVMe Base 2.0, 5.6): CDW10 QID.
    pub const fn delete_io_cq(qid: u16) -> Command {
        let mut c = Command::new(admin::DELETE_IO_CQ, 0);
        c.dw[10] = qid as u32;
        c
    }

    /// Read (02h) or Write (01h) (NVM Command Set 1.0, 3.2.4 / 3.2.6): `blocks` (1..=65536) logical blocks from
    /// `slba` of `nsid`, data at `prp1`/`prp2` ([`crate::prp`]). CDW10–11: SLBA; CDW12: NLB 0-based (15:0), no FUA, no
    /// limited retry, no protection information; CDW13: no dataset management. `None` for any other opcode or a block
    /// count out of range.
    pub const fn read_write(opcode: u8, nsid: u32, slba: u64, blocks: u32, prp1: u64, prp2: u64) -> Option<Command> {
        if !matches!(opcode, nvm::READ | nvm::WRITE) || blocks == 0 || blocks > MAX_BLOCKS {
            return None;
        }
        let mut c = Command::new(opcode, nsid).with_prps(prp1, prp2);
        c.dw[10] = slba as u32;
        c.dw[11] = (slba >> 32) as u32;
        c.dw[12] = blocks - 1;
        Some(c)
    }

    /// Flush (00h; NVM Command Set 1.0, 3.2.3): commits the volatile write cache of `nsid`. No data pointer.
    pub const fn flush(nsid: u32) -> Command {
        Command::new(nvm::FLUSH, nsid)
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

    /// Every field position checked against QEMU's structs (`include/block/nvme.h`): byte offsets of `NvmeCreateCq`
    /// (cqid 40, qsize 42, cq_flags 44, irq_vector 46), `NvmeCreateSq` (sqid 40, qsize 42, sq_flags 44, cqid 46),
    /// `NvmeDeleteQ` (qid 40), `NvmeRwCmd` (slba 40, nlb 48) and the Set Features dwords (fid in CDW10, CDW11).
    #[test]
    fn io_queue_and_nvm_command_layouts_match_qemu() {
        let u16_at = |b: &[u8; 64], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        let cq = Command::create_io_cq(3, 64, 0x1_2345_6000).unwrap().to_bytes();
        assert_eq!(cq[0], 0x05);
        assert_eq!(u64::from_le_bytes(cq[24..32].try_into().unwrap()), 0x1_2345_6000);
        assert_eq!((u16_at(&cq, 40), u16_at(&cq, 42), u16_at(&cq, 44), u16_at(&cq, 46)), (3, 63, 1, 0));
        let sq = Command::create_io_sq(3, 64, 0x7000, 3).unwrap().to_bytes();
        assert_eq!(sq[0], 0x01);
        assert_eq!((u16_at(&sq, 40), u16_at(&sq, 42), u16_at(&sq, 44), u16_at(&sq, 46)), (3, 63, 1, 3));
        assert_eq!(u64::from_le_bytes(sq[24..32].try_into().unwrap()), 0x7000);
        for (c, op) in [(Command::delete_io_sq(9), 0x00), (Command::delete_io_cq(9), 0x04)] {
            let b = c.to_bytes();
            assert_eq!((b[0], u16_at(&b, 40)), (op, 9));
            assert!(c.dw[1..10].iter().chain(&c.dw[11..]).all(|&d| d == 0));
        }
        let rw = Command::read_write(nvm::WRITE, 1, 0x1_0000_0002, 8, 0xA000, 0xB000).unwrap();
        let b = rw.to_bytes();
        assert_eq!((b[0], u32::from_le_bytes(b[4..8].try_into().unwrap())), (0x01, 1));
        assert_eq!(u64::from_le_bytes(b[40..48].try_into().unwrap()), 0x1_0000_0002);
        assert_eq!(u16_at(&b, 48), 7, "NLB is 0-based");
        assert_eq!(u16_at(&b, 50), 0, "control: no FUA, no LR, no PI");
        assert_eq!((rw.prp1(), rw.prp2()), (0xA000, 0xB000));
        assert_eq!(Command::read_write(nvm::READ, 1, 0, 1, 0, 0).unwrap().dw[0] & 0xFF, 0x02);
        let f = Command::flush(1);
        assert_eq!((f.opcode(), f.nsid()), (0x00, 1));
        assert!(f.dw[2..].iter().all(|&d| d == 0));
        let q = Command::set_queue_count(4, 2).unwrap();
        assert_eq!((q.opcode(), q.dw[10], q.dw[11]), (0x09, 0x07, 3 | 1 << 16));
    }

    #[test]
    fn io_builders_refuse_invalid_fields() {
        assert!(Command::create_io_cq(0, 64, 0).is_none(), "QID 0 is the admin queue");
        assert!(Command::create_io_cq(1, 1, 0).is_none());
        assert!(Command::create_io_cq(1, 65537, 0).is_none());
        assert!(Command::create_io_cq(1, 2, 0x800).is_none(), "misaligned");
        assert_eq!(Command::create_io_cq(1, 65536, 0).unwrap().dw[10] >> 16, 0xFFFF);
        assert!(Command::create_io_sq(1, 64, 0, 0).is_none(), "CQID 0");
        assert!(Command::create_io_sq(0, 64, 0, 1).is_none());
        assert!(Command::set_queue_count(0, 1).is_none() && Command::set_queue_count(1, 0).is_none());
        assert!(Command::set_queue_count(0x1_0000, 1).is_none(), "FFFFh 0-based is not allowed");
        assert_eq!(Command::set_queue_count(0xFFFF, 1).unwrap().dw[11], 0xFFFE);
        assert!(Command::read_write(nvm::FLUSH, 1, 0, 1, 0, 0).is_none());
        assert!(Command::read_write(nvm::READ, 1, 0, 0, 0, 0).is_none());
        assert!(Command::read_write(nvm::READ, 1, 0, MAX_BLOCKS + 1, 0, 0).is_none());
        assert_eq!(Command::read_write(nvm::READ, 1, u64::MAX, MAX_BLOCKS, 0, 0).unwrap().dw[10..13], [!0, !0, 0xFFFF]);
    }

    #[test]
    fn with_cid_keeps_opcode_and_flags() {
        let mut c = Command::new(0xC1, 0);
        c.dw[0] |= 0b11 << 8 | 0b10 << 14;
        let c = c.with_cid(0xFFFF).with_cid(3);
        assert_eq!((c.opcode(), c.fuse(), c.psdt(), c.cid()), (0xC1, 3, 2, 3));
    }
}
