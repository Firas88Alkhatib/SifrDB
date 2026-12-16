//! A control virtqueue, driver side (virtio 1.2, 2.7 split rings; virtio-net's commands are 5.1.6.5): one command in
//! flight at a time, as a chain of two descriptors, polled until the device answers.
//!
//! A control command is read by the device from one buffer (the command header and data) and answered in another
//! (the ack byte the device writes), so unlike the data queues ([`queue`](crate::queue)) it needs a descriptor chain:
//! descriptor 0 (`NEXT`, `next = 1`) for the command, descriptor 1 (`WRITE`) for the ack. Commands are rare (the queue
//! pair count, once at init), so the queue keeps no free list: every command uses descriptors 0 and 1 and the
//! available-ring entry at its own position, and the next one may be posted only once the device returned the last.
//!
//! The same memory ordering as the data queues: descriptors and the ring entry are written, then `avail.idx` is
//! stored with `Release`; a full fence before reading `used.flags` for the notification decision; `used.idx` is
//! loaded with `Acquire` before the used element is read. A used ring the device could not legitimately have written
//! (more than one completion, another head id, a longer ack) is an error, never undefined behaviour: the caller then
//! resets the device.

use core::sync::atomic::{AtomicU16, Ordering, fence};

use crate::queue::{AVAIL_F_NO_INTERRUPT, Desc, RingLayout, USED_F_NO_NOTIFY, UsedElem, UsedError, desc_flags};

/// Why [`CtrlQueue::post`] refused a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlError {
    /// The previous command has not completed yet.
    Busy,
    /// A command or ack buffer of 0 bytes (a caller bug).
    ZeroLength,
}

/// The driver side of a control queue (module docs). Owned by one core (`Send`, not `Sync`).
pub struct CtrlQueue {
    desc: *mut Desc,
    avail_idx: *mut u16,
    avail_ring: *mut u16,
    used_flags: *mut u16,
    used_idx: *mut u16,
    used_ring: *mut UsedElem,
    /// `size - 1`.
    mask: u16,
    /// `avail.idx` as last stored: commands posted so far (free-running).
    next_avail: u16,
    /// Used entries consumed so far (free-running, as `used.idx`).
    last_used: u16,
    /// Writable bytes of the command in flight (its ack buffer); `None` when idle.
    in_flight: Option<u32>,
}

// SAFETY: the queue owns its block exclusively (`new`'s contract); moving it to another core moves that ownership.
// It is not `Sync`: every access goes through `&mut self`.
unsafe impl Send for CtrlQueue {}

impl CtrlQueue {
    /// A control queue over the zeroed block at `base`, laid out by `layout` (the same layout as a data queue's: give
    /// the device the same three addresses). `None` for a queue of fewer than 2 entries (a command needs a chain of
    /// two). Sets `avail.flags` to [`AVAIL_F_NO_INTERRUPT`].
    ///
    /// # Safety
    ///
    /// As [`SplitQueue::new`](crate::queue::SplitQueue::new): `base` is aligned to
    /// [`RING_ALIGN`](crate::queue::RING_ALIGN), valid for reads and writes of `layout.total()` zeroed bytes for as
    /// long as the queue lives, and touched only by this queue and the device, never through a Rust reference.
    pub unsafe fn new(base: *mut u8, layout: RingLayout) -> Option<CtrlQueue> {
        if layout.size() < 2 {
            return None;
        }
        // SAFETY: every offset is inside the block and aligned for its type (`RingLayout::new`, as in `SplitQueue`).
        let q = unsafe {
            CtrlQueue {
                desc: base.cast(),
                avail_idx: base.add(layout.avail_offset() + 2).cast(),
                avail_ring: base.add(layout.avail_offset() + 4).cast(),
                used_flags: base.add(layout.used_offset()).cast(),
                used_idx: base.add(layout.used_offset() + 2).cast(),
                used_ring: base.add(layout.used_offset() + 4).cast(),
                mask: layout.size() - 1,
                next_avail: 0,
                last_used: 0,
                in_flight: None,
            }
        };
        // SAFETY: `avail.flags` is an aligned `u16` at the start of the available ring, shared with the device once it
        // has the address, hence atomic.
        unsafe { AtomicU16::from_ptr(base.add(layout.avail_offset()).cast()) }
            .store(AVAIL_F_NO_INTERRUPT, Ordering::Relaxed);
        Some(q)
    }

    /// Whether a command was posted and not yet completed.
    pub fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Posts a command: `cmd` (device address and length) for the device to read, then `ack` for it to write, as one
    /// chain, and publishes it. Returns whether the device wants a notification. The caller keeps both buffers valid
    /// (and does not touch `ack` through a reference) until [`poll`](Self::poll) returns the completion.
    pub fn post(&mut self, cmd: (u64, u32), ack: (u64, u32)) -> Result<bool, CtrlError> {
        if self.in_flight.is_some() {
            return Err(CtrlError::Busy);
        }
        if cmd.1 == 0 || ack.1 == 0 {
            return Err(CtrlError::ZeroLength);
        }
        // SAFETY: descriptors 0 and 1 and ring entry `next_avail & mask` are inside the block (size ≥ 2). No command
        // is in flight, so the device reads none of them now: it reads them only after the `avail.idx` store below.
        unsafe {
            self.desc.write_volatile(Desc { addr: cmd.0, len: cmd.1, flags: desc_flags::NEXT, next: 1 });
            self.desc.add(1).write_volatile(Desc { addr: ack.0, len: ack.1, flags: desc_flags::WRITE, next: 0 });
            self.avail_ring.add(usize::from(self.next_avail & self.mask)).write_volatile(0);
        }
        self.next_avail = self.next_avail.wrapping_add(1);
        self.in_flight = Some(ack.1);
        // SAFETY: aligned `u16`s inside the block, shared with the device, accessed only atomically.
        let (avail_idx, used_flags) =
            unsafe { (AtomicU16::from_ptr(self.avail_idx), AtomicU16::from_ptr(self.used_flags)) };
        // Release: the descriptors and the ring entry are visible before the index that hands them over.
        avail_idx.store(self.next_avail, Ordering::Release);
        // Store→load: the index is globally visible before `used.flags` is read (`SplitQueue::publish`).
        fence(Ordering::SeqCst);
        Ok(used_flags.load(Ordering::Relaxed) & USED_F_NO_NOTIFY == 0)
    }

    /// The completion of the command in flight: `Ok(Some(written))` with the bytes the device wrote into the ack
    /// buffer, `Ok(None)` while it has not answered (or nothing is in flight). An entry the device cannot have written
    /// is an error and leaves the queue unusable (reset the device): more completions than commands
    /// (`IndexOverrun`), a head id other than 0 (`BadId`), or more ack bytes than posted (`BadLen`, token 0).
    pub fn poll(&mut self) -> Result<Option<u32>, UsedError> {
        // SAFETY: an aligned `u16` inside the block, written by the device, accessed only atomically.
        let seen = unsafe { AtomicU16::from_ptr(self.used_idx) }.load(Ordering::Acquire);
        if seen == self.last_used {
            return Ok(None);
        }
        let outstanding = u16::from(self.in_flight.is_some());
        if seen.wrapping_sub(self.last_used) > outstanding {
            return Err(UsedError::IndexOverrun {
                used_idx: seen,
                last_used: self.last_used,
                published: self.next_avail,
            });
        }
        // SAFETY: the element at `last_used & mask` is inside the used ring; the device wrote it before the `used.idx`
        // store the Acquire load above saw.
        let elem = unsafe { self.used_ring.add(usize::from(self.last_used & self.mask)).read_volatile() };
        self.last_used = seen;
        let posted = self.in_flight.take().unwrap_or(0);
        if elem.id != 0 {
            return Err(UsedError::BadId { id: elem.id });
        }
        if elem.len > posted {
            return Err(UsedError::BadLen { token: 0, len: elem.len, posted });
        }
        Ok(Some(elem.len))
    }
}
