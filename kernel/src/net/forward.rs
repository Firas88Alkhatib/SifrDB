//! Frames forwarded between cores (roadmap 4.3b): receive steering's transport. Every serving core has its own queue
//! pair and smoltcp stack on the same address; a frame that arrives on a core that does not own its flow (`steer`
//! crate docs) is handed to the owner over the ring mesh, without a copy: the receive buffer itself travels
//! ([`RxFrame::into_raw`] → one `NET_FRAME` mesh message with its id and length → [`RxFrame::from_raw`] on the owner),
//! and the receiving core's ring is refilled from its own pool as usual.
//!
//! # Path
//!
//! - Sender ([`forward`], from the receiving core's device poll): one [`reactor::notify`] per frame. The mesh keeps half
//!   of every ring for answers, so a ring more than half full refuses the frame: it is dropped (its buffer goes back to
//!   its pool) and counted, never waited for (the reactor must not block; TCP retransmits). Nothing allocates.
//! - Owner ([`handle_frame`], the `NET_FRAME` handler inside its mesh poll): the frame goes into this core's
//!   [`Inbox`] (a bounded FIFO, `INBOX_LEN` frames), which its stack's device drains before its own queue
//!   ([`NetDevice`](super::NetDevice) `receive`). A full inbox, or a core with no stack (none registered), drops the
//!   frame and counts it.
//!
//! The inbox is owner-core only: the mesh handler and the stack run on the same core, one after the other in its
//! reactor pass, never nested and never from an interrupt handler, so it is plain `Cell`s ([`steer::FrameQueue`])
//! reached through a per-core pointer slot. A `NetDevice` registers its inbox on the core that made it and drains and
//! unregisters it when dropped; until then every frame that reached it is either taken by the stack or freed.

#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use core::{
    ptr,
    sync::atomic::{AtomicPtr, AtomicU64, Ordering},
};

use dma_pool::BufId;
use steer::FrameQueue;

use crate::{
    cpu::{get_cpu_id, smp::call::MAX_CPUS},
    drivers::virtio_net::RxFrame,
    mesh::Message,
    reactor::{self, kinds},
};

/// Frames an inbox holds: two mesh poll batches (`reactor::POLL_BATCH`), so a stack that took none in one pass (no
/// transmit room) does not lose the next batch.
pub const INBOX_LEN: usize = 2 * reactor::POLL_BATCH;

/// One core's queue of frames forwarded to it (module docs).
pub struct Inbox {
    frames: FrameQueue<INBOX_LEN>,
}

impl Inbox {
    /// A new inbox, registered as this core's if it has none yet (a second device on a core gets `None`: frames for
    /// the core go to the first). Unregister it with [`unregister`].
    pub(crate) fn register() -> Option<*mut Inbox> {
        let slot = SLOTS.get(get_cpu_id())?;
        if !slot.inbox.load(Ordering::Relaxed).is_null() {
            return None;
        }
        let inbox = Box::into_raw(Box::new(Inbox { frames: FrameQueue::new() }));
        slot.inbox.store(inbox, Ordering::Relaxed);
        Some(inbox)
    }

    /// Takes the oldest frame forwarded to this core.
    #[inline]
    pub(crate) fn pop(&self) -> Option<RxFrame> {
        loop {
            let word = self.frames.pop()?;
            if let Some(frame) = rebuild(word) {
                return Some(frame);
            }
        }
    }

    /// Frames waiting.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.frames.len()
    }
}

/// Unregisters `inbox` (made by [`Inbox::register`] on this core) and frees it with every frame still in it.
///
/// # Safety
///
/// `inbox` came from `Inbox::register` on this core, is unregistered once, and no reference to it outlives the call.
pub(crate) unsafe fn unregister(inbox: *mut Inbox) {
    if let Some(slot) = SLOTS.get(get_cpu_id()) {
        debug_assert_eq!(slot.inbox.load(Ordering::Relaxed), inbox, "net: an inbox unregistered on another core");
        slot.inbox.store(ptr::null_mut(), Ordering::Relaxed);
    }
    // SAFETY: from `Box::into_raw` in `register`; unregistered above, so the handler no longer reaches it, and the
    // caller holds no reference.
    let inbox = unsafe { Box::from_raw(inbox) };
    while let Some(frame) = inbox.pop() {
        drop(frame);
    }
}

/// A core's inbox slot and its forwarding counters, on their own cache lines (written by that core only; atomics only
/// so the static is `Sync` and other cores may read the counters).
#[repr(C, align(64))]
struct Slot {
    inbox: AtomicPtr<Inbox>,
    stats: Counters,
}

/// Forwarding counters of one core (owner-written, plain load and store).
struct Counters {
    /// Frames this core sent to their owner.
    out: AtomicU64,
    /// Frames this core could not send (the ring to the owner was more than half full, or no buffer for a copy).
    out_dropped: AtomicU64,
    /// Frames forwarded to this core that its inbox took.
    in_taken: AtomicU64,
    /// Frames forwarded to this core that it dropped (inbox full, or no stack here).
    in_dropped: AtomicU64,
}

static SLOTS: [Slot; MAX_CPUS] = [const {
    Slot {
        inbox: AtomicPtr::new(ptr::null_mut()),
        stats: Counters {
            out: AtomicU64::new(0),
            out_dropped: AtomicU64::new(0),
            in_taken: AtomicU64::new(0),
            in_dropped: AtomicU64::new(0),
        },
    }
}; MAX_CPUS];

/// A snapshot of a core's forwarding counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardStats {
    pub out: u64,
    pub out_dropped: u64,
    pub in_taken: u64,
    pub in_dropped: u64,
}

/// Core `cpu`'s forwarding counters (any core may read them).
pub fn stats(cpu: usize) -> ForwardStats {
    SLOTS.get(cpu).map_or_else(ForwardStats::default, |s| ForwardStats {
        out: s.stats.out.load(Ordering::Relaxed),
        out_dropped: s.stats.out_dropped.load(Ordering::Relaxed),
        in_taken: s.stats.in_taken.load(Ordering::Relaxed),
        in_dropped: s.stats.in_dropped.load(Ordering::Relaxed),
    })
}

#[inline(always)]
fn bump(counter: &AtomicU64) {
    counter.store(counter.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}

#[inline(always)]
fn here() -> Option<&'static Slot> {
    SLOTS.get(get_cpu_id())
}

/// Rebuilds a forwarded frame from its word; `None` (dropped, freed if possible) for a word no sender made.
#[inline]
fn rebuild(word: u64) -> Option<RxFrame> {
    let (bits, len) = steer::decode(word)?;
    let id = BufId::from_bits(bits)?;
    // SAFETY: the word came from `forward` on the sending core, which gave up the frame with `into_raw` for exactly
    // this one message; the message was delivered once and its word queued once, and this is its only rebuild.
    unsafe { RxFrame::from_raw(id, len) }
}

/// Hands `frame` (received on this core) to core `owner`'s stack, without copying it. Never waits: a ring that has no
/// room for it drops the frame (counted, `out_dropped`); whether it was sent.
#[inline]
pub fn forward(owner: usize, frame: RxFrame) -> bool {
    let (id, len) = frame.into_raw();
    let mut message = Message::new(kinds::NET_FRAME, 0);
    // Frames are at most a receive buffer long (2 KiB), well inside the 16-bit length: `encode` always succeeds.
    let sent = match steer::encode(id.to_bits(), len) {
        Some(word) => {
            message.payload[0] = word;
            reactor::notify(owner, message).is_ok()
        }
        None => false,
    };
    if !sent {
        // SAFETY: given up just above and not sent: this is its only rebuild.
        drop(unsafe { RxFrame::from_raw(id, len) });
    }
    if let Some(slot) = here() {
        bump(if sent { &slot.stats.out } else { &slot.stats.out_dropped });
    }
    sent
}

/// Counts a frame this core wanted to forward but could not (no buffer for a copy).
#[cold]
pub(crate) fn count_out_dropped() {
    if let Some(slot) = here() {
        bump(&slot.stats.out_dropped);
    }
}

/// The `NET_FRAME` mesh handler (`reactor::kinds`): queues the frame for this core's stack, or frees it. One-way.
pub(crate) fn handle_frame(_src: usize, message: &Message) -> crate::reactor::Reply {
    let word = message.payload[0];
    let Some(slot) = here() else {
        drop(rebuild(word));
        return crate::reactor::Reply::None;
    };
    let inbox = slot.inbox.load(Ordering::Relaxed);
    // SAFETY: a registered inbox stays valid until `unregister` on this core, which cannot run inside this handler
    // (the stack and the mesh poll are never nested; module docs); only shared references are made to it.
    let queued = !inbox.is_null() && unsafe { &*inbox }.frames.push(word).is_ok();
    if queued {
        bump(&slot.stats.in_taken);
    } else {
        drop(rebuild(word));
        bump(&slot.stats.in_dropped);
    }
    crate::reactor::Reply::None
}
