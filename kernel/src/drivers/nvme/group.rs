//! One device flush shared by every core (roadmap 7.5b, ADR 0011): [`flush_shared`] is the kernel's only way to make
//! completed writes durable (log batches, table and manifest writes, superblocks).
//!
//! A Flush covers every command the namespace completed before its submission, on any queue (NVMe base specification,
//! Flush command). So a core whose writes completed joins the group's next flush instead of submitting its own
//! (`crates/flushgroup`: the protocol, its ordering rule and its loom models). With no flush in flight it leads: it
//! submits the flush on its own queue, and when it completes publishes the result to every client that waited for it
//! and wakes them (remote wakes through their cores' inboxes). Clients that joined while it was in flight wait for the
//! next one, which goes to one of them as its leader at once. A failed flush fails every client waiting for it; each
//! caller then handles it as it handled its own flush's error before (the log of a core stops acknowledging).
//!
//! # Clients
//!
//! Each core has [`CLIENTS_PER_CORE`] clients in the group: one per flush of that core in progress at a time (the
//! committer, the LSM flusher and compactor, a boot step's `block_on`); a flush takes a free one for its duration and
//! polls again on the next pass in the case (not reached today) that all are taken.
//!
//! # Liveness
//!
//! A flush leader's core must poll its queue for the flush to complete, and the other cores wait for it. A flush holds
//! a [`reactor::LoopHold`] while joined, so a `block_on` (the BSP's only way to run its tasks) does not return with one
//! of its core's flushes still joined. A joined flush future is never dropped: a leader that is dropped abandons its
//! flush (its waiters join again), a waiter that is dropped panics (it may have been named the next leader). The
//! kernel's tasks end only between flushes (their stop flags), so a core that stops never leaves the group without a
//! leader.
//!
//! # Without a volatile write cache
//!
//! A controller that reports no volatile write cache (Identify VWC) makes a completed write durable: no flush at all.

use core::{cell::Cell, future::poll_fn, task::Poll};

use flushgroup::{FlushGroup, Join, Next, Wake};
use nvme_core::{cmd::nvm, cqe::Status};

use super::{io::disk, storage};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    dma::DmaError,
    drivers::block::{BlockDevice, IoError},
    reactor::LoopHold,
};

/// Clients a core has in the group (module docs).
pub const CLIENTS_PER_CORE: usize = 4;
const CLIENTS: usize = MAX_CPUS * CLIENTS_PER_CORE;

/// The group: one state line and a line per client (64 KiB with 256 cores).
static GROUP: FlushGroup<CLIENTS> = FlushGroup::new();

/// A core's side of the group: which of its clients are in use, and its counters. Only its own core touches it.
#[repr(align(64))]
struct Local {
    busy: Cell<u8>,
    stats: Cell<GroupStats>,
}

struct Locals([Local; MAX_CPUS]);

// SAFETY: entry `c` is only touched on core `c` (`local()` indexes by the running core), and never from an interrupt
// handler (flushes run in tasks and `block_on`).
unsafe impl Sync for Locals {}

static LOCALS: Locals = Locals([const { Local { busy: Cell::new(0), stats: Cell::new(GroupStats::ZERO) } }; MAX_CPUS]);

const _: () = assert!(CLIENTS_PER_CORE <= u8::BITS as usize);

/// A core's group counters (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupStats {
    /// Flushes this core joined (each made something of this core durable), and device flushes it submitted as a
    /// leader. Over all cores, joins per led flush is the records' sharing of a host flush.
    pub joins: u64,
    pub led: u64,
    /// Joins that waited for another core's flush (released, not leading).
    pub carried: u64,
    /// Group flushes this core's flushes failed with (as leader or waiter).
    pub errors: u64,
}

impl GroupStats {
    const ZERO: GroupStats = GroupStats { joins: 0, led: 0, carried: 0, errors: 0 };
}

fn local() -> &'static Local {
    &LOCALS.0[get_cpu_id()]
}

fn count(f: impl FnOnce(&mut GroupStats)) {
    let l = local();
    let mut s = l.stats.get();
    f(&mut s);
    l.stats.set(s);
}

/// This core's counters.
pub fn stats() -> GroupStats {
    local().stats.get()
}

/// Clients that may be joined: every core's.
fn scan() -> usize {
    #[cfg(test)]
    {
        let once = SCAN_ONCE.swap(0, core::sync::atomic::Ordering::SeqCst);
        if once != 0 {
            return once;
        }
    }
    (cpu_count() * CLIENTS_PER_CORE).min(CLIENTS)
}

/// An [`IoError`] as the group's error code (the flush's own errors: a status, the queue gone or broken).
fn encode(e: IoError) -> u16 {
    match e {
        IoError::Status { status, .. } => 0x8000 | (status.0 & 0x7FFF),
        IoError::NoQueue => 1,
        IoError::Broken => 2,
        IoError::Buffers => 3,
        IoError::OutOfRange { .. } => 4,
        IoError::Dma(DmaError::NotReady) => 0x10,
        IoError::Dma(DmaError::Exhausted) => 0x11,
        IoError::Dma(DmaError::OutOfMemory) => 0x12,
        IoError::Dma(DmaError::ZeroLength) => 0x13,
        IoError::Dma(DmaError::TooLarge) => 0x14,
    }
}

/// The error a waiter reports for the leader's code (an `OutOfRange` loses its numbers; a flush has none).
fn decode(code: u16) -> IoError {
    match code {
        c if c & 0x8000 != 0 => IoError::Status { opcode: nvm::FLUSH, status: Status(c & 0x7FFF) },
        1 => IoError::NoQueue,
        3 => IoError::Buffers,
        4 => IoError::OutOfRange { lba: 0, blocks: 0, size: 0 },
        0x10 => IoError::Dma(DmaError::NotReady),
        0x11 => IoError::Dma(DmaError::Exhausted),
        0x12 => IoError::Dma(DmaError::OutOfMemory),
        0x13 => IoError::Dma(DmaError::ZeroLength),
        0x14 => IoError::Dma(DmaError::TooLarge),
        _ => IoError::Broken,
    }
}

/// One of this core's clients, freed on drop.
struct Client {
    local: &'static Local,
    slot: usize,
}

impl Client {
    async fn take() -> Client {
        let local = local();
        poll_fn(|cx| {
            let busy = local.busy.get();
            let free = (!busy).trailing_zeros() as usize;
            if free < CLIENTS_PER_CORE {
                local.busy.set(busy | 1 << free);
                return Poll::Ready(Client { local, slot: free });
            }
            // Every client in use (more flushes at once than the core has tasks that flush): poll again next pass.
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    fn id(&self) -> usize {
        get_cpu_id() * CLIENTS_PER_CORE + self.slot
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.local.busy.set(self.local.busy.get() & !(1 << self.slot));
    }
}

/// Panics if a waiting flush is dropped (module docs, "Liveness"); defused once it has its `Wake`.
struct Waiting;

impl Drop for Waiting {
    fn drop(&mut self) {
        panic!("nvme: CPU {}: a shared flush was dropped while waiting (it may lead the next one)", get_cpu_id());
    }
}

/// Abandons the led flush `seq` if dropped before it completed.
struct Leading {
    id: usize,
    seq: u64,
}

impl Drop for Leading {
    fn drop(&mut self) {
        let done = GROUP.abandon(self.id, self.seq, scan());
        error!("nvme: CPU {}: a shared flush ({}) was abandoned by its leader: {done:?}", get_cpu_id(), self.seq);
        if let Next::Me(n) = done.next {
            error!("nvme: shared flush {n} has no leader (a waiter outside the group's clients)");
        }
    }
}

/// Makes every write this core completed before the call durable (module docs): a no-op without a volatile write
/// cache. Not from a mesh handler, device poll or interrupt (it awaits the device).
pub async fn flush_shared() -> Result<(), IoError> {
    if !storage::volatile_cache() {
        return Ok(());
    }
    let _hold = LoopHold::new();
    let client = Client::take().await;
    let id = client.id();
    count(|s| s.joins += 1);
    let mut joined = GROUP.join(id);
    let r = loop {
        let seq = match joined {
            Join::Lead(s) => s,
            Join::Wait(t) => {
                let waiting = Waiting;
                let w = poll_fn(|cx| GROUP.poll(id, t, cx.waker())).await;
                core::mem::forget(waiting);
                match w {
                    Wake::Flushed(r) => {
                        count(|s| s.carried += 1);
                        break r.map_err(decode);
                    }
                    Wake::Lead => t,
                    Wake::Retry => {
                        joined = GROUP.join(id);
                        continue;
                    }
                }
            }
        };
        break lead(id, seq).await;
    };
    if r.is_err() {
        count(|s| s.errors += 1);
    }
    drop(client);
    r
}

/// Leads flush `seq` (and one handed back with `Next::Me`, which a correct group never does); the first one's result.
async fn lead(id: usize, mut seq: u64) -> Result<(), IoError> {
    let mut first = None;
    loop {
        count(|s| s.led += 1);
        let leading = Leading { id, seq };
        let r = match disk() {
            Some(d) => d.flush().await,
            None => Err(IoError::NoQueue),
        };
        #[cfg(test)]
        let r = test_gate(r).await;
        core::mem::forget(leading);
        let done = GROUP.complete(id, seq, r.map_err(encode), scan());
        let r = *first.get_or_insert(r);
        match done.next {
            Next::Me(n) => seq = n,
            Next::Idle | Next::Handed { .. } => return r,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Test hooks

/// Test hook: a leader holds its completed flush (before publishing it) while this is set: until the time in ns
/// (`time::now`), or with `u64::MAX` until a [`PERMITS`] is given. 0: no hold.
#[cfg(test)]
pub(crate) static HOLD_UNTIL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Test hook: flushes let through a `u64::MAX` hold (one each).
#[cfg(test)]
pub(crate) static PERMITS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Test hook: leaders holding a flush now.
#[cfg(test)]
pub(crate) static HELD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Test hook: the next group flush let through fails (`IoError::Broken`) for every client waiting for it.
#[cfg(test)]
pub(crate) static FAIL_NEXT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
async fn test_gate(r: Result<(), IoError>) -> Result<(), IoError> {
    use core::sync::atomic::Ordering::SeqCst;
    HELD.fetch_add(1, SeqCst);
    poll_fn(|cx| {
        let until = HOLD_UNTIL.load(SeqCst);
        let permitted = || PERMITS.try_update(SeqCst, SeqCst, |p| p.checked_sub(1)).is_ok();
        if until == 0 || (until != u64::MAX && crate::time::now().as_nanos() >= until) || permitted() {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
    HELD.fetch_sub(1, SeqCst);
    if FAIL_NEXT.swap(false, SeqCst) { Err(IoError::Broken) } else { r }
}

/// Test hook: the next completion or abandon scans only this many clients (0: all), so a waiter outside it makes the
/// completer lead again (`Next::Me`).
#[cfg(test)]
pub(crate) static SCAN_ONCE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Test hook: the group's last submitted flush and whether it is in flight.
#[cfg(test)]
pub(crate) fn submitted() -> (u64, bool) {
    GROUP.submitted()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn group_error_codes_round_trip() {
        let cases = [
            IoError::Status { opcode: nvm::FLUSH, status: Status(0x4002) },
            IoError::Status { opcode: nvm::FLUSH, status: Status(0x7FFF) },
            IoError::NoQueue,
            IoError::Broken,
            IoError::Buffers,
            IoError::Dma(DmaError::NotReady),
            IoError::Dma(DmaError::Exhausted),
            IoError::Dma(DmaError::OutOfMemory),
            IoError::Dma(DmaError::ZeroLength),
            IoError::Dma(DmaError::TooLarge),
        ];
        for e in cases {
            assert_eq!(decode(encode(e)), e);
        }
        assert_eq!(
            decode(encode(IoError::OutOfRange { lba: 1, blocks: 2, size: 3 })),
            IoError::OutOfRange { lba: 0, blocks: 0, size: 0 }
        );
    }

    #[test_case]
    fn group_layout_puts_every_core_on_its_own_lines() {
        assert_eq!(core::mem::align_of::<Local>(), 64);
        assert_eq!(core::mem::size_of::<Local>(), 64);
    }
}
