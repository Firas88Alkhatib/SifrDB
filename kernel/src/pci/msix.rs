//! MSI-X for drivers (roadmap 4.3c, ADR 0009): a function's table mapped from its BAR, enabled with every entry masked,
//! and entries aimed at one core's LAPIC. The encoding (message control, entry layout, x86 MSI address and data) is
//! `pci_crate`'s; this module only performs the writes it lists.
//!
//! Safe by construction: an entry is only ever given a message from `pci_crate::msi_message` (an address in the LAPIC
//! window `0xFEEx_xxxx`, which the platform turns into an interrupt, never a memory write), and [`MsixTable::enable`]
//! masks every entry before it lets the function send anything (an entry left by firmware or an earlier driver could
//! hold any address). [`MsixTable::disable`] is the teardown: every entry masked, MSI-X off.

use pci_crate::{ConfigSpace, MsixCap, control_with, entry_writes, mask_write, msi_message, msix_control, msix_entry};

use super::{BarError, Device, Mmio};

/// Why [`MsixTable::new`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsixError {
    /// The function has no MSI-X capability.
    NoCapability,
    /// Mapping the table's BAR failed.
    Bar(BarError),
    /// The table does not lie inside its BAR.
    TableOutsideBar,
}

/// A function's MSI-X table (`Copy`: the mapping lives forever).
#[derive(Clone, Copy)]
pub struct MsixTable {
    device: &'static Device,
    cap: MsixCap,
    bar: &'static Mmio,
}

impl core::fmt::Debug for MsixTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MsixTable").field("bdf", &self.device.bdf()).field("cap", &self.cap).finish_non_exhaustive()
    }
}

impl MsixTable {
    /// The table of `device`, mapped (its BAR, uncached, once). Changes nothing on the device.
    pub fn new(device: &'static Device) -> Result<MsixTable, MsixError> {
        let cap = device.info().msix.ok_or(MsixError::NoCapability)?;
        let bar = device.map_bar(usize::from(cap.table_bir)).map_err(MsixError::Bar)?;
        if u64::from(cap.table_offset) + cap.table_bytes() > bar.len() {
            return Err(MsixError::TableOutsideBar);
        }
        Ok(MsixTable { device, cap, bar })
    }

    /// Entries in the table.
    pub fn len(&self) -> u16 {
        self.cap.table_size
    }

    pub fn is_empty(&self) -> bool {
        self.cap.table_size == 0
    }

    fn control(&self) -> u16 {
        self.device.config().read_u16(self.cap.control_offset())
    }

    fn write_control(&self, value: u16) {
        // SAFETY: only the MSI-X message control register of this function's capability: no BAR moves, no bus
        // mastering (MSI writes are interrupt messages, and every entry is masked or holds a LAPIC message).
        unsafe { self.device.config_raw() }.write_u16(self.cap.control_offset(), value);
    }

    fn mask_all(&self) {
        for index in 0..self.cap.table_size {
            if let Some(entry) = self.cap.entry_offset(index) {
                let (offset, value) = mask_write(entry, self.bar.read_u32(entry + msix_entry::VECTOR_CONTROL));
                self.bar.write_u32(offset, value);
            }
        }
    }

    /// Enables MSI-X with every entry masked (Linux `msix_capability_init`: Enable and Function Mask together, mask
    /// each entry, then clear Function Mask). Also turns INTx off (PCI 3.0 6.8.2: a function with MSI-X enabled does
    /// not use INTx). Init path, on the core that owns the device.
    pub fn enable(&self) {
        let control = self.control();
        self.write_control(control | msix_control::ENABLE | msix_control::FUNCTION_MASK);
        self.mask_all();
        self.write_control(control_with(control, true));
    }

    /// Masks every entry and disables MSI-X (teardown: what `enable` did is undone).
    pub fn disable(&self) {
        self.mask_all();
        self.write_control(control_with(self.control(), false));
    }

    /// Whether MSI-X is enabled (and the function not masked as a whole).
    pub fn is_enabled(&self) -> bool {
        let c = self.control();
        c & msix_control::ENABLE != 0 && c & msix_control::FUNCTION_MASK == 0
    }

    /// Entry `index`, if the table has it.
    pub fn entry(&self, index: u16) -> Option<MsixEntry> {
        Some(MsixEntry { bar: self.bar, offset: self.cap.entry_offset(index)?, index })
    }
}

/// One table entry (`Copy`).
#[derive(Clone, Copy, Debug)]
pub struct MsixEntry {
    bar: &'static Mmio,
    /// Offset of the entry in the table's BAR (checked inside it by `MsixTable::new`).
    offset: u64,
    index: u16,
}

impl MsixEntry {
    /// The entry's index in its table (what the device is told, e.g. virtio's `queue_msix_vector`).
    pub fn index(&self) -> u16 {
        self.index
    }

    /// Aims the entry at the LAPIC with ID `apic_id`, `vector`, fixed and edge-triggered, and unmasks it (masked while
    /// the address and data change). `false` (nothing written) if MSI cannot name that LAPIC (an ID above 254 needs
    /// interrupt remapping) or the vector is reserved.
    pub fn target(&self, apic_id: u32, vector: u8) -> bool {
        let Some(msg) = msi_message(apic_id, vector) else { return false };
        for (offset, value) in entry_writes(self.offset, msg, self.vector_control()) {
            self.bar.write_u32(offset, value);
        }
        true
    }

    /// Masks the entry (the device then holds the interrupt as pending instead of sending it).
    pub fn mask(&self) {
        let (offset, value) = mask_write(self.offset, self.vector_control());
        self.bar.write_u32(offset, value);
    }

    /// The entry's vector control (read before each write: its reserved bits are written back unchanged).
    fn vector_control(&self) -> u32 {
        self.bar.read_u32(self.offset + msix_entry::VECTOR_CONTROL)
    }

    /// Whether the entry is masked (tests, diagnostics).
    pub fn is_masked(&self) -> bool {
        self.vector_control() & msix_entry::MASKED != 0
    }

    /// The entry's (address low, data) (tests, diagnostics).
    pub fn message(&self) -> (u32, u32) {
        (self.bar.read_u32(self.offset + msix_entry::ADDR_LO), self.bar.read_u32(self.offset + msix_entry::DATA))
    }
}
