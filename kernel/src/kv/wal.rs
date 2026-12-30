//! Durability of the key-value service (roadmap 6.2, ADR 0002): one write-ahead log per core, in that core's LBA range
//! of the NVMe namespace, written with group commit; a reply is released only once everything it may have seen is
//! durable.
//!
//! # The switch
//!
//! The fw_cfg file [`WAL_FILE`] (`on` or `off`; xtask's `--wal`) turns durability on or off; without the file it is
//! on. Off, the service runs exactly as before this module (a branch per command and per reply). A file that is there
//! but holds anything else stops the boot (as `opt/sifrdb/net` does).
//!
//! # Layout and boot
//!
//! Each core's range starts with a 1 MiB header area whose first page is the core's superblock; the log lies where
//! `wal::superblock::layout` puts it (a quarter of the range up to 2 GiB, after the manifest; ADR 0010; manifest and
//! table area unused until roadmap 7.3b). At boot ([`prepare`], [`start`], from `kv::init` before anything is
//! served) every core reads its superblock and `wal::superblock::decide` picks: all blank, format (the boot CPU picks
//! the key-hash seed from RDRAND; each core writes and flushes its superblock with a fresh log id); all valid for this
//! geometry with one seed, recover (the seed comes from the disk, so keys route to the same owner as before the
//! reboot); some formatted that way and the rest blank, a format that stopped part way (a crash, or a core that failed
//! to start), is finished with that seed, after checking that the formatted cores' logs are empty and the blank ones'
//! log regions start blank (no write is taken before every core's log started, so a partial format holds no data);
//! anything else, or no NVMe, or a core without an I/O queue, is refused: nothing is written, and the
//! key-value server does not start (the echo server does), so no write is ever acknowledged without being durable.
//! Recovery runs on every core (one after the other) before the server listens: `wal::recover` over the log, each
//! record replayed into the core's store (`kvstore::Store::replay`); the writer resumes where it ends, padding over a
//! torn batch's leftovers first. A log that is corrupt (not a torn tail), a read error, or records that do not fit the
//! store's memory cap refuse the boot the same way (never a silent loss).
//!
//! # Writes
//!
//! A write runs on its key's owner (`kv::execute`): first [`reserve`] (room in the active batch and DMA pages for the
//! record; a batch that cannot take it while another is in flight is backpressure, `Busy`: the request is retried, see
//! below), then the store computes and allocates the new state, appends the redo record (`kvstore::redo`) through
//! [`with_log`], and only then applies it (`kvstore::logged`). A log with no room left (no reuse before M7's
//! checkpoints) refuses the write with `-ERR WAL full`, changing nothing; reads keep working.
//!
//! A write over keys of several cores (FLUSHALL, a multi-key DEL, MSET, MSETNX) walks its cores in ascending order
//! (ADR 0012, `kv::jobs`, `server::Fan`): each core logs and applies its own part (one record, so a crash keeps all of
//! it or none) and holds its keys until every part is applied and durable, so single-key commands see it whole or not
//! at all. A part's answer goes out at once (not after durability); the walk then asks each owner for its part's
//! durability ([`handle_sync`]). A crash may still keep the parts of any subset of its cores. If one core refuses its
//! part (`-ERR WAL full`, `-ERR WAL I/O error`), that core is unchanged, the parts before it stay applied (and
//! durable), the cores after it are not visited, and the client gets the error. There is no two-phase admit across
//! cores.
//!
//! # Group commit
//!
//! A task per core, the committer: whenever records are pending and no batch is in flight, it seals the active batch,
//! writes it (one command per run, split at MDTS by the queue), makes it durable if the controller has a volatile
//! write cache (Identify VWC; QEMU's has one), and completes it: the durable LSN moves, held replies go out. The flush
//! is shared by every core (`nvme::group::flush_shared`, ADR 0011): once its batch's writes completed, the committer
//! joins the next device flush any core submits (or submits it, when none is in flight); one flush makes every joined
//! core's batch durable, so the cores' flushes no longer queue up on the host one per batch. A flush that was already
//! in flight when the batch's writes completed does not count. A failed group flush fails the log of every core that
//! waited for it, as described next. Records
//! appended meanwhile go to the other buffer: the next batch. Batch buffers are lists of 4 KiB DMA pages (one per log
//! sector) taken from the core's pool as appends need them, so a batch holds any record a request can carry (up to
//! [`BATCH_SECTORS`] sectors, 8 MiB) while small batches use one page; after a batch completes its buffer keeps
//! [`KEEP_PAGES`] pages and gives the rest back. Two of the largest batches leave the pool a reserve
//! ([`POOL_RESERVE`]) for the PRP lists of the commands and for the engine's reads and writes. An I/O error (or a queue
//! gone) stops the core's log for good: it logs it, answers every held reply with `-ERR WAL I/O error`, and
//! acknowledges nothing more: every later reply executed on that core, reads included, carries a tag past the durable
//! LSN (the failed batch's records count as appended) and gets the same error, until a restart recovers the log.
//!
//! # Replies wait for durability
//!
//! Every reply executed on a core, reads included, is tagged with the core's last appended LSN at execution time
//! ([`tag`]) and released only once the durable LSN reaches it ([`durable`]), so a client never sees anything a crash
//! could take back. A reply whose tag is already durable goes out at once (no cost when no write is pending).
//!
//! - **Local** (the connection's own core ran it): the connection's slot keeps its tag and is written once durable
//!   (`server::Conn::retire`).
//! - **Remote** (a mesh request): the owner's handler returns `reactor::Reply::Later` and keeps the answer in the
//!   core's [`Queue`] in execution (so LSN) order; the committer answers the ones that became durable. No allocation
//!   per request: the queue is allocated once with `(cores - 1) * reactor::PENDING` entries, which it can never
//!   exceed, since each entry is an unanswered request that holds one of its requester's `PENDING` table entries
//!   (abandoned ones included). A lent value (`Outcome::Loan`) stays lent while its reply waits; a reply turned into
//!   an error gives its loan back here.
//! - **Backpressure** (`Busy`): a local request is left in the socket and parsed again on a later pass; a remote one
//!   is queued unexecuted, and every later request to this core queues behind it (requests of one connection to one
//!   core run in order), until the committer runs them in order: after a batch completes, and right after it sealed
//!   one (the active batch is empty then, so a record of any size finds its room before small ones fill it).

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::{Cell, UnsafeCell},
    future::poll_fn,
    sync::atomic::{AtomicBool, AtomicPtr, Ordering},
    task::{Poll, Waker},
};

use kvstore::Log;
use spin::Once;
use wal::{
    AppendError, Config, Crc32c, Position, RECORD_HEADER_LEN, Recovered, SECTOR_HEADER_LEN, SectorBuf, Writer,
    superblock::{self, Decision, Found, Geometry, SUPER_BYTES, Superblock, WAL_SECTOR},
};

use super::{Fail, Outcome, Ran, reply_message, run_request, with_store};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    dma::{self, DmaBuf, DmaError, SizeClass},
    drivers::{
        block::{BlockDevice, IoError},
        fw_cfg,
        nvme::{
            io::{Disk, IO_ENTRIES, disk},
            storage,
        },
    },
    mesh::Message,
    reactor::{self, PENDING, Reply, block_on},
    time::{self, Duration},
};

/// The fw_cfg file with the durability switch (xtask's `qemu::WAL_FW_CFG`; an xtask test checks they match).
pub const WAL_FILE: &str = "opt/sifrdb/wal";
/// Bytes of a log sector (one DMA page).
const SECTOR: usize = WAL_SECTOR as usize;
/// [`SECTOR`] as the superblock gives it.
pub const SECTOR_BYTES: u32 = WAL_SECTOR;
/// Record bytes a sector holds.
const PAYLOAD: usize = SECTOR - SECTOR_HEADER_LEN;
/// The largest record: any request's (its key and value are part of its RESP frame; the margin holds a `SetEx`
/// record's own bytes and INCR's decimal result: asserted at `super::record_bound`).
pub const MAX_RECORD: usize = super::server::MAX_FRAME + 64;
/// Sectors of the largest batch: one holds the largest record.
pub const BATCH_SECTORS: u32 = (MAX_RECORD + RECORD_HEADER_LEN).div_ceil(PAYLOAD) as u32;
/// Pages a batch buffer keeps after its batch completes (64 KiB: every batch of small records fits).
pub const KEEP_PAGES: usize = 16;
/// Buffers of the core's DMA pool that batch buffers leave to everything else ([`Pages::back`]), so nothing that must
/// not fail for want of a page does: a write whose PRP list finds no page fails the log, a flush's or a compaction's
/// breaks the engine. The most the others hold at once: a PRP list per command the queue can have in flight, and the
/// engine's tasks (`lsm::DMA_PAGES`).
pub const POOL_RESERVE: usize = IO_ENTRIES as usize - 1 + super::lsm::DMA_PAGES;

// Two batches of the largest record (one in flight, one being filled) never touch the reserve: a batch only finds the
// pool short when the machine has no memory left for the pool's chunks.
const _: () = assert!(
    2 * BATCH_SECTORS as usize + POOL_RESERVE <= dma::BLOCK_CAP_CHUNKS * SizeClass::Block.per_chunk(),
    "the block pool holds two of the largest batches and the reserve"
);

/// How long one core's recovery may take at boot (the boot waits for it; a log of 256 MiB reads in seconds).
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(600);

const _: () = assert!(SECTOR == SizeClass::Block.size(), "a log sector is one block page");

/// Whether durability is on (set once by [`start`], before anything is served; never cleared).
static WAL_ON: AtomicBool = AtomicBool::new(false);

/// Each core's log, allocated by that core in [`start`] and never freed; used only by that core.
static WALS: [AtomicPtr<WalCell>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

/// The CRC32C to use: SSE4.2 when CPUID has it.
pub(crate) fn crc() -> Crc32c {
    static CRC: Once<Crc32c> = Once::new();
    *CRC.call_once(|| {
        if raw_cpuid::CpuId::new().get_feature_info().is_some_and(|f| f.has_sse42()) {
            // SAFETY: CPUID.01H:ECX.SSE4_2 is set on this core, and every core of the VM is the same CPU model.
            unsafe { Crc32c::sse42() }
        } else {
            Crc32c::SOFTWARE
        }
    })
}

/// The switch in fw_cfg (module docs): `true` for on.
///
/// # Panics
///
/// If [`WAL_FILE`] is there but is not `on` or `off` (a trailing newline is allowed).
pub fn switch_from_fw_cfg() -> bool {
    let mut buf = [0u8; 16];
    match fw_cfg::read_string(WAL_FILE, &mut buf).map(str::trim) {
        None | Some("on") => true,
        Some("off") => false,
        Some(other) => panic!("fw_cfg {WAL_FILE} is `{other}`: expected `on` or `off`"),
    }
}

/// Whether durability is on.
#[inline]
pub fn on() -> bool {
    WAL_ON.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------------------------------
// Batch buffers

/// A batch buffer: one 4 KiB page of the core's DMA pool per log sector, backed as appends need them (module docs).
/// The device only reads these pages (a write command); while a batch is in flight its pages are out of the buffer,
/// lent to the I/O.
pub(crate) struct Pages {
    pages: Box<[Option<DmaBuf>]>,
    /// Sectors `0..backed` have a page (those lent to the I/O included).
    backed: usize,
}

impl Pages {
    fn new() -> Pages {
        Pages { pages: (0..BATCH_SECTORS).map(|_| None).collect(), backed: 0 }
    }

    /// Backs sectors `0..n` with pages, while the core's other buffer has `other`: only if the pool then still has
    /// [`POOL_RESERVE`] buffers beyond the two. On an error it has the pages it had before.
    fn back(&mut self, n: usize, other: usize) -> Result<(), DmaError> {
        if n <= self.backed {
            return Ok(());
        }
        dma::ensure_carved(SizeClass::Block, n + other + POOL_RESERVE)?;
        for i in self.backed..n {
            match dma::alloc(SizeClass::Block) {
                Ok(p) => self.pages[i] = Some(p),
                Err(e) => {
                    self.pages[self.backed..i].fill_with(|| None);
                    return Err(e);
                }
            }
        }
        self.backed = n;
        Ok(())
    }

    /// Gives the pages past the first `keep` back to the pool.
    fn trim(&mut self, keep: usize) {
        if keep < self.backed {
            self.pages[keep..self.backed].fill_with(|| None);
            self.backed = keep;
        }
    }

    /// Pages backing it now (tests: counted).
    #[cfg(test)]
    fn backed(&self) -> usize {
        self.pages.iter().filter(|p| p.is_some()).count()
    }
}

impl SectorBuf for Pages {
    fn sectors(&self, size: usize) -> usize {
        if size == SECTOR { self.pages.len() } else { 0 }
    }

    fn sector(&self, i: usize, _size: usize) -> &[u8] {
        // `reserve` backs every sector an append or a seal reaches before the writer touches it.
        self.pages[i].as_ref().map(DmaBuf::as_bytes).expect("kv: WAL sector without a page")
    }

    fn sector_mut(&mut self, i: usize, _size: usize) -> &mut [u8] {
        self.pages[i].as_mut().map(DmaBuf::as_bytes_mut).expect("kv: WAL sector without a page")
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Held replies and stalled requests

/// One request of another core this core has not answered yet.
#[derive(Clone, Copy)]
enum Item {
    /// Not run yet (backpressure, or behind one that was not): the request itself.
    Stalled(Message),
    /// Run: its outcome, waiting for `lsn` to be durable.
    Done(Outcome),
    /// Run, and deferred to a job of the LSM engine (`lsm`), which answers it: popped without an answer.
    Deferred,
}

#[derive(Clone, Copy)]
struct Entry {
    lsn: u64,
    tag: u64,
    src: usize,
    item: Item,
    /// When it was held or stalled (ns, `time::now`): its wait is counted when it is answered.
    since: u64,
}

/// A walk's `KV_SYNC` request (core `src`, `tag`) waiting for `lsn` to be durable.
#[derive(Clone, Copy)]
struct Sync {
    lsn: u64,
    src: usize,
    tag: u64,
}

/// The core's unanswered requests in arrival order (module docs): a ring of `Done` entries followed by `Stalled` ones.
struct Queue {
    items: Box<[Option<Entry>]>,
    head: usize,
    len: usize,
    /// Entries at the front that are `Done`.
    done: usize,
}

impl Queue {
    /// `None`: no memory.
    fn new() -> Option<Queue> {
        let cap = (cpu_count().saturating_sub(1) * PENDING).max(1);
        let mut items = Vec::new();
        items.try_reserve_exact(cap).ok()?;
        items.resize(cap, None);
        Some(Queue { items: items.into_boxed_slice(), head: 0, len: 0, done: 0 })
    }

    fn at(&self, i: usize) -> usize {
        (self.head + i) % self.items.len()
    }

    fn stalled(&self) -> bool {
        self.done < self.len
    }

    /// Appends an entry; `false` when full (module docs: unreachable).
    fn push(&mut self, e: Entry) -> bool {
        if self.len == self.items.len() {
            return false;
        }
        let i = self.at(self.len);
        self.items[i] = Some(e);
        self.len += 1;
        if matches!(e.item, Item::Done(_) | Item::Deferred) {
            debug_assert_eq!(self.done + 1, self.len, "kv: a done entry behind a stalled one");
            self.done += 1;
        }
        true
    }

    fn front(&self) -> Option<Entry> {
        if self.len == 0 { None } else { self.items[self.head] }
    }

    fn pop(&mut self) {
        if self.len == 0 {
            return;
        }
        self.items[self.head] = None;
        self.head = (self.head + 1) % self.items.len();
        self.len -= 1;
        self.done = self.done.saturating_sub(1);
    }

    /// The first stalled request.
    fn next_stalled(&self) -> Option<Entry> {
        if !self.stalled() { None } else { self.items[self.at(self.done)] }
    }

    /// The first stalled request ran: its outcome waits for `lsn` (`None`: deferred to a job, which answers it).
    fn ran(&mut self, lsn: u64, outcome: Option<Outcome>) {
        if !self.stalled() {
            return;
        }
        let i = self.at(self.done);
        if let Some(e) = self.items[i].as_mut() {
            e.lsn = lsn;
            e.item = outcome.map_or(Item::Deferred, Item::Done);
        }
        self.done += 1;
    }
}

/// An outcome turned into an error: its loan (made on this core) goes back, and a part's hold ends (`jobs`: the
/// error names no hold, so no release will come).
pub(crate) fn without_loan(outcome: Outcome, fail: Fail) -> Outcome {
    // Every variant by name: one that carries a loan must give it back here.
    match outcome {
        Outcome::Loan { raw, .. } | Outcome::Keys { raw, .. } | Outcome::Many { raw, .. } => {
            if raw != 0 {
                // SAFETY: made on this core by `execute` for a reply that was never sent: no other core ever read it.
                unsafe { super::release_local(raw) };
            }
        }
        Outcome::Held { hold, .. } => super::jobs::end_hold(hold),
        Outcome::Ok | Outcome::Nil | Outcome::Int(_) | Outcome::Err(_) | Outcome::Small { .. } => {}
    }
    Outcome::Err(fail)
}

// ---------------------------------------------------------------------------------------------------------------------
// Per-core state

/// Counters of one core's log (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalStats {
    /// Batches written and completed, their records and sectors.
    pub batches: u64,
    pub records: u64,
    pub sectors: u64,
    /// Requests of other cores whose answer waited for durability, and those that waited unexecuted (`Busy`).
    pub held: u64,
    pub stalled: u64,
    /// Local requests left in the socket for a later pass (`Busy`).
    pub local_busy: u64,
    /// Appends refused because the log's LSNs are used up, and appends that found no room before the checkpoint
    /// (parked: `lsm::admit` normally sees it first).
    pub full: u64,
    pub needs_flush: u64,
    /// Answers that found the ring back full (retried), and entries the queue could not take (answered with an
    /// error; unreachable).
    pub answer_retries: u64,
    pub queue_overflows: u64,
    /// Time from seal to durable, in ns: total and largest.
    pub commit_ns: u64,
    pub commit_max_ns: u64,
    /// Of that, the batch's write commands (first submitted to last completed) and its device flush, in ns: totals,
    /// and the largest since the last report ([`print_report`] resets them).
    pub write_ns: u64,
    pub write_max_ns: u64,
    pub flush_ns: u64,
    pub flush_max_ns: u64,
    /// Replies that waited for durability, and the ns they waited in total: local ones (from execution to written,
    /// `server::Conn::retire`), and remote ones (held or stalled here until answered; answers of the LSM engine's
    /// deferred jobs are not counted).
    pub local_waits: u64,
    pub local_wait_ns: u64,
    pub remote_waits: u64,
    pub remote_wait_ns: u64,
}

/// The prefix of a core's WAL report line ([`print_report`]; `cargo xtask bench --wal on` parses it, `WAL_REPORT` in
/// `xtask/src/bench.rs`).
pub const WAL_REPORT: &str = "wal: core ";

/// The writer and what appends touch (borrowed by [`WalLog`] apart from the rest of `CoreWal`).
struct LogState {
    writer: Writer<Pages>,
    /// The committer, parked until there is work.
    waker: Option<Waker>,
    stats: WalStats,
    full_logged: bool,
}

/// One core's log (module docs).
struct CoreWal {
    log: LogState,
    sb: Superblock,
    /// Device blocks per log sector.
    per_sector: u64,
    /// The first batch must pad over a torn batch's leftovers (`Recovered::pad_through`).
    pad_pending: bool,
    in_flight: bool,
    /// A multi-key DEL's record, and the lengths of an MSET's, are built here (reused).
    scratch: Vec<u8>,
    /// Tell the committer to end (tests).
    stop: bool,
}

/// The requests of other cores this core has not answered yet (module docs, "Remote"), with the log on or off.
struct Remote {
    queue: Queue,
    /// Walks waiting for a part's log tag to be durable (`KV_SYNC`, [`handle_sync`]), answered by [`release`]; at
    /// most one per request another core can have in flight here, so it never grows.
    syncs: Vec<Sync>,
    /// Answers that found a full ring: the committer (or, with the log off, the retrier) retries them.
    retry_answers: bool,
    /// The remote counters of `WalStats` (`held`, `stalled`, `answer_retries`, `queue_overflows`, `remote_waits`,
    /// `remote_wait_ns`; the rest stays 0).
    stats: WalStats,
}

/// A core's log and the words read on every reply (module docs). Allocated by its core (at `kv::init`, log on or
/// off), used only there.
#[repr(align(64))]
struct WalCell {
    /// `state` is borrowed (a nested borrow would be a bug: the device poll, mesh poll and tasks never nest).
    lent: Cell<bool>,
    /// The last appended LSN (0: none) and the highest durable one.
    appended: Cell<u64>,
    durable: Cell<u64>,
    /// An I/O failed: nothing is acknowledged any more.
    failed: Cell<bool>,
    /// The committer task is alive.
    running: Cell<bool>,
    state: UnsafeCell<Option<CoreWal>>,
    /// `remote` is borrowed (apart from `state`).
    remote_lent: Cell<bool>,
    /// A remote request waits unexecuted (`Queue::stalled`, kept in step after every borrow of `remote`): later ones
    /// queue behind it. Read on every remote request.
    stalled: Cell<bool>,
    remote: UnsafeCell<Remote>,
}

impl WalCell {
    fn with<R>(&self, f: impl FnOnce(&mut CoreWal) -> R) -> Option<R> {
        assert!(!self.lent.replace(true), "kv: WAL state re-entered on CPU {}", get_cpu_id());
        // SAFETY: `lent` was false, so this is the only reference to the state; it ends before `lent` is cleared.
        // The cell is only used on its own core.
        let r = unsafe { &mut *self.state.get() }.as_mut().map(f);
        self.lent.set(false);
        r
    }

    fn with_remote<R>(&self, f: impl FnOnce(&mut Remote) -> R) -> R {
        assert!(!self.remote_lent.replace(true), "kv: WAL queue re-entered on CPU {}", get_cpu_id());
        // SAFETY: `remote_lent` was false, so this is the only reference to the queue; it ends before the flag is
        // cleared. The cell is only used on its own core.
        let r = unsafe { &mut *self.remote.get() };
        let out = f(r);
        self.stalled.set(r.queue.stalled());
        self.remote_lent.set(false);
        out
    }

    /// Replaces the state (none borrowed: `lent` is checked).
    fn set(&self, state: Option<CoreWal>) -> Option<CoreWal> {
        assert!(!self.lent.get(), "kv: WAL state replaced while borrowed on CPU {}", get_cpu_id());
        // SAFETY: not borrowed (checked), and only this core uses the cell.
        core::mem::replace(unsafe { &mut *self.state.get() }, state)
    }
}

/// This core's log, if it has one.
#[inline]
fn here() -> Option<&'static WalCell> {
    // `gs:[0]` (one load): every reply reads this, and the service runs only after `per_cpu_init`.
    let p = WALS.get(crate::cpu::current_cpu_index())?.load(Ordering::Acquire);
    // SAFETY: a non-null pointer is this core's leaked `WalCell`, never freed; only this core uses it.
    unsafe { p.as_ref() }
}

/// Makes this core's cell (`kv::init`, on every core, log on or off: remote requests queue in it). `false`: no core.
pub(crate) fn setup_here() -> bool {
    cell_here().is_some()
}

/// This core's cell, made on first use (never freed).
fn cell_here() -> Option<&'static WalCell> {
    if let Some(c) = here() {
        return Some(c);
    }
    let slot = WALS.get(get_cpu_id())?;
    let mut syncs = Vec::new();
    syncs.try_reserve_exact((cpu_count().saturating_sub(1) * PENDING).max(1)).ok()?;
    let queue = Queue::new()?;
    let cell = Box::new(WalCell {
        lent: Cell::new(false),
        appended: Cell::new(0),
        durable: Cell::new(0),
        failed: Cell::new(false),
        running: Cell::new(false),
        state: UnsafeCell::new(None),
        remote_lent: Cell::new(false),
        stalled: Cell::new(false),
        remote: UnsafeCell::new(Remote { queue, syncs, retry_answers: false, stats: WalStats::default() }),
    });
    slot.store(Box::into_raw(cell), Ordering::Release);
    here()
}

/// The tag of a reply executed now on this core: its last appended LSN (0 with durability off).
#[inline]
pub fn tag() -> u64 {
    if !on() {
        return 0;
    }
    here().map_or(0, |c| c.appended.get())
}

/// Local replies that waited for durability: `n` of them, `ns` in total (`WalStats::local_waits`).
pub(crate) fn count_local_waits(n: u64, ns: u64) {
    if let Some(c) = here() {
        c.with(|w| {
            w.log.stats.local_waits += n;
            w.log.stats.local_wait_ns += ns;
        });
    }
}

/// Prints this core's WAL counters as one `key=value` line after [`WAL_REPORT`] (the quiet-period report,
/// `kv::report_storage`), with the shared flush's (`nvme::group::GroupStats`: every flush of the core, tables and
/// manifest included), then resets the largest write and flush times. Nothing without a log.
#[cold]
pub fn print_report() {
    let Some(s) = here().and_then(|c| {
        c.with(|w| {
            let s = w.log.stats;
            w.log.stats.write_max_ns = 0;
            w.log.stats.flush_max_ns = 0;
            s
        })
        .map(|s| with_remote_stats(c, s))
    }) else {
        return;
    };
    let g = crate::drivers::nvme::group::stats();
    s_println!(
        "{WAL_REPORT}{}: batches={} records={} sectors={} commit_ns={} write_ns={} write_max_ns={} flush_ns={} \
         flush_max_ns={} local_waits={} local_wait_ns={} remote_waits={} remote_wait_ns={} held={} stalled={} \
         local_busy={} flush_joins={} flush_led={} flush_carried={} flush_errors={}",
        get_cpu_id(),
        s.batches,
        s.records,
        s.sectors,
        s.commit_ns,
        s.write_ns,
        s.write_max_ns,
        s.flush_ns,
        s.flush_max_ns,
        s.local_waits,
        s.local_wait_ns,
        s.remote_waits,
        s.remote_wait_ns,
        s.held,
        s.stalled,
        s.local_busy,
        g.joins,
        g.led,
        g.carried,
        g.errors
    );
}

/// This core's highest durable LSN.
#[inline]
pub fn durable() -> u64 {
    here().map_or(0, |c| c.durable.get())
}

/// Whether this core's log failed (module docs).
#[inline]
pub fn failed() -> bool {
    here().is_some_and(|c| c.failed.get())
}

/// This core's counters.
pub fn stats() -> WalStats {
    here().and_then(|c| c.with(|w| w.log.stats).map(|s| with_remote_stats(c, s))).unwrap_or_default()
}

/// `s` with the remote counters (kept apart from the log's).
fn with_remote_stats(c: &WalCell, s: WalStats) -> WalStats {
    let r = c.with_remote(|r| r.stats);
    WalStats {
        held: r.held,
        stalled: r.stalled,
        answer_retries: r.answer_retries,
        queue_overflows: r.queue_overflows,
        remote_waits: r.remote_waits,
        remote_wait_ns: r.remote_wait_ns,
        ..s
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The write path

/// Why a write cannot run now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Room {
    /// Retry after the batch in flight (or the pending one) is written.
    Busy,
    /// Refused: answer with this error.
    Fail(Fail),
}

/// Makes room for a record of up to `bound` bytes in this core's active batch (module docs, "Writes"): nothing else
/// may change the log before the append it prepares (same core, same synchronous step).
pub(crate) fn reserve(bound: usize) -> Result<(), Room> {
    let Some(cell) = here() else { return Err(Room::Fail(Fail::Internal)) };
    if cell.failed.get() {
        return Err(Room::Fail(Fail::WalIo));
    }
    let r = cell.with(|w| {
        let pending = w.log.writer.pending_bytes();
        let need = pending.saturating_add(RECORD_HEADER_LEN).saturating_add(bound);
        if need > BATCH_SECTORS as usize * PAYLOAD {
            // Only a batch that already holds records can be too full; an empty one takes any record.
            return Err(if pending == 0 { Room::Fail(Fail::Internal) } else { Room::Busy });
        }
        let other = w.log.writer.in_flight_buf_mut().map_or(KEEP_PAGES, |b| b.backed);
        match w.log.writer.active_buf_mut().back(need.div_ceil(PAYLOAD), other) {
            Ok(()) => Ok(()),
            // No memory for the pool to grow, not even for this record in a batch of its own: waiting would not help
            // (the pool only grows), and smaller writes would keep it waiting for ever.
            Err(DmaError::OutOfMemory)
                if dma::ensure_carved(
                    SizeClass::Block,
                    (RECORD_HEADER_LEN + bound).div_ceil(PAYLOAD) + KEEP_PAGES + POOL_RESERVE,
                )
                .is_err() =>
            {
                Err(Room::Fail(Fail::Oom))
            }
            // Too few pages for now. The batch in flight (or the pending one, once written) gives pages back, and its
            // end runs the waiting writes again.
            Err(_) if w.in_flight || pending > 0 => Err(Room::Busy),
            Err(_) => Err(Room::Fail(Fail::Oom)),
        }
    });
    r.unwrap_or(Err(Room::Fail(Fail::Internal)))
}

/// Why the log refused a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogRefusal {
    /// The log's LSNs are used up (`-ERR WAL full`; out of reach in practice).
    Full,
    /// No room before the checkpoint: back-pressure until a flush releases log space (`lsm::admit` checks the room
    /// first, so this is a fallback). Nothing changed.
    NeedsFlush,
    /// No room in the batch: `reserve` was not called (a bug).
    Unreserved,
}

impl From<LogRefusal> for Fail {
    fn from(r: LogRefusal) -> Fail {
        match r {
            LogRefusal::Full => Fail::WalFull,
            LogRefusal::NeedsFlush | LogRefusal::Unreserved => Fail::Internal,
        }
    }
}

/// This core's log as the store's [`Log`] (`kvstore::logged`).
pub(crate) struct WalLog<'a> {
    log: &'a mut LogState,
    cell: &'a WalCell,
}

impl Log for WalLog<'_> {
    type Error = LogRefusal;

    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, LogRefusal> {
        #[cfg(test)]
        let appended = if FULL[get_cpu_id()].load(Ordering::Relaxed) {
            Err(AppendError::LogFull)
        } else {
            self.log.writer.append_parts(parts)
        };
        #[cfg(not(test))]
        let appended = self.log.writer.append_parts(parts);
        match appended {
            Ok(lsn) => {
                self.cell.appended.set(lsn);
                if let Some(w) = self.log.waker.take() {
                    w.wake();
                }
                Ok(lsn)
            }
            Err(AppendError::NeedsFlush) => {
                self.log.stats.needs_flush += 1;
                Err(LogRefusal::NeedsFlush)
            }
            Err(AppendError::LogFull) => {
                self.log.stats.full += 1;
                if !core::mem::replace(&mut self.log.full_logged, true) {
                    warn!("kv: CPU {}: the WAL's LSNs are used up; writes are refused", get_cpu_id());
                }
                Err(LogRefusal::Full)
            }
            Err(AppendError::BatchFull | AppendError::TooLarge { .. }) => Err(LogRefusal::Unreserved),
        }
    }
}

/// Runs `f` with this core's log and the scratch buffer for multi-key records; `None` without a log.
pub(crate) fn with_log<R>(f: impl FnOnce(&mut WalLog<'_>, &mut Vec<u8>) -> R) -> Option<R> {
    let cell = here()?;
    cell.with(|w| {
        let CoreWal { log, scratch, .. } = w;
        f(&mut WalLog { log, cell }, scratch)
    })
}

/// A local request was left for a later pass (counted).
pub(crate) fn count_local_busy() {
    if let Some(c) = here() {
        c.with(|w| w.log.stats.local_busy += 1);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Remote requests

/// The owner's side of a `KV` request (`kv::handle_request`; module docs, "Remote"), with the log on or off (off,
/// nothing waits for durability, but a request can still wait for a job: `jobs`).
pub(crate) fn on_request(src: usize, m: &Message) -> Reply {
    let Some(cell) = here() else { return Reply::Now(reply_message(Outcome::Err(Fail::Internal))) };
    if m.flags & super::jobs::APPLY_FLAG != 0 {
        // A write under a hold taken before: never behind the stalled requests, which may wait for that very hold.
        // Its job answers it, whatever happens to it.
        let target = super::jobs::Target::Remote { src, tag: m.tag };
        return match super::apply_held(m, target) {
            Some(_) => Reply::Later,
            None => Reply::Now(reply_message(Outcome::Err(Fail::WalIo))),
        };
    }
    if !cell.stalled.get() {
        match run_request(m) {
            Ran::Done(outcome) => return finish(cell, src, m.tag, outcome),
            Ran::Defer(p) => {
                super::jobs::submit(p, *m, super::jobs::Target::Remote { src, tag: m.tag });
                return Reply::Later;
            }
            Ran::Busy => {}
        }
    }
    // Behind a stalled request, or busy itself: queued unexecuted; the committer (or the retrier) runs it later.
    let queued = cell.with_remote(|r| {
        r.stats.stalled += 1;
        let e = Entry { lsn: 0, tag: m.tag, src, item: Item::Stalled(*m), since: time::now().as_nanos() };
        let ok = r.queue.push(e);
        if !ok {
            r.stats.queue_overflows += 1;
        }
        ok
    });
    if queued { Reply::Later } else { Reply::Now(reply_message(Outcome::Err(Fail::Internal))) }
}

/// The handler of `KV_SYNC` (ADR 0012): a walk of core `src` asks for its part's log tag `payload[0]` on this core to
/// be durable. Answered `Ok` once it is (at once if it is already, or the log is off), `Err(WalIo)` if the log failed
/// first. Never queued behind a stalled request: a stalled request may wait for the very holds this walk releases.
pub(crate) fn handle_sync(src: usize, m: &Message) -> Reply {
    let lsn = m.payload[0];
    let Some(cell) = here() else { return Reply::Now(reply_message(Outcome::Err(Fail::Internal))) };
    if lsn <= cell.durable.get() {
        return Reply::Now(reply_message(Outcome::Ok));
    }
    if cell.failed.get() || !on() {
        return Reply::Now(reply_message(Outcome::Err(Fail::WalIo)));
    }
    let queued = cell.with_remote(|r| {
        if r.syncs.len() == r.syncs.capacity() {
            r.stats.queue_overflows += 1;
            return false;
        }
        r.syncs.push(Sync { lsn, src, tag: m.tag });
        true
    });
    if queued { Reply::Later } else { Reply::Now(reply_message(Outcome::Err(Fail::Internal))) }
}

/// A request of core `src` (`tag`) ran with `outcome`: answered now if everything it may have seen is durable, else
/// held (module docs).
fn finish(cell: &WalCell, src: usize, tag: u64, outcome: Outcome) -> Reply {
    let lsn = cell.appended.get();
    if cell.failed.get() && lsn > cell.durable.get() {
        return Reply::Now(reply_message(without_loan(outcome, Fail::WalIo)));
    }
    // A part that holds answers at once: its walk waits for its tag itself (`handle_sync`).
    if lsn <= cell.durable.get() || matches!(outcome, Outcome::Held { .. }) {
        return Reply::Now(reply_message(outcome));
    }
    let held = cell.with_remote(|r| {
        r.stats.held += 1;
        let ok = r.queue.push(Entry { lsn, tag, src, item: Item::Done(outcome), since: time::now().as_nanos() });
        if !ok {
            r.stats.queue_overflows += 1;
        }
        ok
    });
    if held { Reply::Later } else { Reply::Now(reply_message(without_loan(outcome, Fail::Internal))) }
}

/// Answers the held replies that are durable now (all of them, as errors, if the log failed). Whether a full ring
/// stopped it (the committer retries).
fn release(cell: &WalCell) -> bool {
    let (durable, failed) = (cell.durable.get(), cell.failed.get());
    // Read once, when the first waiting answer goes out.
    let mut now = 0;
    cell.with_remote(|r| {
        while r.queue.done > 0 {
            let Some(mut e) = r.queue.front() else { break };
            if matches!(e.item, Item::Deferred) {
                r.queue.pop();
                continue;
            }
            let Item::Done(outcome) = e.item else { break };
            let outcome = if e.lsn <= durable {
                outcome
            } else if failed {
                without_loan(outcome, Fail::WalIo)
            } else {
                break;
            };
            if reactor::answer(e.src, e.tag, reply_message(outcome)).is_err() {
                // Keep it (with a loan or a hold already given back, as its error).
                e.item = Item::Done(outcome);
                let i = r.queue.head;
                r.queue.items[i] = Some(e);
                r.stats.answer_retries += 1;
                r.retry_answers = true;
                return true;
            }
            if e.since != 0 {
                if now == 0 {
                    now = time::now().as_nanos();
                }
                r.stats.remote_waits += 1;
                r.stats.remote_wait_ns += now.saturating_sub(e.since);
            }
            r.queue.pop();
        }
        // The walks waiting for durability.
        let mut i = 0;
        while i < r.syncs.len() {
            let w = r.syncs[i];
            if w.lsn > durable && !failed {
                i += 1;
                continue;
            }
            let outcome = if w.lsn <= durable { Outcome::Ok } else { Outcome::Err(Fail::WalIo) };
            if reactor::answer(w.src, w.tag, reply_message(outcome)).is_err() {
                r.stats.answer_retries += 1;
                r.retry_answers = true;
                return true;
            }
            r.syncs.swap_remove(i);
        }
        if failed {
            // Stalled requests never run: an error each.
            while let Some(e) = r.queue.front() {
                let reply = reply_message(Outcome::Err(Fail::WalIo));
                if reactor::answer(e.src, e.tag, reply).is_err() {
                    r.retry_answers = true;
                    return true;
                }
                r.queue.pop();
            }
        }
        r.retry_answers = false;
        false
    })
}

/// Runs the stalled requests in order until one is busy again. Woken by: a sealed or completed batch (the committer),
/// a flush (the flusher, `run_stalled_here`) and a job, a hold or a scan slot coming free (the retrier,
/// `run_stalled_here`).
fn run_stalled(cell: &WalCell) {
    loop {
        let Some(e) = cell.with_remote(|r| r.queue.next_stalled()) else { return };
        let Item::Stalled(m) = e.item else { return };
        // Outside the queue's borrow: the request appends through the log, and may answer through the queue.
        let outcome = match run_request(&m) {
            Ran::Done(o) => Some(o),
            Ran::Defer(p) => {
                super::jobs::submit(p, m, super::jobs::Target::Remote { src: e.src, tag: e.tag });
                None
            }
            Ran::Busy => return,
        };
        let mut lsn = cell.appended.get();
        // A part that holds answers at once (`finish`), ahead of the answers that wait for durability; with a full
        // ring it waits in the queue like them, due at once.
        let outcome = match outcome {
            Some(o @ Outcome::Held { .. }) => match reactor::answer(e.src, e.tag, reply_message(o)) {
                Ok(()) => None,
                Err(_) => {
                    lsn = 0;
                    Some(o)
                }
            },
            o => o,
        };
        cell.with_remote(|r| r.queue.ran(lsn, outcome));
    }
}

/// Runs this core's stalled requests (room may have been freed: a flush ended, a job came free) and answers what
/// became durable.
pub(crate) fn run_stalled_here() {
    if let Some(cell) = here() {
        if cell.stalled.get() {
            run_stalled(cell);
        }
        let retry = cell.with_remote(|r| r.retry_answers || r.queue.done > 0 || !r.syncs.is_empty());
        // A full ring: again on the retrier's next round (with the log off no committer retries it).
        if retry && release(cell) {
            super::jobs::want_retry();
        }
    }
}

/// Room in the log for a record of up to `bound` bytes (0: none), for `lsm::admit`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogRoom {
    /// Free sectors the active batch needs with the record, and the free sectors left.
    pub need: u64,
    pub free: u64,
    /// The active batch's first sector, and the sectors recovery still needs.
    pub seq: u64,
    pub used: u64,
}

/// This core's log room (`None` without a log).
pub(crate) fn log_room(bound: usize) -> Option<LogRoom> {
    here()?.with(|w| {
        let wr = &w.log.writer;
        let need =
            if bound == 0 { 0 } else { (wr.pending_bytes() + RECORD_HEADER_LEN + bound).div_ceil(PAYLOAD) as u64 };
        let free = wr.free_sectors();
        // Test hook: admission sees at most this many free sectors.
        #[cfg(test)]
        let free = match FREE_LIMIT[get_cpu_id()].load(Ordering::Relaxed) {
            0 => free,
            limit => free.min(limit),
        };
        LogRoom { need, free, seq: wr.oldest_seq() + wr.used_sectors(), used: wr.used_sectors() }
    })
}

/// Log sectors one record of up to `bound` bytes can take at most, the padding of the sector it ends in included
/// (`lsm::admit`'s fast window).
pub(crate) const fn sectors_for(bound: usize) -> u64 {
    (RECORD_HEADER_LEN + bound).div_ceil(PAYLOAD) as u64 + 1
}

/// Where a store frozen now is replayed from: the start of the batch now pending (the sectors after the batch in
/// flight, or after the durable position when none is in flight: a batch boundary at or before every later record)
/// and the last appended LSN (`lsm` module docs).
pub(crate) fn freeze_point() -> Option<(Position, u64)> {
    let cell = here()?;
    cell.with(|w| {
        let wr = &w.log.writer;
        let at = wr.in_flight().map_or(wr.durable_position(), |(s, _)| s.end);
        (at, cell.appended.get())
    })
}

/// The log may reuse every sector before `p` (a flush's checkpoint is durable in the manifest).
pub(crate) fn release_to(p: Position) -> Result<(), wal::StateError> {
    here().and_then(|c| c.with(|w| w.log.writer.release(p))).unwrap_or(Ok(()))
}

// ---------------------------------------------------------------------------------------------------------------------
// The committer

/// A sealed batch being written.
#[derive(Clone, Copy)]
struct Job {
    runs: [wal::Run; 2],
    nruns: usize,
    sectors: usize,
    records: u64,
    started: u64,
}

/// Test hooks: hold the committer before it seals (per core), fail the next batch's I/O.
#[cfg(test)]
pub(crate) static HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static FAIL_NEXT: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hook: this core's appends are refused as if the log were full (the writer's own `LogFull` is tested in
/// `crates/wal`).
#[cfg(test)]
pub(crate) static FULL: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// Test hook: this core's range is at most this many blocks (0: its whole share), so a format lays out a small table
/// area that a test can fill and compact many times over. Set before the format (`Session`), kept until the end.
#[cfg(test)]
pub(crate) static RANGE_LIMIT: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];
/// Test hook: `log_room` (write admission) sees at most this many free sectors (0: the real count), so a test can
/// bring a core's log near full without writing it.
#[cfg(test)]
pub(crate) static FREE_LIMIT: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];

/// The blocks of this core's range the log and the engine use: the disk's share (tests: at most `RANGE_LIMIT`).
fn range_blocks(d: &Disk) -> u64 {
    #[cfg(test)]
    {
        let limit = RANGE_LIMIT[get_cpu_id()].load(Ordering::Relaxed);
        if limit != 0 {
            return d.blocks().min(limit);
        }
    }
    d.blocks()
}

impl CoreWal {
    fn ready_to_seal(&self) -> bool {
        #[cfg(test)]
        if HOLD[get_cpu_id()].load(Ordering::Relaxed) {
            return false;
        }
        !self.in_flight && (self.log.writer.pending_records() > 0 || self.pad_pending)
    }

    /// Seals the active batch and moves its pages to `flight`.
    fn start(&mut self, flight: &mut [Option<DmaBuf>]) -> Result<Option<Job>, &'static str> {
        let sealed = match self.log.writer.seal() {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(None),
            Err(wal::SealError::Busy) => return Ok(None),
            Err(wal::SealError::NeedsFlush) => return Err("no room for the padding after a torn batch"),
        };
        self.pad_pending = false;
        self.in_flight = true;
        let sectors = sealed.sectors as usize;
        if let Some(buf) = self.log.writer.in_flight_buf_mut() {
            for (out, page) in flight.iter_mut().zip(buf.pages.iter_mut()).take(sectors) {
                *out = page.take();
            }
        }
        let mut runs = [wal::Run::default(); 2];
        let nruns = sealed.runs().len();
        runs[..nruns].copy_from_slice(sealed.runs());
        Ok(Some(Job { runs, nruns, sectors, records: sealed.records, started: time::now().as_nanos() }))
    }

    /// The batch's I/O ended: pages back, and on success the batch completes.
    fn finish(
        &mut self,
        cell: &WalCell,
        job: &Job,
        result: Result<BatchTimes, IoError>,
        flight: &mut [Option<DmaBuf>],
    ) {
        if let Some(buf) = self.log.writer.in_flight_buf_mut() {
            for (page, back) in buf.pages.iter_mut().zip(flight.iter_mut()).take(job.sectors) {
                *page = back.take();
            }
            if result.is_ok() {
                buf.trim(KEEP_PAGES);
            }
        }
        let times = match result {
            Ok(t) => t,
            Err(e) => {
                // The batch's pages stay in its buffer and `in_flight` stays set: nothing is written again, and the
                // pages are not handed back to the pool (the device layer already dealt with a command that timed
                // out; keeping them costs at most one batch). They go only with the log state (a test's restart).
                cell.failed.set(true);
                error!(
                    "kv: CPU {}: WAL write failed ({e:?}); this core acknowledges no more writes (data not yet durable \
                     is answered with an error)",
                    get_cpu_id()
                );
                return;
            }
        };
        if self.log.writer.complete().is_err() {
            cell.failed.set(true);
            error!("kv: CPU {}: WAL completion without a batch in flight", get_cpu_id());
            return;
        }
        self.in_flight = false;
        cell.durable.set(self.log.writer.durable_lsn());
        let took = time::now().as_nanos().saturating_sub(job.started);
        let s = &mut self.log.stats;
        s.batches += 1;
        s.records += job.records;
        s.sectors += job.sectors as u64;
        s.commit_ns += took;
        s.commit_max_ns = s.commit_max_ns.max(took);
        s.write_ns += times.write;
        s.write_max_ns = s.write_max_ns.max(times.write);
        s.flush_ns += times.flush;
        s.flush_max_ns = s.flush_max_ns.max(times.flush);
    }
}

/// How long a batch's write commands and its device flush took, in ns.
#[derive(Clone, Copy, Debug, Default)]
struct BatchTimes {
    write: u64,
    flush: u64,
}

/// Writes a sealed batch's runs from `flight` and makes them durable; how long each half took.
async fn write_batch(
    sb: Superblock,
    per_sector: u64,
    job: Job,
    flight: &mut [Option<DmaBuf>],
) -> Result<BatchTimes, IoError> {
    #[cfg(test)]
    if FAIL_NEXT[get_cpu_id()].swap(false, Ordering::Relaxed) {
        return Err(IoError::Broken);
    }
    let disk = disk().ok_or(IoError::NoQueue)?;
    if range_blocks(&disk) != sb.range_blocks || disk.block_size() != sb.block_size {
        // Storage was set up again with another layout: this log's blocks are not where they were.
        return Err(IoError::NoQueue);
    }
    let begin = time::now().as_nanos();
    for run in &job.runs[..job.nruns] {
        let first = run.first as usize;
        let n = run.sectors as usize;
        let lba = sb.wal_start + run.slot * per_sector;
        disk.write(lba, n as u64 * per_sector, &mut flight[first..first + n]).await?;
    }
    let written = time::now().as_nanos();
    let mut times = BatchTimes { write: written.saturating_sub(begin), flush: 0 };
    if storage::volatile_cache() {
        // Shared with the other cores' flushes (`nvme::group`, ADR 0011): one device flush carries every core whose
        // batch was written before it was submitted.
        storage::flush_shared().await?;
        times.flush = time::now().as_nanos().saturating_sub(written);
    }
    Ok(times)
}

/// Lets the other ready tasks run. This one may be polled again in the same pass: to let the network and the mesh run,
/// `reactor::next_turn`.
pub(crate) async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if core::mem::replace(&mut yielded, true) {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// The committer task of one core (module docs, "Group commit").
async fn committer(cell: &'static WalCell) {
    let mut flight: Box<[Option<DmaBuf>]> = (0..BATCH_SECTORS).map(|_| None).collect();
    let mut stalled_first = false;
    loop {
        let go = poll_fn(|cx| {
            let r = cell.with(|w| {
                if w.stop {
                    Some(false)
                } else if w.ready_to_seal() || cell.with_remote(|r| r.retry_answers) {
                    Some(true)
                } else {
                    w.log.waker = Some(cx.waker().clone());
                    None
                }
            });
            match r.flatten() {
                Some(go) => Poll::Ready(go),
                None if r.is_none() => Poll::Ready(false),
                None => Poll::Pending,
            }
        })
        .await;
        if !go {
            break;
        }
        if release(cell) {
            // The ring is still full: try again next pass.
            yield_once().await;
        }
        let started = cell.with(|w| w.start(&mut flight).map(|job| (job, w.sb, w.per_sector)));
        let (job, sb, per_sector) = match started {
            Some(Ok((Some(job), sb, per_sector))) => (job, sb, per_sector),
            Some(Ok((None, ..))) => continue,
            Some(Err(why)) => {
                cell.failed.set(true);
                error!("kv: CPU {}: WAL stopped: {why}", get_cpu_id());
                super::jobs::fail_holds();
                // Every held and stalled request answered (with an error), as after a failed write below.
                while release(cell) {
                    yield_once().await;
                }
                break;
            }
            None => break,
        };
        // The next batch is empty now. Small writes fill part of it before this one completes, so a parked or stalled
        // write whose record needs nearly all of a batch gets its room only here; the two queues take turns at it.
        stalled_first = !stalled_first;
        if stalled_first {
            run_stalled(cell);
        }
        super::jobs::kick();
        if !stalled_first {
            run_stalled(cell);
        }
        let result = write_batch(sb, per_sector, job, &mut flight).await;
        cell.with(|w| w.finish(cell, &job, result, &mut flight));
        if cell.failed.get() {
            super::jobs::fail_holds();
        }
        release(cell);
        if cell.failed.get() {
            // Every held answer went out as an error; later requests are answered at once (`finish`).
            while release(cell) {
                yield_once().await;
            }
            break;
        }
        run_stalled(cell);
        release(cell);
        super::jobs::after_batch();
    }
    cell.running.set(false);
}

// ---------------------------------------------------------------------------------------------------------------------
// Boot

/// What a core does at [`start`]: format its range, or recover it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Format {
        seed: u64,
    },
    Recover(Superblock),
    /// Finishing a format that stopped part way (`Decision::Resume`), on a blank core whose log region's first sector
    /// is blank too ([`prepare`] checked: a range that held a log and lost its superblock is refused).
    FinishFormat {
        seed: u64,
    },
    /// Finishing a format, on a core already formatted: its log must be empty (nothing is written to a log before every
    /// core started), else the boot is refused.
    Formatted(Superblock),
}

/// Why a core could not start its log (logged; the server then does not start).
#[derive(Clone, Copy, Debug)]
#[expect(dead_code, reason = "the fields are read through `Debug`, in the log")]
pub(crate) enum StartError {
    NoDisk,
    Geometry,
    Config(wal::ConfigError),
    Io(IoError),
    Dma(DmaError),
    Recover(wal::RecoverError<IoError>),
    /// A record that does not decode, or that the store refused (its memory cap): `lsn`.
    Replay {
        lsn: u64,
        error: kvstore::redo::ReplayError,
    },
    NoStore,
    Spawn,
    /// Finishing a format: a formatted range whose log holds records, or whose manifest is not blank.
    NotEmpty,
    /// The manifest, a table or the log from the checkpoint refused (`lsm::recover`, `lsm::replay`).
    Lsm(lsm::RecoverError<IoError>),
    LsmConfig(lsm::ConfigError),
    /// A replayed FLUSHALL's table removal failed.
    Tables(&'static str),
}

/// What recovery found on a core: the log's state and the engine's.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecoveredLog {
    pub wal: Recovered,
    /// Records replayed from the checkpoint, and records skipped there because the tables hold them.
    pub replayed: u64,
    pub skipped: u64,
    /// Tables the manifest names, and its generation (0: no commit yet).
    pub tables: usize,
    pub generation: u64,
}

impl From<IoError> for StartError {
    fn from(e: IoError) -> Self {
        StartError::Io(e)
    }
}

impl From<DmaError> for StartError {
    fn from(e: DmaError) -> Self {
        StartError::Dma(e)
    }
}

/// One core's part of the boot, filled in on that core (through `run_on`) and read by the boot CPU afterwards.
pub(crate) struct CoreBoot {
    geometry: Option<Geometry>,
    found: Result<Found, IoError>,
    /// For a blank superblock: whether the log region's first sector is blank too (a format to finish needs it).
    log_blank: Result<bool, IoError>,
    plan: Option<Plan>,
    result: Option<Result<RecoveredLog, StartError>>,
    took_ms: u64,
}

impl CoreBoot {
    fn new() -> CoreBoot {
        CoreBoot { geometry: None, found: Ok(Found::Blank), log_blank: Ok(true), plan: None, result: None, took_ms: 0 }
    }

    /// What [`prepare`] decided for this core (tests).
    #[cfg(test)]
    pub(crate) fn plan(&self) -> Option<Plan> {
        self.plan
    }
}

/// This core's geometry, from its disk.
fn geometry(d: &Disk) -> Geometry {
    Geometry {
        core: get_cpu_id() as u32,
        cores: cpu_count() as u32,
        block_size: d.block_size(),
        range_blocks: range_blocks(d),
    }
}

/// One page from this core's pool.
fn page() -> Result<DmaBuf, DmaError> {
    dma::alloc(SizeClass::Block)
}

/// Reads this core's superblock.
fn read_super(d: &Disk) -> Result<Found, IoError> {
    let blocks = (SUPER_BYTES / d.block_size() as usize) as u64;
    let mut p = [Some(page().map_err(IoError::Dma)?)];
    block_on(d.read(0, blocks, &mut p))?;
    let p = p[0].as_ref().ok_or(IoError::Broken)?;
    Ok(superblock::decode(crc(), p.as_bytes()))
}

/// Writes and flushes this core's superblock.
fn write_super(d: &Disk, sb: &Superblock) -> Result<(), IoError> {
    let blocks = (SUPER_BYTES / d.block_size() as usize) as u64;
    let mut p = page().map_err(IoError::Dma)?;
    sb.encode(crc(), p.as_bytes_mut());
    let mut pages = [Some(p)];
    block_on(d.write(0, blocks, &mut pages))?;
    block_on(storage::flush_shared())
}

/// On each core (`run_on`): its geometry and superblock into its `CoreBoot` (`arg`).
fn probe_here(arg: usize) -> u64 {
    // SAFETY: `arg` points to this core's `CoreBoot` in the boot CPU's vector, which it reads only after this call
    // returned and leaks if the call timed out.
    let slot = unsafe { &mut *(arg as *mut CoreBoot) };
    let Some(d) = disk() else { return 0 };
    let g = geometry(&d);
    slot.geometry = Some(g);
    slot.found = read_super(&d);
    if slot.found == Ok(Found::Blank) {
        slot.log_blank = first_log_sector_blank(&d, g).map_err(|e| match e {
            StartError::Io(e) => e,
            _ => IoError::Broken,
        });
    }
    1
}

/// On each core (`run_on`): carries out its plan (format or recover; module docs) and starts its committer.
fn start_here(arg: usize) -> u64 {
    // SAFETY: as `probe_here`.
    let slot = unsafe { &mut *(arg as *mut CoreBoot) };
    let t0 = time::now();
    let r = slot.plan.ok_or(StartError::NoDisk).and_then(start_core);
    slot.took_ms = time::now().saturating_duration_since(t0).as_millis() as u64;
    let ok = r.is_ok();
    slot.result = Some(r);
    u64::from(ok)
}

/// Formats or recovers this core's range (empty store, no log state, no committer): its LSM engine (manifest and
/// tables) and its log replayed from the checkpoint into its memtables (`lsm::recover`); then starts its committer,
/// its flusher and its readers.
fn start_core(plan: Plan) -> Result<RecoveredLog, StartError> {
    let d = disk().ok_or(StartError::NoDisk)?;
    let g = geometry(&d);
    let sb = match plan {
        Plan::Format { seed } | Plan::FinishFormat { seed } => {
            let log_id = (crate::net::random_seed() as u32).max(1);
            let sb = Superblock::new(g, seed, log_id).ok_or(StartError::Geometry)?;
            write_super(&d, &sb)?;
            sb
        }
        Plan::Recover(sb) | Plan::Formatted(sb) if sb.geometry() == g => sb,
        Plan::Recover(_) | Plan::Formatted(_) => return Err(StartError::Geometry),
    };
    let per_sector = u64::from(sb.wal_sector / sb.block_size);
    let cfg = Config::new(WAL_SECTOR, sb.wal_sectors(), BATCH_SECTORS, sb.log_id, crc()).map_err(StartError::Config)?;
    let (engine, recovered) = open_engine(&d, plan, sb)?;
    // The reserve and small batches from the start: no write zeroes 2 MiB chunks for them later.
    dma::ensure_carved(SizeClass::Block, 2 * KEEP_PAGES + POOL_RESERVE)?;
    let mut bufs = [Pages::new(), Pages::new()];
    if let Some(p) = recovered.wal.pad_through {
        // The first batch pads through `p`: its sectors need pages before the seal.
        bufs[0].back((p + 1 - recovered.wal.next.seq) as usize, 0)?;
    }
    let writer = Writer::new(cfg, bufs, recovered.wal.resume()).map_err(StartError::Config)?;
    let lsn = recovered.wal.next.next_lsn - 1;
    let cell = cell_here().ok_or(StartError::NoStore)?;
    cell.set(Some(CoreWal {
        log: LogState { writer, waker: None, stats: WalStats::default(), full_logged: false },
        sb,
        per_sector,
        pad_pending: recovered.wal.pad_through.is_some(),
        in_flight: false,
        scratch: Vec::new(),
        stop: false,
    }));
    cell.appended.set(lsn);
    cell.durable.set(lsn);
    cell.failed.set(false);
    cell.running.set(true);
    spawn_committer(cell)?;
    super::lsm::install(engine, sb).map_err(|why| {
        error!("{why}");
        StartError::Spawn
    })?;
    Ok(recovered)
}

/// The engine of `start_core`: formatted, or recovered with the log replayed into the memtables. Its own frame: the
/// engine is moved through several temporaries here (debug builds), which would push `start_core` past its stack
/// budget.
#[inline(never)]
fn open_engine(d: &Disk, plan: Plan, sb: Superblock) -> Result<(lsm::Engine, RecoveredLog), StartError> {
    match plan {
        Plan::Format { .. } | Plan::FinishFormat { .. } => {
            let engine =
                lsm::Engine::format(lsm::Config::from_superblock(&sb, crc())).map_err(StartError::LsmConfig)?;
            let wal = Recovered { next: Position::GENESIS, oldest_seq: 0, pad_through: None, records: 0, batches: 0 };
            Ok((engine, RecoveredLog { wal, replayed: 0, skipped: 0, tables: 0, generation: 0 }))
        }
        Plan::Recover(_) => recover_core(d, sb),
        Plan::Formatted(_) => {
            let (engine, r) = recover_core(d, sb)?;
            let w = &r.wal;
            // Nothing is written to a log or a manifest before every core started (a manifest page of an earlier
            // format claims a generation but does not decode with this format's log id: not a commit).
            if w.records != 0 || w.batches != 0 || w.pad_through.is_some() || r.tables != 0 || r.generation != 0 {
                return Err(StartError::NotEmpty);
            }
            Ok((engine, r))
        }
    }
}

/// Spawns this core's committer. Its own frame: the future is built on the stack before it is boxed (debug builds),
/// and it is large.
#[inline(never)]
fn spawn_committer(cell: &'static WalCell) -> Result<(), StartError> {
    // Boxed once: the committer's state (a write's I/O future included) is larger than a task slot.
    if reactor::spawn(Box::pin(committer(cell))).is_err() {
        cell.running.set(false);
        cell.set(None);
        return Err(StartError::Spawn);
    }
    Ok(())
}

/// Whether the first sector of this core's log region (where a log's first batch goes) and the first page of both
/// manifest halves (where a manifest's first commit goes) are all zeros: a blank range holds no log and no manifest.
fn first_log_sector_blank(d: &Disk, g: Geometry) -> Result<bool, StartError> {
    let l = superblock::layout(g).ok_or(StartError::Geometry)?;
    let half = l.manifest.blocks / 2;
    let per_page = u64::from(WAL_SECTOR / d.block_size());
    for lba in [l.wal.start, l.manifest.start, l.manifest.start + half] {
        let mut p = [Some(page()?)];
        block_on(d.read(lba, per_page, &mut p))?;
        if !p[0].as_ref().ok_or(StartError::Io(IoError::Broken))?.as_bytes().iter().all(|&b| b == 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Recovers this core's engine and replays its log from the checkpoint into its store (module docs). The memtables
/// are taken out of the store's cell meanwhile (the reads block on the disk: nothing may reach the store then).
fn recover_core(d: &Disk, sb: Superblock) -> Result<(lsm::Engine, RecoveredLog), StartError> {
    let cap = with_store(|m| m.active().cap()).ok_or(StartError::NoStore)?;
    let mut mem = kvstore::Memtables::new(cap);
    let r = super::lsm::recover(&sb, *d, BATCH_SECTORS, &mut mem);
    let (mut engine, log) = match r {
        Ok(v) => v,
        Err(super::lsm::RecoverFailure::Lsm(e)) => return Err(StartError::Lsm(e)),
        Err(super::lsm::RecoverFailure::Replay { lsn, error }) => return Err(StartError::Replay { lsn, error }),
    };
    if mem.take_tables_dropped() {
        // A replayed FLUSHALL dropped the tables: they go before anything is served.
        let n = super::lsm::remove_tables_now(&mut engine, *d).map_err(StartError::Tables)?;
        info!("kv: CPU {}: a replayed FLUSHALL removed {n} tables", get_cpu_id());
    }
    with_store(|m| *m = mem).ok_or(StartError::NoStore)?;
    Ok((engine, log))
}

/// What the boot found, before the stores exist: off, or on with this seed and a plan per core.
pub(crate) enum Prepared {
    Off,
    On { seed: u64, slots: Vec<CoreBoot> },
}

/// Phase one of the boot (module docs): with the switch `on`, every core's superblock and the decision; reads only.
/// `Err` (logged): refuse.
pub(crate) fn prepare(on: bool) -> Result<Prepared, &'static str> {
    if !on {
        info!("kv: WAL off: writes are not durable");
        return Ok(Prepared::Off);
    }
    let cores = cpu_count();
    if storage::installed().is_none() {
        error!("kv: WAL on, but there is no NVMe storage: not serving (no write would be durable)");
        return Err("kv: no storage for the WAL");
    }
    let mut slots: Vec<CoreBoot> = (0..cores).map(|_| CoreBoot::new()).collect();
    for (c, slot) in slots.iter_mut().enumerate() {
        if let Err(e) = crate::run_on(c, probe_here, slot as *mut CoreBoot as usize) {
            error!("kv: reading CPU {c}'s superblock: {e}; not serving");
            if matches!(e, crate::CallError::Timeout(_)) {
                // The core may still write its slot.
                core::mem::forget(slots);
            }
            return Err("kv: a core did not read its superblock");
        }
    }
    let mut found = Vec::with_capacity(cores);
    for (c, s) in slots.iter().enumerate() {
        let Some(g) = s.geometry else {
            error!("kv: WAL on, but CPU {c} has no NVMe I/O queue: not serving");
            return Err("kv: a core has no disk");
        };
        match s.found {
            Ok(f) => found.push((f, g)),
            Err(e) => {
                error!("kv: reading CPU {c}'s superblock failed ({e:?}): not serving");
                return Err("kv: superblock read failed");
            }
        }
    }
    let seed = match superblock::decide(&found) {
        Decision::Format => {
            let seed = crate::net::random_seed();
            for s in slots.iter_mut() {
                s.plan = Some(Plan::Format { seed });
            }
            info!("kv: blank disk: formatting {cores} WAL ranges");
            seed
        }
        Decision::Recover { seed } => {
            for (s, (f, _)) in slots.iter_mut().zip(&found) {
                if let Found::Valid(sb) = f {
                    s.plan = Some(Plan::Recover(*sb));
                }
            }
            seed
        }
        Decision::Resume { seed } => {
            // Reads only so far: a blank range whose log region holds a log lost its superblock; refuse.
            for (c, s) in slots.iter().enumerate() {
                if s.found == Ok(Found::Blank) && s.log_blank != Ok(true) {
                    error!(
                        "kv: the last format stopped part way, but CPU {c}'s blank range holds a log ({:?}); nothing \
                         was written; not serving",
                        s.log_blank
                    );
                    return Err("kv: a blank range holds a log");
                }
            }
            for (s, (f, _)) in slots.iter_mut().zip(&found) {
                s.plan = Some(match f {
                    Found::Valid(sb) => Plan::Formatted(*sb),
                    _ => Plan::FinishFormat { seed },
                });
            }
            warn!("kv: the last format stopped part way: finishing it (the formatted ranges must hold empty logs)");
            seed
        }
        Decision::Refuse { core, why } => {
            error!(
                "kv: the disk is not usable: CPU {core}'s range: {why:?}; nothing was written; not serving (fix or \
                 clear the disk)"
            );
            return Err("kv: the disk's superblocks were refused");
        }
    };
    Ok(Prepared::On { seed, slots })
}

/// Phase two (after the stores exist and the key hash is seeded): every core formats or recovers its log and starts
/// its committer; then durability is on. `Err` (logged): refuse.
pub(crate) fn start(mut slots: Vec<CoreBoot>) -> Result<(), &'static str> {
    // Cores with a log first: when finishing a format, every formatted core's log is checked empty before a blank
    // core's superblock is written.
    let formats = |p: &Option<Plan>| matches!(p, Some(Plan::Format { .. } | Plan::FinishFormat { .. }));
    let order: Vec<usize> = (0..slots.len())
        .filter(|&c| !formats(&slots[c].plan))
        .chain((0..slots.len()).filter(|&c| formats(&slots[c].plan)))
        .collect();
    let to_format = slots.iter().filter(|s| formats(&s.plan)).count();
    let mut announced = false;
    for c in order {
        let slot = &mut slots[c];
        if formats(&slot.plan) && !announced {
            // Right before the first superblock write (xtask's crash loop kills boots after this line).
            info!("kv: writing the superblocks of {to_format} cores");
            announced = true;
        }
        let r =
            crate::cpu::smp::call::run_on_with_timeout(c, start_here, slot as *mut CoreBoot as usize, RECOVERY_TIMEOUT);
        if let Err(e) = r {
            error!("kv: starting CPU {c}'s WAL: {e}; not serving");
            if matches!(e, crate::CallError::Timeout(_)) {
                core::mem::forget(slots);
            }
            return Err("kv: a core did not start its WAL");
        }
        match &slot.result {
            Some(Ok(r)) => {
                info!(
                    "kv: CPU {c}: WAL recovered {} records ({} skipped: in tables) in {} batches in {} ms; {} \
                     tables, manifest generation {}; next sector {}, LSN {}{}",
                    r.replayed,
                    r.skipped,
                    r.wal.batches,
                    slot.took_ms,
                    r.tables,
                    r.generation,
                    r.wal.next.seq,
                    r.wal.next.next_lsn,
                    if r.wal.pad_through.is_some() { " (padding over a torn batch)" } else { "" }
                );
            }
            Some(Err(StartError::Lsm(lsm::RecoverError::Stale { seq, found }))) => {
                error!(
                    "kv: CPU {c}: the manifest is older than the log (log sector {seq}'s slot holds sector {found} of \
                     a later lap): a newer manifest half was lost; replaying from the older checkpoint would drop \
                     acknowledged writes; nothing was written; not serving"
                );
                return Err("kv: a core's manifest is stale");
            }
            Some(Err(e)) => {
                error!("kv: CPU {c}: WAL not started: {e:?}; not serving");
                return Err("kv: a core's WAL did not start");
            }
            None => return Err("kv: a core did not report"),
        }
    }
    WAL_ON.store(true, Ordering::Release);
    info!("kv: WAL on: {} KiB batches at most, acknowledged once durable", (BATCH_SECTORS as usize * SECTOR) >> 10);
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------------
// Test hooks

/// Test hook: stops this core's committer (when idle) and drops its log state; then formats (with `seed`) or recovers
/// its range again into the (emptied) store and starts a new committer. Every core runs it through `run_on`; the
/// boot CPU's committer runs only inside `block_on`, so this waits there.
#[cfg(test)]
pub(crate) fn restart_here(format_seed: Option<u64>) -> Result<RecoveredLog, StartError> {
    stop_here();
    with_store(|m| *m = kvstore::Memtables::new(m.active().cap())).ok_or(StartError::NoStore)?;
    let plan = match format_seed {
        Some(seed) => Plan::Format { seed },
        None => {
            let d = disk().ok_or(StartError::NoDisk)?;
            match read_super(&d)? {
                Found::Valid(sb) => Plan::Recover(sb),
                _ => return Err(StartError::Geometry),
            }
        }
    };
    start_core(plan)
}

/// Test hook: durability on or off for the whole service (a WAL test's session, with every core's log started).
#[cfg(test)]
pub(crate) fn set_on(on: bool) {
    WAL_ON.store(on, Ordering::Release);
}

/// Test hook: stops this core's committer (when idle) and drops its log state (`restart_here`'s first half).
#[cfg(test)]
pub(crate) fn stop_here() {
    super::lsm::stop_here();
    let Some(cell) = here() else { return };
    cell.with(|w| {
        w.stop = true;
        if let Some(waker) = w.log.waker.take() {
            waker.wake();
        }
    });
    let deadline = time::now() + Duration::from_secs(10);
    if cell.running.get() {
        block_on(poll_fn(|cx| {
            if !cell.running.get() || time::now() >= deadline {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }));
    }
    assert!(!cell.running.get(), "kv: CPU {}'s committer did not stop", get_cpu_id());
    cell.set(None);
    let left = cell.with_remote(|r| r.queue.len + r.syncs.len());
    assert_eq!(left, 0, "kv: CPU {}: stopped with requests held", get_cpu_id());
    cell.appended.set(0);
    cell.durable.set(0);
    cell.failed.set(false);
}

/// Test hook: this core's log state for inspection.
#[cfg(test)]
pub(crate) fn inspect<R>(f: impl FnOnce(&WalInfo) -> R) -> Option<R> {
    let cell = here()?;
    let (held, stalled, syncs) = cell.with_remote(|r| (r.queue.len, r.queue.len - r.queue.done, r.syncs.len()));
    let stats = stats();
    let info = cell.with(|w| WalInfo {
        pending_records: w.log.writer.pending_records(),
        in_flight: w.in_flight,
        held,
        stalled,
        syncs,
        appended: cell.appended.get(),
        durable: cell.durable.get(),
        failed: cell.failed.get(),
        running: cell.running.get(),
        next: w.log.writer.durable_position(),
        backed: [w.log.writer.active_buf_mut().backed(), w.log.writer.in_flight().map_or(0, |(_, b)| b.backed())],
        sb: w.sb,
        stats,
    })?;
    Some(f(&info))
}

/// What [`inspect`] shows.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalInfo {
    pub pending_records: u64,
    pub in_flight: bool,
    pub held: usize,
    pub stalled: usize,
    /// Walks' `KV_SYNC` requests waiting here for durability (or for ring room).
    pub syncs: usize,
    pub appended: u64,
    pub durable: u64,
    pub failed: bool,
    pub running: bool,
    pub next: Position,
    /// Pages backing the active and the in-flight buffer.
    pub backed: [usize; 2],
    pub sb: Superblock,
    pub stats: WalStats,
}

/// Test hook: wakes this core's committer (after `HOLD` is cleared).
#[cfg(test)]
pub(crate) fn kick_here() {
    if let Some(c) = here() {
        c.with(|w| {
            if let Some(waker) = w.log.waker.take() {
                waker.wake();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer that finds too few pages gives back those it took and keeps those it had.
    #[test_case]
    fn wal_a_batch_buffer_short_of_pages_gives_back_what_it_took() {
        let cap = dma::BLOCK_CAP_CHUNKS * SizeClass::Block.per_chunk();
        dma::ensure_carved(SizeClass::Block, cap).expect("memory for the whole pool");
        dma::reclaim(SizeClass::Block);
        let free = || dma::stats(SizeClass::Block).map_or(0, |s| s.free_local);
        let mut pages = Pages::new();
        pages.back(5, 0).expect("five pages");
        let mut held: Vec<DmaBuf> = Vec::new();
        while free() > 40 {
            held.push(dma::alloc(SizeClass::Block).expect("a page"));
        }
        assert_eq!(pages.back(100, 0), Err(DmaError::Exhausted));
        assert_eq!((free(), pages.backed, pages.backed()), (40, 5, 5));
        pages.back(45, 0).expect("the rest");
        assert_eq!((free(), pages.backed()), (0, 45));
        pages.trim(16);
        assert_eq!((free(), pages.backed, pages.backed()), (29, 16, 16));
        // Past the cap with the reserve: refused before a page is taken.
        held.clear();
        let all = free();
        assert_eq!(pages.back(100, cap - POOL_RESERVE - 99), Err(DmaError::Exhausted));
        assert_eq!(free(), all);
    }
}
