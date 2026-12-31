//! The key-value service (roadmap 4.5, ADR 0005): one [`kv::Store`](kvstore::Store) per core, owning a slice of the
//! keyspace, and the Redis server ([`server`]) that receives requests on every serving core (each with its own
//! virtio-net queue pair, roadmap 4.3b) and runs each command on the owner of its key.
//!
//! # Ownership
//!
//! A key's owner is `shard::owner(hash, cpu_count())`, `hash` being the boot's key hash ([`hasher`], seeded once per
//! boot from RDRAND, the same on every core). Only the owner touches its store, its table and its values' memory:
//! values are allocated, mutated and freed on their owner only. The requester (the core whose server received the
//! request) hashes the key once and sends the hash along, so the owner does not hash again.
//!
//! # A command on another core
//!
//! The requester sends one mesh request (`reactor::request`, kind `KV`). A key of up to [`INLINE_KEY`] bytes travels
//! inside the message; any other argument (a value, a longer key, a multi-key command's key list) is *lent*: the
//! requester copies it into memory it owns and that nothing else references (the connection's arena, or a block of the
//! request's own: `server`), and the message carries raw pointers to it. The requester reaches that memory only through
//! raw pointers derived from the allocation's own pointer, writes only parts no request in flight holds, and neither
//! frees nor reuses a request's part until it has read the answer; so the owner's shared reads alias no reference or
//! write of the requester (the arguments never point into the socket's buffer, which smoltcp borrows whole and mutably
//! on every receive). The owner runs the command inside its mesh poll (synchronously, `execute`) and answers with an
//! [`Outcome`] in the reply message itself: OK, nil, an integer, an error code, a value of up to [`SMALL`] bytes copied
//! in, or, for a larger value, a [`Loan`](kvstore::Loan): a reference the owner takes on the value, which keeps its
//! bytes alive and unchanged (copy-on-write) however the key changes meanwhile. The requester streams a lent value
//! straight from the owner's memory into the socket (zero copy: one copy in all, into the transmit buffer), then gives
//! the loan back with a one-way `KV_RELEASE` message (up to [`RELEASE_BATCH`] loans per message); the owner drops the
//! reference, freeing the bytes if the key moved on. Cost: one extra mesh message per large remote GET (batched), no
//! copy of the value through an intermediate buffer, no allocation on the requester.
//!
//! Ordering: the ring the reply arrives on orders the owner's writes (store, reference count) before the requester's
//! reads (release/acquire of the SPSC ring); the requester's reads of a lent value end before it sends the release
//! (the ring's release), so the owner frees nothing that is still read.
//!
//! # Commands over several cores
//!
//! A command over keys of several cores runs as one part per owner. A multi-key read (EXISTS, MGET) sends its parts at
//! once and may straddle a concurrent write. MGET's part is one block with every value of that core, small ones
//! copied and large ones lent, given back by one release ([`gather`]). A multi-key write (multi-key DEL, MSET, MSETNX,
//! FLUSHALL) is isolated against single-key commands (ADR 0012): its parts go one core at a time in ascending order,
//! each admitted through its owner's sequencer and keeping its keys held ([`jobs`], with the log on or off) until the
//! requester releases them, once every part is applied and durable. MSETNX visits its cores twice: a check that takes
//! the holds and changes nothing, then the writes under those same holds. Not atomic across a crash: each core's log
//! keeps its own part, whole or not at all. A write whose keys one core owns is that core's one step: no hold.
//!
//! # Memory
//!
//! Each store may charge [`MEMORY_CAP`] bytes (`kv::entry_cost`: key and value allocations as the heap rounds them,
//! fixed overhead); a write that would grow it past that, or whose allocation the heap refuses, gets Redis's `OOM`
//! error. Each core's heap takes its memory from the frame allocator on demand (roadmap 7.1b), so the caps are the
//! bound (all of them together are a small part of the VM's memory); the frame allocator running dry is the outer one.
//!
//! # Durability
//!
//! With the write-ahead log on (`wal`, roadmap 6.2; fw_cfg `opt/sifrdb/wal`, on by default) every write goes through
//! the owner's log before it is applied, and every reply waits until what it may have seen is durable (`wal` module
//! docs). `init` recovers the logs into the stores before anything is served; the key hash's seed then comes from the
//! disk.

pub mod gather;
pub mod jobs;
pub mod lsm;
pub mod server;
pub mod wal;

#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use core::{
    cell::{Cell, UnsafeCell},
    slice,
    sync::atomic::{AtomicPtr, AtomicU64, Ordering},
};

use alloc::vec::Vec;

use kvstore::{
    KvError, Loan, Memtables,
    exec::{self, Known, NoTables},
    gather::Item,
    logged::NoLog,
};
use shard::KeyHasher;
use spin::Once;

use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    mesh::Message,
    reactor::Reply,
    run_on_all,
};
use jobs::Hold;

/// Bytes each core's store may charge (module docs). The largest value (`server::MAX_VALUE`, charged as the 8 MiB page
/// run the heap takes for it) fits twice on an empty core.
pub const MEMORY_CAP: usize = 24 << 20;
/// Values up to this many bytes travel inside the reply message; larger ones are lent.
pub const SMALL: usize = 32;
/// Loans per `KV_RELEASE` message.
pub const RELEASE_BATCH: usize = 5;

/// The boot's key hash: the same on every core (`init` seeds it before any request).
static HASHER: Once<KeyHasher> = Once::new();

/// The key hash every core routes with. Before [`init`]: a fixed seed (tests that run before it still route
/// consistently).
#[inline]
pub fn hasher() -> KeyHasher {
    *HASHER.get().unwrap_or(&KeyHasher::new(0))
}

/// One core's memtables (`kvstore::Memtables`: the active store and, with the WAL on, the frozen ones being flushed:
/// `lsm`), used only by that core. `lent` refuses a nested borrow (a handler re-entering the server's own use of the
/// store, which cannot happen today: the device poll and the mesh poll never nest).
struct OwnedStore {
    lent: Cell<bool>,
    store: UnsafeCell<Memtables>,
}

/// Each core's store, written once by that core in `init`, then only read (by that core): no false sharing.
static STORES: [AtomicPtr<OwnedStore>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];

/// Commands executed per core (tests: which core ran a command), one 128-byte block each.
#[repr(align(128))]
struct Counter(AtomicU64);
static EXECUTED: [Counter; MAX_CPUS] = [const { Counter(AtomicU64::new(0)) }; MAX_CPUS];

/// Commands core `cpu` executed on its store.
pub fn executed(cpu: usize) -> u64 {
    EXECUTED.get(cpu).map_or(0, |c| c.0.load(Ordering::Relaxed))
}

/// Builds every core's store (each on its own core), seeds the key hash and, with the WAL on, formats or recovers
/// every core's log into its store (`wal`: the seed then comes from the disk). Idempotent; call on the BSP after
/// `reactor::init` and the NVMe probe, outside `block_on`, before serving. `Err` (logged): the server must not serve
/// (a disk it must not touch, or no storage with the WAL on).
pub fn init() -> Result<(), &'static str> {
    init_once(wal::switch_from_fw_cfg)
}

/// Test builds: `init` with the WAL off (the test binary stops storage after boot; the WAL tests start it and a log
/// session of their own, `tests::wal`). Call before anything else calls `init`.
#[cfg(test)]
pub(crate) fn init_for_tests() -> Result<(), &'static str> {
    init_once(|| false)
}

/// The seed of the key hash (`init`).
static SEED: Once<u64> = Once::new();

/// The key hash's seed (`init`), for a WAL test that formats a log for the running stores.
#[cfg(test)]
pub(crate) fn seed() -> u64 {
    *SEED.get().expect("kv::init")
}

fn init_once(wal_on: impl FnOnce() -> bool) -> Result<(), &'static str> {
    static DONE: Once<Result<(), &'static str>> = Once::new();
    *DONE.call_once(|| {
        let on = wal_on();
        if on {
            lsm::read_fw_cfg();
        }
        let prepared = wal::prepare(on)?;
        let seed = match &prepared {
            wal::Prepared::Off => crate::net::random_seed(),
            wal::Prepared::On { seed, .. } => *seed,
        };
        SEED.call_once(|| seed);
        HASHER.call_once(|| KeyHasher::new(seed));
        let mut ok = 0;
        run_on_all(setup_store, MEMORY_CAP, |_, made| ok += made as usize)
            .map_err(|_| "kv: a core did not build its store")?;
        if ok != cpu_count() {
            return Err("kv: a core could not build its store");
        }
        info!("kv: {} stores of up to {} MiB, key hash seeded", ok, MEMORY_CAP >> 20);
        if let wal::Prepared::On { slots, .. } = prepared {
            wal::start(slots)?;
        }
        Ok(())
    })
}

/// On each core: its store (never freed). 1 on success.
fn setup_store(cap: usize) -> u64 {
    let Some(slot) = STORES.get(get_cpu_id()) else { return 0 };
    if !slot.load(Ordering::Relaxed).is_null() {
        return 1;
    }
    // The jobs and the remote queue first (log on or off): requests may wait in them once the store serves.
    if !jobs::setup_here() || !wal::setup_here() {
        return 0;
    }
    let store = Box::new(OwnedStore { lent: Cell::new(false), store: UnsafeCell::new(Memtables::new(cap)) });
    slot.store(Box::into_raw(store), Ordering::Release);
    1
}

/// Runs `f` on this core's memtables; `None` before `init` (or on a core without one). Borrow order: `f` must not
/// borrow the LSM state (`lsm`'s `LsmCell::with` may hold this borrow inside its own, never the other way round).
#[inline]
pub(crate) fn with_store<R>(f: impl FnOnce(&mut Memtables) -> R) -> Option<R> {
    let p = STORES.get(get_cpu_id())?.load(Ordering::Acquire);
    // SAFETY: a non-null pointer is this core's leaked `OwnedStore`, never freed; only this core uses it.
    let owned = unsafe { p.as_ref() }?;
    assert!(!owned.lent.replace(true), "kv: store re-entered on CPU {}", get_cpu_id());
    // SAFETY: `lent` was false, so this is the only `&mut`; it ends before `lent` is cleared.
    let r = f(unsafe { &mut *owned.store.get() });
    owned.lent.set(false);
    Some(r)
}

/// Test hook: sets core `cpu`'s memory cap (through `run_on`); the previous cap.
#[cfg(test)]
pub(crate) fn set_memory_cap(cpu: usize, cap: usize) -> usize {
    fn set(cap: usize) -> u64 {
        with_store(|m| {
            let s = m.active_mut();
            let old = s.cap();
            s.set_cap(cap);
            old as u64
        })
        .unwrap_or(0)
    }
    if cpu == get_cpu_id() { set(cap) as usize } else { crate::run_on(cpu, set, cap).unwrap_or(0) as usize }
}

/// What a command does on its owner (the message's `flags`, low byte: `Op::code`).
pub(crate) use kvstore::exec::Op;

/// The op of a request message's flags.
pub(crate) fn op_from_flags(flags: u32) -> Option<Op> {
    Op::from_code((flags & 0xFF) as u8)
}

/// One key of a multi-key command, lent to its owner (pointer and length into the requester's buffers).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct KeyRef {
    pub ptr: *const u8,
    pub len: usize,
    pub hash: u64,
}

impl Default for KeyRef {
    fn default() -> Self {
        KeyRef { ptr: core::ptr::null(), len: 0, hash: 0 }
    }
}

/// The arguments of one command.
#[derive(Clone, Copy)]
pub(crate) enum Args<'a> {
    /// One key (with its hash), a value (SET, GETSET, APPEND) and a number (INCRBY's increment).
    Key {
        hash: u64,
        key: &'a [u8],
        value: &'a [u8],
        n: i64,
    },
    /// Keys of several owners: this core takes the ones it owns (of `cores`).
    Keys {
        keys: &'a [KeyRef],
        cores: usize,
    },
    /// The same with a value per key (MSET, MSETNX): `values` is as long as `keys`.
    Pairs {
        keys: &'a [KeyRef],
        values: &'a [Lent],
        cores: usize,
    },
    None,
}

/// Why a command failed on its owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Fail {
    NotInteger = 1,
    Overflow,
    Oom,
    /// The request reached a core without a store, or was malformed (a bug).
    Internal,
    /// The owner's write-ahead log has no room left (`wal`).
    WalFull,
    /// The owner's write-ahead log failed an I/O (`wal`).
    WalIo,
    /// The owner's table area has no room for a flush (`lsm`).
    DiskFull,
    /// A read of the owner's tables failed, or a table write broke its engine (`lsm`).
    TableIo,
    /// A multi-key write's part found no hold free (`jobs`): nothing changed, the walk sends it again. Never a
    /// client's reply.
    Busy,
    /// An MGET's values read from the tables would pass the owner's budget for them ([`gather`]).
    GatherOom,
}

impl Fail {
    fn from_code(code: u64) -> Fail {
        match code {
            1 => Fail::NotInteger,
            2 => Fail::Overflow,
            3 => Fail::Oom,
            5 => Fail::WalFull,
            6 => Fail::WalIo,
            7 => Fail::DiskFull,
            8 => Fail::TableIo,
            9 => Fail::Busy,
            10 => Fail::GatherOom,
            _ => Fail::Internal,
        }
    }

    /// Redis's error text.
    pub(crate) fn text(self) -> &'static [u8] {
        match self {
            Fail::NotInteger => shard::command::ERR_NOT_INTEGER,
            Fail::Overflow => shard::command::ERR_OVERFLOW,
            Fail::Oom => shard::command::ERR_OOM,
            Fail::Internal | Fail::Busy => b"ERR internal error",
            Fail::WalFull => shard::command::ERR_WAL_FULL,
            Fail::WalIo => shard::command::ERR_WAL_IO,
            Fail::DiskFull => shard::command::ERR_DISK_FULL,
            Fail::TableIo => shard::command::ERR_TABLE_IO,
            Fail::GatherOom => shard::command::ERR_GATHER_OOM,
        }
    }
}

impl From<KvError> for Fail {
    fn from(e: KvError) -> Fail {
        match e {
            KvError::NotInteger => Fail::NotInteger,
            KvError::Overflow => Fail::Overflow,
            KvError::Oom => Fail::Oom,
        }
    }
}

/// A command's result, as it travels back in a reply message (module docs).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Outcome {
    Ok,
    Nil,
    Int(i64),
    Err(Fail),
    /// A value of at most `SMALL` bytes, copied.
    Small {
        len: u8,
        bytes: [u8; SMALL],
    },
    /// A larger value, lent: `ptr`/`len` are its bytes, `raw` the loan (`Loan::into_raw`), released on `core`.
    Loan {
        ptr: *const u8,
        len: usize,
        raw: usize,
        core: usize,
    },
    /// KEYS's part of one core: `count` keys, encoded as RESP bulk strings back to back in a lent value (`raw` 0
    /// and `len` 0 when there are none).
    Keys {
        ptr: *const u8,
        len: usize,
        raw: usize,
        core: usize,
        count: u64,
    },
    /// A multi-key write's part applied on its owner (`n`: its count, DEL's keys deleted), or MSETNX's check passed
    /// there (none of its keys exists), whose keys stay held until the walk releases `hold` (`jobs`, ADR 0012).
    /// Answered at once: `lsn` is the owner's log tag the part is durable at (0: nothing to wait for, as for a
    /// check), which the walk waits for (`KV_SYNC`) before any release.
    Held {
        n: i64,
        hold: jobs::Hold,
        lsn: u64,
    },
    /// MGET's part of one core: `n` items (one per key it owns, in request order) in a block it lends, with every
    /// value they point to; `raw` gives all of it back ([`gather`]).
    Many {
        ptr: *const Item,
        n: usize,
        raw: usize,
        core: usize,
    },
}

const _: () = assert!(size_of::<Outcome>() == 48, "a reply is copied often: its message's payload, no more");

const R_OK: u64 = 0;
const R_NIL: u64 = 1;
const R_INT: u64 = 2;
const R_ERR: u64 = 3;
const R_SMALL: u64 = 4;
const R_LOAN: u64 = 5;
const R_KEYS: u64 = 6;
const R_HELD: u64 = 7;
const R_MANY: u64 = 8;

impl Outcome {
    /// A value's reply: copied if small, else lent.
    fn value(v: &kvstore::Value) -> Outcome {
        let data = v.as_slice();
        if data.len() <= SMALL { Outcome::small(data) } else { Outcome::lent(v.lend(), data.len()) }
    }

    /// At most `SMALL` bytes, copied.
    fn small(data: &[u8]) -> Outcome {
        let len = data.len().min(SMALL);
        let mut bytes = [0; SMALL];
        bytes[..len].copy_from_slice(&data[..len]);
        Outcome::Small { len: len as u8, bytes }
    }

    fn lent(loan: Loan, len: usize) -> Outcome {
        let ptr = loan.as_slice().as_ptr();
        Outcome::Loan { ptr, len, raw: loan.into_raw(), core: get_cpu_id() }
    }

    /// Into a reply payload (the core that executed goes into the flags).
    fn to_payload(self) -> [u64; 6] {
        let mut p = [0u64; 6];
        match self {
            Outcome::Ok => p[0] = R_OK,
            Outcome::Nil => p[0] = R_NIL,
            Outcome::Int(v) => {
                p[0] = R_INT;
                p[1] = v as u64;
            }
            Outcome::Err(f) => {
                p[0] = R_ERR;
                p[1] = f as u64;
            }
            Outcome::Small { len, bytes } => {
                p[0] = R_SMALL;
                p[1] = u64::from(len);
                for (i, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
                    let mut w = [0; 8];
                    w.copy_from_slice(chunk);
                    p[2 + i] = u64::from_le_bytes(w);
                }
            }
            Outcome::Loan { ptr, len, raw, core: _ } => {
                p[0] = R_LOAN;
                p[1] = ptr as u64;
                p[2] = len as u64;
                p[3] = raw as u64;
            }
            Outcome::Keys { ptr, len, raw, core: _, count } => {
                p[0] = R_KEYS;
                p[1] = ptr as u64;
                p[2] = len as u64;
                p[3] = raw as u64;
                p[4] = count;
            }
            Outcome::Held { n, hold, lsn } => {
                p[0] = R_HELD;
                p[1] = n as u64;
                p[2] = hold.pack();
                p[3] = lsn;
            }
            Outcome::Many { ptr, n, raw, core: _ } => {
                p[0] = R_MANY;
                p[1] = ptr as u64;
                p[2] = n as u64;
                p[3] = raw as u64;
            }
        }
        p
    }

    /// From a reply of core `src`.
    pub(crate) fn from_reply(src: usize, m: &Message) -> Outcome {
        let p = &m.payload;
        match p[0] {
            R_OK => Outcome::Ok,
            R_NIL => Outcome::Nil,
            R_INT => Outcome::Int(p[1] as i64),
            R_ERR => Outcome::Err(Fail::from_code(p[1])),
            R_SMALL => {
                let mut bytes = [0u8; SMALL];
                for (i, chunk) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                    chunk.copy_from_slice(&p[2 + i].to_le_bytes());
                }
                Outcome::Small { len: (p[1] as usize).min(SMALL) as u8, bytes }
            }
            R_LOAN => Outcome::Loan { ptr: p[1] as *const u8, len: p[2] as usize, raw: p[3] as usize, core: src },
            R_KEYS => {
                Outcome::Keys { ptr: p[1] as *const u8, len: p[2] as usize, raw: p[3] as usize, core: src, count: p[4] }
            }
            R_HELD => Outcome::Held { n: p[1] as i64, hold: jobs::Hold::unpack(p[2]), lsn: p[3] },
            R_MANY => Outcome::Many { ptr: p[1] as *const Item, n: p[2] as usize, raw: p[3] as usize, core: src },
            _ => Outcome::Err(Fail::Internal),
        }
    }
}

const _: () = assert!(SMALL == 4 * 8, "a small value fills payload[2..6]");

/// What running a command on its owner did ([`execute`]).
#[derive(Debug)]
pub(crate) enum Ran {
    /// Its outcome. The reply must wait for [`wal::tag`] to be durable.
    Done(Outcome),
    /// No room now (the log's batch, or `lsm`'s back-pressure): run it again later. Nothing changed.
    Busy,
    /// Deferred to a job (`jobs`: a table read, a scan, an earlier command on its key, or a part that found no room
    /// while it holds its keys): give the job its request with owned arguments (`jobs::submit`), or `jobs::cancel`
    /// it. Nothing changed yet.
    Defer(jobs::Pending),
}

/// What [`run`] did with a command.
enum Step {
    Done(Outcome),
    Busy,
    /// An earlier deferred command holds one of its keys.
    Wait,
    /// A key must be read from the tables.
    Read,
    /// A merge scan was begun.
    Scan(kvstore::scan::Scan),
}

/// What [`run_job`] did with a deferred command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobRun {
    /// Answered, or handed to a scan.
    Done,
    /// No room: run it again later (`jobs::retry`).
    Busy,
    /// A key must still be read from the tables (`jobs::to_read`).
    Read,
}

/// Runs `op` on this core's store (through its write-ahead log and LSM engine when the log is on: `wal`, `lsm`).
/// Shared by the requester's local path and the owner's handler.
pub(crate) fn execute(op: Op, args: Args<'_>) -> Ran {
    let me = get_cpu_id();
    let step = run(op, args, &NoTables, true);
    if !matches!(step, Step::Busy)
        && let Some(c) = EXECUTED.get(me)
    {
        c.0.store(c.0.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }
    let need = match step {
        Step::Done(o) => return Ran::Done(o),
        Step::Busy => return Ran::Busy,
        Step::Wait => jobs::Need::Wait,
        Step::Read => jobs::Need::Read,
        Step::Scan(s) => jobs::Need::Scan(s),
    };
    jobs::reserve(&seq_keys(op, &args, me), need).map_or(Ran::Busy, Ran::Defer)
}

/// Runs a multi-key write's part (a request with `jobs::HOLD_FLAG`; ADR 0012) here: its hold is reserved first, then
/// it waits for earlier commands on its keys or runs; its success keeps its keys held ([`Outcome::Held`]). No hold
/// free: `Fail::Busy`, nothing changed. Room missing after the hold was taken: parked as a job that keeps holding.
fn execute_held(op: Op, args: Args<'_>) -> Ran {
    let me = get_cpu_id();
    let Some((p, waiting)) = jobs::reserve_hold(&seq_keys(op, &args, me)) else {
        return Ran::Done(Outcome::Err(Fail::Busy));
    };
    if waiting {
        return Ran::Defer(p);
    }
    // Its keys are held: no order check.
    let step = run(op, args, &NoTables, false);
    if !matches!(step, Step::Busy)
        && let Some(c) = EXECUTED.get(me)
    {
        c.0.store(c.0.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }
    match step {
        Step::Done(o) => Ran::Done(jobs::hold_ran(p, op, o)),
        Step::Busy | Step::Wait => {
            jobs::park(p);
            Ran::Defer(p)
        }
        Step::Read => {
            jobs::defer_read(p);
            Ran::Defer(p)
        }
        // A write's part never scans.
        Step::Scan(_) => {
            jobs::cancel(p);
            Ran::Done(Outcome::Err(Fail::Internal))
        }
    }
}

/// Runs a deferred command (job `id` of `lsm`) again, with the table states read for it (`known`): its keys are
/// held, so it does not check the order again.
pub(crate) fn run_job(id: u16, known: &dyn Known) -> JobRun {
    let Some(m) = jobs::job_msg(id) else { return JobRun::Done };
    let step =
        with_request(&m, |op, args| run(op, args, known, false)).unwrap_or(Step::Done(Outcome::Err(Fail::Internal)));
    finish_job(id, step)
}

/// What becomes of job `id` after a run did `step`.
fn finish_job(id: u16, step: Step) -> JobRun {
    match step {
        Step::Done(o) => {
            jobs::complete(id, o);
            JobRun::Done
        }
        Step::Busy | Step::Wait => JobRun::Busy,
        Step::Read => JobRun::Read,
        Step::Scan(s) => {
            if jobs::to_scan(id, s) {
                JobRun::Done
            } else {
                JobRun::Busy
            }
        }
    }
}

/// Runs a write under the hold its request names (MSETNX's second pass: `jobs::APPLY_FLAG`), as the job that already
/// holds its keys: no order check, no new hold. The answer always comes from the job, success or error (`target`;
/// local: [`jobs::take`] with the `Pending` returned). `None`: that hold is gone (the log failed). No room: the job
/// parks and still holds.
pub(crate) fn apply_held(m: &Message, target: jobs::Target) -> Option<jobs::Pending> {
    let (p, id) = jobs::begin_apply(Hold::unpack(m.payload[4]), *m, target)?;
    match run_job(id, &NoTables) {
        JobRun::Done => {}
        JobRun::Busy => jobs::park(p),
        JobRun::Read => jobs::to_read(id),
    }
    Some(p)
}

/// Runs `op` once (module docs of `jobs` and `lsm`): `fresh` commands first check the per-key order (log on or off:
/// one load while nothing waits); writes make room first.
fn run(op: Op, args: Args<'_>, known: &dyn Known, fresh: bool) -> Step {
    let me = get_cpu_id();
    // The time this command judges expiries by (ADR 0013): this core's cached time, the same for the whole pass. Read
    // here, when the command executes (a deferred one runs again after its table read and judges then).
    let now = crate::reactor::now_ms();
    if fresh && !jobs::idle() && jobs::conflicts(&seq_keys(op, &args, me)) {
        return Step::Wait;
    }
    if !wal::on() {
        // Without a log no record is built (an empty scratch that never allocates) and no table exists.
        let r = with_store(|m| {
            with_args(args, me, |a| classify(exec::execute::<NoLog>(m, None, op, a, known, now, &mut Vec::new())))
        });
        return match r {
            Some(Classified::Done(o)) => Step::Done(o),
            Some(Classified::Scan) if op == Op::Keys => Step::Done(list_keys(pattern_of(&args), now)),
            Some(Classified::Gather) => gather::first_run(&args),
            _ => Step::Done(Outcome::Err(Fail::Internal)),
        };
    }
    // MSETNX's check sees a core that cannot take its writes before any core writes.
    if op == Op::NoneExist
        && let Some(f) = lsm::refuses_adds()
    {
        return Step::Done(Outcome::Err(f));
    }
    let bound = record_bound(op, &args, me);
    if op.writes() {
        let kind = match op {
            Op::Del | Op::DelMany => lsm::WriteKind::Deletes,
            Op::FlushAll => lsm::WriteKind::FlushAll,
            _ => lsm::WriteKind::Adds,
        };
        match lsm::admit(mem_growth(op, &args, me), bound, kind) {
            Ok(()) => {}
            Err(wal::Room::Busy) => return Step::Busy,
            Err(wal::Room::Fail(f)) => return Step::Done(Outcome::Err(f)),
        }
    }
    match if bound == 0 { Ok(()) } else { wal::reserve(bound) } {
        Ok(()) => {}
        Err(wal::Room::Busy) => return Step::Busy,
        Err(wal::Room::Fail(f)) => return Step::Done(Outcome::Err(f)),
    }
    let r = with_store(|m| {
        wal::with_log(|log, scratch| {
            with_args(args, me, |a| classify(exec::execute(m, Some(log), op, a, known, now, scratch)))
        })
    })
    .flatten();
    match r {
        None => Step::Done(Outcome::Err(Fail::Internal)),
        Some(Classified::Done(o)) => {
            if op == Op::FlushAll && matches!(o, Outcome::Ok) {
                lsm::after_flush_all();
            }
            Step::Done(o)
        }
        Some(Classified::Busy) => Step::Busy,
        Some(Classified::Read) => Step::Read,
        // Whatever `known` says: the values an MGET's job reads stay with its reader (`gather::read`).
        Some(Classified::Gather) => gather::first_run(&args),
        Some(Classified::Scan) => {
            let older = with_store(|m| m.has_older()).unwrap_or(false);
            if op == Op::Keys && !older {
                return Step::Done(list_keys(pattern_of(&args), now));
            }
            let pattern = if op == Op::Keys { Some(pattern_of(&args)) } else { None };
            match lsm::begin_scan(pattern) {
                Ok(scan) => Step::Scan(scan),
                Err(wal::Room::Busy) => Step::Busy,
                Err(wal::Room::Fail(f)) => Step::Done(Outcome::Err(f)),
            }
        }
    }
}

/// KEYS's pattern (its key argument).
fn pattern_of<'a>(args: &Args<'a>) -> &'a [u8] {
    match args {
        Args::Key { key, .. } => key,
        _ => b"*",
    }
}

/// The keys the sequencer orders `op` by on core `me`: a key list's keys of this core, all of them tracked.
pub(crate) fn seq_keys<'a>(op: Op, args: &Args<'a>, me: usize) -> jobs::SeqKeys<'a> {
    match (op, args) {
        (Op::DbSize | Op::FlushAll | Op::Keys, _) => jobs::SeqKeys::All,
        (_, Args::Key { hash, .. }) => jobs::SeqKeys::One(*hash),
        (_, Args::Keys { keys, cores } | Args::Pairs { keys, cores, .. }) => {
            jobs::SeqKeys::Owned { keys, cores: *cores, me }
        }
        _ => jobs::SeqKeys::All,
    }
}

/// How much a write may grow core `me`'s active store (an estimate for `lsm::admit`; the store's cap is the real
/// check).
fn mem_growth(op: Op, args: &Args<'_>, me: usize) -> usize {
    use kvstore::{Value, entry_cost, value::HEADER};
    match (op, args) {
        (Op::Set | Op::SetNx | Op::SetXx | Op::GetSet | Op::Append, Args::Key { key, value, .. }) => {
            entry_cost(key.len(), value.len() + HEADER)
        }
        (Op::IncrBy, Args::Key { key, .. }) => entry_cost(key.len(), 20 + HEADER),
        (Op::Del, Args::Key { key, .. }) => entry_cost(key.len(), 0),
        (Op::DelMany, Args::Keys { keys, cores }) => {
            keys.iter().filter(|k| shard::owner(k.hash, *cores) == me).map(|k| entry_cost(k.len, 0)).sum()
        }
        (Op::MSet | Op::MSetNx, Args::Pairs { keys, values, cores }) => {
            own_pairs(keys, values, *cores, me).map(|(k, v)| entry_cost(k, Value::footprint_of(v))).sum()
        }
        _ => 0,
    }
}

/// KEYS over the active store alone (nothing lies below it): its matching keys that have not expired at `now` (the
/// command's time, `run`), encoded.
fn list_keys(pattern: &[u8], now: u64) -> Outcome {
    let r = with_store(|m| {
        let all = pattern == b"*";
        let mut out = Vec::new();
        let mut count = 0u64;
        for (k, v) in m.active().iter() {
            if !v.is_expired(now) && (all || kvstore::glob::keys_match(pattern, k)) {
                count += 1;
                if !encode_bulk(&mut out, k) {
                    return None;
                }
            }
        }
        Some((count, out))
    })
    .flatten();
    match r {
        Some((count, out)) => keys_value(count, &out),
        None => Outcome::Err(Fail::Oom),
    }
}

/// KEYS's part of a core from a scan's keys.
pub(crate) fn keys_outcome<'a>(count: u64, keys: impl Iterator<Item = &'a [u8]>) -> Outcome {
    let mut out = Vec::new();
    for k in keys {
        if !encode_bulk(&mut out, k) {
            return Outcome::Err(Fail::Oom);
        }
    }
    keys_value(count, &out)
}

/// Appends `$<len>\r\n<key>\r\n`; `false` without memory.
fn encode_bulk(out: &mut Vec<u8>, key: &[u8]) -> bool {
    let mut digits = [0u8; 20];
    let mut n = key.len();
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let need = 1 + (digits.len() - at) + 2 + key.len() + 2;
    if out.try_reserve(need).is_err() {
        return false;
    }
    out.push(b'$');
    out.extend_from_slice(&digits[at..]);
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(key);
    out.extend_from_slice(b"\r\n");
    true
}

/// KEYS's part as a lent value.
fn keys_value(count: u64, encoded: &[u8]) -> Outcome {
    let core = get_cpu_id();
    if encoded.is_empty() {
        return Outcome::Keys { ptr: core::ptr::null(), len: 0, raw: 0, core, count };
    }
    match kvstore::Value::try_from_slice(encoded) {
        Ok(v) => {
            let len = v.len();
            let loan = v.into_loan();
            let ptr = loan.as_slice().as_ptr();
            Outcome::Keys { ptr, len, raw: loan.into_raw(), core, count }
        }
        Err(_) => Outcome::Err(Fail::Oom),
    }
}

/// The key and value lengths of the pairs core `me` owns (of `cores`).
fn own_pairs<'a>(
    keys: &'a [KeyRef],
    values: &'a [Lent],
    cores: usize,
    me: usize,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    keys.iter().zip(values).filter(move |(k, _)| shard::owner(k.hash, cores) == me).map(|(k, v)| (k.len, v.len))
}

/// The keys of a multi-key command that core `me` owns (of `cores`), lent by the requester, and their values (MSET,
/// MSETNX; else empty).
struct OwnedKeys<'a> {
    keys: &'a [KeyRef],
    values: &'a [Lent],
    cores: usize,
    me: usize,
}

impl exec::KeyList for OwnedKeys<'_> {
    fn count(&self) -> usize {
        self.keys.len()
    }

    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        let k = self.keys.get(i)?;
        // SAFETY: every key is in memory its lender owns and does not touch until this request's answer (module
        // docs), or in the caller's own bytes for a local command.
        (shard::owner(k.hash, self.cores) == self.me).then(|| (k.hash, unsafe { slice::from_raw_parts(k.ptr, k.len) }))
    }
}

impl exec::PairList for OwnedKeys<'_> {
    fn value(&self, i: usize) -> &[u8] {
        // SAFETY: as the keys (`key`): lent until this request's answer, or the caller's own bytes. The pointer is of
        // a slice, so never null.
        self.values.get(i).map_or(&[], |v| unsafe { slice::from_raw_parts(v.ptr, v.len) })
    }
}

/// `f` with the arguments as `kvstore::exec` takes them.
#[inline]
fn with_args<R>(args: Args<'_>, me: usize, f: impl FnOnce(exec::Args<'_>) -> R) -> R {
    match args {
        Args::Key { hash, key, value, n } => f(exec::Args::Key { hash, key, value, n, expiry: 0 }),
        Args::Keys { keys, cores } => f(exec::Args::Keys(&OwnedKeys { keys, values: &[], cores, me })),
        Args::Pairs { keys, values, cores } => f(exec::Args::Pairs(&OwnedKeys { keys, values, cores, me })),
        Args::None => f(exec::Args::None),
    }
}

/// What `kvstore::exec` did, as the kernel handles it.
enum Classified {
    Done(Outcome),
    /// The log had no room before its checkpoint (back-pressure; `lsm::admit` normally sees it first).
    Busy,
    Read,
    Scan,
    /// MGET: [`gather`] answers it.
    Gather,
}

/// A command's result as it travels back (copied if small, else lent), or what it needs first.
#[inline]
fn classify<E: Into<Fail> + IsNeedsFlush>(e: exec::Exec<'_, E>) -> Classified {
    let o = match e {
        exec::Exec::Done(o) => o,
        exec::Exec::Read(_) => return Classified::Read,
        exec::Exec::Scan => return Classified::Scan,
        exec::Exec::Gather => return Classified::Gather,
    };
    Classified::Done(match o {
        exec::Outcome::Ok => Outcome::Ok,
        exec::Outcome::Nil => Outcome::Nil,
        exec::Outcome::Int(v) => Outcome::Int(v),
        exec::Outcome::Value(v) => Outcome::value(v),
        exec::Outcome::Old(old) if old.len() <= SMALL => Outcome::value(&old),
        exec::Outcome::Old(old) => {
            let len = old.len();
            Outcome::lent(old.into_loan(), len)
        }
        exec::Outcome::Bytes(b) if b.len() <= SMALL => Outcome::small(b),
        exec::Outcome::Bytes(b) => match kvstore::Value::try_from_slice(b) {
            Ok(v) => {
                let len = v.len();
                Outcome::lent(v.into_loan(), len)
            }
            Err(_) => Outcome::Err(Fail::Oom),
        },
        exec::Outcome::Err(exec::Error::Kv(e)) => Outcome::Err(e.into()),
        exec::Outcome::Err(exec::Error::Log(e)) if e.is_needs_flush() => return Classified::Busy,
        exec::Outcome::Err(exec::Error::Log(e)) => Outcome::Err(e.into()),
    })
}

/// Whether a log refusal is back-pressure.
trait IsNeedsFlush {
    fn is_needs_flush(&self) -> bool;
}

impl IsNeedsFlush for core::convert::Infallible {
    fn is_needs_flush(&self) -> bool {
        match *self {}
    }
}

impl IsNeedsFlush for wal::LogRefusal {
    fn is_needs_flush(&self) -> bool {
        *self == wal::LogRefusal::NeedsFlush
    }
}

impl From<core::convert::Infallible> for Fail {
    fn from(i: core::convert::Infallible) -> Fail {
        match i {}
    }
}

/// The longest decimal text of an `i64`.
const INCR_DIGITS: usize = 20;
// A key and a value are parts of one request, so the largest record (a `SetEx`, also INCR's) fits a batch of the log,
// whose size, and the DMA pool's share for it, follow from `MAX_RECORD`.
const _: () = assert!(
    server::MAX_FRAME + kvstore::redo::KEY_RECORD_OVERHEAD + kvstore::redo::EXPIRY_BYTES + INCR_DIGITS
        <= wal::MAX_RECORD
);

/// The longest redo record `op` can log on core `me` (0: it logs nothing): `kvstore::redo`'s layouts.
fn record_bound(op: Op, args: &Args<'_>, me: usize) -> usize {
    use kvstore::redo::{EXPIRY_BYTES, KEY_RECORD_OVERHEAD as KEY};
    match (op, args) {
        // `SetEx` with an expiry.
        (Op::Set | Op::SetNx | Op::SetXx, Args::Key { key, value, .. }) => KEY + EXPIRY_BYTES + key.len() + value.len(),
        (Op::GetSet | Op::Append, Args::Key { key, value, .. }) => KEY + key.len() + value.len(),
        // `SetEx` if the key has an expiry.
        (Op::IncrBy, Args::Key { key, .. }) => KEY + EXPIRY_BYTES + key.len() + INCR_DIGITS,
        (Op::Expire, Args::Key { key, .. }) => KEY + EXPIRY_BYTES + key.len(),
        (Op::Del, Args::Key { key, .. }) => KEY + key.len(),
        (Op::DelMany, Args::Keys { keys, cores }) => del_many_bound(keys, *cores, me),
        (Op::MSet | Op::MSetNx, Args::Pairs { keys, values, cores }) => {
            let bytes: usize =
                own_pairs(keys, values, *cores, me).map(|(k, v)| kvstore::redo::PAIR_OVERHEAD + k + v).sum();
            if bytes == 0 { 0 } else { 1 + bytes }
        }
        (Op::FlushAll, _) => 1,
        _ => 0,
    }
}

/// The longest record a multi-key DEL logs on core `me`: its tag and this core's keys; 0 when none of them is this
/// core's (it logs nothing here, so it needs no room and is never refused for want of it).
pub(crate) fn del_many_bound(keys: &[KeyRef], cores: usize, me: usize) -> usize {
    use kvstore::redo::KEY_RECORD_OVERHEAD as KEY;
    let local = keys.iter().filter(|k| shard::owner(k.hash, cores) == me).map(|k| KEY - 1 + k.len);
    let (n, bytes) = local.fold((0usize, 0usize), |(n, b), l| (n + 1, b + l));
    if n == 0 { 0 } else { 1 + bytes }
}

/// Keys of at most this many bytes travel inside the request message itself (5 payload words).
pub const INLINE_KEY: usize = 40;

/// A byte string the requester lends to the owner from memory it owns (`server`'s arena, or a request's own block):
/// the record a request message points to for its value.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct Lent {
    pub ptr: *const u8,
    pub len: usize,
}

/// A request's key: copied into the message (at most [`INLINE_KEY`] bytes), or lent (`ptr`, `len` in owned memory).
#[derive(Clone, Copy)]
pub(crate) enum KeyArg<'a> {
    Inline(&'a [u8]),
    Lent { ptr: *const u8, len: usize },
}

/// Flags bits holding an inline key's length plus one (0: the key is lent). Clear of the reactor's bits (28..32).
const INLINE_SHIFT: u32 = 8;

/// The request message of a one-key command (module docs: what it lends). Inline key: `payload[..5]` the key bytes,
/// `payload[5]` the value record (`has_value`) or `n`; the owner hashes the key again (a few ns for 40 bytes). Lent
/// key: `[hash, key ptr, key len, value record, n, 0]`. `value`: null for none.
pub(crate) fn key_message(op: Op, hash: u64, key: KeyArg<'_>, value: *const Lent, n: i64) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV, 0);
    m.flags = u32::from(op.code());
    let word5 = if op.has_value() { value as u64 } else { n as u64 };
    match key {
        KeyArg::Inline(k) => {
            debug_assert!(k.len() <= INLINE_KEY);
            let len = k.len().min(INLINE_KEY);
            m.flags |= (len as u32 + 1) << INLINE_SHIFT;
            let mut bytes = [0u8; INLINE_KEY];
            bytes[..len].copy_from_slice(&k[..len]);
            for (w, chunk) in m.payload.iter_mut().zip(bytes.as_chunks::<8>().0) {
                *w = u64::from_le_bytes(*chunk);
            }
            m.payload[5] = word5;
        }
        KeyArg::Lent { ptr, len } => m.payload = [hash, ptr as u64, len as u64, value as u64, n as u64, 0],
    }
    m
}

/// The request message of a multi-key command: `keys` (`n` entries, each key lent) in owned memory.
pub(crate) fn keys_message(op: Op, keys: *const KeyRef, n: usize, cores: usize) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV, 0);
    m.flags = u32::from(op.code());
    m.payload = [keys as u64, n as u64, cores as u64, 0, 0, 0];
    m
}

/// The request message of MSET or MSETNX over keys of several cores (`op`: `MSet`, or `NoneExist` for MSETNX's check
/// pass, which leaves the values unread): `keys` and `values`, `n` entries each, everything lent. An apply under a hold
/// (`jobs::APPLY_FLAG`) names it in `payload[4]`.
pub(crate) fn pairs_message(op: Op, keys: *const KeyRef, values: *const Lent, n: usize, cores: usize) -> Message {
    let mut m = keys_message(op, keys, n, cores);
    m.payload[3] = values as u64;
    m
}

/// The request message of a command without arguments (DBSIZE, FLUSHALL).
pub(crate) fn bare_message(op: Op) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV, 0);
    m.flags = u32::from(op.code());
    m
}

/// The owner's side of a `KV` request (a reactor handler: runs inside this core's mesh poll). The answer may wait
/// for durability (the log on), the request for a job or for room in the log (`wal::on_request`).
pub(crate) fn handle_request(src: usize, m: &Message) -> Reply {
    wal::on_request(src, m)
}

/// The reply message of `outcome` (the executing core goes into the flags).
pub(crate) fn reply_message(outcome: Outcome) -> Message {
    let mut reply = Message::new(crate::reactor::kinds::KV, 0);
    reply.flags = get_cpu_id() as u32 & 0xFFFF;
    reply.payload = outcome.to_payload();
    reply
}

/// Decodes a `KV` request and runs it here (`execute`, or `execute_held` for a multi-key write's part).
pub(crate) fn run_request(m: &Message) -> Ran {
    let run = if m.flags & jobs::HOLD_FLAG != 0 { execute_held } else { execute };
    with_request(m, run).unwrap_or(Ran::Done(Outcome::Err(Fail::Internal)))
}

/// Decodes a `KV` request and calls `f` with its op and arguments; `None` for an unknown op.
fn with_request<R>(m: &Message, f: impl FnOnce(Op, Args<'_>) -> R) -> Option<R> {
    let p = &m.payload;
    match op_from_flags(m.flags) {
        // No command sends `Expire` before roadmap 8.3.
        None | Some(Op::Expire) => None,
        Some(op @ (Op::DelMany | Op::ExistsMany | Op::NoneExist | Op::GetMany)) => {
            // SAFETY: the key list (`p[0]`, `p[1]` entries) and every key in it are memory the requester owns and
            // lends until it has read this request's answer (module docs).
            let keys = unsafe { slice::from_raw_parts(p[0] as *const KeyRef, p[1] as usize) };
            Some(f(op, Args::Keys { keys, cores: p[2] as usize }))
        }
        Some(op @ (Op::MSet | Op::MSetNx)) => {
            // SAFETY: as above; the value list (`p[3]`) has as many entries, lent with their bytes in the same way.
            let (keys, values) = unsafe {
                (
                    slice::from_raw_parts(p[0] as *const KeyRef, p[1] as usize),
                    slice::from_raw_parts(p[3] as *const Lent, p[1] as usize),
                )
            };
            Some(f(op, Args::Pairs { keys, values, cores: p[2] as usize }))
        }
        Some(op @ (Op::DbSize | Op::FlushAll)) => Some(f(op, Args::None)),
        Some(
            op @ (Op::Get
            | Op::Set
            | Op::SetNx
            | Op::SetXx
            | Op::GetSet
            | Op::Del
            | Op::Exists
            | Op::IncrBy
            | Op::Append
            | Op::Strlen
            | Op::Keys),
        ) => {
            let inline = (m.flags >> INLINE_SHIFT & 0xFF) as usize;
            let mut bytes = [0u8; INLINE_KEY];
            let (hash, key, record, n): (u64, &[u8], u64, i64) = if inline != 0 {
                for (chunk, w) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(&p[..5]) {
                    *chunk = w.to_le_bytes();
                }
                let key = &bytes[..(inline - 1).min(INLINE_KEY)];
                let (record, n) = if op.has_value() { (p[5], 0) } else { (0, p[5] as i64) };
                (hasher().hash(key), key, record, n)
            } else {
                // SAFETY: a lent key: `p[1]`, `p[2]` bytes of memory the requester owns and lends (module docs).
                let key = unsafe { slice::from_raw_parts(nonnull(p[1]), p[2] as usize) };
                (p[0], key, p[3], p[4] as i64)
            };
            let value: &[u8] = if record == 0 {
                &[]
            } else {
                // SAFETY: `record` is a `Lent` in memory the requester owns and lends, as are the bytes it points to
                // (module docs); an empty value may have any non-null pointer.
                unsafe {
                    let l = (record as *const Lent).read();
                    slice::from_raw_parts(nonnull(l.ptr as u64), l.len)
                }
            };
            Some(f(op, Args::Key { hash, key, value, n }))
        }
    }
}

/// A request's key, for a table read: copied out of the message (an inline key) or lent by the requester.
pub(crate) struct KeyBuf {
    inline: [u8; INLINE_KEY],
    ptr: *const u8,
    len: usize,
}

impl KeyBuf {
    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() {
            &self.inline[..self.len.min(INLINE_KEY)]
        } else {
            // SAFETY: a lent key: memory the requester owns and lends until its request is answered (module docs);
            // the job that reads it answers it only after its last use.
            unsafe { slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

/// The keys of a deferred request, for its table reads.
pub(crate) enum ReqKeys {
    One {
        key: KeyBuf,
    },
    /// A lent key list (`n` entries; the keys of `cores` owners).
    Many {
        keys: *const KeyRef,
        n: usize,
        cores: usize,
    },
    None,
}

/// The keys of request `m` (`with_request`'s decoding).
pub(crate) fn request_keys(m: &Message) -> ReqKeys {
    let p = &m.payload;
    match op_from_flags(m.flags) {
        None | Some(Op::DbSize | Op::FlushAll | Op::Expire) => ReqKeys::None,
        Some(Op::DelMany | Op::ExistsMany | Op::NoneExist | Op::MSet | Op::MSetNx | Op::GetMany) => {
            ReqKeys::Many { keys: p[0] as *const KeyRef, n: p[1] as usize, cores: p[2] as usize }
        }
        Some(
            Op::Get
            | Op::Set
            | Op::SetNx
            | Op::SetXx
            | Op::GetSet
            | Op::Del
            | Op::Exists
            | Op::IncrBy
            | Op::Append
            | Op::Strlen
            | Op::Keys,
        ) => {
            let inline = (m.flags >> INLINE_SHIFT & 0xFF) as usize;
            let mut key = KeyBuf { inline: [0; INLINE_KEY], ptr: core::ptr::null(), len: 0 };
            if inline != 0 {
                for (chunk, w) in key.inline.as_chunks_mut::<8>().0.iter_mut().zip(&p[..5]) {
                    *chunk = w.to_le_bytes();
                }
                key.len = (inline - 1).min(INLINE_KEY);
            } else {
                key.ptr = nonnull(p[1]);
                key.len = p[2] as usize;
            }
            ReqKeys::One { key }
        }
    }
}

/// A lent slice's pointer: a zero-length slice's pointer may be anything, so null becomes dangling.
#[inline]
fn nonnull(p: u64) -> *const u8 {
    if p == 0 { core::ptr::NonNull::<u8>::dangling().as_ptr() } else { p as *const u8 }
}

/// The owner's side of `KV_RELEASE`: gives back `payload[0]` loans listed in `payload[1..]`.
pub(crate) fn handle_release(_src: usize, m: &Message) -> Reply {
    let n = (m.payload[0] as usize).min(RELEASE_BATCH);
    for &raw in &m.payload[1..=n] {
        // SAFETY: each raw loan (or MGET part) was made on this core and is sent back once, after the requester's last
        // read of its bytes (the ring orders that read before this message).
        unsafe { release_local(raw as usize) };
    }
    Reply::None
}

/// The storage lines of the quiet-period report (`net::echo`'s `Report`), with durability on: this core's WAL and LSM
/// counters (`wal::print_report`, `lsm::print_report`), then a one-way `KV_REPORT` to every other core, which prints
/// its own (`handle_report`): the counters are owner-only, and on slirp only this core serves the network and reports.
/// A core whose ring is too full to take the message (it is busy, not quiet) is skipped with a note. Cold: only after
/// `REPORT_AFTER` without traffic.
#[cold]
pub fn report_storage() {
    if !wal::on() {
        return;
    }
    report_storage_here();
    let me = get_cpu_id();
    for c in (0..cpu_count()).filter(|&c| c != me) {
        if crate::reactor::notify(c, Message::new(crate::reactor::kinds::KV_REPORT, 0)).is_err() {
            s_println!("kv: report: CPU {c}'s ring is full; no storage report from it this time");
        }
    }
}

fn report_storage_here() {
    wal::print_report();
    lsm::print_report();
}

/// The handler of `KV_REPORT` (one-way): this core's storage lines (`report_storage`).
pub(crate) fn handle_report(_src: usize, _m: &Message) -> Reply {
    if wal::on() {
        report_storage_here();
    }
    Reply::None
}

/// Gives back what a reply of this core lent: a loan, or an MGET's part with all it lent and its charge ([`gather`]).
/// The one way back for every `raw` of an [`Outcome`].
///
/// # Safety
///
/// `raw` is unreleased, from an [`Outcome`] made on this core, released once, after its last reader.
pub(crate) unsafe fn release_local(raw: usize) {
    // SAFETY: forwarded from the caller.
    gather::give_back(unsafe { kvstore::gather::release(raw) });
}
