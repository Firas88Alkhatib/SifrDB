//! Split virtqueues (virtio 1.2, 2.7) of single-descriptor buffers, driver side: [`RingLayout`] places the rings and
//! the driver's bookkeeping in one zeroed block, [`SplitQueue`] posts buffers and takes completions.
//!
//! # Model
//!
//! Every buffer is one descriptor (no `NEXT` chains, no indirect tables): a virtio-net frame with its 12-byte header
//! fits one 2 KiB buffer, so a descriptor id names a buffer. Free ids sit on a LIFO stack (the most recently completed
//! descriptor is the cache-warmest); each outstanding id has a slot with the caller's `u32` token (the kernel stores a
//! DMA buffer id) and the length it posted, so a completion is checked before it is believed: the id must be in range
//! and outstanding, its available-ring entry published, the length at most what was posted, and the device may not
//! report more completions than were published. A device bug is an error, never undefined behaviour.
//!
//! [`push`](SplitQueue::push) writes the descriptor and the available-ring entry but does not publish them;
//! [`publish`](SplitQueue::publish) stores `avail.idx` once for the whole batch and says whether the device wants a
//! notification. [`pop_used`](SplitQueue::pop_used) reads `used.idx` from the device only when its cached copy is
//! used up, so a batch of completions costs one load of the device-written index.
//!
//! # Memory ordering (Linux `virtio_ring.c`, weak barriers)
//!
//! - Driver → device: descriptors and ring entries are written, then `avail.idx` is stored with `Release` (Linux
//!   `virtio_wmb`: a compiler barrier on x86). The device reads `avail.idx`, then the entries.
//! - Notification check: a full fence (`SeqCst`, Linux `virtio_mb`: x86 `mfence`/locked op) between the `avail.idx`
//!   store and the load of `used.flags`, so the device either sees the new index or the driver sees its
//!   `NO_NOTIFY` cleared (store→load ordering, which `Release`/`Acquire` do not give).
//! - Device → driver: the device writes used elements, then stores `used.idx`; the driver loads `used.idx` with
//!   `Acquire` before reading the elements (Linux `virtio_rmb`).
//! - Interrupt check (before a driver sleeps): [`enable_interrupts`](SplitQueue::enable_interrupts) clears
//!   `NO_INTERRUPT` and runs a full fence before [`has_used`](SplitQueue::has_used) loads `used.idx`; the device
//!   stores `used.idx`, fences, then loads `avail.flags`. One of the two sees the other's store.
//!
//! The fields both sides access concurrently (`avail.idx`, `avail.flags`, `used.idx`, `used.flags`) are accessed as
//! atomics; the rest only after the index that hands them over (volatile, since a device reads them). The 16-bit
//! indices are free-running and wrap at 65536; the queue size is a power of two, so `idx % size` stays continuous
//! across the wrap.

use core::sync::atomic::{AtomicU16, Ordering, fence};

/// Largest split virtqueue (2.7: "the maximum Queue Size value is 32768").
pub const MAX_QUEUE_SIZE: u16 = 32768;

/// Alignment the block given to [`SplitQueue::new`] needs: one cache line (the descriptor table needs 16, and the
/// used ring is placed on its own line).
pub const RING_ALIGN: usize = 64;

/// A descriptor (2.7.5, `struct virtq_desc`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Desc {
    /// Guest-physical address of the buffer.
    pub addr: u64,
    pub len: u32,
    /// [`desc_flags`].
    pub flags: u16,
    /// Next descriptor of a chain (unused: single-descriptor buffers).
    pub next: u16,
}

/// Descriptor flags.
pub mod desc_flags {
    /// The chain continues in `next`.
    pub const NEXT: u16 = 1;
    /// The device writes the buffer (otherwise it reads it).
    pub const WRITE: u16 = 2;
    /// The buffer is a table of indirect descriptors.
    pub const INDIRECT: u16 = 4;
}

/// `avail.flags`: the driver wants no interrupts (it polls). Advisory for the device.
pub const AVAIL_F_NO_INTERRUPT: u16 = 1;
/// `used.flags`: the device wants no notifications now. Advisory for the driver.
pub const USED_F_NO_NOTIFY: u16 = 1;

/// A used-ring element (2.7.8, `struct virtq_used_elem`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsedElem {
    /// Head descriptor id of the completed buffer (`u32` on the bus).
    pub id: u32,
    /// Bytes the device wrote into the buffer (0 for a buffer it only read).
    pub len: u32,
}

const _: () = assert!(size_of::<Desc>() == 16 && size_of::<UsedElem>() == 8);

/// The driver's record of one descriptor: the caller's token, the posted length (0: the descriptor is free) and
/// whether it was published.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    token: u32,
    len: u32,
    /// 1 once `publish` exposed the descriptor to the device: a completion is believed only then. (Not a position
    /// window: with out-of-order completion an outstanding descriptor can be any number of entries old.)
    published: u32,
}

/// Where a queue of `size` entries puts its parts in one block (byte offsets from its start):
///
/// ```text
/// desc   16·N        descriptor table               (driver writes, device reads)
/// avail  6 + 2·N     flags, idx, ring[N], used_event (driver writes, device reads)
/// used   6 + 8·N     flags, idx, ring[N], avail_event (device writes)   on its own cache line
/// slots  8·N         driver bookkeeping, never given to the device      on its own cache line
/// free   2·N         free-id stack
/// ```
///
/// The device only gets the addresses of the first three; they need 16-, 2- and 4-byte alignment (2.7), which a
/// [`RING_ALIGN`]-aligned block gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingLayout {
    size: u16,
    avail: usize,
    used: usize,
    slots: usize,
    free: usize,
    total: usize,
}

const fn round_up(n: usize, align: usize) -> usize {
    n.div_ceil(align) * align
}

impl RingLayout {
    /// The layout for `size` entries, or `None` unless `size` is a power of two in `1..=MAX_QUEUE_SIZE`.
    pub const fn new(size: u16) -> Option<RingLayout> {
        if !size.is_power_of_two() || size > MAX_QUEUE_SIZE {
            return None;
        }
        let n = size as usize;
        let avail = 16 * n;
        let used = round_up(avail + 6 + 2 * n, RING_ALIGN);
        let slots = round_up(used + 6 + 8 * n, RING_ALIGN);
        let free = slots + size_of::<Slot>() * n;
        let total = free + 2 * n;
        Some(RingLayout { size, avail, used, slots, free, total })
    }

    pub const fn size(&self) -> u16 {
        self.size
    }

    /// Offset of the descriptor table (always 0).
    pub const fn desc_offset(&self) -> usize {
        0
    }

    /// Offset of the available ring (the driver area).
    pub const fn avail_offset(&self) -> usize {
        self.avail
    }

    /// Offset of the used ring (the device area).
    pub const fn used_offset(&self) -> usize {
        self.used
    }

    /// Bytes the device may touch: from the descriptor table to the end of the used ring.
    pub const fn device_bytes(&self) -> usize {
        self.used + 6 + 8 * self.size as usize
    }

    /// Bytes of the whole block.
    pub const fn total(&self) -> usize {
        self.total
    }
}

/// Whether the device reads or writes a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// The device reads it (transmit).
    DeviceReads,
    /// The device writes it (receive).
    DeviceWrites,
}

/// Why [`SplitQueue::push`] refused a buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Every descriptor is outstanding: retry after completions.
    Full,
    /// A buffer of 0 bytes (a caller bug).
    ZeroLength,
}

/// A completed buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The token given to `push`.
    pub token: u32,
    /// Bytes the device wrote (≤ the posted length).
    pub len: u32,
    /// The descriptor id (free again).
    pub id: u16,
}

/// A used-ring entry the driver cannot believe: a device (or memory corruption) bug. All but `BadLen` mean the queue's
/// state can no longer be trusted: stop using it and reset the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsedError {
    /// `used.idx` claims more completions than buffers were published. Nothing was consumed.
    IndexOverrun { used_idx: u16, last_used: u16, published: u16 },
    /// The id is not a descriptor of this queue. The entry was consumed.
    BadId { id: u32 },
    /// The id is a descriptor that is not outstanding (completed twice, or never posted). The entry was consumed.
    NotOutstanding { id: u16 },
    /// The id is outstanding but was pushed after the last `publish`: the device cannot have seen it. The entry was
    /// consumed; the descriptor stays outstanding (its ring entry is still to be published), no token is returned.
    Unpublished { id: u16 },
    /// The length exceeds what was posted. The descriptor is free again and `token` is the caller's to recycle.
    BadLen { token: u32, len: u32, posted: u32 },
}

/// The driver side of one split virtqueue. Owned by one core (`Send`, not `Sync`): every operation takes `&mut self`,
/// touches only the queue's block and never allocates or locks.
pub struct SplitQueue {
    desc: *mut Desc,
    avail_flags: *mut u16,
    avail_idx: *mut u16,
    avail_ring: *mut u16,
    used_flags: *mut u16,
    used_idx: *mut u16,
    used_ring: *mut UsedElem,
    slots: *mut Slot,
    free: *mut u16,
    /// `size - 1`.
    mask: u16,
    /// Entries on the free stack.
    free_len: u32,
    /// `avail.idx` including pushed but unpublished entries.
    next_avail: u16,
    /// The last value stored to `avail.idx`.
    published: u16,
    /// Used entries consumed so far (free-running, as `used.idx`).
    last_used: u16,
    /// The last `used.idx` loaded from the device.
    used_seen: u16,
}

// SAFETY: the queue owns its block exclusively (`new`'s contract); moving it to another core moves that ownership.
// It is not `Sync`: every access goes through `&mut self`.
unsafe impl Send for SplitQueue {}

impl SplitQueue {
    /// A queue over the zeroed block at `base`, laid out by `layout`. Every descriptor is free; `avail.flags` is set to
    /// [`AVAIL_F_NO_INTERRUPT`]. Give the device `base + layout.{desc,avail,used}_offset()` (physical) and
    /// `layout.size()`.
    ///
    /// # Safety
    ///
    /// `base` is aligned to [`RING_ALIGN`] and valid for reads and writes of `layout.total()` bytes, which are zeroed,
    /// for as long as the queue lives; nothing but this queue (and the device, through the first
    /// `layout.device_bytes()` bytes) accesses them meanwhile, and no Rust reference to them exists.
    pub unsafe fn new(base: *mut u8, layout: RingLayout) -> SplitQueue {
        debug_assert!((base as usize).is_multiple_of(RING_ALIGN), "virtqueue block misaligned");
        let n = layout.size as usize;
        // SAFETY (all `add`s): every offset is inside the block (`RingLayout::new`); the block is aligned to 64, and
        // each part's offset is a multiple of its alignment (desc 0, avail 16·N, used and slots multiples of 64, free
        // after 8·N bytes of slots).
        let q = unsafe {
            SplitQueue {
                desc: base.cast(),
                avail_flags: base.add(layout.avail).cast(),
                avail_idx: base.add(layout.avail + 2).cast(),
                avail_ring: base.add(layout.avail + 4).cast(),
                used_flags: base.add(layout.used).cast(),
                used_idx: base.add(layout.used + 2).cast(),
                used_ring: base.add(layout.used + 4).cast(),
                slots: base.add(layout.slots).cast(),
                free: base.add(layout.free).cast(),
                mask: layout.size - 1,
                free_len: n as u32,
                next_avail: 0,
                published: 0,
                last_used: 0,
                used_seen: 0,
            }
        };
        // Free stack: id 0 on top, so a fresh queue hands out ids in ascending order.
        for i in 0..n {
            // SAFETY: `i < n`, inside the free stack; the slots are zeroed (len 0: free) already.
            unsafe { q.free.add(i).write((n - 1 - i) as u16) };
        }
        // SAFETY: an aligned `u16` inside the block that the device may read concurrently once it has the address,
        // hence atomic.
        unsafe { AtomicU16::from_ptr(q.avail_flags) }.store(AVAIL_F_NO_INTERRUPT, Ordering::Relaxed);
        q
    }

    /// Entries (descriptors) in the queue.
    #[inline]
    pub fn size(&self) -> u16 {
        self.mask.wrapping_add(1)
    }

    /// Descriptors free for `push`.
    #[inline]
    pub fn num_free(&self) -> usize {
        self.free_len as usize
    }

    /// Descriptors posted and not yet completed (published or not).
    #[inline]
    pub fn outstanding(&self) -> usize {
        usize::from(self.mask) + 1 - self.free_len as usize
    }

    /// Entries pushed but not yet published.
    #[inline]
    pub fn unpublished(&self) -> u16 {
        self.next_avail.wrapping_sub(self.published)
    }

    /// The driver's free-running `avail.idx` (including unpublished entries) and the used entries consumed so far
    /// (diagnostics, tests).
    pub fn indices(&self) -> (u16, u16) {
        (self.next_avail, self.last_used)
    }

    /// Posts one buffer: `len` bytes at device address `addr`, read or written by the device as `dir` says, carrying
    /// `token` back in its [`Completion`]. Not visible to the device until [`publish`](Self::publish). Returns its
    /// descriptor id.
    #[inline]
    pub fn push(&mut self, addr: u64, len: u32, dir: Direction, token: u32) -> Result<u16, PushError> {
        if self.free_len == 0 {
            return Err(PushError::Full);
        }
        if len == 0 {
            return Err(PushError::ZeroLength);
        }
        self.free_len -= 1;
        let flags = match dir {
            Direction::DeviceReads => 0,
            Direction::DeviceWrites => desc_flags::WRITE,
        };
        // SAFETY: `free_len < size` indexes the free stack; ids on it are `< size` (put there by `new` or by
        // `release` after a range check), so `desc[id]` and `slots[id]` are inside the block. The descriptor is free,
        // so the device does not read it now (it reads it only after the `avail.idx` store in `publish`); the ring
        // entry at `next_avail` is past the published index, so the device does not read it either.
        unsafe {
            let id = self.free.add(self.free_len as usize).read();
            self.desc.add(usize::from(id)).write_volatile(Desc { addr, len, flags, next: 0 });
            self.slots.add(usize::from(id)).write(Slot { token, len, published: 0 });
            self.avail_ring.add(usize::from(self.next_avail & self.mask)).write_volatile(id);
            self.next_avail = self.next_avail.wrapping_add(1);
            Ok(id)
        }
    }

    /// Makes every pushed entry visible to the device (one `avail.idx` store for the batch) and returns whether the
    /// device wants a notification for them (`used.flags` has no `NO_NOTIFY`). `false` if nothing was pushed since
    /// the last publish.
    #[inline]
    pub fn publish(&mut self) -> bool {
        if self.next_avail == self.published {
            return false;
        }
        // Mark the batch's descriptors published (driver-only slots; the ids are the ring entries `push` wrote at
        // `published..next_avail`, which the device does not read before the index store below).
        let mut pos = self.published;
        while pos != self.next_avail {
            // SAFETY: ring entry `pos & mask` is inside the available ring and holds an id `<= mask` written by `push`;
            // `slots[id]` is inside the block.
            unsafe {
                let id = self.avail_ring.add(usize::from(pos & self.mask)).read();
                (*self.slots.add(usize::from(id))).published = 1;
            }
            pos = pos.wrapping_add(1);
        }
        // SAFETY: aligned `u16`s inside the block, shared with the device, accessed only atomically.
        let (avail_idx, used_flags) =
            unsafe { (AtomicU16::from_ptr(self.avail_idx), AtomicU16::from_ptr(self.used_flags)) };
        // Release: the descriptor and ring-entry writes of `push` are visible before the index that hands them over.
        avail_idx.store(self.next_avail, Ordering::Release);
        self.published = self.next_avail;
        // The index store must be globally visible before `used.flags` is read (store→load: a full fence). Without
        // it the load could pass the store: the driver reads a stale NO_NOTIFY and skips the notification while the
        // device, having cleared NO_NOTIFY, re-checks `avail.idx` before the store reached it, and goes idle.
        fence(Ordering::SeqCst);
        used_flags.load(Ordering::Relaxed) & USED_F_NO_NOTIFY == 0
    }

    /// Asks the device for an interrupt at its next completion (clears `avail.flags`' `NO_INTERRUPT`), then a full
    /// fence: a later [`has_used`](Self::has_used) and the device's check of the flag after it publishes a completion
    /// form a store-buffering pair (Linux `virtqueue_enable_cb_prepare` + `virtqueue_poll`): with the fence on both
    /// sides (the device's: QEMU `virtio_should_notify`'s `smp_mb`), either the driver sees the completion or the
    /// device sees the flag cleared and interrupts. Without `EVENT_IDX` only (the flag is all the device reads).
    #[inline]
    pub fn enable_interrupts(&mut self) {
        // SAFETY: an aligned `u16` inside the block, read by the device, accessed only atomically.
        unsafe { AtomicU16::from_ptr(self.avail_flags) }.store(0, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    /// Asks the device for no interrupts again (sets `NO_INTERRUPT`; advisory: one already decided may still come).
    #[inline]
    pub fn disable_interrupts(&mut self) {
        // SAFETY: as in `enable_interrupts`.
        unsafe { AtomicU16::from_ptr(self.avail_flags) }.store(AVAIL_F_NO_INTERRUPT, Ordering::Relaxed);
    }

    /// Whether `avail.flags` asks for interrupts now (diagnostics, tests).
    pub fn interrupts_enabled(&self) -> bool {
        // SAFETY: as in `enable_interrupts`.
        unsafe { AtomicU16::from_ptr(self.avail_flags) }.load(Ordering::Relaxed) & AVAIL_F_NO_INTERRUPT == 0
    }

    /// Whether a completion is waiting for [`pop_used`](Self::pop_used) (one load of `used.idx` unless completions
    /// seen earlier are still unconsumed). Checks nothing else: `pop_used` validates what it finds.
    #[inline]
    pub fn has_used(&self) -> bool {
        if self.last_used != self.used_seen {
            return true;
        }
        // SAFETY: an aligned `u16` inside the block, written by the device, accessed only atomically.
        unsafe { AtomicU16::from_ptr(self.used_idx) }.load(Ordering::Acquire) != self.last_used
    }

    /// Takes the next completion, `Ok(None)` if there is none. Loads `used.idx` only when the completions seen at the
    /// last load are all consumed.
    #[inline]
    pub fn pop_used(&mut self) -> Result<Option<Completion>, UsedError> {
        if self.last_used == self.used_seen {
            // SAFETY: an aligned `u16` inside the block, written by the device, accessed only atomically.
            let seen = unsafe { AtomicU16::from_ptr(self.used_idx) }.load(Ordering::Acquire);
            if seen == self.last_used {
                return Ok(None);
            }
            // Single-descriptor buffers: each published entry completes at most once.
            if seen.wrapping_sub(self.last_used) > self.published.wrapping_sub(self.last_used) {
                return Err(UsedError::IndexOverrun {
                    used_idx: seen,
                    last_used: self.last_used,
                    published: self.published,
                });
            }
            self.used_seen = seen;
        }
        // SAFETY: the element at `last_used & mask` is inside the used ring; the device wrote it before its `used.idx`
        // store that the Acquire load above (now or earlier) saw, and does not rewrite it until the driver publishes
        // that ring position again.
        let elem = unsafe { self.used_ring.add(usize::from(self.last_used & self.mask)).read_volatile() };
        self.last_used = self.last_used.wrapping_add(1);
        if elem.id > u32::from(self.mask) {
            return Err(UsedError::BadId { id: elem.id });
        }
        let id = elem.id as u16;
        // SAFETY: `id <= mask`, a slot of this queue; slots are driver-only memory.
        let slot = unsafe { self.slots.add(usize::from(id)).read() };
        if slot.len == 0 {
            return Err(UsedError::NotOutstanding { id });
        }
        if slot.published == 0 {
            return Err(UsedError::Unpublished { id });
        }
        self.release(id);
        if elem.len > slot.len {
            return Err(UsedError::BadLen { token: slot.token, len: elem.len, posted: slot.len });
        }
        Ok(Some(Completion { token: slot.token, len: elem.len, id }))
    }

    /// Marks outstanding descriptor `id` (`<= mask`) free.
    #[inline]
    fn release(&mut self, id: u16) {
        debug_assert!(id <= self.mask && (self.free_len as usize) < usize::from(self.mask) + 1);
        // SAFETY: `id <= mask` (callers check), and an outstanding id means fewer than `size` ids are on the stack, so
        // `free_len < size` is a free-stack entry.
        unsafe {
            self.slots.add(usize::from(id)).write(Slot::default());
            self.free.add(self.free_len as usize).write(id);
        }
        self.free_len += 1;
    }

    /// Hands every outstanding token to `f` and frees its descriptor, without consuming the used ring. Only after the
    /// device was reset (it no longer touches the buffers); the queue must not be given to the device again.
    pub fn drain_outstanding(&mut self, mut f: impl FnMut(u32)) {
        for id in 0..=self.mask {
            // SAFETY: `id <= mask`, a slot of this queue.
            let slot = unsafe { self.slots.add(usize::from(id)).read() };
            if slot.len != 0 {
                self.release(id);
                f(slot.token);
            }
        }
    }
}
