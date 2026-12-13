//! A fake configuration space for the host tests: registers with per-bit write masks (so BAR sizing behaves like
//! hardware), write-1-to-clear status bits, a write log, and a check that BARs are only written with decode off.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

use crate::{Bdf, ConfigAccess, ConfigSpace, command, reg};

/// Status bits 15:11 are write-1-to-clear error bits.
const STATUS_RW1C: u32 = 0xF800 << 16;

#[derive(Debug)]
pub struct FakeFunction {
    regs: RefCell<[u32; 64]>,
    wmask: RefCell<[u32; 64]>,
    /// `(offset, value, width in bytes)` of every write.
    pub writes: RefCell<Vec<(u16, u32, u8)>>,
    /// A BAR register was written while I/O or memory decode was on.
    pub bar_write_with_decode: Cell<bool>,
    pub reads: Cell<usize>,
}

/// A BAR to put into a fake function.
#[derive(Clone, Copy, Debug)]
pub enum FakeBar {
    Mem32 {
        address: u32,
        size: u32,
        prefetchable: bool,
    },
    Mem64 {
        address: u64,
        size: u64,
        prefetchable: bool,
    },
    /// A 16-bit I/O decoder (bits 31:16 hardwired to 0).
    Io {
        address: u16,
        size: u16,
    },
}

impl FakeFunction {
    /// A function with the given IDs and raw header type register (bit 7 = multifunction). Command bits 0..11 are
    /// writable; everything else read-only until set up otherwise.
    pub fn new(vendor: u16, device: u16, class: [u8; 3], raw_header_type: u8) -> FakeFunction {
        let f = FakeFunction {
            regs: RefCell::new([0; 64]),
            wmask: RefCell::new([0; 64]),
            writes: RefCell::new(Vec::new()),
            bar_write_with_decode: Cell::new(false),
            reads: Cell::new(0),
        };
        f.set_u32(reg::VENDOR_ID, u32::from(vendor) | u32::from(device) << 16);
        f.set_u32(
            reg::REVISION_ID,
            0x01 | u32::from(class[2]) << 8 | u32::from(class[1]) << 16 | u32::from(class[0]) << 24,
        );
        f.set_u8(reg::HEADER_TYPE, raw_header_type);
        f.wmask.borrow_mut()[1] = 0x07FF | STATUS_RW1C;
        f
    }

    pub fn reg(&self, offset: u16) -> u32 {
        self.regs.borrow()[usize::from(offset / 4)]
    }

    pub fn set_u32(&self, offset: u16, value: u32) {
        assert_eq!(offset % 4, 0);
        self.regs.borrow_mut()[usize::from(offset / 4)] = value;
    }

    pub fn set_u16(&self, offset: u16, value: u16) {
        assert_eq!(offset % 2, 0);
        let shift = (offset & 2) * 8;
        let mut regs = self.regs.borrow_mut();
        let r = &mut regs[usize::from(offset / 4)];
        *r = (*r & !(0xFFFF << shift)) | u32::from(value) << shift;
    }

    pub fn set_u8(&self, offset: u16, value: u8) {
        let shift = (offset & 3) * 8;
        let mut regs = self.regs.borrow_mut();
        let r = &mut regs[usize::from(offset / 4)];
        *r = (*r & !(0xFF << shift)) | u32::from(value) << shift;
    }

    pub fn set_command(&self, value: u16) {
        self.set_u16(reg::COMMAND, value);
    }

    pub fn set_status(&self, value: u16) {
        self.set_u16(reg::STATUS, value);
    }

    /// Puts `bar` into BAR register `index` (and `index + 1` for a 64-bit BAR) with hardware-like write masks.
    pub fn set_bar(&self, index: usize, bar: FakeBar) {
        let off = usize::from(reg::BAR0 / 4) + index;
        let mut regs = self.regs.borrow_mut();
        let mut wmask = self.wmask.borrow_mut();
        match bar {
            FakeBar::Mem32 { address, size, prefetchable } => {
                assert!(size.is_power_of_two() && size >= 16 && address % size == 0);
                regs[off] = address | if prefetchable { 1 << 3 } else { 0 };
                wmask[off] = !(size - 1) & !0xF;
            }
            FakeBar::Mem64 { address, size, prefetchable } => {
                assert!(size.is_power_of_two() && size >= 16 && address % size == 0);
                regs[off] = address as u32 | 0b100 | if prefetchable { 1 << 3 } else { 0 };
                regs[off + 1] = (address >> 32) as u32;
                let mask = !(size - 1);
                wmask[off] = mask as u32 & !0xF;
                wmask[off + 1] = (mask >> 32) as u32;
            }
            FakeBar::Io { address, size } => {
                assert!(size.is_power_of_two() && size >= 4 && address % size == 0);
                regs[off] = u32::from(address) | 1;
                wmask[off] = u32::from(!(size - 1)) & !0x3;
            }
        }
    }

    /// Writes a capability at `offset` with `id` and `next`, then `body` from `offset + 2`.
    pub fn set_cap(&self, offset: u8, id: u8, next: u8, body: &[u8]) {
        self.set_u8(u16::from(offset), id);
        self.set_u8(u16::from(offset) + 1, next);
        for (i, b) in body.iter().enumerate() {
            self.set_u8(u16::from(offset) + 2 + i as u16, *b);
        }
    }

    /// Sets the status capability-list bit and the capability pointer.
    pub fn set_cap_ptr(&self, ptr: u8) {
        self.set_status(crate::STATUS_CAP_LIST);
        self.set_u8(reg::CAPABILITIES_PTR, ptr);
    }

    fn write(&self, offset: u16, value: u32, lane_mask: u32, width: u8) {
        self.writes.borrow_mut().push((offset, value, width));
        let i = usize::from(offset / 4);
        let shift = (offset & 3) * 8;
        let value = value << shift;
        let lane_mask = lane_mask << shift;
        let is_bar = (usize::from(reg::BAR0 / 4)..usize::from(reg::BAR0 / 4) + 6).contains(&i);
        let cmd = self.reg(reg::COMMAND) as u16;
        if is_bar && cmd & (command::IO_SPACE | command::MEMORY_SPACE) != 0 {
            self.bar_write_with_decode.set(true);
        }
        let mut regs = self.regs.borrow_mut();
        let wmask = self.wmask.borrow()[i] & lane_mask;
        let mut new = (regs[i] & !wmask) | (value & wmask);
        if i == 1 {
            // Write-1-to-clear: a 1 written to an error bit clears it (only within the written lanes).
            let clear = value & STATUS_RW1C & lane_mask;
            new = (new & !STATUS_RW1C) | (regs[i] & STATUS_RW1C & !clear);
        }
        regs[i] = new;
    }
}

impl ConfigSpace for FakeFunction {
    fn read_u32(&self, offset: u16) -> u32 {
        assert_eq!(offset % 4, 0, "unaligned u32 read at {offset:#x}");
        assert!(offset < 0x100, "read past config space at {offset:#x}");
        self.reads.set(self.reads.get() + 1);
        self.reg(offset)
    }

    fn write_u32(&self, offset: u16, value: u32) {
        assert_eq!(offset % 4, 0, "unaligned u32 write at {offset:#x}");
        self.write(offset, value, u32::MAX, 4);
    }

    fn write_u16(&self, offset: u16, value: u16) {
        assert_eq!(offset % 2, 0, "unaligned u16 write at {offset:#x}");
        self.write(offset, u32::from(value), 0xFFFF, 2);
    }
}

/// Functions by address, over buses `buses`. Absent functions read all ones.
#[derive(Default)]
pub struct FakeBus {
    pub functions: BTreeMap<Bdf, Rc<FakeFunction>>,
    pub first_bus: u8,
    pub last_bus: u8,
    /// Every address handed out by `function`.
    pub touched: RefCell<Vec<Bdf>>,
}

impl FakeBus {
    pub fn new(first_bus: u8, last_bus: u8) -> FakeBus {
        FakeBus { first_bus, last_bus, ..FakeBus::default() }
    }

    pub fn add(&mut self, bus: u8, device: u8, function: u8, f: FakeFunction) -> Rc<FakeFunction> {
        let f = Rc::new(f);
        self.functions.insert(Bdf::new(bus, device, function).unwrap(), f.clone());
        f
    }

    /// Adds a type 1 bridge at `bus:device.0` leading to `secondary..=subordinate`.
    pub fn add_bridge(&mut self, bus: u8, device: u8, secondary: u8, subordinate: u8) -> Rc<FakeFunction> {
        let f = FakeFunction::new(0x1B36, 0x000C, [0x06, 0x04, 0x00], 0x01);
        f.set_u32(reg::PRIMARY_BUS, u32::from(bus) | u32::from(secondary) << 8 | u32::from(subordinate) << 16);
        self.add(bus, device, 0, f)
    }

    pub fn touched_buses(&self) -> Vec<u8> {
        let mut buses: Vec<u8> = self.touched.borrow().iter().map(|b| b.bus).collect();
        buses.sort_unstable();
        buses.dedup();
        buses
    }
}

/// One function's view of a [`FakeBus`]: the function, or nothing (reads all ones, writes are dropped).
pub struct FakeCfg(Option<Rc<FakeFunction>>);

impl ConfigSpace for FakeCfg {
    fn read_u32(&self, offset: u16) -> u32 {
        self.0.as_ref().map_or(u32::MAX, |f| f.read_u32(offset))
    }

    fn write_u32(&self, offset: u16, value: u32) {
        if let Some(f) = &self.0 {
            f.write_u32(offset, value);
        }
    }

    fn write_u16(&self, offset: u16, value: u16) {
        if let Some(f) = &self.0 {
            f.write_u16(offset, value);
        }
    }
}

impl ConfigAccess for FakeBus {
    type Function = FakeCfg;

    fn contains_bus(&self, bus: u8) -> bool {
        self.first_bus <= bus && bus <= self.last_bus
    }

    fn function(&self, bdf: Bdf) -> Option<FakeCfg> {
        if !self.contains_bus(bdf.bus) {
            return None;
        }
        self.touched.borrow_mut().push(bdf);
        Some(FakeCfg(self.functions.get(&bdf).cloned()))
    }
}
