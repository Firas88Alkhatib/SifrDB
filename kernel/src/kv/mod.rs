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

use kvstore::{Cond, KvError, Loan, Store};
use shard::KeyHasher;
use spin::Once;

use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    mesh::Message,
    reactor::Reply,
    run_on_all,
};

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

/// One core's store, used only by that core. `lent` refuses a nested borrow (a handler re-entering the server's own
/// use of the store, which cannot happen today: the device poll and the mesh poll never nest).
struct OwnedStore {
    lent: Cell<bool>,
    store: UnsafeCell<Store>,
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
        let prepared = wal::prepare(wal_on())?;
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
    let store = Box::new(OwnedStore { lent: Cell::new(false), store: UnsafeCell::new(Store::new(cap)) });
    slot.store(Box::into_raw(store), Ordering::Release);
    1
}

/// Runs `f` on this core's store; `None` before `init` (or on a core without one).
#[inline]
fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> Option<R> {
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
        with_store(|s| {
            let old = s.cap();
            s.set_cap(cap);
            old as u64
        })
        .unwrap_or(0)
    }
    if cpu == get_cpu_id() { set(cap) as usize } else { crate::run_on(cpu, set, cap).unwrap_or(0) as usize }
}

/// What a command does on its owner (the message's `flags`, low byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Op {
    Get = 1,
    Set,
    SetNx,
    SetXx,
    GetSet,
    Del,
    Exists,
    /// INCRBY by `n` (INCR, DECR, DECRBY too).
    IncrBy,
    Append,
    Strlen,
    /// DEL of the keys in a `KeyRef` list that this core owns.
    DelMany,
    ExistsMany,
    DbSize,
    FlushAll,
}

impl Op {
    fn from_flags(flags: u32) -> Option<Op> {
        Some(match flags & 0xFF {
            1 => Op::Get,
            2 => Op::Set,
            3 => Op::SetNx,
            4 => Op::SetXx,
            5 => Op::GetSet,
            6 => Op::Del,
            7 => Op::Exists,
            8 => Op::IncrBy,
            9 => Op::Append,
            10 => Op::Strlen,
            11 => Op::DelMany,
            12 => Op::ExistsMany,
            13 => Op::DbSize,
            14 => Op::FlushAll,
            _ => return None,
        })
    }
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
}

impl Fail {
    fn from_code(code: u64) -> Fail {
        match code {
            1 => Fail::NotInteger,
            2 => Fail::Overflow,
            3 => Fail::Oom,
            5 => Fail::WalFull,
            6 => Fail::WalIo,
            _ => Fail::Internal,
        }
    }

    /// Redis's error text.
    pub(crate) fn text(self) -> &'static [u8] {
        match self {
            Fail::NotInteger => shard::command::ERR_NOT_INTEGER,
            Fail::Overflow => shard::command::ERR_OVERFLOW,
            Fail::Oom => shard::command::ERR_OOM,
            Fail::Internal => b"ERR internal error",
            Fail::WalFull => shard::command::ERR_WAL_FULL,
            Fail::WalIo => shard::command::ERR_WAL_IO,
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
}

const R_OK: u64 = 0;
const R_NIL: u64 = 1;
const R_INT: u64 = 2;
const R_ERR: u64 = 3;
const R_SMALL: u64 = 4;
const R_LOAN: u64 = 5;

impl Outcome {
    /// A value's reply: copied if small, else lent.
    fn value(v: &kvstore::Value) -> Outcome {
        let data = v.as_slice();
        if data.len() <= SMALL {
            let mut bytes = [0; SMALL];
            bytes[..data.len()].copy_from_slice(data);
            Outcome::Small { len: data.len() as u8, bytes }
        } else {
            Outcome::lent(v.lend(), data.len())
        }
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
            _ => Outcome::Err(Fail::Internal),
        }
    }
}

const _: () = assert!(SMALL == 4 * 8, "a small value fills payload[2..6]");

/// A write that cannot run now for want of room in its owner's log batch (`wal`, backpressure): run it again later,
/// after the batch in flight completes. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Busy;

/// Runs `op` on this core's store (through its write-ahead log when that is on: `wal`). Shared by the requester's
/// local path and the owner's handler. The reply it gives must wait for [`wal::tag`] to be durable.
pub(crate) fn execute(op: Op, args: Args<'_>) -> Result<Outcome, Busy> {
    let me = get_cpu_id();
    let out = if wal::on() {
        let bound = record_bound(op, &args, me);
        let room = if bound == 0 { Ok(()) } else { wal::reserve(bound) };
        match room {
            Ok(()) => with_store(|s| wal::with_log(|log, scratch| run_logged(s, log, scratch, op, args, me))).flatten(),
            Err(wal::Room::Busy) => return Err(Busy),
            Err(wal::Room::Fail(f)) => Some(Outcome::Err(f)),
        }
    } else {
        with_store(|s| run(s, op, args, me))
    };
    if let Some(c) = EXECUTED.get(me) {
        c.0.store(c.0.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }
    Ok(out.unwrap_or(Outcome::Err(Fail::Internal)))
}

/// The longest redo record `op` can log on core `me` (0: it logs nothing): `kvstore::redo`'s layouts.
fn record_bound(op: Op, args: &Args<'_>, me: usize) -> usize {
    use kvstore::redo::KEY_RECORD_OVERHEAD as KEY;
    match (op, args) {
        (Op::Set | Op::SetNx | Op::SetXx | Op::GetSet | Op::Append, Args::Key { key, value, .. }) => {
            KEY + key.len() + value.len()
        }
        // An `i64`'s decimal text: at most 20 bytes.
        (Op::IncrBy, Args::Key { key, .. }) => KEY + key.len() + 20,
        (Op::Del, Args::Key { key, .. }) => KEY + key.len(),
        (Op::DelMany, Args::Keys { keys, cores }) => del_many_bound(keys, *cores, me),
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

/// `run` through the log `log` (module docs, "Durability"): the same results, every change logged before it is
/// applied.
fn run_logged(
    s: &mut Store,
    log: &mut wal::WalLog<'_>,
    scratch: &mut alloc::vec::Vec<u8>,
    op: Op,
    args: Args<'_>,
    me: usize,
) -> Outcome {
    use kvstore::LoggedError;
    let fail = |e: LoggedError<wal::LogRefusal>| match e {
        LoggedError::Kv(e) => Outcome::Err(e.into()),
        LoggedError::Log(r) => Outcome::Err(r.into()),
    };
    let int = |v: usize| Outcome::Int(v as i64);
    match (op, args) {
        (Op::FlushAll, _) => s.flush_logged(log).map_or_else(|r| Outcome::Err(r.into()), |()| Outcome::Ok),
        (Op::DelMany, Args::Keys { keys, cores }) => {
            let mine = keys.iter().filter(|k| shard::owner(k.hash, cores) == me).map(|k| {
                // SAFETY: as in `run`: every key is in memory its lender owns and does not touch until this request's
                // answer, or in the caller's own bytes for a local command.
                (k.hash, unsafe { slice::from_raw_parts(k.ptr, k.len) })
            });
            s.del_many_logged(log, mine, scratch).map_or_else(fail, int)
        }
        (Op::Set | Op::SetNx | Op::SetXx, Args::Key { hash, key, value, .. }) => {
            let cond = match op {
                Op::SetNx => Cond::Nx,
                Op::SetXx => Cond::Xx,
                _ => Cond::Always,
            };
            match s.set_logged(log, hash, key, value, cond) {
                Ok(true) => Outcome::Ok,
                Ok(false) => Outcome::Nil,
                Err(e) => fail(e),
            }
        }
        (Op::GetSet, Args::Key { hash, key, value, .. }) => match s.getset_logged(log, hash, key, value) {
            Ok(None) => Outcome::Nil,
            Ok(Some(old)) if old.len() <= SMALL => Outcome::value(&old),
            Ok(Some(old)) => {
                let len = old.len();
                Outcome::lent(old.into_loan(), len)
            }
            Err(e) => fail(e),
        },
        (Op::Del, Args::Key { hash, key, .. }) => {
            s.del_logged(log, hash, key).map_or_else(|r| Outcome::Err(r.into()), |hit| int(usize::from(hit)))
        }
        (Op::IncrBy, Args::Key { hash, key, n, .. }) => {
            s.incr_by_logged(log, hash, key, n).map_or_else(fail, Outcome::Int)
        }
        (Op::Append, Args::Key { hash, key, value, .. }) => {
            s.append_logged(log, hash, key, value).map_or_else(fail, int)
        }
        // Reads log nothing.
        _ => run(s, op, args, me),
    }
}

fn run(s: &mut Store, op: Op, args: Args<'_>, me: usize) -> Outcome {
    let int = |v: usize| Outcome::Int(v as i64);
    match (op, args) {
        (Op::DbSize, _) => int(s.len()),
        (Op::FlushAll, _) => {
            s.flush();
            Outcome::Ok
        }
        (Op::DelMany | Op::ExistsMany, Args::Keys { keys, cores }) => {
            let mut n = 0;
            for k in keys.iter().filter(|k| shard::owner(k.hash, cores) == me) {
                // SAFETY: every key is in memory its lender owns and does not touch until this request's answer
                // (module docs), or in the caller's own bytes for a local command.
                let key = unsafe { slice::from_raw_parts(k.ptr, k.len) };
                let hit = if op == Op::DelMany { s.del(k.hash, key) } else { s.exists(k.hash, key) };
                n += usize::from(hit);
            }
            int(n)
        }
        (_, Args::Key { hash, key, value, n }) => match op {
            Op::Get => s.get(hash, key).map_or(Outcome::Nil, Outcome::value),
            Op::Set | Op::SetNx | Op::SetXx => {
                let cond = match op {
                    Op::SetNx => Cond::Nx,
                    Op::SetXx => Cond::Xx,
                    _ => Cond::Always,
                };
                match s.set(hash, key, value, cond) {
                    Ok(true) => Outcome::Ok,
                    Ok(false) => Outcome::Nil,
                    Err(e) => Outcome::Err(e.into()),
                }
            }
            Op::GetSet => match s.getset(hash, key, value) {
                Ok(None) => Outcome::Nil,
                Ok(Some(old)) if old.len() <= SMALL => Outcome::value(&old),
                Ok(Some(old)) => {
                    let len = old.len();
                    Outcome::lent(old.into_loan(), len)
                }
                Err(e) => Outcome::Err(e.into()),
            },
            Op::Del => int(usize::from(s.del(hash, key))),
            Op::Exists => int(usize::from(s.exists(hash, key))),
            Op::IncrBy => s.incr_by(hash, key, n).map_or_else(|e| Outcome::Err(e.into()), Outcome::Int),
            Op::Append => s.append(hash, key, value).map_or_else(|e| Outcome::Err(e.into()), int),
            Op::Strlen => int(s.strlen(hash, key)),
            _ => Outcome::Err(Fail::Internal),
        },
        _ => Outcome::Err(Fail::Internal),
    }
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

impl Op {
    /// Whether the command takes a value (SET, GETSET, APPEND): the message's value record.
    fn has_value(self) -> bool {
        matches!(self, Op::Set | Op::SetNx | Op::SetXx | Op::GetSet | Op::Append)
    }
}

/// Flags bits holding an inline key's length plus one (0: the key is lent). Clear of the reactor's bits (28..32).
const INLINE_SHIFT: u32 = 8;

/// The request message of a one-key command (module docs: what it lends). Inline key: `payload[..5]` the key bytes,
/// `payload[5]` the value record (`has_value`) or `n`; the owner hashes the key again (a few ns for 40 bytes). Lent
/// key: `[hash, key ptr, key len, value record, n, 0]`. `value`: null for none.
pub(crate) fn key_message(op: Op, hash: u64, key: KeyArg<'_>, value: *const Lent, n: i64) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV, 0);
    m.flags = op as u32;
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
    m.flags = op as u32;
    m.payload = [keys as u64, n as u64, cores as u64, 0, 0, 0];
    m
}

/// The request message of a command without arguments (DBSIZE, FLUSHALL).
pub(crate) fn bare_message(op: Op) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV, 0);
    m.flags = op as u32;
    m
}

/// The owner's side of a `KV` request (a reactor handler: runs inside this core's mesh poll). With the WAL on the
/// answer may wait for durability, or the request for room in the log (`wal::on_request`).
pub(crate) fn handle_request(src: usize, m: &Message) -> Reply {
    if wal::on() {
        return wal::on_request(src, m);
    }
    // Without the log nothing is ever busy.
    Reply::Now(reply_message(run_request(m).unwrap_or(Outcome::Err(Fail::Internal))))
}

/// The reply message of `outcome` (the executing core goes into the flags).
pub(crate) fn reply_message(outcome: Outcome) -> Message {
    let mut reply = Message::new(crate::reactor::kinds::KV, 0);
    reply.flags = get_cpu_id() as u32 & 0xFFFF;
    reply.payload = outcome.to_payload();
    reply
}

/// Decodes a `KV` request and runs it here (`execute`).
pub(crate) fn run_request(m: &Message) -> Result<Outcome, Busy> {
    let p = &m.payload;
    match Op::from_flags(m.flags) {
        None => Ok(Outcome::Err(Fail::Internal)),
        Some(op @ (Op::DelMany | Op::ExistsMany)) => {
            // SAFETY: the key list (`p[0]`, `p[1]` entries) and every key in it are memory the requester owns and
            // lends until it has read this request's answer (module docs).
            let keys = unsafe { slice::from_raw_parts(p[0] as *const KeyRef, p[1] as usize) };
            execute(op, Args::Keys { keys, cores: p[2] as usize })
        }
        Some(op @ (Op::DbSize | Op::FlushAll)) => execute(op, Args::None),
        Some(op) => {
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
            execute(op, Args::Key { hash, key, value, n })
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
        // SAFETY: each raw loan was made on this core (`Outcome::lent`) and is sent back once, after the requester's
        // last read of its bytes (the ring orders that read before this message).
        unsafe { Loan::from_raw(raw as usize) }.release();
    }
    Reply::None
}

/// Gives back a loan made on this core.
///
/// # Safety
///
/// `raw` is an unreleased loan from `Outcome::lent` on this core, released once, after its last reader.
pub(crate) unsafe fn release_local(raw: usize) {
    // SAFETY: forwarded from the caller.
    unsafe { Loan::from_raw(raw) }.release();
}
