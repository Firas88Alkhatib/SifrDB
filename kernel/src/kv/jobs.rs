//! The per-key order of a core's commands and the jobs that wait in it (roadmap 7.3b-ii, 8.1a; ADR 0012), with the
//! write-ahead log on or off.
//!
//! # Jobs
//!
//! A command that cannot run to its answer at once is *deferred*: it becomes a job of the core (allocated once) and
//! its arguments stay lent by the requester (a remote request's own lent memory, or a local request's connection
//! arena) until it is answered. A job waits for an earlier command on its keys (`Waiting`), for a table read or a scan
//! (`Reading`, `Scanning`: the LSM engine's readers, `lsm`, with the log on), or for room (`Ready`, in the retry
//! queue). A `kvstore::seq::Sequencer` keeps later commands on a job's keys (from any connection and any core) behind
//! it until it is done; commands on other keys run on. Replies still wait for durability: a local job's reply carries
//! its log tag; a remote one waits here until the tag is durable (or the ring has room), then goes out.
//!
//! A multi-key job that only asks which of its keys exist (DEL, EXISTS, MSETNX) keeps what its reader found in the
//! tables as two bits per key ([`note_known`]), so that a run after back-pressure needs no second read. Its keys are
//! held, so only time can change such a note: a value noted as existing may reach its expiry before the job runs
//! (ADR 0013: a command judges expiry when it executes). The job keeps the smallest expiry among them, and [`bits`],
//! the one way to the notes, forgets the notes of existing values once the core's cached time has reached it: the job
//! reads those keys again. A key noted as absent stays so.
//!
//! # Holds
//!
//! A part of a multi-key write (a request with [`HOLD_FLAG`]: a multi-key DEL's or FLUSHALL's part on this core,
//! sent by the requester's walk, `server`) keeps its keys after its answer: its job's state is `Holding` until the
//! requester's one-way release ([`KV_UNHOLD`](crate::reactor::kinds::KV_UNHOLD), [`unhold`]) names it by its job id
//! and epoch (a stale epoch is ignored), or until this core's log fails ([`fail_holds`]: nothing is acknowledged from
//! then on, so nothing waits for the release). A hold reserves its job (and so its sequencer slot) before its part
//! changes anything: with none free the part changes nothing and answers [`Fail::Busy`], which the walk sends again
//! later. Holds have their own budget, [`hold_budget`] (every connection of every core's server can have one walk,
//! and a walk one part per core), apart from the [`MAX_JOBS`] jobs that reads and waits use, so holds can never take
//! the jobs a read needs. A part's answer carries its hold and its log tag ([`Outcome::Held`]) and goes out at once,
//! durable or not: the walk asks for that tag's durability itself (`KV_SYNC`, `wal::handle_sync`) before it releases
//! anything. An error answer holds nothing (the job is freed with it, also when an answer is turned into an error
//! after the log failed).
//!
//! **MSETNX** over several cores takes its holds with a read: its check part (`Op::NoneExist`) holds its keys if none
//! exists, and holds nothing if one does (that is an answer, not a success). Its writes then come as requests with
//! [`APPLY_FLAG`] naming the hold, and run as the job that holds the keys ([`begin_apply`]): `Holding`, `Ready` (parked
//! there while there is no room), `Done`, `Holding` again, the same id and epoch throughout. An apply takes no hold and
//! passes no sequencer, so it waits only for room; one that fails ends its hold.
//!
//! # Who runs what again
//!
//! The retrier task (one per core, log on or off) runs the retry queue, the log's stalled remote requests and the
//! remote answers that met a full ring, whenever a job comes free, a hold ends, a scan slot comes free or a ring was
//! full ([`want_retry`]), and once the log or the engine failed (each parked job then ends with the error); the retry
//! queue also runs when a log batch is sealed (the next one is empty then: the only moment a record near the largest
//! is sure to fit while small writes keep coming), after every batch and every flush (`after_batch`, the flusher). A
//! release runs the commands it lets go at once ([`handle_unhold`]).

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::{Cell, UnsafeCell},
    future::poll_fn,
    sync::atomic::{AtomicPtr, Ordering},
    task::{Poll, Waker},
};

use kvstore::{
    exec::{Known, NoTables, TableState},
    scan::Scan,
    seq::{Admit, Keys, Sequencer, Ticket},
    value::expired,
};

use super::{Fail, KeyRef, Op, Outcome, lsm, reply_message, wal};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    mesh::Message,
    reactor::{self, Reply},
};
#[cfg(test)]
use core::sync::atomic::AtomicUsize;

/// Jobs per core for reads, scans and waits (module docs).
pub const MAX_JOBS: usize = 64;
/// The request flag of a multi-key write's part that keeps its keys until its release (module docs, "Holds"). Clear
/// of the op code (bits 0..8), the inline key length (8..16) and the reactor's bits (28..32).
pub(crate) const HOLD_FLAG: u32 = 1 << 16;
/// The request flag of a write under a hold taken before (`payload[4]`: MSETNX's second pass; module docs, "Holds").
pub(crate) const APPLY_FLAG: u32 = 1 << 17;
/// Key positions a multi-key job tracks (the server's argument limit).
const KEY_WORDS: usize = super::server::MAX_ARGS / 64;
/// Holds one `KV_UNHOLD` message can carry (its payload after the count word): the handler's cap on the count. A walk
/// holds one part per core, so it sends one hold per owner and never batches more.
pub(crate) const UNHOLD_BATCH: usize = 5;

const _: () = assert!(super::server::MAX_ARGS % 64 == 0, "a multi-key job tracks whole words of keys");

/// Holds per core: one per connection of every core's server (a walk takes at most one part per core).
pub(crate) fn hold_budget() -> usize {
    super::server::KV_SOCKETS * cpu_count().max(1)
}

/// Jobs per core, holds included.
pub(crate) fn total() -> usize {
    MAX_JOBS + hold_budget()
}

/// Test hook: holds per core allowed now (`usize::MAX`: the budget), so a test can bring a core to its limit.
#[cfg(test)]
pub(crate) static HOLD_LIMIT: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(usize::MAX) }; MAX_CPUS];

/// Who gets a deferred command's answer.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
    /// Core `src`'s request `tag` (answered once its tag is durable).
    Remote { src: usize, tag: u64 },
    /// This core's server: it polls [`take`].
    Local,
}

/// What a job is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobState {
    Free,
    /// Waiting in the sequencer behind an earlier command.
    Waiting,
    /// Holds its keys and waits for (or is in) a table read.
    Reading,
    /// A scan (its `Scan` in `lsm`'s slots) waiting for (or in) a reader.
    Scanning,
    /// Runnable again after back-pressure (`retry`), or about to run.
    Ready,
    /// Answered: a local job's answer waits for [`take`], a remote one's to go out.
    Done,
    /// A part whose answer went out and that keeps its keys until its release (module docs, "Holds").
    Holding,
}

struct Job {
    /// Bumped at each reuse: a stale `Pending` or `Hold` names no job.
    epoch: u32,
    state: JobState,
    /// A job of the hold budget: a part that holds its keys past its answer.
    hold: bool,
    msg: Message,
    target: Target,
    ticket: Option<Ticket>,
    done: Option<(Outcome, u64)>,
    /// Multi-key commands: positions whose table state is known, and of those the ones that exist.
    known: [u64; KEY_WORDS],
    exists: [u64; KEY_WORDS],
    /// The smallest expiry of the values noted in `exists` (0: none of them has one): once this core's cached time
    /// reaches it, `known` and `exists` are no longer what a command may run on ([`bits`]).
    min_expiry: u64,
}

impl Job {
    fn new(hold: bool) -> Job {
        Job {
            epoch: 0,
            state: JobState::Free,
            hold,
            msg: Message::new(0, 0),
            target: Target::Local,
            ticket: None,
            done: None,
            known: [0; KEY_WORDS],
            exists: [0; KEY_WORDS],
            min_expiry: 0,
        }
    }

    /// Forgets what the tables told this job.
    fn forget(&mut self) {
        self.known = [0; KEY_WORDS];
        self.exists = [0; KEY_WORDS];
        self.min_expiry = 0;
    }

    /// A value noted as existing has reached its expiry: every note of an existing value is forgotten (which of them
    /// expired is not kept, only the smallest expiry). The notes of absent keys stay: they stay true.
    fn forget_existing(&mut self) {
        for (known, exists) in self.known.iter_mut().zip(&mut self.exists) {
            *known &= !*exists;
            *exists = 0;
        }
        self.min_expiry = 0;
    }
}

/// A job reserved by `kv::execute` (the command deferred): give it its request with [`submit`], or [`cancel`] it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    id: u16,
    epoch: u32,
}

/// A hold, as a part's answer names it and its release gives it back (module docs, "Holds").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hold {
    pub id: u16,
    pub epoch: u32,
}

impl Hold {
    /// One message word.
    pub(crate) fn pack(self) -> u64 {
        u64::from(self.epoch) << 16 | u64::from(self.id)
    }

    pub(crate) fn unpack(w: u64) -> Hold {
        Hold { id: w as u16, epoch: (w >> 16) as u32 }
    }
}

/// Why a command was deferred.
pub(crate) enum Need {
    /// An earlier command holds one of its keys.
    Wait,
    /// A key must be read from the tables first.
    Read,
    /// A merge scan (begun: the barrier is over).
    Scan(Scan),
}

/// A command's keys as the sequencer takes them.
#[derive(Clone, Copy)]
pub(crate) enum SeqKeys<'a> {
    One(u64),
    /// Every key (a barrier).
    All,
    /// The keys of a lent key list that core `me` owns (of `cores`): every one is tracked.
    Owned {
        keys: &'a [KeyRef],
        cores: usize,
        me: usize,
    },
}

impl SeqKeys<'_> {
    /// As the sequencer takes them, the list's hashes gathered into `buf` (its room kept from boot: no allocation).
    fn keys<'b>(&self, buf: &'b mut Vec<u64>) -> Keys<'b> {
        match *self {
            SeqKeys::One(h) => Keys::One(h),
            SeqKeys::All => Keys::All,
            SeqKeys::Owned { keys, cores, me } => {
                buf.clear();
                if buf.try_reserve(keys.len()).is_err() {
                    // No memory to list them: every key (correct, only slower).
                    return Keys::All;
                }
                buf.extend(keys.iter().filter(|k| shard::owner(k.hash, cores) == me).map(|k| k.hash));
                Keys::Many(buf)
            }
        }
    }
}

/// Bits of a multi-key job as the store's [`Known`]: only whether each key exists (the commands that run on them
/// need no more). They are judged already ([`note_known`], [`bits`]): "exists" is a value that has not expired at
/// the cached time [`bits`] was called at, so it is handed on without an expiry (the only table value in the kernel
/// that is); "absent" is no value, a tombstone or an expired value.
pub(crate) struct Bits {
    known: [u64; KEY_WORDS],
    exists: [u64; KEY_WORDS],
}

impl Known for Bits {
    fn state(&self, i: usize) -> Option<TableState<'_>> {
        let (w, b) = (i / 64, i % 64);
        if self.known.get(w)? >> b & 1 == 0 {
            return None;
        }
        Some(if self.exists[w] >> b & 1 == 1 { TableState::plain(&[]) } else { TableState::Absent })
    }
}

/// A ring of job ids, as many as the core has jobs (a job is in at most one ring at a time).
pub(crate) struct Ring {
    buf: Box<[u16]>,
    head: usize,
    len: usize,
}

impl Ring {
    pub(crate) fn new(cap: usize) -> Ring {
        Ring { buf: (0..cap.max(1)).map(|_| 0).collect(), head: 0, len: 0 }
    }

    pub(crate) fn push(&mut self, id: u16) {
        let cap = self.buf.len();
        debug_assert!(self.len < cap, "kv: a job ring overflowed");
        if self.len < cap {
            self.buf[(self.head + self.len) % cap] = id;
            self.len += 1;
        }
    }

    fn push_front(&mut self, id: u16) {
        let cap = self.buf.len();
        if self.len < cap {
            self.head = (self.head + cap - 1) % cap;
            self.buf[self.head] = id;
            self.len += 1;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn pop(&mut self) -> Option<u16> {
        if self.len == 0 {
            return None;
        }
        let id = self.buf[self.head];
        self.head = (self.head + 1) % self.buf.len();
        self.len -= 1;
        Some(id)
    }
}

/// A remote job's answer waiting for durability or for ring room.
#[derive(Clone, Copy)]
struct Answer {
    /// The job, freed (or holding) once the answer went out (so `answers` never outgrows the jobs).
    id: u16,
    lsn: u64,
    src: usize,
    tag: u64,
    outcome: Outcome,
}

/// Counters of one core's jobs (owner core only; `lsm::LsmStats` shows the first three).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobStats {
    /// Commands deferred: waiting for an earlier one on a key, reading the tables.
    pub waited: u64,
    pub reads: u64,
    /// Remote answers a full ring refused (each sent again by the retrier).
    pub answer_retries: u64,
    /// Holds taken, parts refused for want of one (`Fail::Busy`), parts parked with their hold for want of room (log,
    /// memory), holds released by their release, releases that named no hold any more (stale), and holds freed
    /// because the log failed.
    pub holds: u64,
    pub holds_busy: u64,
    pub holds_parked: u64,
    pub released: u64,
    pub stale_releases: u64,
    pub holds_failed: u64,
    /// Times a multi-key job's notes of existing values were forgotten because one of them reached its expiry
    /// before the job ran with them ([`bits`]): the job read those keys again.
    pub stale_bits: u64,
}

struct Jobs {
    seq: Sequencer<u16>,
    jobs: Box<[Job]>,
    /// Free jobs of the reads' budget and of the holds' (module docs).
    free: Vec<u16>,
    free_holds: Vec<u16>,
    /// Jobs that found no room (log, memory, a scan slot): run again by `kick`.
    retry_q: Ring,
    /// Remote answers waiting for their tag to be durable (released after every log batch, at once with the log
    /// off) or for room in a full ring (the retrier). At most one per job.
    answers: Vec<Answer>,
    /// The hashes of a key list, gathered for the sequencer (room for the server's argument limit, kept).
    keys: Vec<u64>,
    /// Something a parked command may wait for came free, or an answer found a full ring: the retrier runs.
    retry: bool,
    retrier: Option<Waker>,
    stats: JobStats,
}

impl Jobs {
    fn want_retry(&mut self) {
        self.retry = true;
        if let Some(w) = self.retrier.take() {
            w.wake();
        }
    }

    /// A free job of the reads' budget (`hold`: of the holds'), reset.
    fn alloc(&mut self, hold: bool) -> Option<u16> {
        let id = if hold {
            #[cfg(test)]
            if hold_budget() - self.free_holds.len() >= HOLD_LIMIT[get_cpu_id()].load(Ordering::Relaxed) {
                return None;
            }
            self.free_holds.pop()?
        } else {
            self.free.pop()?
        };
        let j = &mut self.jobs[usize::from(id)];
        j.epoch = j.epoch.wrapping_add(1);
        j.ticket = None;
        j.done = None;
        j.forget();
        j.target = Target::Local;
        Some(id)
    }

    /// Gives a job back to its budget, unregistered.
    fn unalloc(&mut self, id: u16) {
        if self.jobs[usize::from(id)].hold { self.free_holds.push(id) } else { self.free.push(id) }
    }

    /// Frees job `id` (its keys released if it still holds them): something that waits for a job may run.
    fn release(&mut self, id: u16) {
        let j = &mut self.jobs[usize::from(id)];
        if j.state != JobState::Free {
            j.state = JobState::Free;
            if let Some(t) = j.ticket.take() {
                self.seq.finish(t);
            }
            // Both lists have room for every job (allocated with it).
            self.unalloc(id);
            self.want_retry();
        }
    }

    fn job(&mut self, p: Pending) -> Option<&mut Job> {
        self.jobs.get_mut(usize::from(p.id)).filter(|j| j.epoch == p.epoch && j.state != JobState::Free)
    }

    /// Ends the hold `h` names (a stale one is ignored): whether it held.
    fn unhold(&mut self, h: Hold) -> bool {
        let live = self
            .jobs
            .get(usize::from(h.id))
            .is_some_and(|j| j.hold && j.epoch == h.epoch && j.state == JobState::Holding);
        if live {
            self.release(h.id);
            self.stats.released += 1;
        } else {
            self.stats.stale_releases += 1;
        }
        live
    }
}

/// Test hook: when each core last applied a part that holds (`APPLY_SEQ` order, 0: never), so a test sees the order
/// a walk visited the cores in.
#[cfg(test)]
pub(crate) static APPLIED_AT: [core::sync::atomic::AtomicU64; MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static APPLY_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The answer naming `hold` if `outcome` is a success of a part of `op` (it then holds). MSETNX's check succeeds only
/// if no key exists; it changed nothing, so nothing has to become durable for it.
fn held(op: Option<Op>, outcome: Outcome, hold: Hold) -> Option<Outcome> {
    if op == Some(Op::NoneExist) {
        return matches!(outcome, Outcome::Int(1)).then_some(Outcome::Held { n: 1, hold, lsn: 0 });
    }
    #[cfg(test)]
    if matches!(outcome, Outcome::Ok | Outcome::Int(_)) {
        let at = APPLY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        APPLIED_AT[get_cpu_id()].store(at, Ordering::SeqCst);
    }
    match outcome {
        Outcome::Ok => Some(Outcome::Held { n: 0, hold, lsn: wal::tag() }),
        Outcome::Int(n) => Some(Outcome::Held { n, hold, lsn: wal::tag() }),
        _ => None,
    }
}

/// One core's jobs (module docs). Allocated by its core, used only there.
#[repr(align(64))]
struct JobsCell {
    /// `state` is borrowed (a nested borrow would be a bug).
    lent: Cell<bool>,
    /// Some command is active or waiting in the sequencer (kept in step with it after every borrow: the hot path's
    /// one load).
    busy: Cell<bool>,
    state: UnsafeCell<Option<Jobs>>,
}

impl JobsCell {
    fn with<R>(&self, f: impl FnOnce(&mut Jobs) -> R) -> Option<R> {
        assert!(!self.lent.replace(true), "kv: jobs re-entered on CPU {}", get_cpu_id());
        // SAFETY: `lent` was false, so this is the only reference to the state; it ends before `lent` is cleared.
        // The cell is only used on its own core.
        let r = unsafe { &mut *self.state.get() }.as_mut().map(|j| {
            let r = f(j);
            self.busy.set(!j.seq.is_idle());
            r
        });
        self.lent.set(false);
        r
    }
}

/// Each core's jobs, allocated by that core in [`setup_here`] and never freed.
static CELLS: [AtomicPtr<JobsCell>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

#[inline]
fn here() -> Option<&'static JobsCell> {
    // `gs:[0]` (one load): every command reads this, and the service runs only after `per_cpu_init`.
    let p = CELLS.get(crate::cpu::current_cpu_index())?.load(Ordering::Acquire);
    // SAFETY: a non-null pointer is this core's leaked `JobsCell`, never freed; only this core uses it.
    unsafe { p.as_ref() }
}

#[inline]
fn with<R>(f: impl FnOnce(&mut Jobs) -> R) -> Option<R> {
    here()?.with(f)
}

/// Builds this core's jobs and starts its retrier (idempotent; `kv::init`, on every core). `false`: no memory, or the
/// retrier could not be spawned.
pub(crate) fn setup_here() -> bool {
    if here().is_some() {
        return true;
    }
    let Some(slot) = CELLS.get(get_cpu_id()) else { return false };
    let (n, holds) = (total(), hold_budget());
    let Some(seq) = Sequencer::new(n) else { return false };
    let mut free = Vec::new();
    let mut free_holds = Vec::new();
    let mut answers = Vec::new();
    let mut keys = Vec::new();
    if free.try_reserve_exact(MAX_JOBS).is_err()
        || free_holds.try_reserve_exact(holds).is_err()
        || answers.try_reserve_exact(n).is_err()
        || keys.try_reserve_exact(super::server::MAX_ARGS).is_err()
    {
        return false;
    }
    free.extend((0..MAX_JOBS as u16).rev());
    free_holds.extend((MAX_JOBS as u16..n as u16).rev());
    let jobs = Jobs {
        seq,
        jobs: (0..n).map(|i| Job::new(i >= MAX_JOBS)).collect(),
        free,
        free_holds,
        retry_q: Ring::new(n),
        answers,
        keys,
        retry: false,
        retrier: None,
        stats: JobStats::default(),
    };
    let cell =
        Box::new(JobsCell { lent: Cell::new(false), busy: Cell::new(false), state: UnsafeCell::new(Some(jobs)) });
    let cell: &'static JobsCell = Box::leak(cell);
    slot.store(core::ptr::from_ref(cell).cast_mut(), Ordering::Release);
    // Boxed once: not every task slot is large enough for it.
    reactor::spawn(Box::pin(retrier(cell))).is_ok()
}

const _: () = assert!(MAX_JOBS + super::server::KV_SOCKETS * MAX_CPUS <= u16::MAX as usize, "job ids are u16");

/// This core's counters.
pub fn stats() -> JobStats {
    with(|j| j.stats).unwrap_or_default()
}

/// Whether no command is deferred: every command may run at once (the hot path: one load).
#[inline]
pub(crate) fn idle() -> bool {
    here().is_none_or(|c| !c.busy.get())
}

/// Whether a command on `keys` must wait for an earlier deferred one.
pub(crate) fn conflicts(keys: &SeqKeys<'_>) -> bool {
    with(|j| {
        let Jobs { seq, keys: buf, .. } = j;
        seq.conflicts(keys.keys(buf))
    })
    .unwrap_or(false)
}

/// Whether a job can be reserved now (a caller that must not find `execute` busy after it placed arguments).
pub(crate) fn job_free() -> bool {
    with(|j| !j.free.is_empty()).unwrap_or(true)
}

/// Reserves a job for a command deferred for `need` (its keys `keys`): `None` if no job (or sequencer slot) is free
/// (back-pressure: retry later). A `Read` holds its keys from here; a `Wait` is queued behind the earlier command.
pub(crate) fn reserve(keys: &SeqKeys<'_>, need: Need) -> Option<Pending> {
    let (scan, need) = match need {
        Need::Scan(s) => (Some(s), None),
        Need::Wait => (None, Some(true)),
        Need::Read => (None, Some(false)),
    };
    let p = with(|j| {
        let id = j.alloc(false)?;
        let Jobs { seq, keys: buf, jobs, stats, .. } = &mut *j;
        let k = keys.keys(buf);
        let state = match need {
            Some(true) => match seq.admit(k, id) {
                Ok(Admit::Wait(t)) => {
                    jobs[usize::from(id)].ticket = Some(t);
                    stats.waited += 1;
                    JobState::Waiting
                }
                // Nothing holds its keys any more (cannot happen within one step) or no slot: retry it later.
                Ok(Admit::Run) | Err(_) => {
                    j.unalloc(id);
                    return None;
                }
            },
            Some(false) => match seq.hold(k, id) {
                Ok(t) => {
                    jobs[usize::from(id)].ticket = Some(t);
                    stats.reads += 1;
                    JobState::Reading
                }
                Err(_) => {
                    j.unalloc(id);
                    return None;
                }
            },
            None => JobState::Scanning,
        };
        let job = &mut j.jobs[usize::from(id)];
        job.state = state;
        Some(Pending { id, epoch: job.epoch })
    })
    .flatten()?;
    if let Some(scan) = scan
        && !lsm::put_scan(p.id, scan)
    {
        with(|j| {
            j.jobs[usize::from(p.id)].state = JobState::Free;
            j.unalloc(p.id);
        });
        return None;
    }
    Some(p)
}

/// Reserves a hold for a multi-key write's part (module docs, "Holds") over `keys`: `None` if none is free (the part
/// changes nothing: `Fail::Busy`). `Some((p, true))`: queued behind an earlier command (deferred; run by
/// [`drain_ready`]); `Some((p, false))`: its keys are held from now: run it now, then [`hold_ran`] (or [`park`]).
pub(crate) fn reserve_hold(keys: &SeqKeys<'_>) -> Option<(Pending, bool)> {
    with(|j| {
        let Some(id) = j.alloc(true) else {
            j.stats.holds_busy += 1;
            return None;
        };
        let Jobs { seq, keys: buf, stats, .. } = &mut *j;
        let k = keys.keys(buf);
        // Every sequencer slot belongs to a job: a job taken means a slot free.
        let r = match seq.admit(k, id) {
            Ok(Admit::Wait(t)) => {
                stats.waited += 1;
                Ok((t, true))
            }
            Ok(Admit::Run) => seq.hold(k, id).map(|t| (t, false)),
            Err(e) => Err(e),
        };
        let Ok((t, waiting)) = r else {
            j.unalloc(id);
            return None;
        };
        j.stats.holds += 1;
        let job = &mut j.jobs[usize::from(id)];
        job.ticket = Some(t);
        job.state = if waiting { JobState::Waiting } else { JobState::Ready };
        Some((Pending { id, epoch: job.epoch }, waiting))
    })
    .flatten()
}

/// A part of `op` that ran at once (`reserve_hold`'s `false`) ended with `outcome`: a success holds its keys and its
/// answer names the hold; anything else frees the hold (nothing to release).
pub(crate) fn hold_ran(p: Pending, op: Op, outcome: Outcome) -> Outcome {
    with(|j| {
        let Some(job) = j.job(p) else { return outcome };
        match held(Some(op), outcome, Hold { id: p.id, epoch: p.epoch }) {
            Some(o) => {
                job.state = JobState::Holding;
                o
            }
            None => {
                j.release(p.id);
                outcome
            }
        }
    })
    .unwrap_or(outcome)
}

/// A part that holds its keys found no room (`Busy`): it runs again from the retry queue, still holding them, as a
/// deferred job (give it its request with [`submit`]). Nothing changed.
pub(crate) fn park(p: Pending) {
    with(|j| {
        if let Some(job) = j.job(p) {
            job.state = JobState::Ready;
            j.retry_q.push(p.id);
            j.stats.holds_parked += 1;
        }
    });
}

/// The job holding `h` takes a write to run under that hold (`msg`, answered to `target`; module docs, "Holds"): its
/// `Pending` and id, or `None` if the hold ended (the log failed). The table states noted for the request that took
/// the hold are forgotten: they answered that request's key list, at that time.
pub(crate) fn begin_apply(h: Hold, msg: Message, target: Target) -> Option<(Pending, u16)> {
    let p = Pending { id: h.id, epoch: h.epoch };
    with(|j| {
        let job = j.job(p).filter(|job| job.hold && job.state == JobState::Holding)?;
        job.state = JobState::Ready;
        job.msg = msg;
        job.target = target;
        job.forget();
        Some((p, p.id))
    })
    .flatten()
}

/// A part that holds its keys (`reserve_hold`'s `false`) needs a table read: deferred, it goes to a reader once
/// [`submit`] gives it its request.
pub(crate) fn defer_read(p: Pending) {
    with(|j| {
        if let Some(job) = j.job(p) {
            job.state = JobState::Reading;
            j.stats.reads += 1;
        }
    });
}

/// Gives a reserved job its request (`msg`: the arguments it lends stay valid until the job is answered) and who
/// gets the answer; a read or a scan goes to a reader now.
pub(crate) fn submit(p: Pending, msg: Message, target: Target) {
    let read = with(|j| {
        let job = j.job(p)?;
        job.msg = msg;
        job.target = target;
        matches!(job.state, JobState::Reading | JobState::Scanning).then_some(())
    })
    .flatten();
    if read.is_some() {
        lsm::to_reader(p.id);
    }
}

/// Gives back a reserved job that was never submitted (its command did not happen).
pub(crate) fn cancel(p: Pending) {
    let was = with(|j| {
        let job = j.job(p)?;
        if let Some(t) = job.ticket.take() {
            j.seq.cancel(t);
        }
        // `release` wakes the retrier (a job and maybe a scan slot came free).
        j.release(p.id);
        Some(())
    })
    .flatten();
    if was.is_some() {
        lsm::drop_scan(p.id);
    }
}

/// Queues a command that found no room after its arguments were placed (a fan-out's local part): it runs again
/// when room frees (`retry_q`: woken by a log batch, a flush, or a job or scan slot coming free). Its keys `keys` are
/// held in the sequencer from now on, so a later command on them (from the same connection or any other) waits for
/// it. `None` if no job or sequencer slot is free (the caller checked [`job_free`]; every sequencer slot belongs to
/// a job).
pub(crate) fn submit_retry(keys: &SeqKeys<'_>, msg: Message, target: Target) -> Option<Pending> {
    with(|j| {
        let id = j.alloc(false)?;
        let Jobs { seq, keys: buf, .. } = &mut *j;
        let Ok(t) = seq.hold(keys.keys(buf), id) else {
            j.unalloc(id);
            return None;
        };
        let job = &mut j.jobs[usize::from(id)];
        job.ticket = Some(t);
        job.state = JobState::Ready;
        job.msg = msg;
        job.target = target;
        let p = Pending { id, epoch: job.epoch };
        j.retry_q.push(id);
        Some(p)
    })
    .flatten()
}

/// A local job's answer once it is done (its outcome and log tag); the job is freed, or holds its keys if its answer
/// names a hold.
pub(crate) fn take(p: Pending) -> Option<(Outcome, u64)> {
    with(|j| {
        let job = j.job(p)?;
        if job.state != JobState::Done {
            return None;
        }
        let done = job.done.take();
        if matches!(done, Some((Outcome::Held { .. }, _))) {
            job.state = JobState::Holding;
        } else {
            j.release(p.id);
        }
        done
    })
    .flatten()
}

/// The request of job `id` (for running it).
pub(crate) fn job_msg(id: u16) -> Option<Message> {
    with(|j| j.jobs.get(usize::from(id)).filter(|j| j.state != JobState::Free).map(|j| j.msg)).flatten()
}

/// What job `id` is doing (`Free` for no such job).
pub(crate) fn state(id: u16) -> JobState {
    with(|j| j.jobs.get(usize::from(id)).map(|j| j.state)).flatten().unwrap_or(JobState::Free)
}

/// Whether job `id` may keep a reader for more than one key's table read (`lsm`, "Fair reads"): a scan (looked at
/// first: KEYS carries its pattern as one key), or a multi-key command's part, also one with a single key of this core
/// (counting them would walk the key list).
pub(crate) fn is_long(id: u16) -> bool {
    with(|j| {
        j.jobs.get(usize::from(id)).is_some_and(|job| {
            job.state == JobState::Scanning || matches!(super::request_keys(&job.msg), super::ReqKeys::Many { .. })
        })
    })
    .unwrap_or(false)
}

/// Job `id` ran to its outcome: its keys are released (a part's success keeps them: module docs, "Holds") and its
/// answer goes out (local: kept for [`take`]; remote: once its tag is durable, a part at once).
pub(crate) fn complete(id: u16, outcome: Outcome) {
    let lsn = wal::tag();
    let remote = with(|j| {
        let Jobs { jobs, seq, answers, .. } = &mut *j;
        let job = jobs.get_mut(usize::from(id))?;
        let op = super::op_from_flags(job.msg.flags);
        let kept = if job.hold { held(op, outcome, Hold { id, epoch: job.epoch }) } else { None };
        if kept.is_none()
            && let Some(t) = job.ticket.take()
        {
            seq.finish(t);
        }
        let outcome = kept.unwrap_or(outcome);
        job.state = JobState::Done;
        match job.target {
            Target::Local => {
                job.done = Some((outcome, lsn));
                None
            }
            Target::Remote { src, tag } => {
                // The job stays taken until its answer is out (`release_held`), so `answers` never holds more than
                // one answer per job: it was allocated with that room and never grows.
                debug_assert!(answers.len() < answers.capacity(), "kv: more answers than jobs");
                answers.push(Answer { id, lsn, src, tag, outcome });
                Some(())
            }
        }
    })
    .flatten();
    if remote.is_some() {
        release_held();
    }
}

/// Job `id` must run again later (back-pressure): to the retry queue.
pub(crate) fn retry(id: u16) {
    with(|j| {
        if let Some(job) = j.jobs.get_mut(usize::from(id)) {
            job.state = JobState::Ready;
            j.retry_q.push(id);
        }
    });
}

/// Job `id` (holding its keys) needs a table read: to a reader.
pub(crate) fn to_read(id: u16) {
    let ok = with(|j| j.jobs.get_mut(usize::from(id)).map(|job| job.state = JobState::Reading)).flatten();
    if ok.is_some() {
        lsm::to_reader(id);
    }
}

/// Job `id` began its scan: its barrier is over (its keys released), the scan goes to a reader. `false` if no scan
/// slot is free (the scan is dropped: run the job again later).
pub(crate) fn to_scan(id: u16, scan: Scan) -> bool {
    if !lsm::put_scan(id, scan) {
        return false;
    }
    with(|j| {
        let job = &mut j.jobs[usize::from(id)];
        if let Some(t) = job.ticket.take() {
            j.seq.finish(t);
        }
        j.jobs[usize::from(id)].state = JobState::Scanning;
    });
    lsm::to_reader(id);
    true
}

/// Records the table state a reader found for position `i` of a multi-key job: `value` is the expiry (0: none) of
/// the value the tables have, `None` for no value (absent or a tombstone). Call it in the synchronous stretch the
/// read ended in. The value is judged here, by this core's cached time (ADR 0013):
/// - one that has expired is noted as absent, which stays true (the cached time never goes back, and the job holds
///   the key, so nobody writes it);
/// - a live one is noted as existing, and the job keeps the smallest expiry of those (`min_expiry`), by which
///   [`bits`] sees that the note has run out.
pub(crate) fn note_known(id: u16, i: usize, value: Option<u64>) {
    let now = reactor::now_ms();
    with(|j| {
        if let Some(job) = j.jobs.get_mut(usize::from(id))
            && i / 64 < KEY_WORDS
        {
            job.known[i / 64] |= 1 << (i % 64);
            if let Some(expiry) = value
                && !expired(expiry, now)
            {
                job.exists[i / 64] |= 1 << (i % 64);
                if expiry != 0 && (job.min_expiry == 0 || expiry < job.min_expiry) {
                    job.min_expiry = expiry;
                }
            }
        }
    });
}

/// The table states known for a multi-key job, good for a run in the same synchronous stretch (the run judges by the
/// cached time this judged by; every user runs the job, or decides what to read, before its next `await`).
///
/// The one place the notes are checked against the time (ADR 0013: a command judges expiry when it executes): if a
/// value noted as existing has reached its expiry (`min_expiry`), the notes of existing values are forgotten, all of
/// them, and those keys come back as not known; the notes of absent keys stay (they stay true). A run with such bits
/// then answers `Read` and the job reads the forgotten keys again (`lsm::read_job`'s loop, or `to_read` from
/// [`kick`]), which notes the expired value as absent. Each key's expiry passes once, so a job reads again at most
/// as often as it has keys with one.
pub(crate) fn bits(id: u16) -> Bits {
    let now = reactor::now_ms();
    with(|j| {
        let Jobs { jobs, stats, .. } = j;
        let job = jobs.get_mut(usize::from(id))?;
        if expired(job.min_expiry, now) {
            job.forget_existing();
            stats.stale_bits += 1;
        }
        Some(Bits { known: job.known, exists: job.exists })
    })
    .flatten()
    .unwrap_or(Bits { known: [0; KEY_WORDS], exists: [0; KEY_WORDS] })
}

/// Runs the commands the sequencer released (their earlier commands finished), in order. None of them ran before, so
/// no table state is known.
pub(crate) fn drain_ready() {
    loop {
        let next = with(|j| {
            let (t, id) = j.seq.next_ready()?;
            let job = &mut j.jobs[usize::from(id)];
            job.ticket = Some(t);
            job.state = JobState::Ready;
            Some(id)
        })
        .flatten();
        let Some(id) = next else { return };
        match super::run_job(id, &NoTables) {
            super::JobRun::Busy => retry(id),
            super::JobRun::Read => to_read(id),
            super::JobRun::Done => {}
        }
    }
}

/// Room may have been freed (a log batch was sealed or completed, a flush ended, a job came free): parked jobs run
/// again in order, until one finds no room again; then the released ones.
///
/// A multi-key job runs with the table states a reader noted for it ([`bits`]), else it would go back to a reader and
/// lose the room it was woken for to smaller writes, again and again. They are still true: a state is noted only for a
/// key no memtable has, the job has held its keys since before the read, so nobody wrote them (a FLUSHALL waits for
/// every held key), and flushes and compactions change where a key's state lies, not the state. Only time changes
/// one: a value noted as existing may have expired while the job was parked. [`bits`] then hands out only the
/// absent keys, the run answers `Read` and the job does go to a reader instead of using the room it was woken for.
/// That wake is not lost: the loop goes on, so the jobs parked behind it run in this same call and get the room, and
/// the job itself comes back here like any job whose read ends without room. It cannot repeat for ever: the expired
/// value is noted as absent from then on, and each key's expiry passes once. A one-key job has no noted state (its
/// reader hands it the value, which is gone by now): it reads again.
pub(crate) fn kick() {
    while let Some(id) = with(|j| j.retry_q.pop()).flatten() {
        // The bits and the run in one synchronous stretch: the run judges at the time the bits were checked at.
        match super::run_job(id, &bits(id)) {
            super::JobRun::Busy => {
                with(|j| j.retry_q.push_front(id));
                break;
            }
            super::JobRun::Read => to_read(id),
            super::JobRun::Done => {}
        }
    }
    drain_ready();
}

/// Answers the remote jobs whose tags are durable now and the parts that hold (all of them, as errors, if the log
/// failed; such an error frees its hold).
pub(crate) fn release_held() {
    let (durable, failed) = (wal::durable(), wal::failed());
    with(|j| {
        let mut i = 0;
        while i < j.answers.len() {
            let a = j.answers[i];
            // A part's answer goes out at once: its walk waits for its durability itself (`KV_SYNC`).
            let part = matches!(a.outcome, Outcome::Held { .. });
            if a.lsn > durable && !failed && !part {
                i += 1;
                continue;
            }
            let outcome = match a.outcome {
                o if a.lsn <= durable || (part && !failed) => o,
                // Its hold goes with it (below): the error names none.
                Outcome::Held { .. } => Outcome::Err(Fail::WalIo),
                o => wal::without_loan(o, Fail::WalIo),
            };
            if reactor::answer(a.src, a.tag, reply_message(outcome)).is_err() {
                // The ring is full: kept (a loan already given back, as its error) for the retrier's next pass.
                j.answers[i].outcome = outcome;
                j.answers[i].lsn = 0;
                if !matches!(outcome, Outcome::Held { .. }) && matches!(a.outcome, Outcome::Held { .. }) {
                    // Its hold already ended: the answer that goes out is the error.
                    j.release_hold_only(a.id);
                }
                j.stats.answer_retries += 1;
                j.want_retry();
                i += 1;
                continue;
            }
            j.answers.swap_remove(i);
            if matches!(outcome, Outcome::Held { .. }) {
                j.jobs[usize::from(a.id)].state = JobState::Holding;
            } else {
                j.release(a.id);
            }
        }
    });
}

impl Jobs {
    /// A remote part's answer turned into an error while it waits for ring room: its keys are released now (the
    /// job stays taken until the answer is out).
    fn release_hold_only(&mut self, id: u16) {
        if let Some(t) = self.jobs[usize::from(id)].ticket.take() {
            self.seq.finish(t);
            self.want_retry();
        }
    }
}

/// After a log batch completed (the committer): held answers, parked jobs.
pub(crate) fn after_batch() {
    release_held();
    kick();
}

/// Wakes the retrier (a scan slot came free).
pub(crate) fn want_retry() {
    with(Jobs::want_retry);
}

/// Ends hold `h` of this core (a walk's release, its own or another core's; module docs, "Holds"): its keys are
/// released and the commands that waited for them run. A stale hold is ignored.
pub(crate) fn unhold(h: Hold) {
    if with(|j| j.unhold(h)).unwrap_or(false) {
        drain_ready();
    }
}

/// Ends hold `h` of this core because its answer became an error (`wal::without_loan`; inside a borrow of the log's
/// queue): the retrier runs what it lets go.
pub(crate) fn end_hold(h: Hold) {
    with(|j| {
        if j.unhold(h) {
            j.stats.released -= 1;
            j.stats.holds_failed += 1;
        }
    });
}

/// The handler of `KV_UNHOLD` (one-way): `payload[0]` holds of this core, packed in `payload[1..]`, released.
pub(crate) fn handle_unhold(_src: usize, m: &Message) -> Reply {
    let n = (m.payload[0] as usize).min(UNHOLD_BATCH);
    let mut any = false;
    for &w in &m.payload[1..=n] {
        any |= with(|j| j.unhold(Hold::unpack(w))).unwrap_or(false);
    }
    if any {
        drain_ready();
    }
    Reply::None
}

/// This core's log failed: every hold ends (nothing is acknowledged any more, so no reader can see a part of a write
/// that a release would have covered; module docs, "Holds"). Releases that come later are stale. The retrier always
/// runs then: no batch will complete any more, so nothing else would run the parked jobs (each ends with the error).
pub(crate) fn fail_holds() {
    with(|j| {
        for id in 0..j.jobs.len() {
            if j.jobs[id].state == JobState::Holding {
                j.release(id as u16);
                j.stats.holds_failed += 1;
            }
        }
        // Outside the committer's borrow of the log: the retrier runs what they let go, and the parked jobs.
        j.want_retry();
    });
}

/// The retrier task of one core (module docs, "Who runs what again"): runs the retry queue, the log's stalled
/// requests and the remote answers again whenever `want_retry` flagged that a job, a hold or a scan slot came free
/// or a ring was full.
async fn retrier(cell: &'static JobsCell) {
    loop {
        poll_fn(|cx| {
            let go = cell.with(|j| {
                if core::mem::take(&mut j.retry) {
                    true
                } else {
                    j.retrier = Some(cx.waker().clone());
                    false
                }
            });
            if go.unwrap_or(false) { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
        release_held();
        wal::run_stalled_here();
        kick();
        // A round that freed jobs (or met a full ring again) flagged another: the rest of this pass runs first
        // (the ring's reader among it).
        wal::yield_once().await;
    }
}

/// Test hook: jobs left behind by an engine stopped with jobs waiting for a reader go to the new engine's readers.
#[cfg(test)]
pub(crate) fn read_again_here() {
    for id in 0..total() as u16 {
        if matches!(state(id), JobState::Reading | JobState::Scanning) {
            lsm::to_reader(id);
        }
    }
}

/// Test hook: this core's jobs in use.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JobsInfo {
    /// Jobs of the reads' budget in use, holds in use, of those the ones holding past their answer, remote answers
    /// waiting, commands registered in the sequencer.
    pub jobs: usize,
    pub holds: usize,
    pub holding: usize,
    /// Jobs in the retry queue.
    pub parked: usize,
    pub answers: usize,
    pub registered: usize,
    pub stats: JobStats,
}

#[cfg(test)]
pub(crate) fn inspect() -> JobsInfo {
    with(|j| JobsInfo {
        jobs: MAX_JOBS - j.free.len(),
        holds: hold_budget() - j.free_holds.len(),
        holding: j.jobs.iter().filter(|job| job.state == JobState::Holding).count(),
        parked: j.retry_q.len,
        answers: j.answers.len(),
        registered: j.seq.len(),
        stats: j.stats,
    })
    .unwrap_or_default()
}
