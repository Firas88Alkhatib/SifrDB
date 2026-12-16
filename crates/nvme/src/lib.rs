//! Hardware-independent NVMe logic for SifrDB's polled driver (roadmap 5.1, ADR 0003): the controller registers
//! ([`regs`]), the controller sequences written against a [`Registers`] trait ([`ctrl`]: disable, enable with an
//! admin queue, shutdown), submission entries ([`cmd`]), completion entries and status ([`cqe`]), queue index and
//! phase-tag bookkeeping ([`ring`]) and the Identify data structures ([`identify`]).
//!
//! The kernel supplies the register access (32-bit volatile accesses to BAR0, mapped uncached) and the DMA memory;
//! nothing here touches memory it does not own, and there is no `unsafe`. Everything is host-tested against a fake
//! controller that models QEMU's `hw/nvme/ctrl.c` (`nvme_start_ctrl`'s checks, `nvme_write_bar`'s CC handling).
//!
//! Sources: NVM Express Base Specification 2.0 (3.1.3 controller properties: CAP, VS, CC, CSTS, AQA, ASQ, ACQ and the
//! doorbells; 3.3.1 memory-based transport queue model; 3.5.1 controller initialization; 3.6.2 normal shutdown;
//! 4.1 submission queue entry; 4.2 completion queue entry and status field; 5.17 Identify and its data structures);
//! NVM Command Set Specification 1.0 (4.1.5.1 Identify Namespace data structure: NSZE, FLBAS, LBAF); QEMU
//! `include/block/nvme.h` for every offset and bit position (checked against it, not only the spec text); Linux
//! `drivers/nvme/host/pci.c` (doorbell addresses, the two 32-bit halves of 64-bit registers).

#![no_std]

pub mod cmd;
pub mod cqe;
pub mod ctrl;
pub mod identify;
pub mod regs;
pub mod ring;

pub use ctrl::{InitError, Registers};
