//! PCI/PCIe logic for the SifrDB kernel (roadmap 3.1), free of hardware access so it is tested on the host.
//!
//! Everything works over two small traits the kernel implements with volatile ECAM accesses:
//!
//! - [`ConfigSpace`]: one function's configuration space (read/write at a byte offset).
//! - [`ConfigAccess`]: a range of buses (an ECAM region), handing out the [`ConfigSpace`] of any function in it.
//!
//! On top of them: [`Header`] parsing, BAR decoding and sizing ([`size_bars`], the Linux `probe.c` algorithm),
//! the capability walk ([`Capabilities`], [`MsixCap`], [`VirtioCap`]), MSI-X entries and x86 MSI messages
//! ([`msi_message`], [`entry_writes`]), ECAM addressing ([`EcamRegion`]), one call that reads everything about a
//! function ([`probe`]), and two enumeration strategies ([`walk`] follows bridges, [`scan_buses`] probes every bus of
//! a range).
//!
//! Sources: PCI Local Bus 3.0 (type 0/1 headers, BARs, capability list, MSI-X), Intel SDM Vol. 3A 11.11 (MSI
//! format), PCI Express Base 4.0 (ECAM, 7.2.2), PCI Firmware 3.2 (MCFG), the virtio 1.2 spec (4.1.4, "Virtio
//! Structure PCI Capabilities"), Linux `drivers/pci/probe.c` (`__pci_read_base`, `pci_size`).

#![cfg_attr(not(test), no_std)]

mod bar;
mod caps;
mod enumerate;
mod msix;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use core::fmt;

pub use bar::{Bar, BarKind, Bars, decode_bar, size_bars, size_bars_with};
pub use caps::{
    Capabilities, Capability, MAX_VIRTIO_CAPS, MSIX_ENTRY_SIZE, MsixCap, VirtioCap, VirtioCaps, cap_id, virtio_cfg,
};
pub use enumerate::{ConfigAccess, Enumerated, TableFull, probe_all, scan_buses, walk};
pub use msix::{
    MSI_ADDRESS_BASE, MSI_MAX_APIC_ID, MSI_MIN_VECTOR, MsiMessage, control_with, entry_writes, mask_write, msi_message,
    msix_control, msix_entry,
};

/// Configuration-space register offsets (PCI Local Bus 3.0, 6.1; type 1 fields from the PCI-to-PCI Bridge spec 1.2).
pub mod reg {
    pub const VENDOR_ID: u16 = 0x00;
    pub const DEVICE_ID: u16 = 0x02;
    pub const COMMAND: u16 = 0x04;
    pub const STATUS: u16 = 0x06;
    pub const REVISION_ID: u16 = 0x08;
    pub const PROG_IF: u16 = 0x09;
    pub const SUBCLASS: u16 = 0x0A;
    pub const CLASS: u16 = 0x0B;
    pub const HEADER_TYPE: u16 = 0x0E;
    /// BAR0; BAR `n` is at `BAR0 + 4·n` (6 BARs in a type 0 header, 2 in a type 1 header).
    pub const BAR0: u16 = 0x10;
    /// Type 1 only: primary, secondary and subordinate bus numbers.
    pub const PRIMARY_BUS: u16 = 0x18;
    pub const SECONDARY_BUS: u16 = 0x19;
    pub const SUBORDINATE_BUS: u16 = 0x1A;
    /// Type 0 only.
    pub const SUBSYSTEM_VENDOR_ID: u16 = 0x2C;
    pub const SUBSYSTEM_ID: u16 = 0x2E;
    /// Types 0 and 1: offset of the first capability (low 2 bits reserved).
    pub const CAPABILITIES_PTR: u16 = 0x34;
}

/// Command register bits.
pub mod command {
    pub const IO_SPACE: u16 = 1 << 0;
    pub const MEMORY_SPACE: u16 = 1 << 1;
    pub const BUS_MASTER: u16 = 1 << 2;
    pub const INTX_DISABLE: u16 = 1 << 10;
}

/// Status register bit: the function has a capability list at `CAPABILITIES_PTR`.
pub const STATUS_CAP_LIST: u16 = 1 << 4;

/// What a vendor ID read returns for a function that does not exist.
pub const NO_VENDOR: u16 = 0xFFFF;

/// Header type (bits 6:0 of the header type register).
pub mod header_type {
    pub const GENERAL: u8 = 0;
    pub const PCI_BRIDGE: u8 = 1;
    pub const CARDBUS_BRIDGE: u8 = 2;
}

/// Bytes of configuration space per function under ECAM.
pub const ECAM_FUNCTION_SIZE: u64 = 1 << 12;
/// Bytes of ECAM space per bus (32 devices × 8 functions × 4 KiB).
pub const ECAM_BUS_SIZE: u64 = 1 << 20;

/// One function's configuration space. The kernel implements it with volatile ECAM loads and stores; offsets are
/// naturally aligned for the access size (the callers in this crate guarantee it).
///
/// Reads must not have side effects (true for every standard header and capability register this crate reads).
/// Writes are only `write_u16` (command register: a 32-bit write would also hit the status register, whose error bits
/// are write-1-to-clear) and `write_u32` (BARs).
pub trait ConfigSpace {
    fn read_u32(&self, offset: u16) -> u32;
    fn write_u32(&self, offset: u16, value: u32);
    fn write_u16(&self, offset: u16, value: u16);

    fn read_u16(&self, offset: u16) -> u16 {
        (self.read_u32(offset & !3) >> ((offset & 2) * 8)) as u16
    }

    fn read_u8(&self, offset: u16) -> u8 {
        (self.read_u32(offset & !3) >> ((offset & 3) * 8)) as u8
    }
}

/// A function address: bus, device (0..32), function (0..8). The PCI segment is kept next to it where needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bdf {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl Bdf {
    /// `None` if `device ≥ 32` or `function ≥ 8`.
    pub const fn new(bus: u8, device: u8, function: u8) -> Option<Bdf> {
        if device < 32 && function < 8 { Some(Bdf { bus, device, function }) } else { None }
    }
}

impl fmt::Display for Bdf {
    /// `bb:dd.f`, as `lspci` prints it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.device, self.function)
    }
}

/// Largest physical address width x86_64 allows (MAXPHYADDR ≤ 52, SDM Vol. 1, 3.3.7.1 / Vol. 3A, 4.1.4): an ECAM
/// window must lie below it.
pub const MAX_PHYS_ADDR: u64 = 1 << 52;

/// One ECAM region (an MCFG allocation): segment `segment`, buses `bus_start..=bus_end`.
///
/// `base` is the ECAM address of **bus 0** of the segment, even when `bus_start` is not 0 (PCI Firmware 3.2, 4.1.2:
/// "base address of enhanced configuration mechanism"), so the configuration space of `bus:dev.fn` is at
/// `base + (bus << 20 | dev << 15 | fn << 12)` and only the window `[base + (bus_start << 20), base + ((bus_end + 1)
/// << 20))` exists. Linux does the same (`arch/x86/pci/mmconfig-shared.c`, `pci_mmconfig_alloc`: `res->start = addr +
/// PCI_MMCFG_BUS_OFFSET(start)`; `mmconfig_64.c`, `pci_dev_base`: absolute bus), as does FreeBSD
/// (`sys/amd64/pci/pci_cfgreg.c`, `pcie_cfgregopen`: maps `base + (minbus << 20)`, indexes `bus - minbus` from there).
/// The `acpi` crate's `PciConfigRegions::physical_address` (6.1.1) subtracts the start bus from `base` instead, which
/// is wrong for `bus_start != 0`: don't use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EcamRegion {
    pub base: u64,
    pub segment: u16,
    pub bus_start: u8,
    pub bus_end: u8,
}

impl EcamRegion {
    /// `None` if `bus_end < bus_start`, `base` is not 4 KiB aligned, or the window does not fit below
    /// [`MAX_PHYS_ADDR`].
    pub const fn new(base: u64, segment: u16, bus_start: u8, bus_end: u8) -> Option<EcamRegion> {
        if bus_end < bus_start || !base.is_multiple_of(ECAM_FUNCTION_SIZE) {
            return None;
        }
        match base.checked_add((bus_end as u64 + 1) * ECAM_BUS_SIZE) {
            Some(end) if end <= MAX_PHYS_ADDR => Some(EcamRegion { base, segment, bus_start, bus_end }),
            _ => None,
        }
    }

    /// Bytes of the window: 1 MiB per bus in `bus_start..=bus_end`.
    pub const fn size(&self) -> u64 {
        (self.bus_end as u64 - self.bus_start as u64 + 1) * ECAM_BUS_SIZE
    }

    /// Physical address of the window: the configuration space of `bus_start:00.0`.
    pub const fn window_start(&self) -> u64 {
        self.base + self.bus_start as u64 * ECAM_BUS_SIZE
    }

    pub const fn contains_bus(&self, bus: u8) -> bool {
        self.bus_start <= bus && bus <= self.bus_end
    }

    /// Physical address of `bdf`'s configuration space: `base + (bus << 20 | device << 15 | function << 12)` (PCIe
    /// Base 4.0, 7.2.2, absolute bus number). `None` if the bus is outside the region.
    pub const fn function_address(&self, bdf: Bdf) -> Option<u64> {
        match self.window_offset(bdf) {
            Some(offset) => Some(self.window_start() + offset),
            None => None,
        }
    }

    /// Offset of `bdf`'s configuration space from [`window_start`](Self::window_start) (where a mapping of the window
    /// begins): `(bus − bus_start) << 20 | device << 15 | function << 12`. `None` if the bus is outside the region.
    pub const fn window_offset(&self, bdf: Bdf) -> Option<u64> {
        if !self.contains_bus(bdf.bus) {
            return None;
        }
        Some(
            ((bdf.bus - self.bus_start) as u64) << 20
                | ((bdf.device as u64 & 0x1F) << 15)
                | ((bdf.function as u64 & 0x7) << 12),
        )
    }
}

/// One MCFG "configuration space base address allocation" structure (PCI Firmware 3.2, table 4-3), by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McfgAllocation {
    pub base: u64,
    pub segment: u16,
    pub bus_start: u8,
    pub bus_end: u8,
}

/// Why the MCFG's allocations could not be turned into regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McfgError {
    /// An entry's end bus is below its start bus.
    BusRange,
    /// An entry's base is not 4 KiB aligned, or its window does not fit below [`MAX_PHYS_ADDR`].
    BadBase,
    /// More entries than the output has room for.
    TooMany,
    /// Two entries of one segment cover the same bus.
    Overlap,
}

impl McfgError {
    pub const fn as_str(self) -> &'static str {
        match self {
            McfgError::BusRange => "MCFG entry with end bus < start bus",
            McfgError::BadBase => "MCFG entry base misaligned or beyond the physical address space",
            McfgError::TooMany => "more MCFG entries than ECAM region slots",
            McfgError::Overlap => "two MCFG entries cover the same bus",
        }
    }
}

/// Validates the MCFG's allocations into `out` (in table order) and returns how many there are. Fails on the first bad
/// entry, on more entries than `out` holds, and on two entries of one segment sharing a bus.
pub fn ecam_regions(
    entries: impl IntoIterator<Item = McfgAllocation>,
    out: &mut [Option<EcamRegion>],
) -> Result<usize, McfgError> {
    let mut n = 0;
    for e in entries {
        if e.bus_end < e.bus_start {
            return Err(McfgError::BusRange);
        }
        let region = EcamRegion::new(e.base, e.segment, e.bus_start, e.bus_end).ok_or(McfgError::BadBase)?;
        let overlaps = out[..n]
            .iter()
            .flatten()
            .any(|r| r.segment == region.segment && r.bus_start <= region.bus_end && region.bus_start <= r.bus_end);
        if overlaps {
            return Err(McfgError::Overlap);
        }
        *out.get_mut(n).ok_or(McfgError::TooMany)? = Some(region);
        n += 1;
    }
    Ok(n)
}

/// The type 0/1 header fields every function has, plus the type-specific ones this kernel uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub vendor_id: u16,
    pub device_id: u16,
    pub command: u16,
    pub status: u16,
    pub revision: u8,
    pub prog_if: u8,
    pub subclass: u8,
    pub class: u8,
    /// Bits 6:0 of the header type register (see [`header_type`]).
    pub header_type: u8,
    /// Bit 7 of the header type register (meaningful on function 0): functions 1..8 may exist.
    pub multifunction: bool,
    /// Type 0 only (0 otherwise).
    pub subsystem_vendor_id: u16,
    /// Type 0 only (0 otherwise).
    pub subsystem_id: u16,
}

impl Header {
    /// Reads the header, or `None` if no function answers (vendor ID 0xFFFF).
    pub fn read<C: ConfigSpace + ?Sized>(cfg: &C) -> Option<Header> {
        let id = cfg.read_u32(reg::VENDOR_ID);
        let vendor_id = id as u16;
        if vendor_id == NO_VENDOR {
            return None;
        }
        let cmd_status = cfg.read_u32(reg::COMMAND);
        let class = cfg.read_u32(reg::REVISION_ID);
        let raw_type = cfg.read_u8(reg::HEADER_TYPE);
        let header_type = raw_type & 0x7F;
        let subsystem = if header_type == header_type::GENERAL { cfg.read_u32(reg::SUBSYSTEM_VENDOR_ID) } else { 0 };
        Some(Header {
            vendor_id,
            device_id: (id >> 16) as u16,
            command: cmd_status as u16,
            status: (cmd_status >> 16) as u16,
            revision: class as u8,
            prog_if: (class >> 8) as u8,
            subclass: (class >> 16) as u8,
            class: (class >> 24) as u8,
            header_type,
            multifunction: raw_type & 0x80 != 0,
            subsystem_vendor_id: subsystem as u16,
            subsystem_id: (subsystem >> 16) as u16,
        })
    }

    /// How many BAR registers the header has: 6 (type 0), 2 (type 1), 0 otherwise (CardBus bridges are not sized).
    pub const fn bar_count(&self) -> usize {
        match self.header_type {
            header_type::GENERAL => 6,
            header_type::PCI_BRIDGE => 2,
            _ => 0,
        }
    }

    /// Whether the header has a capability pointer at 0x34 that the status register says is valid.
    pub const fn has_capabilities(&self) -> bool {
        self.status & STATUS_CAP_LIST != 0 && matches!(self.header_type, header_type::GENERAL | header_type::PCI_BRIDGE)
    }
}

/// A type 1 (PCI-to-PCI) bridge's bus numbers, as the firmware programmed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeBuses {
    pub primary: u8,
    pub secondary: u8,
    pub subordinate: u8,
}

impl BridgeBuses {
    pub fn read<C: ConfigSpace + ?Sized>(cfg: &C) -> BridgeBuses {
        let v = cfg.read_u32(reg::PRIMARY_BUS);
        BridgeBuses { primary: v as u8, secondary: (v >> 8) as u8, subordinate: (v >> 16) as u8 }
    }
}

/// Everything [`probe`] reads about one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    pub bdf: Bdf,
    pub header: Header,
    /// Sized BARs (see [`size_bars`]). Empty for CardBus bridges.
    pub bars: Bars,
    /// Type 1 headers only.
    pub bridge: Option<BridgeBuses>,
    /// The first MSI-X capability, if any.
    pub msix: Option<MsixCap>,
    /// Virtio structure capabilities (vendor-specific capabilities of a virtio device, vendor 0x1AF4).
    pub virtio: VirtioCaps,
    /// Capabilities in the list (after cycle and bounds checks).
    pub capability_count: u8,
}

/// The PCI vendor ID of virtio devices.
pub const VIRTIO_VENDOR_ID: u16 = 0x1AF4;

/// Class code of a host bridge (class 06h, subclass 00h).
pub const fn is_host_bridge(header: &Header) -> bool {
    header.class == 0x06 && header.subclass == 0x00
}

/// Reads a function's header, sizes its BARs (memory and I/O decode are off while sizing, then the command register
/// is restored; host bridges keep decode on, as in Linux) and walks its capability list. `None` if no function answers
/// at `cfg`.
///
/// Must not race with anything else using the function: its BARs are briefly overwritten and its decode is off.
pub fn probe<C: ConfigSpace + ?Sized>(cfg: &C, bdf: Bdf) -> Option<Function> {
    let header = Header::read(cfg)?;
    let bars = size_bars_with(cfg, header.bar_count(), !is_host_bridge(&header));
    let bridge = (header.header_type == header_type::PCI_BRIDGE).then(|| BridgeBuses::read(cfg));
    let mut msix = None;
    let mut virtio = VirtioCaps::default();
    let mut capability_count = 0u8;
    for cap in Capabilities::new(cfg, &header) {
        capability_count += 1;
        match cap.id {
            cap_id::MSIX if msix.is_none() => msix = Some(MsixCap::read(cfg, cap.offset)),
            cap_id::VENDOR if header.vendor_id == VIRTIO_VENDOR_ID => {
                if let Some(v) = VirtioCap::read(cfg, cap.offset) {
                    virtio.push(v);
                }
            }
            _ => {}
        }
    }
    Some(Function { bdf, header, bars, bridge, msix, virtio, capability_count })
}
