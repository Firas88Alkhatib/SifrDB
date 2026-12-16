//! PCIe (roadmap 3.1): ECAM regions from the ACPI MCFG, enumeration at boot, a `'static` device table, and uncached
//! BAR mappings for drivers. The logic (header parsing, BAR sizing, capability walk, enumeration) is in `crates/pci`;
//! this module provides its configuration access (volatile loads and stores through the ECAM mapping) and the table.
//!
//! - `init` (BSP, before the APs start) maps every MCFG region uncached with `vmm::map_mmio` (2 MiB pages: a 256 MiB
//!   region costs one page-directory page), then walks each region from its first bus, following PCI-to-PCI bridges
//!   (`pci_crate::walk`; on QEMU q35 that is 32 vendor-ID reads instead of 8192 for a brute-force scan of 256 buses,
//!   each an MMIO exit under KVM: ~0.4 ms against ~65 ms). Every function found is probed once: header, BAR sizing
//!   (decode briefly off, then the command register restored), capabilities (MSI-X, virtio). Nothing is logged while
//!   a BAR is being sized.
//! - Afterwards the table is read-only: `devices()`, `find`. A driver takes its `&'static Device`, maps BARs with
//!   `Device::map_bar` (UC, once per BAR), enables memory decode with `enable_memory` and DMA with the `unsafe`
//!   `enable_bus_master` (no IOMMU: the device can then write any physical memory). Configuration space is read-only
//!   through `Device::config`; raw writes need the `unsafe` `Device::config_raw` (a moved BAR would leave a stale
//!   mapping). Hot-path register access goes through `Mmio::reg` handles (checked once, then branch-free).
//!
//! - MSI-X: [`MsixTable`] (module `msix`) maps a function's table, enables it with every entry masked and aims single
//!   entries at one core's LAPIC.
//!
//! Limits: functions behind a bridge the firmware left unprogrammed are not found (OVMF programs every bridge); a
//! hot-plugged device is not seen; at most `MAX_DEVICES` functions (more fails `init`).

use alloc::{boxed::Box, vec::Vec};
use core::{fmt, marker::PhantomData};

use acpi_crate::sdt::mcfg::Mcfg;
use pci_crate::{Bar, BarKind, Bdf, ConfigAccess, ConfigSpace, EcamRegion, Function, McfgAllocation, command, reg};
use spin::Once;
use x86_64::PhysAddr;

use crate::{acpi::get_acpi, memory::vmm, time};

pub mod msix;
#[cfg(test)]
pub(crate) mod tests;

pub use msix::{MsixEntry, MsixError, MsixTable};

/// Capacity of the device table (QEMU q35 with our devices has about 10 functions).
pub const MAX_DEVICES: usize = 256;
/// MCFG allocations supported (one per segment / bus range; QEMU has one).
pub const MAX_ECAM_REGIONS: usize = 8;

/// One function's 4 KiB configuration space inside an ECAM mapping.
#[derive(Clone, Copy, Debug)]
pub struct EcamFunction {
    base: *mut u8,
}

// SAFETY: `base` points into an ECAM mapping that lives forever (never unmapped) and is only reached through volatile
// accesses, never through Rust references; any core may issue them (configuration accesses are serialized by the
// device; coordinating what is written is the caller's job, as for any MMIO).
unsafe impl Send for EcamFunction {}
// SAFETY: as for `Send`.
unsafe impl Sync for EcamFunction {}

impl EcamFunction {
    /// Pointer to `offset` (< 4096, aligned to `size_of::<T>()`).
    fn reg<T>(&self, offset: u16) -> *mut T {
        assert!(
            u64::from(offset) + size_of::<T>() as u64 <= pci_crate::ECAM_FUNCTION_SIZE
                && usize::from(offset).is_multiple_of(size_of::<T>()),
            "bad configuration-space access at {offset:#x}"
        );
        self.base.wrapping_add(usize::from(offset)).cast()
    }
}

impl ConfigSpace for EcamFunction {
    fn read_u32(&self, offset: u16) -> u32 {
        // SAFETY: `reg` checked the offset is aligned and inside this function's 4 KiB, which is mapped UC for the
        // kernel's lifetime (`init`); a configuration read has no side effect on memory.
        unsafe { self.reg::<u32>(offset).read_volatile() }
    }

    fn read_u16(&self, offset: u16) -> u16 {
        // SAFETY: as in `read_u32`.
        unsafe { self.reg::<u16>(offset).read_volatile() }
    }

    fn read_u8(&self, offset: u16) -> u8 {
        // SAFETY: as in `read_u32`.
        unsafe { self.reg::<u8>(offset).read_volatile() }
    }

    fn write_u32(&self, offset: u16, value: u32) {
        // SAFETY: as in `read_u32`; the device decides what the write does (the caller asked for it), and no Rust
        // memory is touched.
        unsafe { self.reg::<u32>(offset).write_volatile(value) }
    }

    fn write_u16(&self, offset: u16, value: u16) {
        // SAFETY: as in `write_u32`.
        unsafe { self.reg::<u16>(offset).write_volatile(value) }
    }
}

/// Read-only access to one function's configuration space (what `Device::config` hands out): config writes can move a
/// BAR under a live mapping or enable DMA, so they need `Device::config_raw`.
#[derive(Clone, Copy, Debug)]
pub struct ConfigRead(EcamFunction);

impl ConfigRead {
    pub fn read_u8(&self, offset: u16) -> u8 {
        self.0.read_u8(offset)
    }

    pub fn read_u16(&self, offset: u16) -> u16 {
        self.0.read_u16(offset)
    }

    pub fn read_u32(&self, offset: u16) -> u32 {
        self.0.read_u32(offset)
    }

    /// Virtual address of the function's configuration space (tests compare it with the ECAM mapping).
    #[cfg(test)]
    pub(crate) fn base(&self) -> *mut u8 {
        self.0.base
    }
}

/// An ECAM region and where its window (`region.window_start()`, `region.size()` bytes) is mapped.
struct Ecam {
    region: EcamRegion,
    /// Virtual address of `region.window_start()`, i.e. of bus `region.bus_start` (not of bus 0).
    virt: u64,
}

impl ConfigAccess for Ecam {
    type Function = EcamFunction;

    fn contains_bus(&self, bus: u8) -> bool {
        self.region.contains_bus(bus)
    }

    fn function(&self, bdf: Bdf) -> Option<EcamFunction> {
        let offset = self.region.window_offset(bdf)?;
        Some(EcamFunction { base: (self.virt + offset) as *mut u8 })
    }
}

/// A memory BAR mapped uncached. All accesses are volatile, naturally aligned and bounds-checked.
#[derive(Debug)]
pub struct Mmio {
    base: *mut u8,
    len: u64,
    phys: PhysAddr,
}

// SAFETY: `base..base + len` is device memory mapped for the kernel's lifetime and only reached through volatile
// accesses (never Rust references); which core accesses which register is the driver's business, as for any MMIO.
unsafe impl Send for Mmio {}
// SAFETY: as for `Send`.
unsafe impl Sync for Mmio {}

macro_rules! mmio_accessors {
    ($($read:ident $write:ident $t:ty),*) => {$(
        pub fn $read(&self, offset: u64) -> $t {
            // SAFETY: `ptr` checked the access is aligned and inside the BAR, which is mapped UC forever.
            unsafe { self.ptr::<$t>(offset).read_volatile() }
        }

        pub fn $write(&self, offset: u64, value: $t) {
            // SAFETY: as in the read; the device decides what the write does (the driver asked for it), and no Rust
            // memory is touched.
            unsafe { self.ptr::<$t>(offset).write_volatile(value) }
        }
    )*};
}

/// Register widths an `Mmio` handle can access (sealed: plain integers only).
pub trait MmioValue: Copy + sealed::Sealed {}
mod sealed {
    pub trait Sealed {}
}
macro_rules! mmio_value {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {}
        impl MmioValue for $t {}
    )*};
}
mmio_value!(u8, u16, u32, u64);

/// One register of a mapped BAR, checked (in bounds, naturally aligned) once by `Mmio::reg`. `read` and `write` are a
/// single volatile access with no branch: the handle for doorbells and other hot-path registers. `Copy`, `Send` and
/// `Sync`: BAR mappings live forever.
#[derive(Debug)]
pub struct Reg<T: MmioValue> {
    ptr: *mut T,
    _marker: PhantomData<T>,
}

impl<T: MmioValue> Clone for Reg<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: MmioValue> Copy for Reg<T> {}

// SAFETY: `ptr` is an aligned register inside a BAR mapping that is never unmapped, reached only by volatile accesses
// (no Rust reference); which core touches which register is the driver's business, as for `Mmio`.
unsafe impl<T: MmioValue> Send for Reg<T> {}
// SAFETY: as for `Send`.
unsafe impl<T: MmioValue> Sync for Reg<T> {}

impl<T: MmioValue> Reg<T> {
    #[inline(always)]
    pub fn read(self) -> T {
        // SAFETY: `Mmio::reg` checked that `ptr` is aligned and inside a BAR mapped UC for the kernel's lifetime.
        unsafe { self.ptr.read_volatile() }
    }

    /// The device decides what the write does (the driver asks for it); no Rust memory is touched.
    #[inline(always)]
    pub fn write(self, value: T) {
        // SAFETY: as in `read`.
        unsafe { self.ptr.write_volatile(value) }
    }

    pub fn addr(self) -> *mut T {
        self.ptr
    }
}

impl Mmio {
    mmio_accessors!(read_u8 write_u8 u8, read_u16 write_u16 u16, read_u32 write_u32 u32, read_u64 write_u64 u64);

    /// A handle to the `T` at `offset`, or `None` if it is not naturally aligned or not inside the BAR. The check runs
    /// here, once; the handle's accesses are unchecked.
    pub fn reg<T: MmioValue>(&self, offset: u64) -> Option<Reg<T>> {
        let size = size_of::<T>() as u64;
        let fits = offset.checked_add(size).is_some_and(|end| end <= self.len) && offset.is_multiple_of(size);
        fits.then(|| Reg { ptr: self.base.wrapping_add(offset as usize).cast(), _marker: PhantomData })
    }

    /// Pointer to `offset`, which must be aligned to `size_of::<T>()` and leave room for a `T` inside the BAR.
    fn ptr<T>(&self, offset: u64) -> *mut T {
        let size = size_of::<T>() as u64;
        assert!(
            offset.checked_add(size).is_some_and(|end| end <= self.len) && offset.is_multiple_of(size),
            "MMIO access of {size} bytes at {offset:#x} outside a {:#x}-byte BAR or unaligned",
            self.len
        );
        self.base.wrapping_add(offset as usize).cast()
    }

    pub fn virt(&self) -> *mut u8 {
        self.base
    }

    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Why `Device::map_bar` failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarError {
    /// The index is not an implemented BAR (or is the high half of a 64-bit BAR).
    NoSuchBar,
    /// An I/O-space BAR: use port I/O.
    NotMemory,
    /// The firmware assigned no address (0).
    Unassigned,
    /// `vmm::map_mmio` failed.
    Map(&'static str),
}

/// A PCI function found at boot.
pub struct Device {
    segment: u16,
    /// `info.header.command` is the command register as `init` found it, before sizing (which restores it).
    info: Function,
    cfg: EcamFunction,
    bar_maps: [Once<Mmio>; 6],
}

impl Device {
    pub fn segment(&self) -> u16 {
        self.segment
    }

    pub fn bdf(&self) -> Bdf {
        self.info.bdf
    }

    /// Everything probed at boot: header, BARs, bridge buses, MSI-X and virtio capabilities.
    pub fn info(&self) -> &Function {
        &self.info
    }

    pub fn vendor_id(&self) -> u16 {
        self.info.header.vendor_id
    }

    pub fn device_id(&self) -> u16 {
        self.info.header.device_id
    }

    /// `(class, subclass, prog_if)`.
    pub fn class(&self) -> (u8, u8, u8) {
        (self.info.header.class, self.info.header.subclass, self.info.header.prog_if)
    }

    pub fn bar(&self, index: usize) -> Option<&Bar> {
        self.info.bars.get(index)
    }

    /// The command register as `init` found it, before probing.
    pub fn command_at_boot(&self) -> u16 {
        self.info.header.command
    }

    /// This function's configuration space, read-only (for device-specific registers).
    pub fn config(&self) -> ConfigRead {
        ConfigRead(self.cfg)
    }

    /// This function's configuration space with writes.
    ///
    /// # Safety
    ///
    /// Writes must not break what the kernel relies on: never move a BAR after `map_bar` (the mapping would point at
    /// the old address, or at another device), never set bus master unless every DMA address programmed into the
    /// device is memory the caller owns (see `enable_bus_master`), and nothing else may use the function meanwhile
    /// (e.g. while its BARs are being sized).
    pub unsafe fn config_raw(&self) -> &EcamFunction {
        &self.cfg
    }

    /// Maps memory BAR `index` uncached (once; later calls return the same mapping, from any core) and returns it.
    /// Does not enable memory decode: see `enable_memory`.
    pub fn map_bar(&'static self, index: usize) -> Result<&'static Mmio, BarError> {
        let bar = *self.bar(index).ok_or(BarError::NoSuchBar)?;
        if bar.kind == BarKind::Io {
            return Err(BarError::NotMemory);
        }
        if bar.address == 0 {
            return Err(BarError::Unassigned);
        }
        self.bar_maps[index].try_call_once(|| {
            let phys =
                PhysAddr::try_new(bar.address).map_err(|_| BarError::Map("BAR beyond physical address space"))?;
            let virt = vmm::map_mmio(phys, bar.size).map_err(BarError::Map)?;
            Ok(Mmio { base: virt.as_mut_ptr(), len: bar.size, phys })
        })
    }

    pub fn command(&self) -> u16 {
        self.cfg.read_u16(reg::COMMAND)
    }

    /// Sets `set` and clears `clear` in the command register (a 16-bit read-modify-write, so the status register's
    /// write-1-to-clear bits are untouched). Not atomic: call it from the core that owns the device (driver init).
    ///
    /// # Safety
    ///
    /// Setting `BUS_MASTER` has `enable_bus_master`'s contract; other bits must not break a driver that relies on them
    /// (e.g. clearing memory decode under a live BAR user).
    pub unsafe fn update_command(&self, set: u16, clear: u16) {
        let cmd = self.command();
        self.cfg.write_u16(reg::COMMAND, (cmd & !clear) | set);
    }

    /// Lets the device decode accesses to its memory BARs (at the addresses the firmware assigned, which `map_bar`
    /// maps).
    pub fn enable_memory(&self) {
        // SAFETY: memory decode only makes the device answer at its firmware-assigned BAR addresses; no DMA.
        unsafe { self.update_command(command::MEMORY_SPACE, 0) };
    }

    /// Lets the device issue DMA (bus master).
    ///
    /// # Safety
    ///
    /// There is no IOMMU: from here on the device can read and write any physical address it is given. Every DMA
    /// address the caller programs (queues, buffers, doorbell-adjacent memory) must be memory it owns, kept alive and
    /// not otherwise used for as long as the device may access it.
    pub unsafe fn enable_bus_master(&self) {
        // SAFETY: the caller upholds the DMA contract above.
        unsafe { self.update_command(command::BUS_MASTER, 0) };
    }

    /// Stops the device from issuing DMA (clears bus master). Safe: it only takes a capability away; a driver that
    /// still relies on DMA stops working, but no memory is touched.
    pub fn disable_bus_master(&self) {
        // SAFETY: clearing BUS_MASTER grants the device nothing and moves no BAR.
        unsafe { self.update_command(0, command::BUS_MASTER) };
    }
}

impl fmt::Display for Device {
    /// One line: `ssss:bb:dd.f vvvv:dddd class cc.ss.pp hdr t BARi kind addr+size ... msix n@BARi virtio k`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = &self.info.header;
        write!(
            f,
            "{:04x}:{} {:04x}:{:04x} class {:02x}.{:02x}.{:02x} hdr {}",
            self.segment, self.info.bdf, h.vendor_id, h.device_id, h.class, h.subclass, h.prog_if, h.header_type
        )?;
        for (i, bar) in self.info.bars.iter() {
            let kind = match bar.kind {
                BarKind::Io => "io",
                BarKind::Mem32 => "mem32",
                BarKind::Mem64 => "mem64",
            };
            let pf = if bar.prefetchable { " pf" } else { "" };
            write!(f, " BAR{i} {kind}{pf} {:#x}+{:#x}", bar.address, bar.size)?;
        }
        if let Some(m) = &self.info.msix {
            write!(f, " msix {}@BAR{}", m.table_size, m.table_bir)?;
        }
        if !self.info.virtio.is_empty() {
            write!(f, " virtio-caps {}", self.info.virtio.len())?;
        }
        if let Some(b) = &self.info.bridge {
            write!(f, " buses {:02x}..={:02x}", b.secondary, b.subordinate)?;
        }
        Ok(())
    }
}

static DEVICES: Once<&'static [Device]> = Once::new();

/// Every function found at boot, in discovery order (per region: breadth-first over buses, then device, function).
///
/// # Panics
///
/// Before `init` (it runs during boot, before anything else can ask).
pub fn devices() -> &'static [Device] {
    DEVICES.get().expect("pci::init has not run")
}

/// The functions with this vendor and device ID.
pub fn find(vendor_id: u16, device_id: u16) -> impl Iterator<Item = &'static Device> {
    devices().iter().filter(move |d| d.vendor_id() == vendor_id && d.device_id() == device_id)
}

/// Maps the MCFG's ECAM regions, enumerates and probes every function reachable from each region's first bus, logs a
/// line per function and builds the device table. Call once, on the BSP, after `memory::init` and before the APs
/// start (nothing else may touch configuration space while BARs are sized).
pub fn init() -> Result<(), &'static str> {
    let start = time::now();
    let mcfg = get_acpi().find_table::<Mcfg>().ok_or("no MCFG table: PCIe ECAM unavailable")?;
    let mut regions = [None; MAX_ECAM_REGIONS];
    // `McfgEntry` is packed: copy the fields out by value. Not `acpi`'s `PciConfigRegions`: it gets the address of a
    // region whose start bus is not 0 wrong (see `pci_crate::EcamRegion`).
    let mcfg = mcfg.get();
    let allocations = mcfg.entries().iter().map(|e| McfgAllocation {
        base: e.base_address,
        segment: e.pci_segment_group,
        bus_start: e.bus_number_start,
        bus_end: e.bus_number_end,
    });
    let count = pci_crate::ecam_regions(allocations, &mut regions).map_err(|e| e.as_str())?;
    let mut ecams: [Option<Ecam>; MAX_ECAM_REGIONS] = [const { None }; MAX_ECAM_REGIONS];
    for (slot, region) in ecams.iter_mut().zip(regions.iter().flatten()) {
        // `ecam_regions` checked the window lies below 2^52.
        let virt = vmm::map_mmio(PhysAddr::new(region.window_start()), region.size())?.as_u64();
        *slot = Some(Ecam { region: *region, virt });
    }

    let mut devices: Vec<Device> = Vec::with_capacity(MAX_DEVICES);
    let mut buses = 0;
    for ecam in ecams.iter().flatten() {
        let room = MAX_DEVICES - devices.len();
        let found = pci_crate::probe_all(ecam, ecam.region.bus_start, room, |cfg, info| {
            devices.push(Device { segment: ecam.region.segment, info, cfg: *cfg, bar_maps: [const { Once::new() }; 6] })
        })
        .map_err(|_| "more PCI functions than pci::MAX_DEVICES")?;
        buses += found.buses;
    }
    let elapsed = time::now() - start;
    for device in &devices {
        info!("pci {device}");
    }
    info!(
        "pci: {} functions on {} buses in {} ECAM region(s), enumerated in {} us",
        devices.len(),
        buses,
        count,
        elapsed.as_micros()
    );
    // Exactly as long as the table (no unused capacity leaked).
    let table: &'static [Device] = Box::leak(devices.into_boxed_slice());
    DEVICES.call_once(|| table);
    Ok(())
}
