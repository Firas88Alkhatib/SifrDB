//! MSI-X programming (PCI Local Bus 3.0, 6.8.2) and the x86 MSI message format (Intel SDM Vol. 3A, 11.11 "Message
//! Signalled Interrupts"): pure encoding, so the kernel only performs the writes this module lists.
//!
//! - Message control (capability + 2): bit 15 MSI-X Enable, bit 14 Function Mask, bits 10:0 table size − 1.
//! - Table entry (16 bytes, in the BAR the capability names): message address low (+0), high (+4), message data
//!   (+8), vector control (+12, bit 0 = masked). An entry resets masked. Software must not change the address or data
//!   of an unmasked entry (6.8.2.9: the result is undefined), so [`entry_writes`] masks first and unmasks last.
//! - x86 message address: bits 31:20 = 0xFEE, 19:12 destination APIC ID, bit 3 redirection hint (0), bit 2
//!   destination mode (0 = physical); the high half is 0. Message data: bits 7:0 vector, 10:8 delivery mode (000 =
//!   fixed), bit 15 trigger mode (0 = edge). Without interrupt remapping the destination is 8 bits, in xAPIC and in
//!   x2APIC mode alike, and 0xFF is the broadcast ID: only APIC IDs 0..=254 can be targeted ([`msi_message`]).

use crate::{MSIX_ENTRY_SIZE, MsixCap};

/// Message control bits.
pub mod msix_control {
    pub const ENABLE: u16 = 1 << 15;
    pub const FUNCTION_MASK: u16 = 1 << 14;
}

/// Offsets in a table entry, and the vector control's mask bit.
pub mod msix_entry {
    pub const ADDR_LO: u64 = 0;
    pub const ADDR_HI: u64 = 4;
    pub const DATA: u64 = 8;
    pub const VECTOR_CONTROL: u64 = 12;
    pub const MASKED: u32 = 1;
}

/// The fixed part of an x86 MSI address (bits 31:20 = 0xFEE).
pub const MSI_ADDRESS_BASE: u32 = 0xFEE0_0000;
/// The highest APIC ID an MSI can name without interrupt remapping (0xFF is broadcast).
pub const MSI_MAX_APIC_ID: u32 = 0xFE;
/// The lowest vector a fixed interrupt may use (0..=15 are reserved, SDM 11.5.2: "illegal vector").
pub const MSI_MIN_VECTOR: u8 = 0x10;

/// One MSI message: the 32-bit address (the high half is 0 for x86 LAPIC targets) and the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiMessage {
    pub address: u32,
    pub data: u32,
}

/// The message that delivers `vector` as a fixed, edge-triggered interrupt to the LAPIC with ID `apic_id`, physical
/// destination mode. `None` for an ID MSI cannot name (above [`MSI_MAX_APIC_ID`]) or a reserved vector.
pub const fn msi_message(apic_id: u32, vector: u8) -> Option<MsiMessage> {
    if apic_id > MSI_MAX_APIC_ID || vector < MSI_MIN_VECTOR {
        return None;
    }
    Some(MsiMessage { address: MSI_ADDRESS_BASE | apic_id << 12, data: vector as u32 })
}

impl MsixCap {
    /// Offset of the message control register in configuration space.
    pub const fn control_offset(&self) -> u16 {
        self.offset as u16 + 2
    }

    /// Offset of entry `index` in the table's BAR; `None` past the table.
    pub const fn entry_offset(&self, index: u16) -> Option<u64> {
        if index >= self.table_size {
            return None;
        }
        Some(self.table_offset as u64 + index as u64 * MSIX_ENTRY_SIZE)
    }
}

/// Message control with MSI-X enabled (`true`: Enable set, Function Mask cleared) or disabled (Enable cleared; the
/// other bits kept). The table size bits are read-only, so writing them back is harmless.
pub const fn control_with(control: u16, enable: bool) -> u16 {
    if enable {
        (control | msix_control::ENABLE) & !msix_control::FUNCTION_MASK
    } else {
        control & !msix_control::ENABLE
    }
}

/// The 32-bit writes, in order and relative to the table's BAR, that program the entry at `entry` (an offset from
/// [`MsixCap::entry_offset`]) with `msg` and leave it unmasked: mask, address low, address high, data, unmask.
/// `vector_control` is the entry's current vector control: its reserved bits 31:1 are written back unchanged (6.8.2.9:
/// software must preserve them), only the mask bit changes.
pub const fn entry_writes(entry: u64, msg: MsiMessage, vector_control: u32) -> [(u64, u32); 5] {
    let reserved = vector_control & !msix_entry::MASKED;
    [
        (entry + msix_entry::VECTOR_CONTROL, reserved | msix_entry::MASKED),
        (entry + msix_entry::ADDR_LO, msg.address),
        (entry + msix_entry::ADDR_HI, 0),
        (entry + msix_entry::DATA, msg.data),
        (entry + msix_entry::VECTOR_CONTROL, reserved),
    ]
}

/// The write that masks the entry at `entry`, given its current `vector_control` (reserved bits kept).
pub const fn mask_write(entry: u64, vector_control: u32) -> (u64, u32) {
    (entry + msix_entry::VECTOR_CONTROL, vector_control | msix_entry::MASKED)
}
