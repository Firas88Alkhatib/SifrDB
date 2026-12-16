//! A simulated virtio device for the split-queue tests: it reads the available ring and writes the used ring through
//! raw pointers into the queue's block, at positions computed here from the spec (virtio 1.2, 2.7) rather than taken
//! from the crate, so a layout bug in the crate shows up as a mismatch.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    sync::atomic::{AtomicU16, Ordering},
};

use virtio_core::queue::{Desc, RingLayout, SplitQueue};

/// A zeroed, page-aligned block, freed on drop.
pub struct Block {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: the block is plain memory owned by this handle; the tests share it between a queue and a device thread only
// through raw pointers with the spec's atomic handover.
unsafe impl Send for Block {}
// SAFETY: as above.
unsafe impl Sync for Block {}

impl Block {
    pub fn new(len: usize) -> Block {
        let layout = Layout::from_size_align(len.max(1), 4096).expect("layout");
        // SAFETY: the layout has a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        Block { ptr, layout }
    }

    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout, freed once.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// A queue and its block. The block outlives the queue (field order: the queue drops first).
pub struct Setup {
    pub queue: SplitQueue,
    pub device: FakeDevice,
    pub block: Block,
}

pub fn setup(size: u16) -> Setup {
    let layout = RingLayout::new(size).expect("power of two");
    let block = Block::new(layout.total());
    // SAFETY: the block is page aligned, zeroed, `layout.total()` bytes, and lives as long as the queue (`Setup`'s
    // field order); only the queue and the fake device (through the device part) touch it.
    let queue = unsafe { SplitQueue::new(block.ptr(), layout) };
    let device = FakeDevice::new(block.ptr(), layout);
    Setup { queue, device, block }
}

/// The device side of one queue.
pub struct FakeDevice {
    desc: *mut u8,
    avail: *mut u8,
    used: *mut u8,
    size: u16,
    /// Next available-ring position to read (free-running).
    pub last_avail: u16,
    /// The device's `used.idx` (free-running).
    pub used_idx: u16,
}

// SAFETY: the pointers name the device part of a block that outlives the device (tests keep the `Block`); the device
// thread accesses it with the spec's atomic handover.
unsafe impl Send for FakeDevice {}

impl FakeDevice {
    pub fn new(base: *mut u8, layout: RingLayout) -> FakeDevice {
        FakeDevice {
            desc: base.wrapping_add(layout.desc_offset()),
            avail: base.wrapping_add(layout.avail_offset()),
            used: base.wrapping_add(layout.used_offset()),
            size: layout.size(),
            last_avail: 0,
            used_idx: 0,
        }
    }

    fn atomic(&self, p: *mut u8) -> &AtomicU16 {
        // SAFETY: `p` is a 2-byte-aligned field of the block (flags or idx of a ring), accessed only atomically by
        // both sides.
        unsafe { AtomicU16::from_ptr(p.cast()) }
    }

    pub fn avail_flags(&self) -> u16 {
        self.atomic(self.avail).load(Ordering::Relaxed)
    }

    /// The driver's published `avail.idx`.
    pub fn avail_idx(&self) -> u16 {
        self.atomic(self.avail.wrapping_add(2)).load(Ordering::Acquire)
    }

    /// The driver's view of whether we want notifications.
    pub fn set_no_notify(&self, on: bool) {
        self.atomic(self.used).store(u16::from(on), Ordering::Relaxed);
    }

    /// Takes every newly published buffer: (id, descriptor).
    pub fn take_avail(&mut self) -> Vec<(u16, Desc)> {
        let idx = self.avail_idx();
        let mut out = Vec::new();
        while self.last_avail != idx {
            let pos = usize::from(self.last_avail % self.size);
            // SAFETY: ring entry `pos < size` of the available ring (offset 4 + 2·pos), written by the driver before
            // its Release store of the index we loaded with Acquire.
            let id = unsafe { self.avail.add(4 + 2 * pos).cast::<u16>().read_volatile() };
            assert!(id < self.size, "driver published descriptor {id} of a {}-entry queue", self.size);
            // SAFETY: descriptor `id < size`, 16 bytes each, written before the index store.
            let desc = unsafe { self.desc.add(16 * usize::from(id)).cast::<Desc>().read_volatile() };
            out.push((id, desc));
            self.last_avail = self.last_avail.wrapping_add(1);
        }
        out
    }

    /// Descriptor `id` as the driver wrote it (to follow a chain's `next`).
    pub fn desc(&self, id: u16) -> Desc {
        assert!(id < self.size, "descriptor {id} of a {}-entry queue", self.size);
        // SAFETY: descriptor `id < size`, 16 bytes each, inside the descriptor table.
        unsafe { self.desc.add(16 * usize::from(id)).cast::<Desc>().read_volatile() }
    }

    /// Writes used element `elem` (id, len) at the current used position without publishing it.
    pub fn write_used(&mut self, offset: u16, id: u32, len: u32) {
        let pos = usize::from(self.used_idx.wrapping_add(offset) % self.size);
        // SAFETY: used element `pos < size` (offset 4 + 8·pos); the driver reads it only after our Release store.
        unsafe {
            let p = self.used.add(4 + 8 * pos).cast::<u32>();
            p.write_volatile(id);
            p.add(1).write_volatile(len);
        }
    }

    /// Stores `used.idx`.
    pub fn store_used_idx(&self, idx: u16) {
        self.atomic(self.used.wrapping_add(2)).store(idx, Ordering::Release);
    }

    /// Completes `elems` (id, len) in that order and publishes them with one index store.
    pub fn complete(&mut self, elems: &[(u32, u32)]) {
        for (i, &(id, len)) in elems.iter().enumerate() {
            self.write_used(i as u16, id, len);
        }
        self.used_idx = self.used_idx.wrapping_add(elems.len() as u16);
        self.store_used_idx(self.used_idx);
    }
}
