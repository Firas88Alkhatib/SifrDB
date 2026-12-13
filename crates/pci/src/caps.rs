//! The capability list (PCI Local Bus 3.0, 6.7), MSI-X (6.8.2) and virtio structure capabilities (virtio 1.2,
//! 4.1.4).

use crate::{ConfigSpace, Header, reg};

/// Capability IDs used here.
pub mod cap_id {
    pub const MSI: u8 = 0x05;
    pub const VENDOR: u8 = 0x09;
    pub const PCIE: u8 = 0x10;
    pub const MSIX: u8 = 0x11;
}

/// Virtio `cfg_type` values (virtio 1.2, 4.1.4).
pub mod virtio_cfg {
    pub const COMMON: u8 = 1;
    pub const NOTIFY: u8 = 2;
    pub const ISR: u8 = 3;
    pub const DEVICE: u8 = 4;
    pub const PCI_CFG: u8 = 5;
}

/// One entry of the capability list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub id: u8,
    /// Offset of the capability in configuration space (dword aligned, ≥ 0x40).
    pub offset: u8,
}

/// The first capability lives at or above the end of the standard header.
const FIRST_CAP_OFFSET: u8 = 0x40;

/// Iterator over a function's capability list. Stops at a null pointer, at a pointer into the standard header (below
/// 0x40), and at an offset it has already visited (a cyclic list), so it yields at most 48 entries (the dwords in
/// 0x40..0x100) whatever the hardware returns.
pub struct Capabilities<'a, C: ConfigSpace + ?Sized> {
    cfg: &'a C,
    next: u8,
    /// One bit per dword of the 256-byte configuration space.
    visited: u64,
}

impl<'a, C: ConfigSpace + ?Sized> Capabilities<'a, C> {
    /// The list of the function whose header is `header` (empty if the status register has no capability list).
    pub fn new(cfg: &'a C, header: &Header) -> Self {
        let next = if header.has_capabilities() { cfg.read_u8(reg::CAPABILITIES_PTR) & 0xFC } else { 0 };
        Capabilities { cfg, next, visited: 0 }
    }
}

impl<C: ConfigSpace + ?Sized> Iterator for Capabilities<'_, C> {
    type Item = Capability;

    fn next(&mut self) -> Option<Capability> {
        let offset = self.next;
        if offset < FIRST_CAP_OFFSET {
            return None;
        }
        let bit = 1u64 << (offset / 4);
        if self.visited & bit != 0 {
            self.next = 0;
            return None;
        }
        self.visited |= bit;
        let head = self.cfg.read_u16(u16::from(offset));
        self.next = (head >> 8) as u8 & 0xFC;
        Some(Capability { id: head as u8, offset })
    }
}

/// An MSI-X capability (PCI Local Bus 3.0, 6.8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsixCap {
    /// Offset of the capability in configuration space.
    pub offset: u8,
    /// Number of table entries (message control bits 10:0, plus one).
    pub table_size: u16,
    /// BAR register index holding the table (0..6; 6 and 7 are reserved).
    pub table_bir: u8,
    /// Offset of the table in that BAR (8-byte aligned).
    pub table_offset: u32,
    pub pba_bir: u8,
    pub pba_offset: u32,
}

/// Bytes per MSI-X table entry.
pub const MSIX_ENTRY_SIZE: u64 = 16;

impl MsixCap {
    /// Reads the capability at `offset` (which must be an MSI-X capability).
    pub fn read<C: ConfigSpace + ?Sized>(cfg: &C, offset: u8) -> MsixCap {
        let base = u16::from(offset);
        let control = cfg.read_u16(base + 2);
        let table = cfg.read_u32(base + 4);
        let pba = cfg.read_u32(base + 8);
        MsixCap {
            offset,
            table_size: (control & 0x7FF) + 1,
            table_bir: (table & 0x7) as u8,
            table_offset: table & !0x7,
            pba_bir: (pba & 0x7) as u8,
            pba_offset: pba & !0x7,
        }
    }

    /// Bytes the table spans.
    pub const fn table_bytes(&self) -> u64 {
        self.table_size as u64 * MSIX_ENTRY_SIZE
    }

    /// Bytes the pending-bit array spans: one bit per entry, in whole qwords.
    pub const fn pba_bytes(&self) -> u64 {
        (self.table_size as u64).div_ceil(64) * 8
    }
}

/// A virtio structure capability (`struct virtio_pci_cap`, plus `notify_off_multiplier` for the notify type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioCap {
    /// Offset of the capability in configuration space.
    pub cap_offset: u8,
    /// See [`virtio_cfg`].
    pub cfg_type: u8,
    /// BAR register index holding the structure (0..=5).
    pub bar: u8,
    /// Offset of the structure in the BAR.
    pub offset: u32,
    /// Length of the structure in bytes.
    pub length: u32,
    /// Notify capability only (0 otherwise): queue notify address = `offset + queue_notify_off · multiplier`.
    pub notify_off_multiplier: u32,
}

/// `cap_len` of a `struct virtio_pci_cap` and of a `struct virtio_pci_notify_cap`.
const VIRTIO_CAP_LEN: u8 = 16;
const VIRTIO_NOTIFY_CAP_LEN: u8 = 20;

impl VirtioCap {
    /// Reads the vendor-specific capability at `offset` as a virtio structure capability. `None` if it is too short for
    /// its type, or names a reserved BAR (> 5): the spec tells drivers to ignore those.
    pub fn read<C: ConfigSpace + ?Sized>(cfg: &C, offset: u8) -> Option<VirtioCap> {
        let base = u16::from(offset);
        let head = cfg.read_u32(base);
        let cap_len = (head >> 16) as u8;
        let cfg_type = (head >> 24) as u8;
        let min_len = if cfg_type == virtio_cfg::NOTIFY { VIRTIO_NOTIFY_CAP_LEN } else { VIRTIO_CAP_LEN };
        // The structure must also fit in the 256-byte configuration space.
        if cap_len < min_len || u16::from(offset) + u16::from(min_len) > 0x100 {
            return None;
        }
        let bar = cfg.read_u8(base + 4);
        if bar > 5 {
            return None;
        }
        let notify_off_multiplier = if cfg_type == virtio_cfg::NOTIFY { cfg.read_u32(base + 16) } else { 0 };
        Some(VirtioCap {
            cap_offset: offset,
            cfg_type,
            bar,
            offset: cfg.read_u32(base + 8),
            length: cfg.read_u32(base + 12),
            notify_off_multiplier,
        })
    }
}

/// Room for this many virtio capabilities per function (QEMU's modern virtio-pci has 5).
pub const MAX_VIRTIO_CAPS: usize = 8;

/// The virtio capabilities of one function, in list order (fixed capacity; extra ones are counted, not stored).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtioCaps {
    caps: [Option<VirtioCap>; MAX_VIRTIO_CAPS],
    len: u8,
    /// Capabilities that did not fit.
    pub dropped: u8,
}

impl VirtioCaps {
    pub fn push(&mut self, cap: VirtioCap) {
        if usize::from(self.len) < MAX_VIRTIO_CAPS {
            self.caps[usize::from(self.len)] = Some(cap);
            self.len += 1;
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &VirtioCap> {
        self.caps[..self.len()].iter().flatten()
    }

    /// The first capability of `cfg_type` (the spec lets a device offer several, preferred first).
    pub fn find(&self, cfg_type: u8) -> Option<&VirtioCap> {
        self.iter().find(|c| c.cfg_type == cfg_type)
    }
}
