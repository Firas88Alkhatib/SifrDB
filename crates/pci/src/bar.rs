//! Base address registers: decoding and sizing (PCI Local Bus 3.0, 6.2.5.1; Linux `__pci_read_base`).

use crate::{ConfigSpace, command, reg};

/// What a BAR decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    /// I/O space (bit 0 set).
    Io,
    /// 32-bit memory space (type 00b, or the legacy below-1-MiB type 01b).
    Mem32,
    /// 64-bit memory space (type 10b): this BAR is the low half, the next BAR register the high half.
    Mem64,
}

/// A sized BAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    /// Bus address the firmware assigned (flag bits removed). May be 0 if nothing was assigned.
    pub address: u64,
    /// Bytes decoded: a power of two.
    pub size: u64,
    pub kind: BarKind,
    /// Memory BARs only: reads have no side effects (bit 3).
    pub prefetchable: bool,
}

impl Bar {
    pub const fn is_memory(&self) -> bool {
        !matches!(self.kind, BarKind::Io)
    }

    /// One past the last byte; `None` if the range wraps (a bogus assignment).
    pub const fn end(&self) -> Option<u64> {
        self.address.checked_add(self.size)
    }

    /// Whether `[offset, offset + len)` lies inside the BAR.
    pub const fn contains(&self, offset: u64, len: u64) -> bool {
        match offset.checked_add(len) {
            Some(end) => end <= self.size,
            None => false,
        }
    }
}

/// The BARs of one function, by register index. The register holding the high half of a 64-bit BAR (index `n + 1` of
/// a [`BarKind::Mem64`] at `n`) is `None`, as are unimplemented ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bars(pub [Option<Bar>; 6]);

impl Bars {
    pub fn get(&self, index: usize) -> Option<&Bar> {
        self.0.get(index)?.as_ref()
    }

    /// `(index, bar)` for every implemented BAR.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &Bar)> {
        self.0.iter().enumerate().filter_map(|(i, b)| Some((i, b.as_ref()?)))
    }
}

/// Bits 0..4 of a memory BAR are flags (space, type, prefetchable); bits 0..2 of an I/O BAR.
const MEM_FLAGS: u32 = 0xF;
const IO_FLAGS: u32 = 0x3;
const BAR_IO: u32 = 1;
const BAR_PREFETCHABLE: u32 = 1 << 3;
const BAR_TYPE_SHIFT: u32 = 1;
const BAR_TYPE_32: u32 = 0b00;
const BAR_TYPE_BELOW_1M: u32 = 0b01;
const BAR_TYPE_64: u32 = 0b10;

/// Decodes one BAR from its original value(s) and what it read back after all ones were written. `high` is the
/// `(original, readback)` pair of the next register, used only when `low` is a 64-bit memory BAR (pass `None` if
/// there is no next register: such a 64-bit BAR is malformed and decodes as `None`).
///
/// Size is the lowest set bit of the writable address bits (Linux `pci_size`), so an I/O BAR whose upper 16 bits are
/// hardwired to 0 still sizes right. `None` for an unimplemented BAR (no writable address bit) and for the reserved
/// memory type 11b.
pub const fn decode_bar(low: (u32, u32), high: Option<(u32, u32)>) -> Option<Bar> {
    let (orig, readback) = low;
    if orig & BAR_IO != 0 {
        let mask = readback & !IO_FLAGS;
        if mask == 0 {
            return None;
        }
        let size = mask.isolate_lowest_one();
        return Some(Bar {
            address: (orig & !IO_FLAGS) as u64,
            size: size as u64,
            kind: BarKind::Io,
            prefetchable: false,
        });
    }
    let prefetchable = orig & BAR_PREFETCHABLE != 0;
    match (orig >> BAR_TYPE_SHIFT) & 0b11 {
        BAR_TYPE_32 | BAR_TYPE_BELOW_1M => {
            let mask = readback & !MEM_FLAGS;
            if mask == 0 {
                return None;
            }
            let size = mask.isolate_lowest_one();
            Some(Bar { address: (orig & !MEM_FLAGS) as u64, size: size as u64, kind: BarKind::Mem32, prefetchable })
        }
        BAR_TYPE_64 => {
            let Some((orig_hi, readback_hi)) = high else { return None };
            let mask = ((readback_hi as u64) << 32) | (readback & !MEM_FLAGS) as u64;
            if mask == 0 {
                return None;
            }
            let size = mask.isolate_lowest_one();
            let address = ((orig_hi as u64) << 32) | (orig & !MEM_FLAGS) as u64;
            Some(Bar { address, size, kind: BarKind::Mem64, prefetchable })
        }
        _ => None,
    }
}

/// Writes all ones to the BAR register at `offset`, reads the result back and restores the original. Returns
/// `(original, readback)`.
fn probe_register<C: ConfigSpace + ?Sized>(cfg: &C, offset: u16) -> (u32, u32) {
    let orig = cfg.read_u32(offset);
    cfg.write_u32(offset, u32::MAX);
    let readback = cfg.read_u32(offset);
    cfg.write_u32(offset, orig);
    (orig, readback)
}

/// Sizes the first `count` (≤ 6) BAR registers of a function: clears I/O and memory decode in the command register (so
/// the all-ones values written to the BARs never decode), sizes each BAR in place and restores it, then restores the
/// command register. Each BAR register is written exactly twice (all ones, then the original value) and the command
/// register at most twice (only if decode was on).
///
/// The caller must make sure nothing uses the function meanwhile (and must not log: on real hardware the serial port
/// could sit behind a bridge whose window is being sized).
pub fn size_bars<C: ConfigSpace + ?Sized>(cfg: &C, count: usize) -> Bars {
    size_bars_with(cfg, count, true)
}

/// [`size_bars`], optionally leaving decode on (`disable_decode == false`): Linux does that for host bridges
/// (`mmio_always_on`), where turning decode off can cut the CPU off from memory on some chipsets.
pub fn size_bars_with<C: ConfigSpace + ?Sized>(cfg: &C, count: usize, disable_decode: bool) -> Bars {
    let count = if count < 6 { count } else { 6 };
    let mut bars = Bars::default();
    if count == 0 {
        return bars;
    }
    let cmd = cfg.read_u16(reg::COMMAND);
    let decode = if disable_decode { command::IO_SPACE | command::MEMORY_SPACE } else { 0 };
    if cmd & decode != 0 {
        cfg.write_u16(reg::COMMAND, cmd & !decode);
    }
    let mut i = 0;
    while i < count {
        let offset = reg::BAR0 + 4 * i as u16;
        let low = probe_register(cfg, offset);
        let is_mem64 = low.0 & BAR_IO == 0 && (low.0 >> BAR_TYPE_SHIFT) & 0b11 == BAR_TYPE_64;
        if is_mem64 && i + 1 < count {
            let high = probe_register(cfg, offset + 4);
            bars.0[i] = decode_bar(low, Some(high));
            // The high half is not a BAR of its own.
            i += 2;
        } else {
            bars.0[i] = decode_bar(low, None);
            i += 1;
        }
    }
    if cmd & decode != 0 {
        cfg.write_u16(reg::COMMAND, cmd);
    }
    bars
}
