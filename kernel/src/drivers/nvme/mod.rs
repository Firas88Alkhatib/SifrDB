//! NVMe (roadmap 5.1, 5.2, ADR 0003): a polled driver for an NVMe controller (QEMU `-device nvme`, 1b36:0010, class
//! 01.08.02): controller reset and enable, the admin queue pair, Identify Controller / active namespace list /
//! Identify Namespace, and one I/O queue pair per core ([`io`], set up and torn down by [`storage`]). No interrupts:
//! completions are found by polling the phase tag. The logic (register fields, the disable/enable/shutdown sequences,
//! entries, ring indices, Identify parsing, PRPs, LBA ranges, the command identifier tracker) is `crates/nvme`
//! (`nvme_core`); this module maps BAR0, provides the DMA memory and runs admin commands.
//!
//! # Use
//!
//! [`init`] claims the first function of class 01.08.02 (a second `init` while a [`Controller`] lives is
//! `AlreadyClaimed`), then follows NVMe Base 2.0 3.5.1: memory decode on, bus mastering off (whatever the firmware's
//! driver left running cannot DMA while we reset it), CAP checked (NVM command set, 4 KiB pages), controller reset
//! (CC.EN = 0, CSTS.RDY = 0 within CAP.TO), the admin queues (one zeroed 8 KiB region: [`ADMIN_ENTRIES`] submission
//! entries in its first page, as many completion entries in its second) in AQA/ASQ/ACQ, bus mastering on, CC with
//! EN = 1, CSTS.RDY = 1 within CAP.TO (CSTS.CFS, how QEMU refuses a configuration, is reported as fatal), then
//! Identify Controller, the active namespace list and Identify Namespace 1, each checked (`nvme_core::identify`). It
//! logs one line with the results and returns the [`Controller`].
//!
//! [`Controller::shutdown`] (or dropping it) does a normal shutdown (CC.SHN = 01b, CSTS.SHST = 10b within the RTD3
//! entry latency, at least 5 s and at most 60 s, as Linux), resets the controller (CC.EN = 0, CSTS.RDY = 0), clears
//! bus mastering, frees the admin queues and the I/O queues given back to it ([`Controller::retire`]) and releases the
//! claim; a later `init` starts again from the reset.
//!
//! One admin command is in flight at a time (`&mut self`); it is posted at the submission tail, the tail doorbell is
//! written after a release fence, and its completion is polled at the completion head (phase tag first, then the
//! rest of the entry after an acquire fence), checked (submission queue 0, our command identifier, an SQ head inside
//! the submitted range), consumed, and the head doorbell written. A command that does not complete within
//! [`ADMIN_TIMEOUT`], or a completion that breaks these rules, makes the controller `Broken` for every later command:
//! the caller drops it (reset) and may `init` again.
//!
//! # DMA contract (`dma` module docs)
//!
//! The admin region is only reached through `DmaRegion::ptr_at` with volatile accesses once the controller may see
//! it (the device reads the submission entries and writes the completion entries; no `view`/`as_bytes` borrow ever
//! exists). Identify data goes to a 4 KiB `Block` buffer lent with `DmaBuf::into_raw` and rebuilt with `from_raw`
//! only after its command completed; after a timeout or a protocol error it stays lent until a confirmed reset in
//! teardown gives it back (leaked if the reset is not confirmed). The
//! admin region is freed only after a reset the controller confirmed (CSTS.RDY = 0: it no longer touches host
//! memory) or if bus mastering was never enabled; otherwise it is leaked. The same flag decides for every retired I/O
//! queue: its rings, the data pages of commands still in flight and their PRP lists are freed only after the
//! confirmed reset and leaked otherwise (`io` module docs).

pub mod group;
pub mod io;
pub mod storage;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering, fence};

use nvme_core::{
    InitError, Registers,
    cmd::{Command, IDENTIFY_LEN, cns},
    cqe::{CQE_SIZE, Completion, Status},
    ctrl::{self, AdminQueues},
    identify::{self, IdController, IdNamespace, IdentifyError},
    io::granted_queues,
    regs::{self, Cap, Cc, Csts, Version},
    ring::{CqRing, SqRing},
};

use crate::{
    dma::{self, BufId, DmaBuf, DmaError, DmaRegion, RegionAlign, SizeClass},
    pci::{self, BarError, Mmio, Reg},
    time::{self, Duration, Instant},
};

#[cfg(test)]
mod tests;
/// Test hook (the test entry point, before any test runs): what the boot probe left in the controller.
#[cfg(test)]
pub(crate) use tests::snapshot_after_boot;

/// PCI class, subclass and programming interface of an NVMe controller (mass storage, NVM, NVM Express).
pub const NVME_CLASS: (u8, u8, u8) = (0x01, 0x08, 0x02);

/// Entries of the admin submission and completion queues: one command is in flight at a time, so the queues never
/// fill; 32 × 64 B fits the first page of the admin region, 32 × 16 B the second.
pub const ADMIN_ENTRIES: u32 = 32;
/// Offset of the completion queue in the admin region (each queue starts on its own 4 KiB page: ASQ and ACQ must be
/// page aligned).
const ACQ_OFFSET: usize = regs::PAGE_SIZE as usize;
/// Bytes of the admin region.
const ADMIN_REGION_LEN: usize = 2 * regs::PAGE_SIZE as usize;

/// How long an admin command may take (QEMU answers Identify in microseconds; generous for TCG).
pub const ADMIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounds of the shutdown wait (Linux `nvme_wait_ready`'s shutdown: the RTD3 entry latency, clamped to 5..=60 s).
const SHUTDOWN_MIN: Duration = Duration::from_secs(5);
const SHUTDOWN_MAX: Duration = Duration::from_secs(60);
/// Spins between CSTS checks while a command is pending (an MMIO read is a VM exit: rare enough not to slow the
/// poll, often enough to see CSTS.CFS within microseconds instead of at the timeout).
const CSTS_CHECK_SPINS: u32 = 1024;
/// Most the boot probe may wait in total (every reset, enable, command and shutdown wait is cut at this budget), so a
/// hung controller delays the network server by at most this much plus [`TEARDOWN_GRACE`]. Logged when hit.
pub const BOOT_PROBE_BUDGET: Duration = Duration::from_secs(10);
/// What a teardown still gets for its shutdown and reset once its budget ran out (QEMU resets synchronously; a
/// controller that needs longer is left reset-pending and its admin region leaked).
const TEARDOWN_GRACE: Duration = Duration::from_secs(1);

/// The namespace the driver uses.
pub const NSID: u32 = 1;

/// Why the driver failed or refused an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvmeError {
    /// `init`: no function of class 01.08.02 was enumerated.
    NoDevice,
    /// `init`: a `Controller` already exists (drop it first). One given to `mem::forget` keeps the claim forever.
    AlreadyClaimed,
    /// `init`: mapping BAR0 failed.
    Bar(BarError),
    /// `init`: BAR0 is too small for the registers and the admin doorbells.
    BarTooSmall(u64),
    /// A controller sequence (CAP check, reset, enable) failed.
    Init(InitError),
    /// DMA memory for the admin queues or an Identify buffer (`Exhausted`/`OutOfMemory`: retry later).
    Dma(DmaError),
    /// An Identify data structure failed its checks.
    Identify(IdentifyError),
    /// The active namespace list lacks [`NSID`].
    NoNamespace,
    /// A command completed with an error status.
    Command { opcode: u8, status: Status },
    /// A command did not complete within its timeout (CSTS as read then): the controller is now `Broken`.
    Timeout { opcode: u8, csts: Csts },
    /// CSTS.CFS set while a command was pending: the controller is now `Broken`.
    Fatal(Csts),
    /// The controller broke the queue protocol (a device bug): the controller is now `Broken`.
    Protocol(&'static str),
    /// An earlier timeout, fatal status or protocol error made the controller unusable: drop it.
    Broken,
    /// `shutdown`: the controller was not ready (failed or broken by CFS), so no shutdown notification was sent; it
    /// was still reset.
    NotReady,
    /// `shutdown`: the controller was already torn down.
    TornDown,
    /// A DMA buffer is not 4 KiB aligned (PRP1 alone must describe it): a pool bug.
    Misaligned(u64),
    /// A driver parameter out of what the controller or the command allows (e.g. a queue size or count): a caller bug.
    Config(&'static str),
}

/// One instance at a time. Set by `init`, cleared when the `Controller` (or a failed init) is gone.
static CLAIMED: AtomicBool = AtomicBool::new(false);

/// Holds `CLAIMED`; releases it on drop.
struct Claim(());

impl Claim {
    fn take() -> Result<Claim, NvmeError> {
        CLAIMED
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| NvmeError::AlreadyClaimed)?;
        Ok(Claim(()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Release: the reset and the frees before it happen before a new `init` takes the claim.
        CLAIMED.store(false, Ordering::Release);
    }
}

/// BAR0 as `nvme_core`'s register access: 32-bit volatile accesses (QEMU logs narrower ones as undefined).
#[derive(Clone, Copy)]
struct Bar0(&'static Mmio);

impl Registers for Bar0 {
    fn read32(&self, offset: u32) -> u32 {
        self.0.read_u32(u64::from(offset))
    }

    fn write32(&self, offset: u32, value: u32) {
        self.0.write_u32(u64::from(offset), value)
    }
}

/// When a wait of `timeout` starting now ends: no later than `limit` (the boot probe's budget), if any.
fn end_of(timeout: Duration, limit: Option<Instant>) -> Instant {
    let end = time::now() + timeout;
    limit.map_or(end, |l| end.min(l))
}

/// A wait for `nvme_core::ctrl`: spins once, `false` once `timeout` (from the first call's creation) or `limit` has
/// passed.
fn deadline(timeout: Duration, limit: Option<Instant>) -> impl FnMut() -> bool {
    let end = end_of(timeout, limit);
    move || {
        core::hint::spin_loop();
        time::now() < end
    }
}

/// The ready timeout CAP.TO gives (500 ms units). Not below 500 ms: a controller reporting 0 still gets a bound that
/// works under TCG.
fn ready_timeout(cap: Cap) -> Duration {
    Duration::from_millis(cap.ready_timeout_ms().max(500))
}

/// What `Controller::shutdown` saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShutdownReport {
    /// CSTS once the shutdown completed (SHST = 10b), before the reset.
    pub csts: Csts,
    /// Microseconds from CC.SHN = 01b to CSTS.SHST = 10b.
    pub shutdown_us: u64,
}

/// The admin queue pair and everything teardown needs. Dropping it shuts the controller down, resets it and frees
/// (or leaks) the admin region, then releases the claim.
struct Admin {
    pci: &'static pci::Device,
    regs: Bar0,
    cap: Cap,
    /// `None` only once teardown freed or leaked it.
    region: Option<DmaRegion>,
    sq: SqRing,
    cq: CqRing,
    sq_doorbell: Reg<u32>,
    cq_doorbell: Reg<u32>,
    /// Every wait ends by then (the boot probe's budget); `None` outside the boot probe.
    limit: Option<Instant>,
    /// Memory decode was on when `init` found the function: teardown turns it off again otherwise.
    memory_was_on: bool,
    next_cid: u16,
    /// The command posted and not yet completed.
    in_flight: Option<(u16, u8)>,
    /// The Identify buffer of a command that broke the controller (the device may still write it): given back only
    /// after a confirmed reset, leaked otherwise.
    lent: Option<BufId>,
    broken: bool,
    /// Bus mastering was enabled: the region is freed only after a confirmed reset.
    bus_master: bool,
    /// CC.EN was written 1 (the shutdown notification is only sent to an enabled controller).
    enabled: bool,
    shutdown_timeout: Duration,
    torn_down: bool,
    /// I/O queues given back by their cores (`Controller::retire`): freed after the confirmed reset, leaked otherwise.
    retired: Vec<io::IoQueue>,
    /// Dropped last: the next `init` may start only after this one's reset and frees.
    _claim: Claim,
}

impl Admin {
    fn region(&self) -> Result<&DmaRegion, NvmeError> {
        self.region.as_ref().ok_or(NvmeError::Broken)
    }

    /// Writes `cmd` (with a fresh command identifier) at the submission tail and advances the tail, without the
    /// doorbell. Returns the command identifier. The tail moves only once the slot is written; an error after that
    /// cannot happen, and every error before it leaves the queue as it was.
    fn post(&mut self, cmd: Command) -> Result<u16, NvmeError> {
        if self.broken {
            return Err(NvmeError::Broken);
        }
        if self.in_flight.is_some() {
            return Err(NvmeError::Protocol("an admin command is already in flight"));
        }
        if self.sq.is_full() {
            return Err(NvmeError::Protocol("admin submission queue full"));
        }
        let slot = self.sq.tail();
        let entry = self
            .region()?
            .ptr_at::<[u32; 16]>(usize::from(slot) * size_of::<[u32; 16]>())
            .ok_or(NvmeError::Protocol("submission slot outside the admin region"))?;
        let cid = self.next_cid;
        // SAFETY: `ptr_at` checked the entry lies inside the admin region, which this `Admin` owns and keeps alive;
        // the controller only reads submission entries, and only those before the tail we publish below, so nothing
        // else writes this slot (it is past the tail until the doorbell).
        unsafe { entry.write_volatile(cmd.with_cid(cid).dw) };
        if self.sq.push() != Ok(slot) {
            // Checked `is_full` above and nothing moved the tail since: unreachable, but never trust the queue then.
            self.broken = true;
            return Err(NvmeError::Protocol("admin submission tail moved"));
        }
        self.next_cid = cid.wrapping_add(1);
        self.in_flight = Some((cid, cmd.opcode()));
        Ok(cid)
    }

    /// Publishes every posted entry: the tail doorbell, after a release fence (the entry's stores are ordered before
    /// the doorbell's on x86 anyway; the fence keeps the compiler from moving them).
    fn ring(&self) {
        fence(Ordering::Release);
        self.sq_doorbell.write(u32::from(self.sq.tail()));
    }

    /// Polls for the completion of the command in flight, up to `timeout`. On a completion: consumes it, writes the
    /// head doorbell and checks it (queue 0, our identifier, a valid SQ head). A timeout, CSTS.CFS or a protocol
    /// violation makes the controller `Broken` (the command may still run: its memory must not be reused).
    fn wait(&mut self, timeout: Duration) -> Result<Completion, NvmeError> {
        let result = self.poll_completion(timeout);
        // Every failure (timeout, CFS, protocol, an unexpected internal state) may leave a command with the
        // controller: `identify` leaks its buffer exactly when `broken` is set.
        if result.is_err() {
            self.broken = true;
        }
        result
    }

    fn poll_completion(&mut self, timeout: Duration) -> Result<Completion, NvmeError> {
        let (cid, opcode) = self.in_flight.ok_or(NvmeError::Protocol("no admin command in flight"))?;
        let end = end_of(timeout, self.limit);
        let mut spins = 0u32;
        loop {
            let at = usize::from(self.cq.head()) * CQE_SIZE;
            let entry = self.region()?.ptr_at::<[u32; 4]>(ACQ_OFFSET + at).ok_or(NvmeError::Broken)?;
            // SAFETY: `ptr_at` checked the entry is inside the admin region (owned, alive). The controller writes it
            // by DMA; we only read it, volatile, with no reference to it.
            let dw3 = unsafe { entry.cast::<u32>().add(3).read_volatile() };
            if self.cq.is_new(dw3) {
                // The rest of the entry was written before its phase tag (the controller writes the whole entry;
                // on x86 loads are not reordered with older loads, the fence keeps the compiler in order too).
                fence(Ordering::Acquire);
                // SAFETY: as above.
                let dw = unsafe { entry.read_volatile() };
                let c = Completion::from_dwords([dw[0], dw[1], dw[2], dw3]);
                let head = self.cq.advance();
                self.cq_doorbell.write(u32::from(head));
                self.in_flight = None;
                return self.check(c, cid);
            }
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(CSTS_CHECK_SPINS) || time::now() >= end {
                let csts = ctrl::read_csts(&self.regs);
                if csts.fatal() || csts.is_all_ones() {
                    return Err(NvmeError::Fatal(csts));
                }
                if time::now() >= end {
                    return Err(NvmeError::Timeout { opcode, csts });
                }
            }
            core::hint::spin_loop();
        }
    }

    fn check(&mut self, c: Completion, cid: u16) -> Result<Completion, NvmeError> {
        let error = if c.sq_id != 0 {
            Some("completion for another submission queue")
        } else if c.cid != cid {
            Some("completion for a command identifier not in flight")
        } else if self.sq.set_head(c.sq_head).is_err() {
            Some("completion with an SQ head outside the submitted range")
        } else {
            None
        };
        match error {
            Some(e) => {
                self.broken = true;
                Err(NvmeError::Protocol(e))
            }
            None => Ok(c),
        }
    }

    /// Posts `cmd`, rings, waits. `Command` if it completed with an error status.
    fn execute(&mut self, cmd: Command, timeout: Duration) -> Result<Completion, NvmeError> {
        self.post(cmd)?;
        self.ring();
        let c = self.wait(timeout)?;
        if c.status.is_success() { Ok(c) } else { Err(NvmeError::Command { opcode: cmd.opcode(), status: c.status }) }
    }

    /// Identify `cns` for `nsid` into a lent 4 KiB buffer; `parse` gets the data once the command completed
    /// successfully.
    fn identify<R>(&mut self, cns: u8, nsid: u32, parse: impl FnOnce(&[u8]) -> R) -> Result<R, NvmeError> {
        if self.broken {
            return Err(NvmeError::Broken);
        }
        let buf = dma::alloc(SizeClass::Block).map_err(NvmeError::Dma)?;
        // PRP1 alone describes the data only if it is one whole page (`buf` is dropped, unlent, on these errors).
        if !buf.phys().is_aligned(regs::PAGE_SIZE) || buf.len() < IDENTIFY_LEN {
            return Err(NvmeError::Misaligned(buf.phys().as_u64()));
        }
        // Lent: the controller writes it, so no CPU handle exists until the command completed.
        let (phys, id) = buf.into_raw();
        let result = self.execute(Command::identify(cns, nsid, phys.as_u64()), ADMIN_TIMEOUT);
        if self.broken {
            // Timed out, fatal or a protocol error: the controller may still write the buffer. Keep it lent until a
            // confirmed reset (`teardown`).
            self.lent = Some(id);
            return Err(result.err().unwrap_or(NvmeError::Broken));
        }
        // SAFETY: `id` came from the `into_raw` above and is rebuilt only here; the command completed (successfully
        // or with an error status), so the controller is done with the buffer.
        let buf = unsafe { DmaBuf::from_raw(id) };
        result?;
        Ok(parse(&buf.as_bytes()[..IDENTIFY_LEN]))
    }

    /// Shutdown (if the controller is ready), reset, bus mastering off, then frees the admin region if the reset was
    /// confirmed or no DMA was ever allowed (leaks it otherwise), and turns memory decode off if `init` found it off.
    /// Runs once (`TornDown` afterwards); logs a failed shutdown or reset. Returns the shutdown's report, `NotReady`
    /// if none was sent.
    fn teardown(&mut self) -> Result<ShutdownReport, NvmeError> {
        if core::mem::replace(&mut self.torn_down, true) {
            return Err(NvmeError::TornDown);
        }
        // A spent budget still leaves a short grace for the shutdown and the reset.
        if let Some(limit) = self.limit {
            self.limit = Some(limit.max(time::now() + TEARDOWN_GRACE));
        }
        let mut report = Err(NvmeError::NotReady);
        if self.enabled && ctrl::read_csts(&self.regs).ready() {
            let start = time::now();
            report = ctrl::shutdown(&self.regs, deadline(self.shutdown_timeout, self.limit))
                .map(|()| ShutdownReport {
                    csts: ctrl::read_csts(&self.regs),
                    shutdown_us: (time::now() - start).as_micros() as u64,
                })
                .map_err(NvmeError::Init);
            if let Err(e) = report {
                warn!("nvme {}: shutdown: {e:?}", self.pci.bdf());
            }
        }
        let reset = ctrl::disable(&self.regs, deadline(ready_timeout(self.cap), self.limit));
        // Test hook: QEMU always confirms a reset, so a test asks for an unconfirmed one (after the real reset ran).
        #[cfg(test)]
        let reset = if tests::FAIL_NEXT_RESET.swap(false, Ordering::Relaxed) {
            Err(InitError::DisableTimeout(ctrl::read_csts(&self.regs)))
        } else {
            reset
        };
        // After a failed reset too: stop new DMA even if the memory must stay leaked.
        self.pci.disable_bus_master();
        // Undo the decode `init` turned on (the BAR mapping stays: the next `init` turns decode on again).
        if !self.memory_was_on {
            // SAFETY: clears memory decode only; nothing uses BAR0 after teardown (the claim is still held).
            unsafe { self.pci.update_command(0, pci_crate::command::MEMORY_SPACE) };
        }
        let bdf = self.pci.bdf();
        let retired = core::mem::take(&mut self.retired);
        match (&reset, self.region.take()) {
            (Ok(()), region) => {
                drop(region);
                if let Some(id) = self.lent.take() {
                    // SAFETY: `id` was lent by `identify` and never rebuilt (`lent` is taken once); the confirmed
                    // reset means the controller no longer accesses host memory.
                    drop(unsafe { DmaBuf::from_raw(id) });
                }
                // SAFETY: the confirmed reset: the controller no longer accesses any queue or data page.
                retired.into_iter().for_each(|q| unsafe { q.release() });
            }
            // The controller never had bus mastering: it cannot have written the region.
            (Err(e), region) if !self.bus_master => {
                warn!("nvme {bdf}: reset failed ({})", e.as_str());
                drop(region);
                // SAFETY: without bus mastering the controller never reached any queue or page.
                retired.into_iter().for_each(|q| unsafe { q.release() });
            }
            (Err(e), region) => {
                warn!("nvme {bdf}: reset failed ({}); leaking the admin and I/O queues", e.as_str());
                if let Some(region) = region {
                    region.leak();
                }
                retired.into_iter().for_each(|q| q.leak());
            }
        }
        reset.map_err(NvmeError::Init)?;
        report
    }
}

impl Drop for Admin {
    fn drop(&mut self) {
        // `teardown` logs what failed; a drop has no one to report to.
        let _ = self.teardown();
    }
}

/// The namespace the driver uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Namespace {
    pub nsid: u32,
    pub id: IdNamespace,
}

/// A live NVMe controller: enabled, its admin queues set up, identified (module docs). `Send`, not `Sync`: one core
/// drives it at a time.
pub struct Controller {
    admin: Admin,
    version: Version,
    identity: IdController,
    namespace: Namespace,
    active: u32,
}

/// Brings up the first NVMe controller (module docs). Needs the DMA pools (`dma::init`); runs on any core.
pub fn init() -> Result<Controller, NvmeError> {
    let device = pci::devices().iter().find(|d| d.class() == NVME_CLASS).ok_or(NvmeError::NoDevice)?;
    Controller::new(device, None)
}

impl Admin {
    /// Claims the controller, maps BAR0, checks CAP, allocates the admin region, resets the controller and programs
    /// the admin queues, with bus mastering off. From the moment it exists, dropping it undoes all of that.
    fn new(device: &'static pci::Device, limit: Option<Instant>) -> Result<Admin, NvmeError> {
        let claim = Claim::take()?;
        let bar = device.map_bar(0).map_err(NvmeError::Bar)?;
        let memory_was_on = device.command() & pci_crate::command::MEMORY_SPACE != 0;
        device.enable_memory();
        // No DMA until the admin queues are ours (whatever the firmware's driver set up may still be running), so a
        // failure before `enable_bus_master` can free what it allocated.
        device.disable_bus_master();
        let restore = |e: NvmeError| {
            if !memory_was_on {
                // SAFETY: clears memory decode only, which this function turned on; nothing else uses BAR0 (claim).
                unsafe { device.update_command(0, pci_crate::command::MEMORY_SPACE) };
            }
            e
        };
        let regs = Bar0(bar);
        let cap = ctrl::read_cap(&regs);
        ctrl::check_cap(cap).map_err(|e| restore(NvmeError::Init(e)))?;
        let doorbells = (
            bar.reg::<u32>(cap.sq_tail_doorbell(0)).ok_or_else(|| restore(NvmeError::BarTooSmall(bar.len())))?,
            bar.reg::<u32>(cap.cq_head_doorbell(0)).ok_or_else(|| restore(NvmeError::BarTooSmall(bar.len())))?,
        );
        // The admin queues are not bound by MQES (AQA has its own 4096 limit), but never ask a controller for more
        // than it says a queue may hold. `check_cap` refused MQES 0, so this is at least 2.
        let entries = ADMIN_ENTRIES.min(cap.max_queue_entries());
        let sq = SqRing::new(entries).ok_or_else(|| restore(NvmeError::Init(InitError::AdminQueueSize)))?;
        let cq = CqRing::new(entries).ok_or_else(|| restore(NvmeError::Init(InitError::AdminQueueSize)))?;
        let region = DmaRegion::new(ADMIN_REGION_LEN, RegionAlign::Page).map_err(|e| restore(NvmeError::Dma(e)))?;
        let queues = AdminQueues {
            sq_phys: region.phys().as_u64(),
            sq_entries: entries,
            cq_phys: region.phys().as_u64() + ACQ_OFFSET as u64,
            cq_entries: entries,
        };
        let admin = Admin {
            pci: device,
            regs,
            cap,
            region: Some(region),
            sq,
            cq,
            sq_doorbell: doorbells.0,
            cq_doorbell: doorbells.1,
            limit,
            memory_was_on,
            next_cid: 0,
            in_flight: None,
            lent: None,
            broken: false,
            bus_master: false,
            enabled: false,
            shutdown_timeout: SHUTDOWN_MIN,
            torn_down: false,
            retired: Vec::new(),
            _claim: claim,
        };
        // From here, every error drops `admin`: reset, bus mastering off, decode as found, region freed or leaked,
        // claim released.
        ctrl::disable(&admin.regs, deadline(ready_timeout(cap), limit)).map_err(NvmeError::Init)?;
        ctrl::configure_admin(&admin.regs, queues).map_err(NvmeError::Init)?;
        Ok(admin)
    }
}

impl Controller {
    fn new(device: &'static pci::Device, limit: Option<Instant>) -> Result<Controller, NvmeError> {
        let start = time::now();
        let mut admin = Admin::new(device, limit)?;
        let (regs, cap) = (admin.regs, admin.cap);
        let version = Version(regs.read32(regs::VS));
        admin.bus_master = true;
        // SAFETY: the only DMA addresses the controller has are ASQ and ACQ, inside the admin region `admin` owns
        // and frees only after a confirmed reset (or leaks); Identify buffers are lent (`into_raw`) while it may
        // write them. `Admin::new` reset the controller, so nothing the firmware programmed is live.
        unsafe { device.enable_bus_master() };
        admin.enabled = true;
        ctrl::enable(&regs, Cc::DRIVER, deadline(ready_timeout(cap), limit)).map_err(NvmeError::Init)?;

        let identity = admin.identify(cns::CONTROLLER, 0, IdController::parse)?.map_err(NvmeError::Identify)?;
        admin.shutdown_timeout = Duration::from_micros(u64::from(identity.rtd3e)).clamp(SHUTDOWN_MIN, SHUTDOWN_MAX);
        let (active, has_nsid) = admin
            .identify(cns::ACTIVE_NAMESPACES, 0, |b| {
                identify::active_namespaces(b)
                    .map(|ids| ids.fold((0u32, false), |(n, has), id| (n + 1, has || id == NSID)))
            })?
            .map_err(NvmeError::Identify)?;
        if !has_nsid {
            return Err(NvmeError::NoNamespace);
        }
        let ns = admin.identify(cns::NAMESPACE, NSID, IdNamespace::parse)?.map_err(NvmeError::Identify)?;
        let c = Controller { admin, version, identity, namespace: Namespace { nsid: NSID, id: ns }, active };
        info!(
            "nvme {}: {}, serial {}, firmware {}, NVMe {}, VID {:#06x}, MQES {}, DSTRD {}, MDTS {}, {} of NN {} \
             namespaces active; namespace {}: {} blocks of {} B ({} MiB); up in {} us",
            device.bdf(),
            c.identity.model,
            c.identity.serial,
            c.identity.firmware,
            c.version,
            c.identity.vid,
            cap.max_queue_entries(),
            cap.dstrd(),
            c.identity.mdts,
            c.active,
            c.identity.nn,
            NSID,
            ns.nsze,
            ns.block_size(),
            ns.bytes() >> 20,
            (time::now() - start).as_micros()
        );
        Ok(c)
    }

    /// Identify Controller, as checked at init.
    pub fn identity(&self) -> &IdController {
        &self.identity
    }

    /// Namespace [`NSID`], as checked at init.
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// Namespaces in the active list at init.
    pub fn active_namespaces(&self) -> u32 {
        self.active
    }

    pub fn cap(&self) -> Cap {
        self.admin.cap
    }

    /// VS as read at init.
    pub fn version(&self) -> Version {
        self.version
    }

    /// CSTS now.
    pub fn csts(&self) -> Csts {
        ctrl::read_csts(&self.admin.regs)
    }

    pub fn pci(&self) -> &'static pci::Device {
        self.admin.pci
    }

    /// Normal shutdown, then reset (module docs); reports what the shutdown saw. Dropping the controller does the
    /// same and logs a failure instead.
    pub fn shutdown(mut self) -> Result<ShutdownReport, NvmeError> {
        self.admin.teardown()
    }

    /// Whether an earlier timeout, fatal status or protocol error made the admin queue unusable.
    pub fn is_broken(&self) -> bool {
        self.admin.broken
    }

    /// Ends the boot probe's budget: later waits get their own timeouts again.
    pub(crate) fn clear_limit(&mut self) {
        self.admin.limit = None;
    }

    /// BAR0, for the I/O queues' doorbells and CSTS checks.
    fn regs(&self) -> Bar0 {
        self.admin.regs
    }

    /// Set Features Number of Queues (NVMe Base 2.0, 5.27.1.5), before any I/O queue exists: asks for `wanted` I/O
    /// submission and completion queues and returns how many pairs may be created (the smallest of `wanted` and the
    /// granted NSQA + 1 and NCQA + 1 from DW0). QEMU refuses it once a queue was created (Command Sequence Error).
    pub fn set_queue_count(&mut self, wanted: u32) -> Result<u32, NvmeError> {
        let cmd =
            Command::set_queue_count(wanted, wanted).ok_or(NvmeError::Config("I/O queue count out of 1..=65535"))?;
        let c = self.admin.execute(cmd, ADMIN_TIMEOUT)?;
        let (sq, cq) = granted_queues(c.result);
        Ok(wanted.min(sq).min(cq))
    }

    /// Creates I/O completion queue `qid` at `cq_phys`, then I/O submission queue `qid` at `sq_phys` feeding it (NVMe
    /// Base 2.0, 5.4, 5.5: a submission queue names an existing completion queue), each of `entries` (2..=MQES + 1),
    /// polled (IEN = 0). If the submission queue is refused, deletes the completion queue again.
    ///
    /// # Safety
    ///
    /// Both addresses are page-aligned, physically contiguous memory of `entries` entries that the caller owns and
    /// keeps alive, unread and unwritten by the CPU except through raw volatile access, until the queues are deleted
    /// and the controller reset (or forever, leaked): the controller reads the submission queue and writes the
    /// completion queue by DMA.
    pub unsafe fn create_queue_pair(
        &mut self,
        qid: u16,
        entries: u32,
        sq_phys: u64,
        cq_phys: u64,
    ) -> Result<(), NvmeError> {
        if entries > self.admin.cap.max_queue_entries() {
            return Err(NvmeError::Config("I/O queue larger than CAP.MQES + 1"));
        }
        let cq = Command::create_io_cq(qid, entries, cq_phys).ok_or(NvmeError::Config("I/O completion queue"))?;
        let sq = Command::create_io_sq(qid, entries, sq_phys, qid).ok_or(NvmeError::Config("I/O submission queue"))?;
        self.admin.execute(cq, ADMIN_TIMEOUT)?;
        if let Err(e) = self.admin.execute(sq, ADMIN_TIMEOUT) {
            if let Err(d) = self.admin.execute(Command::delete_io_cq(qid), ADMIN_TIMEOUT) {
                warn!("nvme: deleting I/O completion queue {qid} after a refused submission queue: {d:?}");
            }
            return Err(e);
        }
        Ok(())
    }

    /// Deletes I/O submission queue `qid`, then its completion queue (NVMe Base 2.0, 5.6, 5.7: the controller aborts
    /// the submission queue's outstanding commands; a completion queue is deleted only once no submission queue uses
    /// it). Stops at the first failure. The queues' memory stays the caller's to retire ([`retire`](Self::retire)).
    pub fn delete_queue_pair(&mut self, qid: u16) -> Result<(), NvmeError> {
        self.admin.execute(Command::delete_io_sq(qid), ADMIN_TIMEOUT)?;
        self.admin.execute(Command::delete_io_cq(qid), ADMIN_TIMEOUT)?;
        Ok(())
    }

    /// Takes an I/O queue back for teardown: its memory (rings, pages of commands in flight, PRP lists) is freed after
    /// the controller's confirmed reset and leaked otherwise (module docs).
    pub fn retire(&mut self, queue: io::IoQueue) {
        self.admin.retired.push(queue);
    }
}

/// Boot: brings the controller up (which logs its identity) and hands it to [`storage::start`], which gives every
/// core its I/O queue pair and keeps the controller. A missing or failing controller, or a failed queue setup, is
/// logged, never fatal: the network server does not need it. Every wait is cut at [`BOOT_PROBE_BUDGET`] (plus
/// [`TEARDOWN_GRACE`] for a teardown after a failure; the cross-core calls of the queue setup have their own
/// `CALL_TIMEOUT`), so a hung controller delays the boot by about 11 s at most; hitting the budget is logged.
pub fn probe_at_boot() {
    let Some(device) = pci::devices().iter().find(|d| d.class() == NVME_CLASS) else {
        info!("nvme: no controller");
        return;
    };
    let limit = time::now() + BOOT_PROBE_BUDGET;
    match Controller::new(device, Some(limit)) {
        Ok(c) => {
            if let Err(e) = storage::start(c) {
                warn!("nvme: no I/O queues: {e:?}");
            }
        }
        Err(e) => {
            warn!("nvme: not available: {e:?}");
        }
    }
    if time::now() >= limit {
        warn!("nvme: the boot probe hit its {} s budget", BOOT_PROBE_BUDGET.as_secs());
    }
}
