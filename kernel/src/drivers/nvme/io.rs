//! Per-core NVMe I/O queue pairs (roadmap 5.2, ADRs 0002, 0003, 0005): one submission and one completion queue per
//! core, polled by that core's reactor, behind the [`BlockDevice`] handle [`Disk`].
//!
//! # Shape
//!
//! [`storage`](super::storage) creates the pairs (`qid` = core + 1) and installs each [`IoQueue`] on its core: in a
//! per-core slot only that core reads ([`QUEUES`]), and as the core's [`DeviceSlot::Storage`] device poll. A task on
//! the core gets the handle with [`disk`] and awaits reads, writes and flushes ([`Io`]). The queue never leaves its
//! core while installed; nothing is shared with other cores but the controller's doorbell registers (each core writes
//! only its own pair's) and the [`LIVE_INSTANCE`] word, read once per publish.
//!
//! - **Submit** (in the task's poll): range check (before anything is taken), a command identifier from the
//!   [`Tracker`] (none free: `IoStats::full`, the task parks its waker in the queue's room list and is woken, in
//!   arrival order, by the device poll once an identifier is free again), the data pointer
//!   (`nvme_core::prp`: PRP1, PRP2 or a PRP list page from this core's pool), the pages lent to the device
//!   (`DmaBuf::into_raw`, ids kept in the slot), the entry written at the submission tail. The tail doorbell is
//!   written once per reactor pass, by the device poll after the tasks ran (one MMIO write for a batch).
//! - **Complete** (the device poll, every pass): new completion entries by phase tag (DW3 first, then the rest after
//!   an acquire fence), each checked (this queue's SQ, a command identifier in flight, an SQ head inside the
//!   submitted range); the waiting task is woken after the queue is no longer borrowed; one head doorbell write per
//!   batch. The task's next poll takes its pages back (`from_raw`) and frees the identifier. A request larger than
//!   the transfer limit (MDTS, one PRP list) is split into commands (`nvme_core::io::split`), sent one after the other.
//! - **Idle** (ADR 0009, `DevicePoll`): a core with commands in flight never sleeps (`arm` answers `Busy`, before the
//!   network device is armed, so polling I/O costs no MSI-X arm and disarm); one without has nothing the queue could
//!   wake it for (no interrupts: completions are polled), so it may sleep. NVMe MSI-X while idle is a follow-up.
//! - **Failures**: no completion within [`IO_TIMEOUT`], CSTS.CFS (both checked every [`HEALTH_CHECK_POLLS`] empty
//!   polls) or a completion that breaks the rules make the queue broken: every waiting future resolves to
//!   `IoError::Broken` and its pages stay lent.
//!
//! # DMA contract (`dma` module docs)
//!
//! The rings live in one zeroed `DmaRegion`, reached only through `ptr_at` with volatile accesses. Data pages are
//! lent (`into_raw`) from submission until the completion was seen; a PRP list page is a live `DmaBuf` the device only
//! reads. Pages and list pages of commands still in flight when the queue broke or was taken off its core stay lent
//! until the queue is given to its controller ([`Controller::retire`](super::Controller::retire)): its teardown
//! [`release`](IoQueue::release)s them after the controller's confirmed reset, or [`leak`](IoQueue::leak)s them. A
//! queue dropped any other way leaks its region and every lent page.

use alloc::boxed::Box;
use core::{
    cell::{Cell, UnsafeCell},
    marker::PhantomData,
    mem::MaybeUninit,
    pin::Pin,
    ptr,
    sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence},
    task::{Context, Poll, Waker},
};

use nvme_core::{
    cmd::{Command, SQE_SIZE, nvm},
    cqe::{CQE_SIZE, Completion, Status},
    ctrl,
    io::{self as io_logic, CidState, LbaRange, Tracker},
    prp::{self, PAGE},
    regs::Cap,
    ring::{CqRing, SqRing},
};

use super::Bar0;
use crate::{
    cpu::{get_cpu_id, smp::call::MAX_CPUS},
    dma::{self, BufId, DmaBuf, DmaRegion, RegionAlign, SizeClass},
    drivers::block::{BlockDevice, IoError, pages_for},
    pci::Reg,
    reactor::{self, DevicePoll, DeviceSleep, DeviceSlot},
    time::{self, Duration},
};

#[cfg(test)]
mod tests;

/// Entries of each I/O submission and completion queue (capped at CAP.MQES + 1): up to `IO_ENTRIES − 1` commands in
/// flight per core. 64 × 64 B is one page of submission entries.
pub const IO_ENTRIES: u32 = 64;
/// Command identifiers per queue (the tracker's capacity).
const DEPTH: usize = IO_ENTRIES as usize;
/// How long a command may stay in flight before the queue counts as broken (QEMU completes in microseconds; generous
/// for TCG and a host under load).
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Empty polls (with commands in flight) between two checks of the oldest command's age and CSTS (an MMIO read is a
/// VM exit: rare enough not to slow the poll).
pub const HEALTH_CHECK_POLLS: u32 = 4096;
/// How long taking a queue off its core waits for its commands in flight.
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Tasks a full queue keeps parked for room: every task a core can have and a few `block_on` roots (more are
/// re-polled every pass instead).
const ROOM_WAITERS: usize = reactor::TASKS + 16;
/// Wakers one pass collects at most: one per command identifier and as many parked tasks (room for at most `DEPTH`
/// of them frees in a pass; a broken queue wakes its parked tasks a batch per pass).
const WAKERS: usize = 2 * DEPTH;

/// The storage instance whose queues may ring the controller's doorbells (`storage::start` sets it, `stop` clears it
/// before the controller is torn down); 0: none. A queue of another instance (left on a core after a failed teardown)
/// refuses to publish and breaks instead of ringing a doorbell of the next controller's queues.
pub(super) static LIVE_INSTANCE: AtomicU32 = AtomicU32::new(0);

/// What the setup gives each queue.
#[derive(Clone, Copy)]
pub(super) struct QueueSpec {
    pub qid: u16,
    pub entries: u32,
    pub range: LbaRange,
    pub nsid: u32,
    pub lbads: u8,
    /// Most blocks per command (`nvme_core::io::max_blocks`).
    pub max_blocks: u32,
    pub regs: Bar0,
    pub cap: Cap,
    pub instance: u32,
}

/// Counters of one queue (owner-written; read on the owner core).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoStats {
    /// Commands put on the submission queue.
    pub submitted: u64,
    /// Completions consumed.
    pub completed: u64,
    /// Completions with an error status.
    pub errors: u64,
    /// Submissions that found every command identifier taken (the task waits for room, then retries).
    pub full: u64,
    /// Tail doorbell writes (one per pass that submitted).
    pub doorbells: u64,
    /// Most commands in flight at once.
    pub max_in_flight: u64,
}

/// What a command identifier carries while it is taken.
struct Slot {
    /// The task waiting for the completion.
    waker: Option<Waker>,
    /// The completion's status, once `Done`.
    status: Status,
    opcode: u8,
    /// Pages lent (their ids in `IoQueue::page_ids`).
    pages: u16,
    /// Its future was dropped: the completion frees the pages.
    abandoned: bool,
    /// The PRP list page (live: the device only reads it).
    list: Option<DmaBuf>,
    /// TSC at submission.
    submitted_at: u64,
}

/// Why a submission did not happen.
enum SubmitError {
    /// Every command identifier is taken: retry after a completion.
    Full,
    Io(IoError),
}

/// One core's I/O queue pair (module docs).
pub struct IoQueue {
    qid: u16,
    instance: u32,
    /// The rings: submission entries from 0, completion entries from `cq_offset`. `None` once released or leaked.
    region: Option<DmaRegion>,
    cq_offset: usize,
    sq: SqRing,
    cq: CqRing,
    sq_doorbell: Reg<u32>,
    cq_doorbell: Reg<u32>,
    regs: Bar0,
    tracker: Tracker<DEPTH>,
    slots: Box<[Slot]>,
    /// `DEPTH × max_pages` page ids (`BufId::to_bits`) of the lent pages, by command identifier.
    page_ids: Box<[u32]>,
    /// Physical addresses of a command's pages, for `prp::build` (no stack array of up to 513 entries).
    scratch: Box<[u64]>,
    max_pages: usize,
    max_blocks: u32,
    nsid: u32,
    lbads: u8,
    range: LbaRange,
    /// Tasks waiting for a free command identifier.
    room: RoomWaiters,
    /// Entries written since the last tail doorbell.
    unpublished: bool,
    broken: bool,
    /// Polls in a row that found no completion while commands were in flight.
    empty_polls: u32,
    timeout_ticks: u64,
    stats: IoStats,
    /// Test hook: the device poll does not ring the tail doorbell (the commands stay unseen until it is cleared).
    #[cfg(test)]
    hold_doorbell: bool,
    /// Test hook: entries `hold_doorbell` kept from the controller.
    #[cfg(test)]
    held: bool,
}

impl IoQueue {
    /// The queue's memory and bookkeeping (the controller does not know it yet): one zeroed region for both rings,
    /// allocated by the calling core (its owner). Cold path.
    pub(super) fn new(spec: &QueueSpec) -> Result<IoQueue, super::NvmeError> {
        use super::NvmeError;
        let entries = spec.entries;
        let sq = SqRing::new(entries).ok_or(NvmeError::Config("I/O queue size"))?;
        let cq = CqRing::new(entries).ok_or(NvmeError::Config("I/O queue size"))?;
        let limit = (entries as usize - 1).min(DEPTH);
        let tracker = Tracker::new(limit).ok_or(NvmeError::Config("I/O queue depth"))?;
        let sq_bytes = (entries as usize * SQE_SIZE).next_multiple_of(PAGE as usize);
        let cq_bytes = (entries as usize * CQE_SIZE).next_multiple_of(PAGE as usize);
        let bar = spec.regs.0;
        let sq_doorbell = bar.reg::<u32>(spec.cap.sq_tail_doorbell(spec.qid));
        let cq_doorbell = bar.reg::<u32>(spec.cap.cq_head_doorbell(spec.qid));
        let (Some(sq_doorbell), Some(cq_doorbell)) = (sq_doorbell, cq_doorbell) else {
            return Err(NvmeError::BarTooSmall(bar.len()));
        };
        let max_pages = pages_for(1u32 << spec.lbads, u64::from(spec.max_blocks));
        if max_pages == 0 || max_pages > prp::MAX_PAGES {
            return Err(NvmeError::Config("transfer limit"));
        }
        let region = DmaRegion::new(sq_bytes + cq_bytes, RegionAlign::Page).map_err(NvmeError::Dma)?;
        let slots = (0..DEPTH)
            .map(|_| Slot {
                waker: None,
                status: Status::SUCCESS,
                opcode: 0,
                pages: 0,
                abandoned: false,
                list: None,
                submitted_at: 0,
            })
            .collect();
        Ok(IoQueue {
            qid: spec.qid,
            instance: spec.instance,
            region: Some(region),
            cq_offset: sq_bytes,
            sq,
            cq,
            sq_doorbell,
            cq_doorbell,
            regs: spec.regs,
            tracker,
            slots,
            page_ids: alloc::vec![0; DEPTH * max_pages].into_boxed_slice(),
            scratch: alloc::vec![0; max_pages].into_boxed_slice(),
            max_pages,
            max_blocks: spec.max_blocks,
            nsid: spec.nsid,
            lbads: spec.lbads,
            range: spec.range,
            room: RoomWaiters::new(),
            unpublished: false,
            broken: false,
            empty_polls: 0,
            timeout_ticks: time::nanos_to_tsc(IO_TIMEOUT),
            stats: IoStats::default(),
            #[cfg(test)]
            hold_doorbell: false,
            #[cfg(test)]
            held: false,
        })
    }

    pub fn qid(&self) -> u16 {
        self.qid
    }

    /// Physical addresses of the submission and completion rings (for Create I/O SQ/CQ).
    pub(super) fn ring_phys(&self) -> Option<(u64, u64)> {
        let r = self.region.as_ref()?;
        Some((r.phys().as_u64(), r.phys().as_u64() + self.cq_offset as u64))
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    pub fn in_flight(&self) -> usize {
        self.tracker.in_flight()
    }

    pub fn stats(&self) -> IoStats {
        self.stats
    }

    /// Puts one command on the submission queue (without the doorbell): `blocks` blocks at the namespace LBA `lba`
    /// with the data in `pages` (exactly the pages the transfer spans, from offset 0 of the first), or a flush
    /// (`pages` empty). On success the pages are lent (the entries `None`) and the command identifier returned; on
    /// any error nothing was taken.
    fn submit(&mut self, opcode: u8, lba: u64, blocks: u32, pages: &mut [Option<DmaBuf>]) -> Result<u16, SubmitError> {
        if self.broken {
            return Err(SubmitError::Io(IoError::Broken));
        }
        let cid = match self.tracker.alloc() {
            Ok(cid) => cid,
            Err(_) => {
                self.stats.full += 1;
                return Err(SubmitError::Full);
            }
        };
        match self.prepare(cid, opcode, lba, blocks, pages) {
            Ok((cmd, entry)) => {
                // SAFETY: `ptr_at` checked the entry lies inside the region this queue owns; the controller reads only
                // entries before the tail it was given, and this slot is at the tail (not yet published), so nothing
                // else touches it.
                unsafe { entry.write_volatile(cmd.with_cid(cid).dw) };
                if self.sq.push().is_err() || self.tracker.submit(cid).is_err() {
                    // Unreachable: at most `entries − 1` identifiers exist, so the queue has room, and `cid` was just
                    // reserved. The pages are lent: never trust the queue again.
                    self.broken = true;
                    return Err(SubmitError::Io(IoError::Broken));
                }
                self.unpublished = true;
                self.stats.submitted += 1;
                self.stats.max_in_flight = self.stats.max_in_flight.max(self.tracker.in_flight() as u64);
                Ok(cid)
            }
            Err(e) => {
                let _ = self.tracker.cancel(cid);
                Err(SubmitError::Io(e))
            }
        }
    }

    /// Builds command `cid` and lends its pages; returns the command and the submission slot to write it to. Every
    /// check runs before the first page is lent, so an error leaves `pages` as they were.
    fn prepare(
        &mut self,
        cid: u16,
        opcode: u8,
        lba: u64,
        blocks: u32,
        pages: &mut [Option<DmaBuf>],
    ) -> Result<(Command, *mut [u32; 16]), IoError> {
        let region = self.region.as_ref().ok_or(IoError::Broken)?;
        let entry = region.ptr_at::<[u32; 16]>(usize::from(self.sq.tail()) * SQE_SIZE).ok_or(IoError::Broken)?;
        let n = pages.len();
        let mut list = None;
        let cmd = if opcode == nvm::FLUSH {
            Command::flush(self.nsid)
        } else {
            if n > self.max_pages {
                return Err(IoError::Buffers);
            }
            for (phys, page) in self.scratch.iter_mut().zip(pages.iter()) {
                match page {
                    Some(buf) if buf.class() == SizeClass::Block => *phys = buf.phys().as_u64(),
                    _ => return Err(IoError::Buffers),
                }
            }
            let bytes = u64::from(blocks) << self.lbads;
            let prps = if n > 2 {
                let mut page = dma::alloc(SizeClass::Block).map_err(IoError::Dma)?;
                let phys = page.phys().as_u64();
                let p = prp::build(&self.scratch[..n], 0, bytes, Some((phys, page.as_bytes_mut())));
                list = Some(page);
                p
            } else {
                prp::build(&self.scratch[..n], 0, bytes, None)
            }
            .map_err(|_| IoError::Buffers)?;
            Command::read_write(opcode, self.nsid, lba, blocks, prps.prp1, prps.prp2).ok_or(IoError::Buffers)?
        };
        let start = usize::from(cid) * self.max_pages;
        for (id, page) in self.page_ids[start..start + n].iter_mut().zip(pages.iter_mut()) {
            // Checked `Some` above.
            if let Some(buf) = page.take() {
                *id = buf.into_raw().1.to_bits();
            }
        }
        let slot = &mut self.slots[usize::from(cid)];
        *slot = Slot {
            waker: None,
            status: Status::SUCCESS,
            opcode,
            pages: n as u16,
            abandoned: false,
            list,
            submitted_at: time::tsc::read(),
        };
        Ok((cmd, entry))
    }

    /// Rings the tail doorbell for the entries written since the last one (after a release fence: the entries'
    /// stores are ordered before the doorbell's on x86 anyway; the fence keeps the compiler from moving them).
    fn publish(&mut self, wakers: &mut Wakers) {
        if !self.unpublished {
            return;
        }
        self.unpublished = false;
        #[cfg(test)]
        if self.hold_doorbell {
            self.held = true;
            return;
        }
        if LIVE_INSTANCE.load(Ordering::Acquire) != self.instance {
            self.fail("its controller was torn down", wakers);
            return;
        }
        fence(Ordering::Release);
        self.sq_doorbell.write(u32::from(self.sq.tail()));
        self.stats.doorbells += 1;
    }

    /// One pass (the device poll): publishes what the tasks submitted, then consumes up to a full queue of
    /// completions; collects the wakers of the commands that completed. Whether it did anything.
    fn poll(&mut self, wakers: &mut Wakers) -> bool {
        let mut worked = self.unpublished;
        self.publish(wakers);
        if !self.broken && self.tracker.in_flight() > 0 {
            worked |= self.reap(wakers);
        }
        if self.room.len > 0 {
            worked |= self.wake_for_room(wakers);
        }
        worked
    }

    /// Consumes the new completions (commands in flight, queue not broken); whether there were any.
    #[inline]
    fn reap(&mut self, wakers: &mut Wakers) -> bool {
        let mut worked = false;
        let mut consumed = 0u32;
        while let Some(c) = self.next_completion() {
            consumed += 1;
            if let Err(why) = self.complete(c, wakers) {
                self.fail(why, wakers);
                break;
            }
            if self.tracker.in_flight() == 0 {
                break;
            }
        }
        if consumed > 0 {
            self.cq_doorbell.write(u32::from(self.cq.head()));
            self.stats.completed += u64::from(consumed);
            self.empty_polls = 0;
            worked = true;
        } else if !self.broken {
            self.empty_polls += 1;
            if self.empty_polls >= HEALTH_CHECK_POLLS {
                self.empty_polls = 0;
                self.check_health(wakers);
            }
        }
        worked
    }

    /// Identifiers free (collected by their tasks, or abandoned commands completed): wakes as many parked tasks, oldest
    /// first (broken: every parked task, as many as `wakers` holds; the rest next pass). Whether it woke any.
    fn wake_for_room(&mut self, wakers: &mut Wakers) -> bool {
        let mut free = if self.broken { usize::MAX } else { self.tracker.limit() - self.tracker.taken() };
        let mut woke = false;
        while free > 0
            && wakers.has_room()
            && let Some(w) = self.room.pop()
        {
            wakers.push(w);
            free -= 1;
            woke = true;
        }
        woke
    }

    /// Whether a parked task could take an identifier now (or must learn the queue broke).
    #[inline]
    fn room_ready(&self) -> bool {
        self.room.len > 0 && (self.broken || self.tracker.taken() < self.tracker.limit())
    }

    /// The completion entry at the head if the controller posted it (its phase tag is the expected one); consumes it.
    #[inline]
    fn next_completion(&mut self) -> Option<Completion> {
        let at = self.cq_offset + usize::from(self.cq.head()) * CQE_SIZE;
        let entry = self.region.as_ref()?.ptr_at::<[u32; 4]>(at)?;
        // SAFETY: `ptr_at` checked the entry is inside the region (owned, alive). The controller writes it by DMA; it
        // is read volatile, with no reference to it.
        let dw3 = unsafe { entry.cast::<u32>().add(3).read_volatile() };
        if !self.cq.is_new(dw3) {
            return None;
        }
        // The rest of the entry was written before its phase tag (the controller writes the whole entry; on x86 loads
        // are not reordered with older loads, the fence keeps the compiler in order too).
        fence(Ordering::Acquire);
        // SAFETY: as above.
        let dw = unsafe { entry.read_volatile() };
        self.cq.advance();
        Some(Completion::from_dwords([dw[0], dw[1], dw[2], dw3]))
    }

    /// Checks and records one completion; takes its waker (or frees an abandoned command's pages).
    fn complete(&mut self, c: Completion, wakers: &mut Wakers) -> Result<(), &'static str> {
        if c.sq_id != self.qid {
            return Err("a completion for another submission queue");
        }
        self.tracker.complete(c.cid).map_err(|_| "a completion for a command identifier not in flight")?;
        self.sq.set_head(c.sq_head).map_err(|_| "a completion with an SQ head outside the submitted range")?;
        if !c.status.is_success() {
            self.stats.errors += 1;
        }
        let slot = &mut self.slots[usize::from(c.cid)];
        slot.status = c.status;
        if slot.abandoned {
            self.free_pages(c.cid);
            let _ = self.tracker.release(c.cid);
        } else if let Some(w) = slot.waker.take() {
            wakers.push(w);
        }
        Ok(())
    }

    /// Breaks the queue (logged once): every waiting future is woken and resolves to `Broken`; the pages of commands
    /// in flight stay lent (module docs).
    fn fail(&mut self, why: &'static str, wakers: &mut Wakers) {
        if !self.broken {
            warn!("nvme: I/O queue {} on CPU {} broken: {why}", self.qid, get_cpu_id());
        }
        self.broken = true;
        for cid in 0..self.tracker.limit() as u16 {
            if self.tracker.state(cid) == Some(CidState::InFlight)
                && let Some(w) = self.slots[usize::from(cid)].waker.take()
            {
                wakers.push(w);
            }
        }
        // Their next submission sees `Broken`.
        self.wake_for_room(wakers);
    }

    /// The oldest command's age and CSTS (module docs).
    #[cold]
    fn check_health(&mut self, wakers: &mut Wakers) {
        let now = time::tsc::read();
        let oldest = self
            .tracker
            .in_state(CidState::InFlight)
            .map(|cid| self.slots[usize::from(cid)].submitted_at)
            .min()
            .unwrap_or(now);
        let csts = ctrl::read_csts(&self.regs);
        if csts.fatal() || csts.is_all_ones() {
            self.fail("controller fatal status (CSTS.CFS) or gone", wakers);
        } else if now.wrapping_sub(oldest) > self.timeout_ticks {
            self.fail("a command did not complete within IO_TIMEOUT", wakers);
        }
    }

    /// Returns command `cid`'s pages and list page to the pool. Only for a command the device is done with (its
    /// completion was seen) or after the controller's confirmed reset.
    fn free_pages(&mut self, cid: u16) {
        let start = usize::from(cid) * self.max_pages;
        let slot = &mut self.slots[usize::from(cid)];
        for &bits in &self.page_ids[start..start + usize::from(slot.pages)] {
            if let Some(id) = BufId::from_bits(bits) {
                // SAFETY: lent by `prepare` with `into_raw` and rebuilt only here or in `collect`, each once per
                // submission (`pages` is cleared right after); the caller guarantees the device is done with it.
                drop(unsafe { DmaBuf::from_raw(id) });
            }
        }
        slot.pages = 0;
        slot.list = None;
        slot.waker = None;
    }

    /// The future's check on command `cid`: done (pages back into `pages`, identifier freed, the status as result),
    /// still in flight (waker registered), or the queue broke (the command is abandoned to the queue).
    fn poll_command(
        &mut self,
        cid: u16,
        cx: &mut Context<'_>,
        pages: &mut [Option<DmaBuf>],
    ) -> Poll<Result<(), IoError>> {
        match self.tracker.state(cid) {
            Some(CidState::Done) => Poll::Ready(self.collect(cid, pages)),
            Some(CidState::InFlight) if self.broken => {
                self.slots[usize::from(cid)].abandoned = true;
                Poll::Ready(Err(IoError::Broken))
            }
            Some(CidState::InFlight) => {
                let slot = &mut self.slots[usize::from(cid)];
                match &slot.waker {
                    Some(w) if w.will_wake(cx.waker()) => {}
                    _ => slot.waker = Some(cx.waker().clone()),
                }
                Poll::Pending
            }
            _ => Poll::Ready(Err(IoError::NoQueue)),
        }
    }

    /// Gives a completed command's pages back to its future and frees the identifier.
    fn collect(&mut self, cid: u16, pages: &mut [Option<DmaBuf>]) -> Result<(), IoError> {
        let n = usize::from(self.slots[usize::from(cid)].pages);
        let start = usize::from(cid) * self.max_pages;
        for (page, &bits) in pages.iter_mut().zip(&self.page_ids[start..start + n]) {
            if let Some(id) = BufId::from_bits(bits) {
                // SAFETY: lent by `prepare` with `into_raw`, rebuilt once (`pages` is cleared below); the completion
                // was seen, so the device is done with it.
                *page = Some(unsafe { DmaBuf::from_raw(id) });
            }
        }
        let slot = &mut self.slots[usize::from(cid)];
        slot.pages = 0;
        slot.list = None;
        slot.waker = None;
        let (opcode, status) = (slot.opcode, slot.status);
        let _ = self.tracker.release(cid);
        if status.is_success() { Ok(()) } else { Err(IoError::Status { opcode, status }) }
    }

    /// A future dropped while waiting for command `cid`: the queue frees its pages once the device is done.
    fn abandon(&mut self, cid: u16) {
        match self.tracker.state(cid) {
            Some(CidState::Done) => {
                self.free_pages(cid);
                let _ = self.tracker.release(cid);
            }
            Some(CidState::InFlight) => {
                let slot = &mut self.slots[usize::from(cid)];
                slot.abandoned = true;
                slot.waker = None;
            }
            _ => {}
        }
    }

    /// Taken off its core: frees what completed and was not collected (the device is done with it) and wakes every
    /// waiting future (it resolves to `NoQueue`). Commands still in flight keep their pages lent.
    fn detached(&mut self, wakers: &mut Wakers) {
        for cid in 0..self.tracker.limit() as u16 {
            match self.tracker.state(cid) {
                Some(CidState::Done) => {
                    if let Some(w) = self.slots[usize::from(cid)].waker.take() {
                        wakers.push(w);
                    }
                    self.free_pages(cid);
                    let _ = self.tracker.release(cid);
                }
                Some(CidState::InFlight) => {
                    if let Some(w) = self.slots[usize::from(cid)].waker.take() {
                        wakers.push(w);
                    }
                    self.slots[usize::from(cid)].abandoned = true;
                }
                _ => {}
            }
        }
    }

    /// Frees the rings and every page and list page still lent.
    ///
    /// # Safety
    ///
    /// The controller no longer accesses this queue's memory: it confirmed a reset (CSTS.RDY = 0 after CC.EN = 0) or
    /// never had bus mastering. (Retired queues go through `Admin::teardown`, which decides this with its reset flag.)
    pub(super) unsafe fn release(mut self) {
        for cid in 0..self.tracker.limit() as u16 {
            if matches!(self.tracker.state(cid), Some(CidState::InFlight | CidState::Done)) {
                self.free_pages(cid);
            }
        }
        drop(self.region.take());
    }

    /// Gives up the rings, the lent pages and the PRP list pages without freeing them (the controller may still use
    /// them): they stay allocated forever.
    pub(super) fn leak(mut self) {
        for slot in self.slots.iter_mut() {
            if let Some(list) = slot.list.take() {
                core::mem::forget(list);
            }
        }
        if let Some(region) = self.region.take() {
            region.leak();
        }
    }
}

impl Drop for IoQueue {
    fn drop(&mut self) {
        // Neither released nor leaked explicitly: nothing proves the controller is done with it, so leak.
        if self.region.is_some() {
            warn!("nvme: I/O queue {} dropped without a confirmed reset; leaking its memory", self.qid);
            for slot in self.slots.iter_mut() {
                if let Some(list) = slot.list.take() {
                    core::mem::forget(list);
                }
            }
            if let Some(region) = self.region.take() {
                region.leak();
            }
        }
    }
}

/// The wakers a pass collected, woken once the queue is no longer borrowed (a waker may run arbitrary code).
/// Uninitialized storage: a busy pass does not clear 2 KiB of stack first.
pub(super) struct Wakers {
    /// Entries `..len` are initialized.
    list: [MaybeUninit<Waker>; WAKERS],
    len: usize,
}

impl Wakers {
    pub(super) const fn new() -> Wakers {
        Wakers { list: [const { MaybeUninit::uninit() }; WAKERS], len: 0 }
    }

    fn push(&mut self, w: Waker) {
        // At most one per command identifier and one per parked task (`WAKERS`); never more.
        if let Some(slot) = self.list.get_mut(self.len) {
            slot.write(w);
            self.len += 1;
        } else {
            w.wake();
        }
    }

    fn has_room(&self) -> bool {
        self.len < WAKERS
    }

    pub(super) fn wake_all(&mut self) {
        // Emptied first: a waker that panics leaks the rest instead of leaving them to be dropped twice.
        let n = core::mem::take(&mut self.len);
        for w in &mut self.list[..n] {
            // SAFETY: entries `..n` were initialized by `push`; each is read once (`len` is already 0).
            unsafe { w.assume_init_read() }.wake();
        }
    }
}

impl Drop for Wakers {
    fn drop(&mut self) {
        let n = core::mem::take(&mut self.len);
        for w in &mut self.list[..n] {
            // SAFETY: as in `wake_all`.
            drop(unsafe { w.assume_init_read() });
        }
    }
}

/// Tasks waiting for a free command identifier, in arrival order (a ring of `ROOM_WAITERS`, allocated with the queue).
/// A task whose future was dropped while parked is woken once for nothing.
struct RoomWaiters {
    list: Box<[Option<Waker>]>,
    head: usize,
    len: usize,
}

impl RoomWaiters {
    fn new() -> RoomWaiters {
        RoomWaiters { list: (0..ROOM_WAITERS).map(|_| None).collect(), head: 0, len: 0 }
    }

    /// Parks `w` unless it is parked already; false if the list is full (the caller then retries next pass).
    fn park(&mut self, w: &Waker) -> bool {
        let parked =
            (0..self.len).any(|i| self.list[(self.head + i) % ROOM_WAITERS].as_ref().is_some_and(|p| p.will_wake(w)));
        if parked {
            return true;
        }
        if self.len == ROOM_WAITERS {
            return false;
        }
        self.list[(self.head + self.len) % ROOM_WAITERS] = Some(w.clone());
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<Waker> {
        if self.len == 0 {
            return None;
        }
        let w = self.list[self.head].take();
        self.head = (self.head + 1) % ROOM_WAITERS;
        self.len -= 1;
        w
    }
}

/// A queue installed on its core: `lent` refuses a nested borrow (a waker or callback re-entering the queue).
pub(super) struct QueueCell {
    lent: Cell<bool>,
    queue: UnsafeCell<IoQueue>,
}

impl QueueCell {
    pub(super) fn into_inner(self) -> IoQueue {
        self.queue.into_inner()
    }

    /// The queue, while no core has it installed (the box is exclusively the caller's).
    pub(super) fn queue_mut(&mut self) -> &mut IoQueue {
        self.queue.get_mut()
    }
}

/// Each core's installed queue (`Box<QueueCell>` as a raw pointer, null: none). Entry `i` is written (install,
/// detach) and read only by core `i`, so `Relaxed` suffices; the queue itself moves between cores only inside
/// `run_on` calls, whose request/answer handshake orders it.
static QUEUES: [AtomicPtr<QueueCell>; MAX_CPUS] = [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];

/// Runs `f` on this core's queue; `None` if it has none.
#[inline]
fn with_queue<R>(f: impl FnOnce(&mut IoQueue) -> R) -> Option<R> {
    let p = QUEUES.get(get_cpu_id())?.load(Ordering::Relaxed);
    // SAFETY: a non-null entry is a `Box<QueueCell>` this core installed (`install_here`) and only this core removes
    // (`detach_here`, which swaps the entry to null before it touches the box); no interrupt handler uses it.
    let cell = unsafe { p.as_ref() }?;
    assert!(!cell.lent.replace(true), "nvme: I/O queue re-entered on CPU {}", get_cpu_id());
    // SAFETY: `lent` was false, so this is the only `&mut`; it ends before `lent` is cleared.
    let r = f(unsafe { &mut *cell.queue.get() });
    cell.lent.set(false);
    Some(r)
}

/// Why installing a queue on a core failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InstallError {
    /// This core has a queue already.
    Occupied,
    /// The reactor refused the device poll.
    Reactor(reactor::DevicePollError),
}

/// On the owner core: makes `queue` this core's queue and its reactor's storage device poll. On failure the queue is
/// handed back untouched.
pub(super) fn install_here(queue: Box<QueueCell>) -> Result<(), (InstallError, Box<QueueCell>)> {
    let Some(entry) = QUEUES.get(get_cpu_id()) else { return Err((InstallError::Occupied, queue)) };
    if !entry.load(Ordering::Relaxed).is_null() {
        return Err((InstallError::Occupied, queue));
    }
    if let Err(refused) = reactor::set_device_poll(DeviceSlot::Storage, Box::new(QueuePoll)) {
        return Err((InstallError::Reactor(refused.error), queue));
    }
    entry.store(Box::into_raw(queue), Ordering::Relaxed);
    Ok(())
}

/// A fresh, unshared cell for a queue built on its owner core.
pub(super) fn cell(queue: IoQueue) -> Box<QueueCell> {
    Box::new(QueueCell { lent: Cell::new(false), queue: UnsafeCell::new(queue) })
}

/// On the owner core: takes the queue off this core (device poll removed, slot emptied), waits up to
/// [`DRAIN_TIMEOUT`] for its commands in flight, then frees what completed and wakes every waiting future (module
/// docs). `Ok(None)` if this core has no queue; `Err(InPoll)` (the queue stays installed and polled) if called from
/// inside a device poll, where the reactor cannot remove the queue's poll.
pub(super) fn detach_here() -> Result<Option<Box<QueueCell>>, reactor::DevicePollError> {
    // Otherwise taken, or none there (no storage poll, no reactor): only the queue's slot to empty.
    if let Err(e @ reactor::DevicePollError::InPoll) = reactor::take_device_poll(DeviceSlot::Storage) {
        return Err(e);
    }
    let Some(entry) = QUEUES.get(get_cpu_id()) else { return Ok(None) };
    let p = entry.swap(ptr::null_mut(), Ordering::Relaxed);
    if p.is_null() {
        return Ok(None);
    }
    // SAFETY: from `Box::into_raw` in `install_here` on this core; the entry is null now, so `with_queue` can no longer
    // reach it, and this function is never called from inside `with_queue` (asserted below).
    let mut cell = unsafe { Box::from_raw(p) };
    assert!(!cell.lent.get(), "nvme: I/O queue detached from inside its own use on CPU {}", get_cpu_id());
    let q = cell.queue.get_mut();
    let end = time::now() + DRAIN_TIMEOUT;
    let mut wakers = Wakers::new();
    while q.in_flight() > 0 && !q.broken && time::now() < end {
        q.poll(&mut wakers);
        wakers.wake_all();
        core::hint::spin_loop();
    }
    q.detached(&mut wakers);
    wakers.wake_all();
    // Off its core already (no `with_queue` reaches it), so woken directly: their next submission finds no queue.
    while let Some(w) = q.room.pop() {
        w.wake();
    }
    Ok(Some(cell))
}

/// The storage device poll: the queue lives in [`QUEUES`], so this is a zero-sized handle (no allocation).
struct QueuePoll;

impl QueuePoll {
    #[inline(never)]
    fn poll_busy(&mut self) -> bool {
        let mut wakers = Wakers::new();
        let worked = with_queue(|q| q.poll(&mut wakers)).unwrap_or(false);
        wakers.wake_all();
        worked
    }
}

// The queue moves between cores (by raw pointer, inside `run_on` calls) between setup, install and teardown.
const _: () = {
    const fn send<T: Send>() {}
    send::<IoQueue>();
};

impl DevicePoll for QueuePoll {
    #[inline]
    fn poll(&mut self) -> bool {
        // An idle queue costs one check, not a waker list.
        if !with_queue(|q| q.unpublished || q.tracker.in_flight() > 0 || q.room.len > 0).unwrap_or(false) {
            return false;
        }
        self.poll_busy()
    }

    /// No interrupt to arm (module docs): entries not yet published, commands in flight (their completions are
    /// polled) or a parked task with room now keep the core polling. Armed before the network device (reverse slot
    /// order), so this answer costs no MSI-X arm and disarm.
    fn arm(&mut self) -> DeviceSleep {
        match with_queue(|q| q.unpublished || q.tracker.in_flight() > 0 || q.room_ready()) {
            Some(true) => DeviceSleep::Busy,
            _ => DeviceSleep::Until(None),
        }
    }

    /// Commands in flight: the core keeps polling for their completions.
    fn has_pending(&self) -> bool {
        with_queue(|q| q.tracker.in_flight() > 0).unwrap_or(false)
    }
}

/// This core's share of the NVMe namespace as a [`BlockDevice`] (blocks `0..blocks()` of its range). `Copy`, but not
/// `Send`: it names this core's queue.
#[derive(Clone, Copy, Debug)]
pub struct Disk {
    instance: u32,
    range: LbaRange,
    lbads: u8,
    max_blocks: u32,
    _core: PhantomData<*const ()>,
}

/// This core's disk, if it has an I/O queue.
pub fn disk() -> Option<Disk> {
    with_queue(|q| Disk {
        instance: q.instance,
        range: q.range,
        lbads: q.lbads,
        max_blocks: q.max_blocks,
        _core: PhantomData,
    })
}

/// This core's queue counters, if it has a queue.
pub fn stats() -> Option<IoStats> {
    with_queue(|q| q.stats)
}

impl Disk {
    /// The namespace blocks this core owns.
    pub fn range(&self) -> LbaRange {
        self.range
    }

    /// Most blocks one command moves; larger transfers are split.
    pub fn max_blocks(&self) -> u32 {
        self.max_blocks
    }

    /// Checks a request (range, then pages) and builds its future; an error resolves at the first poll without
    /// submitting anything.
    fn io<'a>(&self, opcode: u8, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Io<'a> {
        let checked = self.range.absolute(lba, blocks).map_err(|e| IoError::OutOfRange {
            lba: e.lba,
            blocks: e.blocks,
            size: e.size,
        });
        self.io_at(opcode, checked, blocks, pages)
    }

    fn io_at<'a>(&self, opcode: u8, lba: Result<u64, IoError>, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Io<'a> {
        let error = match lba {
            Err(e) => Some(e),
            Ok(_) if pages.len() != pages_for(1u32 << self.lbads, blocks) => Some(IoError::Buffers),
            Ok(_) if pages.iter().any(|p| !p.as_ref().is_some_and(|b| b.class() == SizeClass::Block)) => {
                Some(IoError::Buffers)
            }
            Ok(_) => None,
        };
        Io {
            opcode,
            lba: lba.unwrap_or(0),
            blocks,
            done: 0,
            pages,
            waiting: None,
            error,
            finished: false,
            instance: self.instance,
            lbads: self.lbads,
            max_blocks: self.max_blocks,
            _core: PhantomData,
        }
    }

    /// Test hook: an I/O at the namespace LBA `lba`, without the range check (to reach blocks past the namespace).
    #[cfg(test)]
    pub(crate) fn raw<'a>(&self, opcode: u8, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Io<'a> {
        self.io_at(opcode, Ok(lba), blocks, pages)
    }
}

impl BlockDevice for Disk {
    type Io<'a> = Io<'a>;

    fn block_size(&self) -> u32 {
        1 << self.lbads
    }

    fn blocks(&self) -> u64 {
        self.range.blocks
    }

    fn read<'a>(&'a self, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Io<'a> {
        self.io(nvm::READ, lba, blocks, pages)
    }

    fn write<'a>(&'a self, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Io<'a> {
        self.io(nvm::WRITE, lba, blocks, pages)
    }

    fn flush(&self) -> Io<'_> {
        Io {
            opcode: nvm::FLUSH,
            lba: 0,
            blocks: 0,
            done: 0,
            pages: &mut [],
            waiting: None,
            error: None,
            finished: false,
            instance: self.instance,
            lbads: self.lbads,
            max_blocks: self.max_blocks,
            _core: PhantomData,
        }
    }
}

/// The command a request waits for.
#[derive(Clone, Copy)]
struct Waiting {
    cid: u16,
    blocks: u32,
    first_page: usize,
    pages: usize,
}

/// A read, write or flush on this core's queue (module docs): submits at the first poll, one command at a time when
/// split. Small (a slice and a few words): fits a task slot.
pub struct Io<'a> {
    opcode: u8,
    /// Namespace LBA of the first block.
    lba: u64,
    blocks: u64,
    /// Blocks whose command completed.
    done: u64,
    pages: &'a mut [Option<DmaBuf>],
    waiting: Option<Waiting>,
    /// Refused before submission: the first poll's result.
    error: Option<IoError>,
    finished: bool,
    instance: u32,
    lbads: u8,
    max_blocks: u32,
    /// Not `Send`: the command identifier names a slot of this core's queue; polled on another core (same instance)
    /// it would collect another command's pages.
    _core: PhantomData<*const ()>,
}

impl Io<'_> {
    fn step(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        if let Some(e) = self.error.take() {
            return Poll::Ready(Err(e));
        }
        loop {
            if let Some(w) = self.waiting {
                let pages = &mut self.pages[w.first_page..w.first_page + w.pages];
                let instance = self.instance;
                let r = with_queue(|q| (q.instance == instance).then(|| q.poll_command(w.cid, cx, pages))).flatten();
                match r {
                    None => {
                        self.waiting = None;
                        return Poll::Ready(Err(IoError::NoQueue));
                    }
                    Some(Poll::Pending) => return Poll::Pending,
                    Some(Poll::Ready(result)) => {
                        self.waiting = None;
                        result?;
                        self.done += u64::from(w.blocks);
                        if self.opcode == nvm::FLUSH {
                            return Poll::Ready(Ok(()));
                        }
                    }
                }
            }
            if self.opcode != nvm::FLUSH && self.done == self.blocks {
                return Poll::Ready(Ok(()));
            }
            let chunk =
                io_logic::split(self.lba.wrapping_add(self.done), self.blocks - self.done, self.max_blocks, self.lbads)
                    .next()
                    .map(|c| (c.blocks, pages_for(1u32 << self.lbads, u64::from(c.blocks))));
            let (blocks, n) = chunk.unwrap_or((0, 0));
            // Chunks before this one moved whole pages (`max_blocks` is a page multiple).
            let first = pages_for(1u32 << self.lbads, self.done);
            let Some(pages) = self.pages.get_mut(first..first + n) else { return Poll::Ready(Err(IoError::Buffers)) };
            let (opcode, lba, instance) = (self.opcode, self.lba.wrapping_add(self.done), self.instance);
            let r = with_queue(|q| {
                (q.instance == instance).then(|| {
                    let r = q.submit(opcode, lba, blocks, pages);
                    let parked = matches!(r, Err(SubmitError::Full)) && q.room.park(cx.waker());
                    (r, parked)
                })
            })
            .flatten();
            match r {
                None => return Poll::Ready(Err(IoError::NoQueue)),
                Some((Err(SubmitError::Full), parked)) => {
                    // Backpressure: parked, the device poll wakes this task once an identifier is free; with the room
                    // list full, poll again next pass.
                    if !parked {
                        cx.waker().wake_by_ref();
                    }
                    return Poll::Pending;
                }
                Some((Err(SubmitError::Io(e)), _)) => return Poll::Ready(Err(e)),
                Some((Ok(cid), _)) => self.waiting = Some(Waiting { cid, blocks, first_page: first, pages: n }),
            }
        }
    }
}

impl core::future::Future for Io<'_> {
    type Output = Result<(), IoError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        let this = self.get_mut();
        assert!(!this.finished, "nvme: an I/O future polled after it completed");
        let r = this.step(cx);
        this.finished = r.is_ready();
        r
    }
}

impl Drop for Io<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.waiting.take() {
            let instance = self.instance;
            with_queue(|q| {
                if q.instance == instance {
                    q.abandon(w.cid);
                }
            });
        }
    }
}

/// Test hooks on this core's queue.
#[cfg(test)]
pub(crate) fn with_queue_for_test<R>(f: impl FnOnce(&mut IoQueue) -> R) -> Option<R> {
    with_queue(f)
}

#[cfg(test)]
impl IoQueue {
    /// Holds back (or, cleared, publishes at the next pass) the tail doorbell.
    pub(crate) fn set_hold_doorbell(&mut self, hold: bool) {
        self.hold_doorbell = hold;
        if !hold && core::mem::take(&mut self.held) {
            self.unpublished = true;
        }
    }
}
