//! Hardware-independent NVMe logic for SifrDB's polled driver (roadmap 5.1, 5.2, ADR 0003): the controller registers
//! ([`regs`]), the controller sequences written against a [`Registers`] trait ([`ctrl`]: disable, enable with an
//! admin queue, shutdown), submission entries ([`cmd`]: admin, I/O queue management, NVM read/write/flush),
//! completion entries and status ([`cqe`]), queue index and phase-tag bookkeeping ([`ring`]), the Identify data
//! structures ([`identify`]), data pointers ([`prp`]) and the per-core I/O queue logic ([`io`]: queues granted, LBA
//! ranges, splitting at the transfer limit, the command identifier tracker).
//!
//! The kernel supplies the register access (32-bit volatile accesses to BAR0, mapped uncached) and the DMA memory;
//! nothing here touches memory it does not own, and there is no `unsafe`. Everything is host-tested against a fake
//! controller that models QEMU's `hw/nvme/ctrl.c` (`nvme_start_ctrl`'s checks, `nvme_write_bar`'s CC handling).
//!
//! Sources: NVM Express Base Specification 2.0 (3.1.3 controller properties: CAP, VS, CC, CSTS, AQA, ASQ, ACQ and the
//! doorbells; 3.3.1 memory-based transport queue model; 3.5.1 controller initialization; 3.6.2 normal shutdown;
//! 4.1 submission queue entry; 4.1.1 PRPs; 4.2 completion queue entry and status field; 5.4–5.7 Create/Delete I/O
//! Completion/Submission Queue; 5.17 Identify and its data structures; 5.27.1.5 Number of Queues); NVM Command Set
//! Specification 1.0 (3.2.3 Flush, 3.2.4 Read, 3.2.6 Write; 4.1.5.1 Identify Namespace data structure: NSZE, FLBAS,
//! LBAF); QEMU
//! `include/block/nvme.h` for every offset and bit position (checked against it, not only the spec text); Linux
//! `drivers/nvme/host/pci.c` (doorbell addresses, the two 32-bit halves of 64-bit registers).

#![no_std]

pub mod cmd;
pub mod cqe;
pub mod ctrl;
pub mod identify;
pub mod io;
pub mod prp;
pub mod regs;
pub mod ring;

pub use ctrl::{InitError, Registers};
