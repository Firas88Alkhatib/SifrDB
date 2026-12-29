//! Setting up and tearing down the per-core I/O queues (roadmap 5.2): the control path around [`io`](super::io).
//!
//! [`start`] takes an identified [`Controller`] and, on the calling core (the BSP at boot):
//!
//! 1. asks for one I/O queue pair per core with Set Features Number of Queues and uses what was granted (cores past
//!    that get none, logged);
//! 2. splits the namespace into one [`LbaRange`] per queue pair (`nvme_core::io`, 1 MiB aligned);
//! 3. for each core `c` with a pair: the core builds its [`IoQueue`] (rings from the frame allocator, bookkeeping on
//!    its heap; `run_on`), the controller creates completion queue `c + 1` and then submission queue `c + 1` on it,
//!    and the core installs the queue as its storage device poll (`run_on`). A core whose setup fails gets no queue;
//!    the queue's memory goes to the controller ([`Controller::retire`]) when the controller may have seen it;
//! 4. keeps the controller in [`STORAGE`] and marks the instance live ([`io::LIVE_INSTANCE`]).
//!
//! [`stop`] undoes it: every core takes its queue off (waiting up to `DRAIN_TIMEOUT` for its commands), the
//! controller deletes each submission queue and then its completion queue, the queues are retired, and the
//! controller is shut down and reset; its teardown frees the queues' memory after a confirmed reset (or leaks it).
//!
//! Every admin command is bounded (`ADMIN_TIMEOUT`, and the boot probe's budget at boot); every cross-core call by
//! `CALL_TIMEOUT`. A queue whose core did not answer stays where it is: it cannot ring the next controller's doorbells
//! (`LIVE_INSTANCE`), and its memory is never freed.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use nvme_core::io::{LbaRange, max_blocks};
use spin::Mutex;

pub use super::group::flush_shared;
use super::{
    Controller, NvmeError, ShutdownReport,
    io::{self, IO_ENTRIES, IoQueue, QueueCell, QueueSpec},
};
use crate::{
    cpu::{cpu_count, smp::call::CallError},
    run_on,
};

/// The controller while its queues are set up, with what `stop` needs.
struct Storage {
    controller: Controller,
    /// Bit `c`: core `c` has its queue (qid `c + 1`).
    installed: u64,
    instance: u32,
}

/// Where the storage is. The lock is held only to read or change this, never across a cross-core call.
#[expect(clippy::large_enum_variant, reason = "one static, never moved on a hot path")]
enum State {
    Idle,
    /// `start` or `stop` is running (without the lock).
    Busy,
    Running(Storage),
}

/// The live storage (one controller), if any.
static STORAGE: Mutex<State> = Mutex::new(State::Idle);
/// The next storage instance (never 0: `LIVE_INSTANCE` 0 means none).
static NEXT_INSTANCE: AtomicU32 = AtomicU32::new(1);

/// Whether the running controller reports a volatile write cache (Identify Controller VWC bit 0): a completed write is
/// durable only after a Flush. Set by `start` before any queue is installed.
static VOLATILE_CACHE: AtomicBool = AtomicBool::new(true);

/// Whether writes need a Flush to be durable (module docs, `VOLATILE_CACHE`); `true` when unknown (no storage).
pub fn volatile_cache() -> bool {
    VOLATILE_CACHE.load(Ordering::Relaxed)
}

/// Most cores that get a queue pair: `installed` is a 64-bit mask (QEMU's default is 64 pairs too).
pub const MAX_QUEUE_PAIRS: usize = 64;

/// What [`start`] set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Started {
    /// Cores with a queue pair.
    pub queues: u32,
    /// Entries per queue.
    pub entries: u32,
    /// Blocks per core's range.
    pub range_blocks: u64,
}

/// Sets up an I/O queue pair on every core (module docs) and keeps `controller`. Fails (shutting the controller down)
/// if storage is already running (or starting, or stopping: `AlreadyClaimed`), no queue could be created, or the
/// namespace is too small for 1 MiB per core.
pub fn start(controller: Controller) -> Result<Started, NvmeError> {
    {
        let mut state = STORAGE.lock();
        if !matches!(*state, State::Idle) {
            return Err(NvmeError::AlreadyClaimed);
        }
        *state = State::Busy;
    }
    // Only this call leaves `Busy`, so nothing else changes the state meanwhile.
    let (result, next) = match start_unlocked(controller) {
        Ok((started, storage)) => (Ok(started), State::Running(storage)),
        Err(e) => (Err(e), State::Idle),
    };
    *STORAGE.lock() = next;
    result
}

/// `start` after it claimed the state (`Busy`).
fn start_unlocked(mut controller: Controller) -> Result<(Started, Storage), NvmeError> {
    let cores = cpu_count().min(MAX_QUEUE_PAIRS) as u32;
    let pairs = controller.set_queue_count(cores)?;
    let cap = controller.cap();
    let entries = IO_ENTRIES.min(cap.max_queue_entries());
    let ns = controller.namespace().id;
    let per_command = max_blocks(controller.identity().max_transfer(nvme_core::prp::PAGE), ns.lbads);
    let Some(first) = LbaRange::of(ns.nsze, ns.lbads, pairs, 0) else {
        return Err(NvmeError::Config("namespace smaller than 1 MiB per core"));
    };
    VOLATILE_CACHE.store(controller.identity().vwc & 1 != 0, Ordering::Relaxed);
    let instance = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
    // Every core gets its queue after this through `run_on`, whose call handshake orders this store before its reads.
    io::LIVE_INSTANCE.store(instance, Ordering::Release);
    let mut installed = 0u64;
    for core in 0..pairs {
        let Some(range) = LbaRange::of(ns.nsze, ns.lbads, pairs, core) else { break };
        let spec = QueueSpec {
            qid: core as u16 + 1,
            entries,
            range,
            nsid: controller.namespace().nsid,
            lbads: ns.lbads,
            max_blocks: per_command,
            regs: controller.regs(),
            cap,
            instance,
        };
        match start_on(&mut controller, core as usize, &spec) {
            Ok(()) => installed |= 1 << core,
            Err(e) => {
                warn!("nvme: no I/O queue on CPU {core}: {e:?}");
            }
        }
        if controller.is_broken() {
            break;
        }
    }
    controller.clear_limit();
    if installed == 0 {
        io::LIVE_INSTANCE.store(0, Ordering::Release);
        return Err(NvmeError::Config("no I/O queue could be set up"));
    }
    let started = Started { queues: installed.count_ones(), entries, range_blocks: first.blocks };
    info!(
        "nvme: {} I/O queue pairs of {} entries (granted {pairs} of {cores}), {} MiB per core, up to {} KiB per command",
        started.queues,
        entries,
        (first.blocks << ns.lbads) >> 20,
        (u64::from(per_command) << ns.lbads) >> 10
    );
    Ok((started, Storage { controller, installed, instance }))
}

/// Why setting up one core's queue failed (logged).
#[derive(Clone, Copy, Debug)]
#[expect(dead_code, reason = "the fields are read through `Debug`, in the log")]
enum CoreError {
    Build(NvmeError),
    Call(CallError),
    Create(NvmeError),
    Install(io::InstallError),
}

/// Builds, creates and installs core `core`'s queue (module docs, step 3).
fn start_on(controller: &mut Controller, core: usize, spec: &QueueSpec) -> Result<(), CoreError> {
    fn build(spec: usize) -> u64 {
        // SAFETY: from `Box::into_raw` in `start_on`, which frees it only after this call ended (never after a
        // timeout, when this may still run): alive and unaliased by writes while this reads it.
        let spec = unsafe { &*(spec as *const QueueSpec) };
        match IoQueue::new(spec) {
            Ok(q) => Box::into_raw(io::cell(q)) as u64,
            Err(_) => 0,
        }
    }
    fn install(cell: usize) -> u64 {
        // SAFETY: from `Box::into_raw` in `start_on`, which hands it over for this call and takes it back only when
        // the result says it was refused.
        let cell = unsafe { Box::from_raw(cell as *mut QueueCell) };
        match io::install_here(cell) {
            Ok(()) => 0,
            Err((e, cell)) => {
                // Back to the caller: the same allocation, so `start_on`'s pointer stays valid.
                let _ = Box::into_raw(cell);
                match e {
                    io::InstallError::Occupied => 1,
                    io::InstallError::Reactor(r) => 2 + r as u64,
                }
            }
        }
    }
    // Boxed, not borrowed: after a timeout the core may still run `build` later, so the spec is leaked then.
    let spec_box = Box::into_raw(Box::new(*spec));
    let built = run_on(core, build, spec_box as usize);
    if !matches!(built, Err(CallError::Timeout(_))) {
        // SAFETY: from `Box::into_raw` above; the call ended (or never ran), so no core reads it any more.
        drop(unsafe { Box::from_raw(spec_box) });
    }
    // A timeout: the call slot is poisoned, and the queue the core may still build leaks.
    let raw = built.map_err(CoreError::Call)?;
    if raw == 0 {
        return Err(CoreError::Build(NvmeError::Dma(crate::dma::DmaError::OutOfMemory)));
    }
    // SAFETY: from `Box::into_raw` in `build`, which returned it and keeps no copy.
    let mut cell = unsafe { Box::from_raw(raw as *mut QueueCell) };
    let Some((sq_phys, cq_phys)) = cell.queue_mut().ring_phys() else {
        return Err(CoreError::Build(NvmeError::Broken));
    };
    // SAFETY: the rings are the queue's region (page aligned, zeroed, contiguous), which stays allocated until the
    // queue is released after a confirmed reset (retired) or leaked; the CPU reaches it only through `ptr_at`.
    if let Err(e) = unsafe { controller.create_queue_pair(spec.qid, spec.entries, sq_phys, cq_phys) } {
        // The controller may have seen the rings (a completion queue created, then deleted or not): only its reset
        // proves it is done with them.
        controller.retire(cell.into_inner());
        return Err(CoreError::Create(e));
    }
    // The box the owner core allocated goes back to it.
    let raw = Box::into_raw(cell);
    match run_on(core, install, raw as usize) {
        Ok(0) => Ok(()),
        Ok(code) => {
            // SAFETY: `install` refused the cell and gave the allocation back (`Box::into_raw`), keeping no copy.
            let cell = unsafe { Box::from_raw(raw) };
            undo(controller, spec.qid, cell.into_inner());
            Err(CoreError::Install(if code == 1 {
                io::InstallError::Occupied
            } else {
                io::InstallError::Reactor(reactor_error(code - 2))
            }))
        }
        Err(e) => {
            // A timeout: the core may still install it later. Then it runs there outside `installed` (`stop` does not
            // take it back) until the core goes down, harmlessly: its pair is real while this instance lives, so I/O
            // on it works; `stop` clears `LIVE_INSTANCE`, after which it never rings a doorbell again (the next
            // controller's queues have the same ids), only breaks; its memory is never freed (the device may still
            // use it until the reset, and nothing tells when the core installed it), and the next `start` finds that
            // core occupied. Any other error: the call never ran, the cell is ours.
            if !matches!(e, CallError::Timeout(_)) {
                // SAFETY: from `Box::into_raw` above; no core took it.
                let cell = unsafe { Box::from_raw(raw) };
                undo(controller, spec.qid, cell.into_inner());
            }
            Err(CoreError::Call(e))
        }
    }
}

fn reactor_error(code: u64) -> crate::reactor::DevicePollError {
    use crate::reactor::DevicePollError as E;
    match code {
        0 => E::NotReady,
        1 => E::Occupied,
        2 => E::InPoll,
        _ => E::NoDevice,
    }
}

/// Deletes a queue pair the controller created and retires its memory.
fn undo(controller: &mut Controller, qid: u16, queue: IoQueue) {
    if let Err(e) = controller.delete_queue_pair(qid) {
        warn!("nvme: deleting I/O queue pair {qid}: {e:?}");
    }
    controller.retire(queue);
}

/// Tears the storage down (module docs): every core's queue off, every pair deleted, the controller shut down and
/// reset. `TornDown` if none is running.
/// `Config` if storage is starting or stopping on another core.
pub fn stop() -> Result<ShutdownReport, NvmeError> {
    let Storage { mut controller, installed, instance } = {
        let mut state = STORAGE.lock();
        match core::mem::replace(&mut *state, State::Busy) {
            State::Running(storage) => storage,
            other => {
                let busy = matches!(other, State::Busy);
                *state = other;
                return Err(if busy {
                    NvmeError::Config("storage is starting or stopping")
                } else {
                    NvmeError::TornDown
                });
            }
        }
    };
    retire_all(&mut controller, installed, instance);
    let report = controller.shutdown();
    *STORAGE.lock() = State::Idle;
    report
}

/// `detach`'s answer when the core refused (`detach_here`'s `InPoll`): never a box address (aligned).
const DETACH_REFUSED: u64 = 1;

/// `stop` after it claimed the state: takes every queue back, deletes the pairs and retires the queues.
fn retire_all(controller: &mut Controller, installed: u64, instance: u32) {
    fn detach(_: usize) -> u64 {
        match io::detach_here() {
            Ok(None) => 0,
            Ok(Some(cell)) => Box::into_raw(cell) as u64,
            Err(_) => DETACH_REFUSED,
        }
    }
    let mut queues = alloc::vec::Vec::new();
    for core in (0..MAX_QUEUE_PAIRS).filter(|&c| installed & 1 << c != 0) {
        match run_on(core, detach, 0) {
            Ok(0) => {
                warn!("nvme: CPU {core} had no I/O queue to give back");
            }
            // Like a timeout below: the queue stays installed (and is never freed).
            Ok(DETACH_REFUSED) => {
                error!("nvme: CPU {core} was asked for its I/O queue from inside a device poll; it stays there");
            }
            // SAFETY: from `Box::into_raw` in `detach`, which keeps no copy.
            Ok(raw) => queues.push(unsafe { Box::from_raw(raw as *mut QueueCell) }.into_inner()),
            // The queue stays on that core: it can no longer publish (below) and is never freed.
            Err(e) => {
                error!("nvme: taking CPU {core}'s I/O queue back: {e}");
            }
        }
    }
    // From here no queue of this instance rings a doorbell.
    let _ = io::LIVE_INSTANCE.compare_exchange(instance, 0, Ordering::AcqRel, Ordering::Relaxed);
    for queue in queues {
        if let Err(e) = controller.delete_queue_pair(queue.qid()) {
            warn!("nvme: deleting I/O queue pair {}: {e:?}", queue.qid());
        }
        controller.retire(queue);
    }
}

/// Whether storage is running, and which cores have a queue (bit per core).
pub fn installed() -> Option<u64> {
    match &*STORAGE.lock() {
        State::Running(s) => Some(s.installed),
        _ => None,
    }
}

#[cfg(test)]
mod group_tests {
    use core::sync::atomic::Ordering;

    use super::{VOLATILE_CACHE, flush_shared};
    use crate::{drivers::nvme::group, reactor::block_on};

    /// Without a volatile write cache a completed write is durable: `flush_shared` returns `Ok` at once, joins nothing
    /// and submits no device flush (with one it would join, and without a running queue fail with `NoQueue`).
    #[test_case]
    fn group_without_a_volatile_cache_flush_shared_is_a_no_op() {
        let was = VOLATILE_CACHE.swap(false, Ordering::Relaxed);
        let (sub, stats) = (group::submitted(), group::stats());
        let r = block_on(flush_shared());
        let (sub_after, stats_after) = (group::submitted(), group::stats());
        VOLATILE_CACHE.store(was, Ordering::Relaxed);
        assert_eq!(r, Ok(()));
        assert_eq!(sub_after, sub, "a device flush was submitted without a volatile cache");
        assert_eq!(stats_after, stats, "the group was joined without a volatile cache");
    }
}
