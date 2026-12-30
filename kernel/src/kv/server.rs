//! The Redis server (roadmap 4.5): RESP2 over TCP port [`KV_PORT`] on every serving core's network stack (one per
//! virtio-net queue pair, roadmap 4.3b; only the boot CPU's on a single-queue NIC), an [`App`] next to the echo server.
//! Each connection ([`Conn`]) parses requests in place, runs each command on the owner of its key (here, or over the
//! mesh: `super` module docs) and writes the replies back in request order.
//!
//! # A connection
//!
//! Requests are parsed (`resp::parse`) straight from the socket's receive buffer, which is a ring: the parser sees the
//! bytes from the read position up to the ring's end ([`Pipe::rx_front`]). A parsed request is dispatched and then
//! dequeued at once (which also reopens the TCP window): nothing keeps pointing into the receive buffer, which
//! smoltcp borrows whole and mutably on every receive. A local command runs right there on the request's bytes;
//! what a remote one lends its owner (a value, a key longer than [`INLINE_KEY`](super::INLINE_KEY), a key list, or
//! ECHO's argument for its reply) is first copied into memory the connection owns: its arena ([`ARENA`] bytes,
//! allocated on first use, carved in request order: `kvstore::Fifo`), or, for a request larger than that, a block of
//! its own. A request that finds the arena full waits (still queued in the socket) until earlier ones retire. Only a
//! request that crosses the ring's end, or that does not fit three quarters of it (64 KiB; values go up to
//! [`MAX_VALUE`]), is *linearized*: copied, as it arrives, into the connection's own buffer (grown on demand, fallibly), then parsed
//! there; a large one's buffer is then handed to the request as its block (no second copy). Inline requests that need
//! unescaping use a 64 KiB scratch buffer allocated on first use. While a request with a block of its own (or a
//! fan-out) is in flight, parsing waits: one large request per connection at a time.
//!
//! Each parsed request takes one of the connection's [`DEPTH`] slots, in order (the connection's credits: a full
//! queue stops parsing, and TCP's window then holds the client back). A local command (no key, or a key this core
//! owns) completes at once; a remote one waits for its owner's reply. Replies are written from the head of the queue
//! only, so they go out in request order whatever order the owners answer in; a reply that does not fit the transmit
//! buffer is streamed (a large value) or waits for room. A slow owner holds up only the connections waiting on it:
//! the requests to each core are bounded per core ([`Shared`]'s credits, a share of the reactor's `PENDING` table)
//! and per connection and core (a quarter of that), and the server starts each pass at the next connection, so other
//! cores' requests, every local command and the other connections keep going.
//!
//! Every serving core runs its own server, and every core owns keys, so each core both sends requests and answers
//! them. That needs no more than the single-server design: each core's [`Shared`] credits bound only its own
//! requests, which only its own `PENDING` table holds (the other cores' servers use theirs), so a core never has more
//! than `PENDING - CREDIT_RESERVE` requests in flight; owners answer synchronously inside their mesh poll (no handler
//! waits for anything), and the reactor's reply-room invariant (`reactor::request`: per ring at most half
//! non-answers, at most `PENDING` answers) keeps room for every answer whatever the other direction carries. So no
//! wait-for cycle forms when all cores forward to each other: a core that stops reading a peer never makes that peer
//! wait on it to answer. Forwarded frames (`net::forward`) are non-answers too and share the same half of a ring: a
//! full half refuses them (dropped, TCP retransmits) and makes requests wait for a credit or room, never blocks.
//!
//! Requests to one core leave in the order they were parsed (a request is not sent while an earlier one to the same
//! core waits for a credit or ring room), so commands on one key run in order; local keys run at parse time, and no
//! other core touches them.
//!
//! # Commands over several cores
//!
//! A multi-key EXISTS, MGET, DBSIZE and KEYS send their parts to every core at once (`Fan`). MGET's reply is written
//! from the parts once all are in: for each key of the request the next value of its owner's part, large values
//! straight from the owner's memory; the parts go back when it is written (or the connection died). An MGET whose
//! keys one core owns is one plain request with one part, so the connection keeps parsing behind it. A multi-key DEL
//! and FLUSHALL *walk* their cores instead (ADR 0012): one part at a time, in ascending core order (this core's in its
//! place), each part holding its keys on its owner (`super::jobs`) until every part is applied and durable, then a
//! one-way release to each owner. Single-key commands thus see such a write whole or not at all; a multi-key read may
//! straddle it, and a crash may keep the parts of any subset of its cores. MSET walks the same way. MSETNX walks
//! twice: a check that holds the keys if none exists (the first core where one does ends it: `:0`, nothing written),
//! then the writes under those holds. A multi-key write whose keys one core owns needs none of this: it runs there
//! in one step (here, or as one plain request), which no other command can see half of.
//!
//! # Durability
//!
//! With the write-ahead log on (`super::wal`), a reply run on this core waits in its slot until what it may have seen
//! is durable: each slot keeps the tag `wal::tag` gave when it ran, and `retire` writes a reply only once
//! `wal::durable` reaches it (one comparison per reply; a tag of 0, the log off or nothing written yet, never waits).
//! The connection keeps being polled meanwhile (it has requests queued). A remote reply arrives only once its owner
//! made it durable (a walk's part excepted: its walk waits for that itself, `KV_SYNC`). A local write that finds no
//! room in the log's batch (`kv::Busy`) is left in the socket and parsed again on a later pass, as a request that finds
//! the arena full; a linearized one stays in its buffer.
//!
//! # Ending a connection
//!
//! QUIT and a protocol error (`-ERR Protocol error: ...`) end parsing; the socket is closed once that reply is
//! queued. A peer that half-closes is answered, then closed. A connection that dies (reset, timeout) sends nothing
//! more, but its requests already sent finish before the connection's state (arena, blocks) is reused: their owners
//! may still read what they lend; a walk sends no more parts, but waits for its syncs and sends every release
//! (retried while the ring is full) before its state is reset. Then the socket listens again, in the same pass as the
//! drain that retired the last request (a closed socket has no smoltcp deadline: a later pass may come only with the
//! next frame, after the core slept). An owner that never answers keeps the socket out of service for good (counted,
//! and logged after [`STALL`]), and keeps its core awake: every pass of a draining connection counts as work, so the
//! core polls (ADR 0009's idle sleep never starts) until the owner answers.
//!
//! There is no listen backlog: a SYN that arrives while every socket is busy or still closing (its FIN handshake) is
//! reset. Follow-up: spare listeners beyond the served connections.

use alloc::{
    alloc::{Layout, alloc, dealloc},
    boxed::Box,
    vec,
    vec::Vec,
};
use core::{
    future::Future,
    mem::ManuallyDrop,
    pin::Pin,
    ptr::{self, NonNull},
    slice,
    task::{Context, Poll, Waker},
};

use kvstore::{Fifo, gather::Item};

use resp::{Arg, EncodeError, Encoder, Limits, Parsed, Proto, ProtoError, Resume};
use shard::{Cmd, ErrText, KeyHasher, Route, command};
use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::tcp,
    time::{Duration, Instant},
};

use super::{
    Args, Fail, INLINE_KEY, KeyArg, KeyRef, Lent, Op, Outcome, RELEASE_BATCH, Ran, bare_message, execute,
    jobs::{self, APPLY_FLAG, HOLD_FLAG, Hold},
    key_message, keys_message, release_local, run_request,
};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    mesh::Message,
    net::{App, MAX_SOCKETS, SOCKET_BUFFER, Stack, StackError},
    reactor::{self, PENDING, Request, RequestError},
};

/// The Redis port.
pub const KV_PORT: u16 = 6379;
/// Listening sockets (connections served at once).
pub const KV_SOCKETS: usize = 16;
/// Requests in flight per connection (parsed, reply not yet written).
pub const DEPTH: usize = 16;
/// Bytes of a slot's reply buffer: the longest error text (`shard::command::ERR_TEXT_MAX`) with `-` and CRLF, a
/// HELLO reply, or a small bulk reply.
pub const SLOT_BUF: usize = 352;
const _: () = assert!(SLOT_BUF >= command::ERR_TEXT_MAX + 3);
/// Arguments per request.
pub const MAX_ARGS: usize = 1024;
/// Pairs of one MSET.
const MAX_PAIRS: usize = (MAX_ARGS - 1) / 2;
/// Bytes of a connection's arena for the arguments its requests lend (module docs).
pub const ARENA: usize = 32 * 1024;
/// Room a linearization buffer keeps after its request for the request's records (a key list of `MAX_ARGS` entries,
/// a value record, alignment), so handing the buffer over needs no reallocation.
const LIN_SLACK: usize = MAX_ARGS * size_of::<KeyRef>() + 64;
const _: () = assert!(MAX_PAIRS * (size_of::<KeyRef>() + size_of::<Lent>()) + 16 <= LIN_SLACK, "a pair list fits too");
// An MSET's record fits the largest: a pair costs it 8 bytes and its request at least 12 (`$n`, CRLF, CRLF, twice), or
// the request is an inline one, far smaller.
const _: () = assert!(
    kvstore::redo::PAIR_OVERHEAD <= 2 * b"$1\r\n\r\n".len()
        && LIMITS.max_inline + MAX_PAIRS * kvstore::redo::PAIR_OVERHEAD < super::wal::MAX_RECORD
);
/// Longest request: its linearization buffer, with `LIN_SLACK`, fits one 8 MiB block of the heap (which takes a
/// power-of-two page run for every large allocation: a request just over 8 MiB would take 16).
pub const MAX_FRAME: usize = (8 << 20) - 32 * 1024;
/// Longest value (any bulk argument): a SET of it fits `MAX_FRAME` with a key of up to ~1 KB, and the stored value
/// (header included) one 8 MiB block. Longer: `-ERR Protocol error: invalid bulk length` at its `$` header, before
/// any of it is uploaded, and the connection closes (Redis's answer above `proto-max-bulk-len`).
pub const MAX_VALUE: usize = MAX_FRAME - 1024;
const _: () = assert!(MAX_FRAME + LIN_SLACK <= 8 << 20 && MAX_VALUE + kvstore::value::HEADER <= 8 << 20);
/// The parser's limits ([`MAX_VALUE`] bulk strings, [`MAX_FRAME`] requests, 1024 arguments, 64 KiB inline).
pub const LIMITS: Limits = Limits { max_bulk_len: MAX_VALUE, max_frame: MAX_FRAME, ..Limits::DEFAULT };
/// Requests in flight per destination core, at most: the reactor's `PENDING` table minus this reserve, shared by the
/// other cores.
const CREDIT_RESERVE: usize = 8;
/// `KV_SYNC`s in flight from this core at most, apart from the credits (taken from [`CREDIT_RESERVE`]'s entries):
/// requests on a held key wait at its owner with their credits until the walk's release, and the walk's syncs must
/// still go out. A sync never waits on a hold, so these always come back.
const SYNC_CREDITS: u16 = 4;
/// MSETNX's writes under their holds (`jobs::APPLY_FLAG`) in flight from this core beyond the credits at most, from the
/// same reserve: a request like any other when a credit is free, but the credits may all be with requests that wait for
/// those very holds. Apart from the syncs', so that writes parked for a flush on one core never stop another walk's
/// syncs. A write under its hold waits only for room, so these always come back.
const APPLY_CREDITS: u16 = 2;
const _: () = assert!((SYNC_CREDITS + APPLY_CREDITS) as usize <= CREDIT_RESERVE, "both take entries of the reserve");
/// A walk's part refused for want of a hold (`Fail::Busy`) is tried again after this long, doubled on each refusal up
/// to `BUSY_MAX_NS` (ns).
const BUSY_MIN_NS: u64 = 20_000;
const BUSY_MAX_NS: u64 = 1_000_000;
/// A linearization buffer larger than this is freed once its request is answered.
const LIN_KEEP: usize = SOCKET_BUFFER;
/// A request still incomplete with less than this part (1/n) of the receive ring free is linearized (`Conn::parse`).
const RX_FREE: usize = 4;
const _: () = assert!(SOCKET_BUFFER / RX_FREE >= 2 * 1460, "whole segments fit what is left free");
/// A connection with replies queued that the peer does not take for this long is reset (a vanished peer can leave the
/// windows at zero for ever: `net::echo`).
pub const STALL: Duration = Duration::from_secs(60);

/// A connection's byte stream: received bytes (a ring, read in place) and room to send.
pub(crate) trait Pipe {
    /// The received bytes from the read position up to the ring's end (or the last byte).
    fn rx_front(&mut self) -> &[u8];
    /// All received bytes waiting (may be more than `rx_front` when they wrap).
    fn rx_queued(&self) -> usize;
    /// Size of the receive ring.
    fn rx_capacity(&self) -> usize;
    /// Drops `n <= rx_queued()` received bytes from the front.
    fn rx_consume(&mut self, n: usize);
    /// Moves up to `dst.len()` received bytes into `dst`, dequeued; how many.
    fn rx_take(&mut self, dst: &mut [u8]) -> usize;
    /// Free room in the transmit buffer (0 if the connection cannot send).
    fn tx_room(&self) -> usize;
    /// Queues up to `data.len()` bytes; how many.
    fn tx_write(&mut self, data: &[u8]) -> usize;
}

impl Pipe for tcp::Socket<'_> {
    #[inline]
    fn rx_front(&mut self) -> &[u8] {
        self.peek(usize::MAX).unwrap_or(&[])
    }

    #[inline]
    fn rx_queued(&self) -> usize {
        self.recv_queue()
    }

    fn rx_capacity(&self) -> usize {
        self.recv_capacity()
    }

    fn rx_consume(&mut self, mut n: usize) {
        while n > 0 {
            match self.recv(|b| {
                let k = b.len().min(n);
                (k, k)
            }) {
                Ok(k) if k > 0 => n -= k,
                _ => break,
            }
        }
    }

    fn rx_take(&mut self, dst: &mut [u8]) -> usize {
        self.recv_slice(dst).unwrap_or(0)
    }

    #[inline]
    fn tx_room(&self) -> usize {
        if self.may_send() { self.send_capacity() - self.send_queue() } else { 0 }
    }

    #[inline]
    fn tx_write(&mut self, data: &[u8]) -> usize {
        self.send_slice(data).unwrap_or(0)
    }
}

/// Counters of the server (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvStats {
    pub accepted: u64,
    pub commands: u64,
    /// Requests sent to another core (fan-out parts included).
    pub forwarded: u64,
    /// Requests that needed linearizing.
    pub linearized: u64,
    /// Parser calls for them.
    #[cfg(test)]
    pub lin_parses: u64,
    pub protocol_errors: u64,
    pub relistens: u64,
    pub stalled: u64,
    /// Dead connections still waiting for an owner's answer after `STALL` (their socket stays out of service).
    pub stuck_drains: u64,
    /// Server passes in which a connection parsed, answered or wrote something, and their time (the server's share of
    /// a KV round trip, without the stack's).
    pub passes: u64,
    pub pass_ns: u64,
    pub pass_max_ns: u64,
}

/// State every connection of one server shares: the parser's argument array, per-core credits, loans to give back.
pub(crate) struct Shared {
    me: usize,
    cores: usize,
    hasher: KeyHasher,
    argv: Box<[Arg]>,
    /// MSET's values where the request's bytes are, next to `Conn::keys`, while it is dispatched.
    values: Box<[Lent]>,
    /// Requests in flight per destination core.
    credits: Box<[u16]>,
    credit_max: u16,
    /// `KV_SYNC`s in flight (to any core) and their bound ([`SYNC_CREDITS`]; tests lower it).
    syncs: u16,
    sync_max: u16,
    /// Writes under a hold in flight on a credit of their own (at most [`APPLY_CREDITS`]).
    applies: u16,
    /// Loans (core, raw) waiting to go back to their owners (`KV_RELEASE`, batched). Never grows past its initial
    /// capacity: a reply whose loan finds it full is not retired until a flush makes room.
    releases: Vec<(usize, usize)>,
    /// The last connection id handed out (HELLO's `id`).
    next_id: u64,
    /// A connection took, answered or wrote something this pass (the pass is timed).
    moved: bool,
    pub(crate) stats: KvStats,
}

impl Shared {
    pub(crate) fn new() -> Shared {
        let cores = cpu_count().max(1);
        let per_core = (PENDING - CREDIT_RESERVE) / (cores - 1).max(1);
        Shared {
            me: get_cpu_id(),
            cores,
            hasher: super::hasher(),
            argv: vec![Arg::default(); MAX_ARGS].into_boxed_slice(),
            values: vec![Lent { ptr: ptr::null(), len: 0 }; MAX_PAIRS].into_boxed_slice(),
            credits: vec![0; cores].into_boxed_slice(),
            credit_max: per_core.clamp(1, u16::MAX as usize) as u16,
            syncs: 0,
            sync_max: SYNC_CREDITS,
            applies: 0,
            releases: Vec::with_capacity(KV_SOCKETS * DEPTH),
            next_id: 0,
            moved: false,
            stats: KvStats::default(),
        }
    }

    /// Requests one connection may have in flight to one core: a quarter of the core's credits (at least 1), so a few
    /// connections hammering one core leave credits to the others (with 4 cores 10 of 40; with 16, 2 of 8).
    #[inline]
    pub(crate) fn conn_credit_max(&self) -> u16 {
        (self.credit_max / 4).max(1)
    }

    /// Takes a credit for a request of a connection (its per-core counts `mine`) to `dst`; false if the core's share
    /// or the connection's is in flight.
    #[inline]
    fn take_credit(&mut self, mine: &mut [u16], dst: usize) -> bool {
        let conn_max = self.conn_credit_max();
        match (self.credits.get_mut(dst), mine.get_mut(dst)) {
            (Some(c), Some(m)) if *c < self.credit_max && *m < conn_max => {
                *c += 1;
                *m += 1;
                true
            }
            _ => false,
        }
    }

    /// Takes a credit for a walk's request of `phase` to `dst`: a sync one of the syncs' own, a write under its hold an
    /// ordinary one or else one of the applies' own, anything else as [`take_credit`](Self::take_credit).
    fn take_walk_credit(&mut self, mine: &mut [u16], dst: usize, phase: Phase) -> Option<Credit> {
        let own = |used: &mut u16, max: u16| {
            let free = *used < max;
            *used += u16::from(free);
            free
        };
        match phase {
            Phase::Syncs => own(&mut self.syncs, self.sync_max).then_some(Credit::Sync),
            Phase::Parts | Phase::Applies if self.take_credit(mine, dst) => Some(Credit::Normal),
            Phase::Parts => None,
            Phase::Applies => own(&mut self.applies, APPLY_CREDITS).then_some(Credit::Apply),
        }
    }

    fn return_walk_credit(&mut self, mine: &mut [u16], dst: usize, credit: Credit) {
        match credit {
            Credit::Normal => self.return_credit(mine, dst),
            Credit::Sync => self.syncs = self.syncs.saturating_sub(1),
            Credit::Apply => self.applies = self.applies.saturating_sub(1),
        }
    }

    #[inline]
    fn return_credit(&mut self, mine: &mut [u16], dst: usize) {
        if let Some(c) = self.credits.get_mut(dst) {
            *c = c.saturating_sub(1);
        }
        if let Some(m) = mine.get_mut(dst) {
            *m = m.saturating_sub(1);
        }
    }

    /// Whether a loan of `core` can be queued for release now (flushing first if the queue is full).
    fn release_room(&mut self, core: usize) -> bool {
        if core == self.me || self.releases.len() < self.releases.capacity() {
            return true;
        }
        self.flush_releases();
        self.releases.len() < self.releases.capacity()
    }

    /// A reply's loan is done with: released here if this core made it, else queued for its owner.
    fn release(&mut self, core: usize, raw: usize) {
        if core == self.me {
            // SAFETY: a release word made on this core by `execute` or a job of it (local path): one value's loan or an
            // MGET's whole part. Given back once, after the last read of what it covers (all written out, or dropped).
            unsafe { release_local(raw) };
        } else {
            self.releases.push((core, raw));
        }
    }

    /// Sends the queued loans back, up to `RELEASE_BATCH` per message; what a full ring refuses stays queued.
    pub(crate) fn flush_releases(&mut self) {
        while let Some(&(core, _)) = self.releases.first() {
            let mut m = Message::new(reactor::kinds::KV_RELEASE, 0);
            let mut n = 0;
            for &(c, raw) in self.releases.iter().filter(|(c, _)| *c == core).take(RELEASE_BATCH) {
                debug_assert_eq!(c, core);
                m.payload[1 + n] = raw as u64;
                n += 1;
            }
            m.payload[0] = n as u64;
            if reactor::notify(core, m).is_err() {
                // Keep them (and the order of the rest): the owner drains its ring, the next pass retries.
                return;
            }
            let mut left = n;
            self.releases.retain(|&(c, _)| {
                if c == core && left > 0 {
                    left -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// Loans waiting to go back.
    pub(crate) fn pending_releases(&self) -> usize {
        self.releases.len()
    }
}

/// Test hook: a walk of core `r` neither runs nor sends a part to a core at or above `WALK_GATE[r]` (its parts
/// already applied stay held) until the gate is raised (`usize::MAX`: no gate).
#[cfg(test)]
pub(crate) static WALK_GATE: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(usize::MAX) }; MAX_CPUS];

/// Test hook: as [`WALK_GATE`], for MSETNX's writes under their holds (its check passes run on).
#[cfg(test)]
pub(crate) static APPLY_GATE: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(usize::MAX) }; MAX_CPUS];

/// Test hook: the next this many `KV_UNHOLD`s act as if the ring were full (the walk sends them again later).
#[cfg(test)]
pub(crate) static UNHOLD_FAIL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Test hooks: the credit limits and the credits in use.
#[cfg(test)]
impl Shared {
    pub(crate) fn credit_max(&self) -> u16 {
        self.credit_max
    }

    /// Syncs in flight allowed from now on (0: none goes out).
    pub(crate) fn set_sync_max(&mut self, max: u16) {
        self.sync_max = max;
    }

    /// Writes under a hold in flight on credits of their own.
    pub(crate) fn applies_in_use(&self) -> u16 {
        self.applies
    }

    pub(crate) fn set_credit_max(&mut self, max: u16) {
        self.credit_max = max;
    }

    /// Requests to `dst` in flight now.
    pub(crate) fn credits_in_use(&self, dst: usize) -> u16 {
        self.credits.get(dst).copied().unwrap_or(0)
    }
}

/// Where a slot's reply bytes are.
#[derive(Clone, Copy, Debug)]
enum Reply {
    /// Encoded in the slot's buffer.
    Buf,
    /// A bulk string streamed from lent bytes (a value's loan, or the request's own copy of ECHO/PING's argument).
    Bulk { ptr: *const u8, len: usize, loan: Option<(usize, usize)> },
    /// KEYS's array of `count` keys: the parts the connection's fan-out collected (`Fan::keys`), streamed in order.
    Keys { count: u64 },
    /// MGET's array whose `n` keys one core owns: its part (`Outcome::Many`). Its whole position is here (`item`: 0 the
    /// array's header, then the items; `Slot::sent` the offset in it), since several may be queued, before a fan-out
    /// too.
    Many { ptr: *const Item, n: usize, raw: usize, core: usize, item: usize },
    /// MGET's array over several cores: the values of the `n` keys at `keys` (the request's list, in the slot's home),
    /// each the next item of its owner's part (`Fan::keys`); its position is in `Fan` (`item`, `LentPart::next`).
    Gather { keys: *const KeyRef, n: usize },
}

/// What `Slot::write` queued of a reply.
enum Wrote {
    All,
    /// Not all (`moved`: some of it now).
    Part {
        moved: bool,
    },
}

/// The owned memory a request's lent arguments live in until its slot retires (module docs).
#[derive(Clone, Copy, Debug)]
enum Home {
    None,
    /// A range of the connection's arena ending at `end` (freed in request order).
    Arena {
        end: usize,
    },
    /// A block of its own: the buffer of a `Vec<u8>` of capacity `cap`, given up (a large request's copy, or its
    /// linearization buffer handed over).
    Block {
        ptr: NonNull<u8>,
        cap: usize,
    },
}

enum SlotState {
    Free,
    /// The reply is ready to write.
    Ready,
    /// For core `dst`, not sent yet (no credit, or an earlier request to `dst` is not out yet).
    Waiting {
        dst: usize,
        msg: Message,
    },
    /// Sent (or being sent) to `dst`.
    Remote {
        dst: usize,
        msg: Message,
        req: Request,
    },
    /// The connection's fan-out (`Fan`) answers it.
    Fan,
    /// Deferred on this core (`lsm`: a table read, a scan, an earlier command on its key): the job answers it.
    Job(jobs::Pending),
}

/// One request in flight on a connection.
struct Slot {
    state: SlotState,
    /// What it lends lives here.
    home: Home,
    /// It holds a block of its own or the fan-out: no parsing until it is answered.
    lends: bool,
    /// Close the connection once this reply is queued (QUIT, a protocol error).
    close_after: bool,
    reply: Reply,
    /// Bytes of a streamed reply already queued.
    sent: usize,
    /// The WAL tag of a reply run on this core: written only once it is durable (module docs, "Durability").
    lsn: u64,
    /// When it was tagged with an LSN not durable yet (ns, `time::now`; 0: it need not wait): its wait is counted when
    /// it is written (`wal::count_local_waits`).
    wait_from: u64,
    buf_len: usize,
    buf: [u8; SLOT_BUF],
}

impl Slot {
    fn new() -> Slot {
        Slot {
            state: SlotState::Free,
            home: Home::None,
            lends: false,
            close_after: false,
            reply: Reply::Buf,
            sent: 0,
            lsn: 0,
            wait_from: 0,
            buf_len: 0,
            buf: [0; SLOT_BUF],
        }
    }

    /// Encodes a reply into the buffer; the slot is ready.
    fn put(&mut self, f: impl FnOnce(&mut Encoder<'_>) -> Result<(), EncodeError>) {
        let mut e = Encoder::new(&mut self.buf, Proto::Resp2);
        let len = match f(&mut e) {
            Ok(()) => e.len(),
            Err(_) => {
                // Every reply built here fits `SLOT_BUF` (sizes checked at compile time or bounded by `SMALL`).
                debug_assert!(false, "kv: a reply did not fit its slot");
                let mut e = Encoder::new(&mut self.buf, Proto::Resp2);
                let _ = e.error(b"ERR internal error");
                e.len()
            }
        };
        self.buf_len = len;
        self.reply = Reply::Buf;
        self.state = SlotState::Ready;
    }

    /// Ready with no reply (a dead connection's request that is never sent).
    fn nothing(&mut self) {
        self.buf_len = 0;
        self.reply = Reply::Buf;
        self.state = SlotState::Ready;
    }

    fn error(&mut self, text: &[u8]) {
        self.put(|e| e.error(text));
    }

    fn simple(&mut self, text: &[u8]) {
        self.put(|e| e.simple(text));
    }

    fn integer(&mut self, v: i64) {
        self.put(|e| e.integer(v));
    }

    fn outcome(&mut self, o: Outcome, sh: &mut Shared) {
        match o {
            Outcome::Ok => self.simple(b"OK"),
            Outcome::Nil => self.put(|e| e.null()),
            Outcome::Int(v) => self.integer(v),
            Outcome::Err(f) => self.error(f.text()),
            Outcome::Small { len, bytes } => self.put(|e| e.bulk(&bytes[..usize::from(len)])),
            Outcome::Loan { ptr, len, raw, core } => {
                self.reply = Reply::Bulk { ptr, len, loan: Some((core, raw)) };
                self.state = SlotState::Ready;
            }
            Outcome::Many { ptr, n, raw, core } => {
                self.reply = Reply::Many { ptr, n, raw, core, item: 0 };
                self.state = SlotState::Ready;
            }
            // Only a fan-out collects KEYS's parts and a walk the holds (`Fan::take`): a bug, yet no loan is lost.
            Outcome::Keys { raw, core, .. } => {
                debug_assert!(false, "kv: a KEYS part outside a fan-out");
                if raw != 0 {
                    sh.release(core, raw);
                }
                self.error(b"ERR internal error");
            }
            Outcome::Held { .. } => self.error(b"ERR internal error"),
        }
    }

    /// Tags the reply with `lsn` (raised, never lowered): it is written once that is durable. A tag past the durable
    /// LSN starts its wait (`wait_from`; a clock read only while a write is pending).
    #[inline]
    fn tag(&mut self, lsn: u64) {
        self.lsn = self.lsn.max(lsn);
        // A zero tag (WAL off, or nothing written yet) never waits: no per-core lookup on that path.
        if self.wait_from == 0 && self.lsn != 0 && self.lsn > super::wal::durable() {
            self.wait_from = crate::time::now().as_nanos();
        }
    }

    /// The reply's data never became durable (the WAL failed): `-ERR WAL I/O error` instead, its loan given back.
    fn fail_wal(&mut self, sh: &mut Shared) {
        match self.reply {
            // Made on this core (only local replies carry a tag): released at once.
            Reply::Bulk { loan: Some((core, raw)), .. } | Reply::Many { raw, core, .. } => sh.release(core, raw),
            // A fan-out's parts: `retire` gave them back before (they need room in the release queue).
            Reply::Keys { .. } | Reply::Gather { .. } => {}
            Reply::Bulk { loan: None, .. } | Reply::Buf => {}
        }
        self.error(super::Fail::WalIo.text());
        self.lsn = 0;
    }

    /// Queues as much of the reply as fits (`fan`: the connection's fan-out, for the replies made of its parts);
    /// whether all of it is queued.
    #[inline]
    fn write(&mut self, pipe: &mut impl Pipe, fan: &mut Fan) -> Wrote {
        let (before, mut items) = (self.sent, 0);
        let all = match self.reply {
            Reply::Many { ptr, n, ref mut item, .. } => {
                // SAFETY: the part's `n` items: its owner changes and frees nothing it lent until the loan goes back,
                // after the reply is written.
                let mut values = unsafe { slice::from_raw_parts(ptr, n) };
                let from = *item;
                let all = write_values(item, &mut self.sent, n, &mut values, pipe);
                items = *item - from;
                all
            }
            Reply::Gather { keys, n } => {
                // SAFETY: the request's key list, in the slot's home until it retires; nothing writes it.
                let keys = unsafe { slice::from_raw_parts(keys, n) };
                let mut values = Gathered { keys, cores: fan.parts.len(), parts: &mut fan.keys };
                let from = fan.item;
                let all = write_values(&mut fan.item, &mut self.sent, n, &mut values, pipe);
                items = fan.item - from;
                all
            }
            Reply::Keys { count } => write_keys(&mut self.sent, count, &fan.keys, pipe),
            Reply::Buf | Reply::Bulk { .. } => self.write_bulk(pipe),
        };
        if all { Wrote::All } else { Wrote::Part { moved: items != 0 || self.sent != before } }
    }

    /// [`write`](Self::write) of a reply in the slot's buffer or of one lent string.
    #[inline]
    fn write_bulk(&mut self, pipe: &mut impl Pipe) -> bool {
        match self.reply {
            Reply::Buf => {
                if pipe.tx_room() < self.buf_len {
                    return false;
                }
                let n = pipe.tx_write(&self.buf[..self.buf_len]);
                debug_assert_eq!(n, self.buf_len);
                true
            }
            // `write` streams the arrays itself.
            Reply::Keys { .. } | Reply::Many { .. } | Reply::Gather { .. } => false,
            Reply::Bulk { ptr, len, .. } => {
                let mut hdr = [0u8; 24];
                let mut e = Encoder::new(&mut hdr, Proto::Resp2);
                // 24 bytes hold `$` + 20 digits + CRLF.
                let _ = e.bulk_header(len);
                let h = e.len();
                let total = h + len + 2;
                while self.sent < total {
                    let room = pipe.tx_room();
                    if room == 0 {
                        return false;
                    }
                    let piece: &[u8] = if self.sent < h {
                        &hdr[self.sent..h]
                    } else if self.sent < h + len {
                        let at = self.sent - h;
                        // SAFETY: `ptr..ptr+len` stays valid and unwritten until the slot retires: a value's loan (the
                        // owner changes and frees nothing it lent) or the slot's own copy in its home, which nothing
                        // writes while the slot holds it.
                        unsafe { slice::from_raw_parts(ptr.add(at), len - at) }
                    } else {
                        &b"\r\n"[self.sent - h - len..]
                    };
                    let n = pipe.tx_write(&piece[..piece.len().min(room)]);
                    if n == 0 {
                        return false;
                    }
                    self.sent += n;
                }
                true
            }
        }
    }
}

/// A connection's arena: [`ARENA`] bytes reached only through raw pointers derived from `base` (never a reference to
/// the whole), carved in request order (module docs). Leaked if dropped with ranges live (their owners may read them).
struct Arena {
    base: NonNull<u8>,
    fifo: Fifo,
}

const ARENA_LAYOUT: Layout = match Layout::from_size_align(ARENA, 8) {
    Ok(l) => l,
    Err(_) => panic!("kv: arena layout"),
};

impl Arena {
    fn try_new() -> Option<Arena> {
        // SAFETY: a nonzero size.
        let p = unsafe { alloc(ARENA_LAYOUT) };
        Some(Arena { base: NonNull::new(p)?, fifo: Fifo::new(ARENA) })
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        if self.fifo.live() == 0 {
            // SAFETY: allocated with this layout in `try_new`; no range is lent any more.
            unsafe { dealloc(self.base.as_ptr(), ARENA_LAYOUT) };
        }
    }
}

/// A linearization buffer holding a whole parsed request (`len` bytes, capacity `cap`), its vector given up.
#[derive(Clone, Copy)]
struct LinBuf {
    base: *mut u8,
    len: usize,
    cap: usize,
}

/// Bytes a lent string takes in its home (records stay 8-aligned after it).
#[inline]
fn lent_size(len: usize) -> usize {
    len.next_multiple_of(8)
}

/// Lays out one request's lent arguments in its home, `[base + at, base + end)`, through raw pointers only. `own`:
/// the request's input (address, length) when it is the start of that same memory (a linearization buffer handed
/// over): its arguments are pointed to there, not copied.
struct Writer {
    base: *mut u8,
    at: usize,
    end: usize,
    own: Option<(usize, usize)>,
}

impl Writer {
    /// Owned bytes equal to `data`: a copy, or `data`'s place in the handed-over buffer.
    fn bytes(&mut self, data: &[u8]) -> *const u8 {
        let addr = data.as_ptr() as usize;
        if let Some((start, len)) = self.own
            && addr >= start
            && addr + data.len() <= start + len
        {
            return self.base.wrapping_add(addr - start);
        }
        assert!(self.end.saturating_sub(self.at) >= data.len(), "kv: lent arguments outgrew their home");
        let p = self.base.wrapping_add(self.at);
        // SAFETY: `[at, at + len)` lies inside this request's home (checked above), which no reference covers and no
        // other request uses; `data` is elsewhere (the socket's buffer, the scratch buffer, or the input part of a
        // handed-over buffer, which ends before `at`).
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
        self.at += lent_size(data.len());
        p
    }

    /// Room for `n` `T`s, 8-aligned, in the home.
    fn reserve<T>(&mut self, n: usize) -> *mut T {
        const { assert!(align_of::<T>() <= 8) };
        let addr = self.base as usize + self.at;
        self.at += addr.next_multiple_of(8) - addr;
        let size = n * size_of::<T>();
        assert!(self.end.saturating_sub(self.at) >= size, "kv: lent records outgrew their home");
        let p = self.base.wrapping_add(self.at).cast::<T>();
        self.at += size;
        p
    }
}

/// Where `place` put a request's lent arguments.
enum Placed {
    /// Write them with this, into this home; `true`: the linearization buffer was handed over.
    At(Writer, Home, bool),
    /// The arena has no room now: retry once earlier requests retire.
    Full,
    Oom,
}

/// What `dispatch` did with a request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    Done,
    /// Not taken (the arena is full): leave it queued and parse it again later.
    Retry,
    /// Taken, and it keeps the linearization buffer.
    TookLin,
}

/// Which count a request of a fan-out is in flight on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Credit {
    /// The destination's and the connection's (`Shared::take_credit`).
    Normal,
    /// [`SYNC_CREDITS`].
    Sync,
    /// [`APPLY_CREDITS`].
    Apply,
}

/// Where a walk is ([`Fan`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The parts that take the holds: the write itself, or MSETNX's check.
    Parts,
    /// MSETNX's writes, under the holds its check took.
    Applies,
    /// The waits for the parts' durability (`KV_SYNC`).
    Syncs,
}

/// One part of a fan-out: a request to one core.
enum Part {
    Idle,
    Waiting(Message),
    Sent {
        msg: Message,
        req: Request,
        credit: Credit,
    },
    /// This core's part, deferred (`jobs`).
    Local(jobs::Pending),
    /// A walk's part on this core, not run yet: it runs in its turn (again while it finds no hold free).
    Here(Message),
}

/// A fan-out's local part as it ran.
enum LocalPart {
    Done(Outcome),
    Job(jobs::Pending),
}

/// A part lent by `core` until `raw` goes back: KEYS's encoded keys (`len` bytes at `ptr`), or MGET's values (`len`
/// [`Item`]s at `ptr`, the ones before `next` written).
#[derive(Clone, Copy)]
struct LentPart {
    ptr: *const u8,
    len: usize,
    raw: usize,
    core: usize,
    next: usize,
}

impl LentPart {
    /// MGET: the next item to write (nil past the end: owner and requester disagree on whose a key is, a bug).
    fn item(&self) -> Item {
        debug_assert!(self.next < self.len, "kv: an MGET part has fewer values than keys");
        if self.next >= self.len {
            return Item::NIL;
        }
        // SAFETY: one of the part's `len` items: its owner changes and frees nothing it lent until the loan goes back.
        unsafe { *self.ptr.cast::<Item>().add(self.next) }
    }
}

/// A command run on several cores (multi-key EXISTS, MGET, DBSIZE and KEYS at once; multi-key DEL, MSET, MSETNX and
/// FLUSHALL as a *walk*), at most one per connection.
///
/// A walk (ADR 0012) visits its owner cores one after another in ascending core order, this core in its place: each
/// part (a request with `jobs::HOLD_FLAG`) is admitted on its owner after the earlier commands on its keys, applied
/// and logged there, and keeps its keys held; its answer (with the owner's log tag) comes at once and the next part
/// goes out without waiting for it to be durable. A part refused (an error) holds nothing and ends the walk: the
/// parts already applied stay, the rest is not sent, and the client gets the error. A part that found no hold free
/// (`Fail::Busy`) changed nothing and goes again on a later pass. Once every part is answered, one `KV_SYNC` to each
/// remote owner (all at once, so one shared flush) answers when its part is durable; once those are in and this
/// core's part is durable (or a log failed), every hold is released (a one-way `KV_UNHOLD` to each owner, sent again
/// on later passes while the ring is full); only then is the reply ready. So every single-key command sees the write
/// whole or not at all, and no reader sees a part a crash could take back. A dead connection's walk sends no more
/// parts but waits for the ones sent and their syncs, and releases every hold taken before its state is reset.
///
/// MSETNX has one phase more ([`Phase`]). Its parts are checks: each holds its keys if none exists; the first that
/// finds one answers so (holding nothing, once what it saw is durable) and ends the walk (`found`: the holds are
/// released, the reply is `:0`). When every check held, its writes go out under those holds, again one at a time in
/// ascending order; a write that fails gives its hold up on its owner and ends the walk like a refused part. These
/// writes go back to a lower core while requests waiting for the holds may have every credit to it: they have credits
/// of their own ([`APPLY_CREDITS`]) and wait behind no request of this connection (the ones before the walk are out).
struct Fan {
    parts: Box<[Part]>,
    /// Parts not answered yet.
    open: usize,
    /// Integers summed so far (the local part's included).
    sum: i64,
    op: Op,
    fail: Option<Fail>,
    /// The log tag of a deferred local part (the reply waits for it).
    lsn: u64,
    /// KEYS: keys counted. KEYS and MGET: each core's part (kept until the reply is written). MGET: how far the reply
    /// is written (`Reply::Many`'s `item`).
    count: u64,
    keys: Box<[Option<LentPart>]>,
    item: usize,
    /// A walk (above), and each core's hold not released yet.
    walk: bool,
    holds: Box<[Option<Hold>]>,
    /// A walk's remote parts' log tags on their owners (0: none to wait for).
    lsns: Box<[u64]>,
    phase: Phase,
    /// The parts' request (MSETNX: its check, which its writes' are made from).
    msg: Message,
    /// MSETNX: a check found a key.
    found: bool,
    /// A part was refused for want of a hold (`Fail::Busy`): not tried again before `busy_until` (`time::now`, ns);
    /// `busy_ns` is the current backoff (0: none).
    busy_until: u64,
    busy_ns: u64,
}

impl Fan {
    /// A part was refused for want of a hold: back off (doubled each time).
    fn refused(&mut self) {
        self.busy_ns = (self.busy_ns * 2).clamp(BUSY_MIN_NS, BUSY_MAX_NS);
        self.busy_until = crate::time::now().as_nanos() + self.busy_ns;
    }

    /// Whether a refused part must still wait before it is tried again.
    fn backing_off(&self) -> bool {
        self.busy_until != 0 && crate::time::now().as_nanos() < self.busy_until
    }
}

impl Fan {
    /// Takes core `core`'s outcome into the result.
    fn take(&mut self, core: usize, o: Outcome) {
        match o {
            // A check's success is `Held`: this one found a key.
            Outcome::Int(_) if self.op == Op::MSetNx => self.found = true,
            Outcome::Int(v) => self.sum += v,
            Outcome::Ok => {}
            Outcome::Err(f) => self.fail = Some(f),
            Outcome::Keys { ptr, len, raw, core: owner, count } => {
                self.count += count;
                self.keep(core, LentPart { ptr, len, raw, core: owner, next: 0 });
            }
            Outcome::Many { ptr, n, raw, core: owner } => {
                self.keep(core, LentPart { ptr: ptr.cast(), len: n, raw, core: owner, next: 0 });
            }
            Outcome::Held { n, hold, lsn } => {
                self.sum += n;
                match (self.holds.get_mut(core), self.lsns.get_mut(core)) {
                    (Some(h), Some(l)) => {
                        *h = Some(hold);
                        *l = lsn;
                    }
                    _ => self.fail = Some(Fail::Internal),
                }
            }
            // No command run as a fan-out answers these (a bug); a loan goes back with the parts.
            Outcome::Loan { ptr, len, raw, core: owner } => {
                self.keep(core, LentPart { ptr, len, raw, core: owner, next: 0 });
                self.fail = Some(Fail::Internal);
            }
            Outcome::Nil | Outcome::Small { .. } => self.fail = Some(Fail::Internal),
        }
    }

    /// Keeps core `core`'s part until the reply is written (or failed): [`release_keys`](Self::release_keys).
    fn keep(&mut self, core: usize, part: LentPart) {
        if part.raw != 0 {
            debug_assert!(self.keys[core].is_none(), "kv: core {core} answered twice");
            self.keys[core] = Some(part);
        }
    }

    /// Core `dst`'s part is over.
    fn done(&mut self, dst: usize) {
        self.parts[dst] = Part::Idle;
        self.open -= 1;
    }

    /// A walk's request to core `dst` was answered with `o`. A part or a write that failed there has no hold any more
    /// (an error frees it on its owner); a sync's error ends no hold.
    fn part_answered(&mut self, dst: usize, o: Outcome) {
        if self.phase != Phase::Syncs && matches!(o, Outcome::Err(_)) {
            self.holds[dst] = None;
        }
        self.take(dst, o);
        self.done(dst);
    }

    /// The reply waits for what this core's part `o` (run at tag `lsn`) wrote or saw: a check that holds, nothing.
    fn wait_for(&mut self, o: &Outcome, lsn: u64) {
        self.lsn = self.lsn.max(if let Outcome::Held { lsn, .. } = *o { lsn } else { lsn });
    }

    /// Gives the loans of KEYS's or MGET's parts back (queued for their owners); `false` if the release queue had no
    /// room for all (the rest stays, retry later).
    fn release_keys(&mut self, sh: &mut Shared) -> bool {
        for k in self.keys.iter_mut() {
            if let Some(part) = *k {
                if !sh.release_room(part.core) {
                    return false;
                }
                sh.release(part.core, part.raw);
                *k = None;
            }
        }
        true
    }
}

/// Writes as much of KEYS's reply (`*count`, then each part's bulk strings) as fits; whether all of it is queued.
fn write_keys(sent: &mut usize, count: u64, parts: &[Option<LentPart>], pipe: &mut impl Pipe) -> bool {
    let mut hdr = [0u8; 24];
    let mut e = Encoder::new(&mut hdr, Proto::Resp2);
    // 24 bytes hold `*` + 20 digits + CRLF.
    let _ = e.array(count as usize);
    let h = e.len();
    let total = h + parts.iter().flatten().map(|p| p.len).sum::<usize>();
    while *sent < total {
        let room = pipe.tx_room();
        if room == 0 {
            return false;
        }
        let piece: &[u8] = if *sent < h {
            &hdr[*sent..h]
        } else {
            let mut at = *sent - h;
            let mut piece: &[u8] = &[];
            for p in parts.iter().flatten() {
                if at < p.len {
                    // SAFETY: a KEYS part's lent value: its owner changes and frees nothing it lent until the loan
                    // goes back, after the reply is written.
                    piece = unsafe { slice::from_raw_parts(p.ptr.add(at), p.len - at) };
                    break;
                }
                at -= p.len;
            }
            piece
        };
        let n = pipe.tx_write(&piece[..piece.len().min(room)]);
        if n == 0 {
            return false;
        }
        *sent += n;
    }
    true
}

/// Bytes of small pieces gathered before they go to the socket.
const OUT: usize = 1024;

/// Writes pieces to a pipe, small ones gathered (one `tx_write` for many values of a few bytes).
struct Out<'a, P: Pipe> {
    pipe: &'a mut P,
    /// Room left in the pipe, the bytes gathered counted: what `put` accepted always fits.
    room: usize,
    len: usize,
    buf: [u8; OUT],
}

impl<P: Pipe> Out<'_, P> {
    /// Takes as much of `data` as the pipe has room for; how much.
    fn put(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.room);
        if n > OUT - self.len {
            self.flush();
        }
        if n > OUT / 2 {
            self.flush();
            let n = self.pipe.tx_write(&data[..n]);
            self.room -= n;
            return n;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
        self.len += n;
        self.room -= n;
        n
    }

    fn flush(&mut self) {
        if self.len > 0 {
            let n = self.pipe.tx_write(&self.buf[..self.len]);
            debug_assert_eq!(n, self.len, "kv: the pipe took less than its room");
            self.len = 0;
        }
    }
}

/// The values of MGET's array, taken in order.
trait Values {
    /// Value `k`, the first one not [`done`](Self::done).
    fn value(&self, k: usize) -> Item;
    /// Value `k` is written.
    fn done(&mut self, k: usize);
}

/// One part with every value.
impl Values for &[Item] {
    fn value(&self, k: usize) -> Item {
        self[k]
    }

    fn done(&mut self, _: usize) {}
}

/// A fan-out's parts: the value of key `k` is the next item of its owner's part.
struct Gathered<'a> {
    keys: &'a [KeyRef],
    cores: usize,
    parts: &'a mut [Option<LentPart>],
}

impl Values for Gathered<'_> {
    fn value(&self, k: usize) -> Item {
        self.parts[shard::owner(self.keys[k].hash, self.cores)].as_ref().map_or(Item::NIL, LentPart::item)
    }

    fn done(&mut self, k: usize) {
        if let Some(p) = &mut self.parts[shard::owner(self.keys[k].hash, self.cores)] {
            p.next += 1;
        }
    }
}

/// Writes as much of MGET's array of `n` values as fits; whether all of it is queued. The position is `item` (0: the
/// array's header, then value `item - 1`) and `sent`, the offset in it.
///
/// Never inlined: `retire`, which every reply goes through, would carry `Out`'s buffer in its frame.
#[inline(never)]
fn write_values(item: &mut usize, sent: &mut usize, n: usize, values: &mut impl Values, pipe: &mut impl Pipe) -> bool {
    if *item > n {
        return true;
    }
    let room = pipe.tx_room();
    if room == 0 {
        return false;
    }
    let mut out = Out { pipe, room, len: 0, buf: [0; OUT] };
    while *item <= n {
        // 24 bytes hold `*` or `$` + 20 digits + CRLF.
        let mut hdr = [0u8; 24];
        let mut e = Encoder::new(&mut hdr, Proto::Resp2);
        let mut data: &[u8] = &[];
        let mut end: &[u8] = &[];
        if *item == 0 {
            let _ = e.array(n);
        } else {
            let v = values.value(*item - 1);
            if v.is_nil() {
                let _ = e.null();
            } else {
                let _ = e.bulk_header(v.len);
                // SAFETY: a value of a part whose loan is not given back yet: its owner changes and frees nothing it
                // lent.
                data = unsafe { slice::from_raw_parts(v.ptr, v.len) };
                end = b"\r\n";
            }
        }
        let h = e.len();
        let mut from = *sent;
        for piece in [&hdr[..h], data, end] {
            if from >= piece.len() {
                from -= piece.len();
                continue;
            }
            let rest = &piece[from..];
            let k = out.put(rest);
            *sent += k;
            if k < rest.len() {
                out.flush();
                return false;
            }
            from = 0;
        }
        if *item > 0 {
            values.done(*item - 1);
        }
        *item += 1;
        *sent = 0;
    }
    out.flush();
    true
}

/// Cores a pass must not send to any more on this connection (an earlier request to them is still unsent).
struct Blocked([u64; 4]);

const _: () = assert!(MAX_CPUS <= 256, "Blocked holds 256 cores");

impl Blocked {
    fn has(&self, core: usize) -> bool {
        self.0.get(core / 64).is_some_and(|w| w >> (core % 64) & 1 == 1)
    }

    fn set(&mut self, core: usize) {
        if let Some(w) = self.0.get_mut(core / 64) {
            *w |= 1 << (core % 64);
        }
    }
}

/// Polls a request once without a waker: the device poll runs every pass, so it is simply polled again.
fn poll_request(req: &mut Request) -> Poll<Result<Message, RequestError>> {
    let mut cx = Context::from_waker(Waker::noop());
    Pin::new(req).poll(&mut cx)
}

/// One client connection (module docs).
pub(crate) struct Conn {
    slots: Box<[Slot]>,
    head: usize,
    len: usize,
    /// The request being linearized (`lin_active`: still arriving), or an empty buffer kept for the next one.
    lin: Vec<u8>,
    lin_active: bool,
    /// How far the bytes in `lin` are parsed; default whenever `lin` is empty or holds a whole request.
    lin_resume: Resume,
    scratch: Option<Box<[u8]>>,
    arena: Option<Arena>,
    /// Queued slots that hold a block of their own or the fan-out.
    lent: usize,
    /// Keys of a multi-key command while it is split by owner (not lent: the lent list is in the request's home).
    keys: Box<[KeyRef]>,
    fan: Fan,
    /// This connection's requests in flight per core (its share of `Shared`'s credits).
    inflight: Box<[u16]>,
    /// HELLO's `id` (0: not assigned yet).
    id: u64,
    /// A request was left for a later pass for want of room in the WAL (`kv::Busy`): poll again.
    wal_wait: bool,
    /// The last `dispatch` returned `Retry` because of the WAL (`wal_busy`), not the arena.
    wal_busy_last: bool,
    /// No more parsing: a reply that closes the connection is queued.
    closing: bool,
    /// That reply is queued: close the socket.
    close: bool,
    /// The connection is gone: replies are dropped, in-flight requests finish before the socket is reused.
    dead: bool,
    /// When it died with requests in flight, and whether that was logged as stuck.
    dead_at: Option<Instant>,
    stuck: bool,
    /// The established connection was counted.
    counted: bool,
    /// (send queue, slots, receive queue) when the connection last moved.
    watch: (usize, usize, usize),
    progress_at: Instant,
}

impl Conn {
    pub(crate) fn new(cores: usize) -> Conn {
        Conn {
            slots: (0..DEPTH).map(|_| Slot::new()).collect(),
            head: 0,
            len: 0,
            lin: Vec::new(),
            lin_active: false,
            lin_resume: Resume::default(),
            scratch: None,
            arena: None,
            lent: 0,
            keys: vec![KeyRef::default(); MAX_ARGS].into_boxed_slice(),
            fan: Fan {
                parts: (0..cores).map(|_| Part::Idle).collect(),
                open: 0,
                sum: 0,
                op: Op::DbSize,
                fail: None,
                lsn: 0,
                count: 0,
                keys: (0..cores).map(|_| None).collect(),
                item: 0,
                walk: false,
                holds: (0..cores).map(|_| None).collect(),
                lsns: (0..cores).map(|_| 0).collect(),
                phase: Phase::Parts,
                msg: Message::new(0, 0),
                found: false,
                busy_until: 0,
                busy_ns: 0,
            },
            inflight: vec![0; cores].into_boxed_slice(),
            id: 0,
            wal_wait: false,
            wal_busy_last: false,
            closing: false,
            close: false,
            dead: false,
            dead_at: None,
            stuck: false,
            counted: false,
            watch: (0, 0, 0),
            progress_at: Instant::ZERO,
        }
    }

    /// Requests in flight or replies not yet written.
    pub(crate) fn queued(&self) -> usize {
        self.len
    }

    /// The connection asked to be closed (its closing reply is queued).
    #[cfg(test)]
    pub(crate) fn wants_close(&self) -> bool {
        self.close
    }

    /// Parts of its fan-out (KEYS, MGET) that arrived and hold a loan.
    #[cfg(test)]
    pub(crate) fn parts_held(&self) -> usize {
        self.fan.keys.iter().flatten().count()
    }

    /// What the server does with a closed connection's slot before the next client takes it.
    #[cfg(test)]
    pub(crate) fn reuse(&mut self) {
        self.reset();
    }

    /// Back to a fresh connection (the socket listens again). Only when nothing is queued.
    fn reset(&mut self) {
        debug_assert_eq!(self.len, 0);
        self.head = 0;
        self.lin.clear();
        if self.lin.capacity() > LIN_KEEP {
            self.lin = Vec::new();
        }
        self.lin_active = false;
        self.lin_resume = Resume::default();
        self.lent = 0;
        self.id = 0;
        self.wal_wait = false;
        self.wal_busy_last = false;
        self.closing = false;
        self.close = false;
        self.dead = false;
        self.dead_at = None;
        self.stuck = false;
        self.counted = false;
    }

    fn slot_index(&self, i: usize) -> usize {
        (self.head + i) % DEPTH
    }

    /// One pass over a live connection: progress of requests in flight, replies written, new requests parsed and
    /// dispatched, their remote parts sent, and the replies that completed at once written. Whether anything moved
    /// or is still in flight.
    pub(crate) fn poll(&mut self, pipe: &mut impl Pipe, sh: &mut Shared) -> bool {
        if self.id == 0 {
            sh.next_id += 1;
            self.id = sh.next_id;
        }
        self.wal_wait = false;
        self.progress(sh);
        let mut worked = self.retire(Some(&mut *pipe), sh);
        worked |= self.parse(pipe, sh);
        self.progress(sh);
        worked |= self.retire(Some(pipe), sh);
        sh.moved |= worked;
        worked || self.len != 0 || self.wal_wait
    }

    /// A dead connection: sends nothing more (requests not sent yet are dropped), lets the sent ones finish and
    /// writes nothing. Whether any are left.
    pub(crate) fn drain(&mut self, sh: &mut Shared) -> bool {
        self.dead = true;
        self.abandon_unsent(sh);
        self.progress(sh);
        self.abandon_unsent(sh);
        self.retire(None::<&mut NoPipe>, sh);
        self.len != 0
    }

    /// Drops the requests of a dead connection that have not gone out (their slots retire without a reply).
    fn abandon_unsent(&mut self, sh: &mut Shared) {
        for i in 0..self.len {
            let idx = self.slot_index(i);
            let slot = &mut self.slots[idx];
            match &slot.state {
                SlotState::Waiting { .. } => slot.nothing(),
                SlotState::Remote { dst, req, .. } if !req.is_sent() => {
                    sh.return_credit(&mut self.inflight, *dst);
                    slot.nothing();
                }
                // A walk drops its unsent parts itself and releases its holds first (`walk_progress`).
                SlotState::Fan if self.fan.walk => {}
                SlotState::Fan => {
                    let fan = &mut self.fan;
                    for (dst, part) in fan.parts.iter_mut().enumerate() {
                        match part {
                            Part::Waiting(_) => {}
                            Part::Sent { req, .. } if !req.is_sent() => sh.return_credit(&mut self.inflight, dst),
                            _ => continue,
                        }
                        *part = Part::Idle;
                        fan.open -= 1;
                    }
                    // Still a fan-out, with nothing open too: `progress` ends it, and `retire` gives the loans of the
                    // parts that arrived back.
                }
                _ => {}
            }
        }
    }

    /// Sends what may be sent and collects answers, in queue order.
    fn progress(&mut self, sh: &mut Shared) {
        let mut blocked = Blocked([0; 4]);
        for i in 0..self.len {
            let idx = self.slot_index(i);
            if matches!(self.slots[idx].state, SlotState::Fan) {
                let done = if self.fan.walk {
                    self.walk_progress(sh, &mut blocked)
                } else {
                    self.fan_progress(sh, &mut blocked)
                };
                if done {
                    if self.fan.fail.is_some() && !self.fan.release_keys(sh) {
                        // The other parts (KEYS, MGET) go back first (next pass if the release queue is full).
                        continue;
                    }
                    let fan = &self.fan;
                    let slot = &mut self.slots[idx];
                    slot.tag(fan.lsn);
                    match (fan.fail, fan.op) {
                        // A core refused its part (e.g. its disk is full): the client gets that error, though the
                        // cores the walk visited before applied theirs (`Fan`: isolated, not crash-atomic).
                        (Some(f), _) => slot.error(f.text()),
                        (None, Op::FlushAll | Op::MSet) => slot.simple(b"OK"),
                        (None, Op::MSetNx) => slot.integer(i64::from(!fan.found)),
                        (None, Op::Keys) => {
                            slot.reply = Reply::Keys { count: fan.count };
                            slot.state = SlotState::Ready;
                        }
                        (None, Op::GetMany) => {
                            // Its key list, as its message names it (`keys_message`).
                            let [keys, n, ..] = fan.msg.payload;
                            slot.reply = Reply::Gather { keys: keys as *const KeyRef, n: n as usize };
                            slot.state = SlotState::Ready;
                        }
                        (None, _) => slot.integer(fan.sum),
                    }
                }
                continue;
            }
            let slot = &mut self.slots[idx];
            if let SlotState::Job(p) = slot.state {
                if let Some((o, lsn)) = jobs::take(p) {
                    slot.outcome(o, sh);
                    slot.tag(lsn);
                }
                continue;
            }
            if let SlotState::Waiting { dst, msg } = slot.state {
                if self.dead {
                    continue;
                }
                if blocked.has(dst) || !sh.take_credit(&mut self.inflight, dst) {
                    blocked.set(dst);
                    continue;
                }
                sh.stats.forwarded += 1;
                slot.state = SlotState::Remote { dst, msg, req: reactor::request(dst, msg) };
            }
            let SlotState::Remote { dst, msg, req } = &mut slot.state else { continue };
            let (dst, msg) = (*dst, *msg);
            if self.dead && !req.is_sent() {
                continue;
            }
            let polled = poll_request(req);
            let sent = req.is_sent();
            match polled {
                Poll::Ready(Ok(reply)) => {
                    sh.return_credit(&mut self.inflight, dst);
                    slot.outcome(Outcome::from_reply(dst, &reply), sh);
                }
                Poll::Ready(Err(RequestError::Busy)) => {
                    // The reactor's table is full (other users): try again later, in order.
                    sh.return_credit(&mut self.inflight, dst);
                    slot.state = SlotState::Waiting { dst, msg };
                    blocked.set(dst);
                }
                Poll::Ready(Err(_)) => {
                    sh.return_credit(&mut self.inflight, dst);
                    slot.error(Fail::Internal.text());
                }
                Poll::Pending if !sent => blocked.set(dst),
                Poll::Pending => {}
            }
        }
    }

    /// Advances the fan-out; whether it is complete.
    fn fan_progress(&mut self, sh: &mut Shared, blocked: &mut Blocked) -> bool {
        let (fan, inflight, dead) = (&mut self.fan, &mut self.inflight, self.dead);
        for dst in 0..fan.parts.len() {
            if let Part::Local(p) = fan.parts[dst] {
                if let Some((o, lsn)) = jobs::take(p) {
                    fan.lsn = fan.lsn.max(lsn);
                    fan.take(dst, o);
                    fan.parts[dst] = Part::Idle;
                    fan.open -= 1;
                }
                continue;
            }
            let part = &mut fan.parts[dst];
            if let Part::Waiting(msg) = *part {
                if dead {
                    continue;
                }
                if blocked.has(dst) || !sh.take_credit(inflight, dst) {
                    blocked.set(dst);
                    continue;
                }
                sh.stats.forwarded += 1;
                *part = Part::Sent { msg, req: reactor::request(dst, msg), credit: Credit::Normal };
            }
            if let Part::Sent { msg, req, .. } = part {
                let msg = *msg;
                if dead && !req.is_sent() {
                    continue;
                }
                let polled = poll_request(req);
                let sent = req.is_sent();
                match polled {
                    Poll::Ready(Ok(reply)) => {
                        sh.return_credit(inflight, dst);
                        *part = Part::Idle;
                        fan.open -= 1;
                        fan.take(dst, Outcome::from_reply(dst, &reply));
                    }
                    Poll::Ready(Err(RequestError::Busy)) => {
                        sh.return_credit(inflight, dst);
                        *part = Part::Waiting(msg);
                        blocked.set(dst);
                    }
                    Poll::Ready(Err(_)) => {
                        sh.return_credit(inflight, dst);
                        fan.fail = Some(Fail::Internal);
                        *part = Part::Idle;
                        fan.open -= 1;
                    }
                    Poll::Pending if !sent => blocked.set(dst),
                    Poll::Pending => {}
                }
            }
        }
        fan.open == 0
    }

    /// Advances the walk (`Fan`): its parts one at a time in ascending core order, for MSETNX then its writes in the
    /// same way, then the waits for the remote parts' durability (`KV_SYNC`, all at once), then the releases; whether
    /// it is complete.
    fn walk_progress(&mut self, sh: &mut Shared, blocked: &mut Blocked) -> bool {
        let (fan, inflight, dead) = (&mut self.fan, &mut self.inflight, self.dead);
        loop {
            // Syncs go out together and are never dropped (a dead connection still waits for them before its
            // releases); the parts and MSETNX's writes go one at a time.
            let phase = fan.phase;
            let syncing = phase == Phase::Syncs;
            for dst in 0..fan.parts.len() {
                // Not sent yet and never to be: a dead connection, or the walk ended at a refused part or a found key.
                let drop = !syncing && (dead || fan.fail.is_some() || fan.found);
                #[cfg(test)]
                if !syncing && !drop && matches!(fan.parts[dst], Part::Here(_) | Part::Waiting(_)) {
                    let gate = if phase == Phase::Parts { &WALK_GATE } else { &APPLY_GATE };
                    if dst >= gate[sh.me].load(core::sync::atomic::Ordering::Relaxed) {
                        return false;
                    }
                }
                match fan.parts[dst] {
                    Part::Idle => continue,
                    Part::Here(_) | Part::Waiting(_) if drop => {
                        fan.done(dst);
                        continue;
                    }
                    Part::Here(_) | Part::Waiting(_) if !syncing && fan.backing_off() => return false,
                    // Its hold's job runs it and answers, now or once there is room.
                    Part::Here(msg) if phase == Phase::Applies => match super::apply_held(&msg, jobs::Target::Local) {
                        Some(p) => fan.parts[dst] = Part::Local(p),
                        None => {
                            fan.part_answered(dst, Outcome::Err(Fail::WalIo));
                            continue;
                        }
                    },
                    Part::Here(msg) => match run_request(&msg) {
                        // No hold free here: nothing changed; again after a backoff.
                        Ran::Done(Outcome::Err(Fail::Busy)) => {
                            fan.refused();
                            return false;
                        }
                        // No room in the log: again on a later pass, as any local write.
                        Ran::Busy => return false,
                        Ran::Done(o) => {
                            fan.busy_ns = 0;
                            fan.busy_until = 0;
                            fan.wait_for(&o, super::wal::tag());
                            fan.part_answered(dst, o);
                            continue;
                        }
                        Ran::Defer(p) => {
                            jobs::submit(p, msg, jobs::Target::Local);
                            fan.parts[dst] = Part::Local(p);
                            return false;
                        }
                    },
                    Part::Waiting(msg) => {
                        // A part after this connection's earlier requests to `dst`; a sync, and a write under its
                        // hold, whatever waits (they have credits that requests waiting on this walk's holds cannot
                        // take).
                        let in_order = phase == Phase::Parts;
                        let credit =
                            if in_order && blocked.has(dst) { None } else { sh.take_walk_credit(inflight, dst, phase) };
                        let Some(credit) = credit else {
                            if in_order {
                                blocked.set(dst);
                            }
                            if syncing {
                                continue;
                            }
                            return false;
                        };
                        sh.stats.forwarded += 1;
                        fan.parts[dst] = Part::Sent { msg, req: reactor::request(dst, msg), credit };
                    }
                    Part::Local(_) | Part::Sent { .. } => {}
                }
                if let Part::Local(p) = fan.parts[dst] {
                    let Some((o, lsn)) = jobs::take(p) else { return false };
                    fan.wait_for(&o, lsn);
                    fan.part_answered(dst, o);
                    continue;
                }
                let Part::Sent { msg, req, credit } = &mut fan.parts[dst] else { continue };
                let (msg, credit) = (*msg, *credit);
                if dead && !syncing && !req.is_sent() {
                    sh.return_walk_credit(inflight, dst, credit);
                    fan.done(dst);
                    continue;
                }
                let polled = poll_request(req);
                let sent = req.is_sent();
                if polled.is_ready() {
                    sh.return_walk_credit(inflight, dst, credit);
                }
                match polled {
                    Poll::Ready(Ok(reply)) => match Outcome::from_reply(dst, &reply) {
                        // No hold free there: sent again after a backoff.
                        Outcome::Err(Fail::Busy) => {
                            fan.parts[dst] = Part::Waiting(msg);
                            fan.refused();
                            return false;
                        }
                        o => {
                            fan.busy_ns = 0;
                            fan.busy_until = 0;
                            fan.part_answered(dst, o);
                        }
                    },
                    Poll::Ready(Err(RequestError::Busy)) => {
                        fan.parts[dst] = Part::Waiting(msg);
                        if phase == Phase::Parts {
                            blocked.set(dst);
                        }
                        if !syncing {
                            return false;
                        }
                    }
                    // The request itself failed (its hold, if it had one, may still be there: released below).
                    Poll::Ready(Err(_)) => {
                        fan.fail = Some(Fail::Internal);
                        fan.done(dst);
                    }
                    Poll::Pending => {
                        if !sent && phase == Phase::Parts {
                            blocked.set(dst);
                        }
                        if !syncing {
                            return false;
                        }
                    }
                }
            }
            if fan.open > 0 {
                return false;
            }
            let me = sh.me;
            let goes_on = !dead && fan.fail.is_none() && !fan.found;
            match phase {
                // Every check held: the writes, under those holds.
                Phase::Parts if fan.op == Op::MSetNx && goes_on => {
                    fan.phase = Phase::Applies;
                    for (c, hold) in fan.holds.iter().enumerate() {
                        let Some(hold) = hold else { continue };
                        let mut m = fan.msg;
                        m.flags = u32::from(Op::MSet.code()) | APPLY_FLAG;
                        m.payload[4] = hold.pack();
                        fan.parts[c] = if c == me { Part::Here(m) } else { Part::Waiting(m) };
                        fan.open += 1;
                    }
                }
                // Every part answered: ask each remote owner whose part is not known durable to answer once it is.
                Phase::Parts | Phase::Applies => {
                    fan.phase = Phase::Syncs;
                    for (c, lsn) in fan.lsns.iter_mut().enumerate() {
                        if c != me && *lsn != 0 && fan.holds[c].is_some() {
                            let mut m = Message::new(reactor::kinds::KV_SYNC, 0);
                            m.payload[0] = *lsn;
                            fan.parts[c] = Part::Waiting(m);
                            fan.open += 1;
                        }
                        *lsn = 0;
                    }
                }
                Phase::Syncs => break,
            }
        }
        // Every part answered and durable: the releases, once this core's part is durable too.
        if fan.lsn > super::wal::durable() && !super::wal::failed() {
            return false;
        }
        let me = sh.me;
        for (c, h) in fan.holds.iter_mut().enumerate() {
            let Some(hold) = *h else { continue };
            if c == me {
                jobs::unhold(hold);
            } else {
                let mut m = Message::new(reactor::kinds::KV_UNHOLD, 0);
                m.payload[0] = 1;
                m.payload[1] = hold.pack();
                #[cfg(test)]
                if UNHOLD_FAIL
                    .try_update(core::sync::atomic::Ordering::SeqCst, core::sync::atomic::Ordering::SeqCst, |n| {
                        n.checked_sub(1)
                    })
                    .is_ok()
                {
                    return false;
                }
                if reactor::notify(c, m).is_err() {
                    // The ring is full: the owner drains it; the next pass sends it again.
                    return false;
                }
            }
            *h = None;
        }
        true
    }

    /// Writes the ready replies at the head of the queue, in order, and retires them (their homes freed). Whether any
    /// was retired.
    fn retire<P: Pipe>(&mut self, mut pipe: Option<&mut P>, sh: &mut Shared) -> bool {
        let mut worked = false;
        // Replies written after waiting for durability: how many, how long in total (`now` read once, when needed).
        let (mut waits, mut wait_ns, mut now) = (0, 0, 0);
        while self.len > 0 {
            let idx = self.head;
            let slot = &mut self.slots[idx];
            if !matches!(slot.state, SlotState::Ready) {
                break;
            }
            // Not before what it may have seen is durable (module docs, "Durability").
            if slot.lsn != 0 && slot.lsn > super::wal::durable() {
                if !super::wal::failed() {
                    break;
                }
                match slot.reply {
                    Reply::Keys { .. } | Reply::Gather { .. } => {
                        if !self.fan.release_keys(sh) {
                            break;
                        }
                    }
                    // `fail_wal` gives their loans back.
                    Reply::Buf | Reply::Bulk { .. } | Reply::Many { .. } => {}
                }
                slot.fail_wal(sh);
            }
            if let Some(p) = pipe.as_deref_mut()
                && !self.dead
                && let Wrote::Part { moved } = slot.write(p, &mut self.fan)
            {
                worked |= moved;
                break;
            }
            // The loans go back. No room in the release queue (its owners' rings are full too): retire later; the reply
            // is not written twice (its position stays at its end).
            match slot.reply {
                Reply::Keys { .. } | Reply::Gather { .. } => {
                    if !self.fan.release_keys(sh) {
                        break;
                    }
                }
                Reply::Bulk { loan: Some((core, raw)), .. } | Reply::Many { raw, core, .. } => {
                    if !sh.release_room(core) {
                        break;
                    }
                    sh.release(core, raw);
                }
                Reply::Bulk { loan: None, .. } | Reply::Buf => {}
            }
            let home = slot.home;
            if slot.lends {
                self.lent -= 1;
            }
            if slot.close_after {
                self.close = true;
            }
            slot.state = SlotState::Free;
            slot.home = Home::None;
            slot.reply = Reply::Buf;
            slot.sent = 0;
            slot.lsn = 0;
            if slot.wait_from != 0 {
                if now == 0 {
                    now = crate::time::now().as_nanos();
                }
                waits += 1;
                wait_ns += now.saturating_sub(slot.wait_from);
                slot.wait_from = 0;
            }
            slot.lends = false;
            slot.close_after = false;
            self.head = (self.head + 1) % DEPTH;
            self.len -= 1;
            self.free_home(home);
            worked = true;
        }
        if waits > 0 {
            super::wal::count_local_waits(waits, wait_ns);
        }
        worked
    }

    /// Gives a retired request's home back.
    fn free_home(&mut self, home: Home) {
        match home {
            Home::None => {}
            Home::Arena { end } => {
                if let Some(a) = self.arena.as_mut() {
                    a.fifo.free(end);
                }
            }
            Home::Block { ptr, cap } => {
                // SAFETY: the buffer of a `Vec<u8>` of capacity `cap` given up in `place` (or `linearize`); its
                // request is answered, so nothing reads it any more.
                let v = unsafe { Vec::from_raw_parts(ptr.as_ptr(), 0, cap) };
                if self.lin.capacity() == 0 && cap <= LIN_KEEP {
                    self.lin = v;
                }
            }
        }
    }

    /// Parses and dispatches requests while slots are free (module docs); whether any was taken.
    fn parse(&mut self, pipe: &mut impl Pipe, sh: &mut Shared) -> bool {
        let mut worked = false;
        while !self.closing && self.lent == 0 && self.len < DEPTH {
            if self.lin_active {
                match self.linearize(pipe, sh) {
                    Some(true) => {
                        worked = true;
                        continue;
                    }
                    Some(false) => return worked,
                    None => return true,
                }
            }
            let (queued, capacity) = (pipe.rx_queued(), pipe.rx_capacity());
            let input = pipe.rx_front();
            if input.is_empty() {
                return worked;
            }
            let wrapped = queued > input.len();
            let mut scratch = self.scratch.take();
            let result = resp::parse(input, &LIMITS, scratch.as_deref_mut().unwrap_or(&mut []), &mut sh.argv);
            match result {
                Ok(Parsed::Command { argc, consumed }) => {
                    let used = scratch.is_some() && sh.argv[..argc].iter().any(|a| a.in_scratch());
                    let sc: &[u8] = scratch.as_deref().unwrap_or(&[]);
                    let d = self.dispatch(sh, argc, input, sc, None, used);
                    self.scratch = scratch;
                    if d == Dispatch::Retry {
                        return worked;
                    }
                    // Nothing points into the receive buffer any more (module docs).
                    pipe.rx_consume(consumed);
                    worked = true;
                }
                Ok(Parsed::Empty { consumed }) => {
                    self.scratch = scratch;
                    pipe.rx_consume(consumed);
                    worked = true;
                }
                Ok(Parsed::Incomplete { min_len }) => {
                    self.scratch = scratch;
                    // The request crosses the ring's end, can never fit the ring, or leaves little of it free:
                    // linearize it. The last, since a sender holds back a segment that does not fit the window
                    // (silly window avoidance) until its persist timer: with less than a segment free and the
                    // request still short of `min_len`, both sides would wait (5 s with slirp).
                    if wrapped || min_len > capacity || capacity - queued < capacity / RX_FREE {
                        self.lin_active = true;
                        sh.stats.linearized += 1;
                        continue;
                    }
                    return worked;
                }
                Err(ProtoError::ScratchTooSmall) if scratch.is_none() => {
                    let mut v = Vec::new();
                    if v.try_reserve_exact(LIMITS.max_inline).is_err() {
                        self.fail_oom();
                        return true;
                    }
                    v.resize(LIMITS.max_inline, 0);
                    self.scratch = Some(v.into_boxed_slice());
                }
                Err(e) => {
                    self.scratch = scratch;
                    self.protocol_error(sh, e);
                    return true;
                }
            }
        }
        worked
    }

    /// Moves the next bytes of the request being linearized into `lin` and parses on from where the last ones ended:
    /// `Some(true)` dispatched (or an empty request), `Some(false)` waiting for bytes, `None` failed (an error reply is
    /// queued).
    fn linearize(&mut self, pipe: &mut impl Pipe, sh: &mut Shared) -> Option<bool> {
        loop {
            let mut scratch = self.scratch.take();
            let result = if self.lin.is_empty() {
                Ok(Parsed::Incomplete { min_len: 1 })
            } else {
                #[cfg(test)]
                {
                    sh.stats.lin_parses += 1;
                }
                let sc = scratch.as_deref_mut().unwrap_or(&mut []);
                // Resets `lin_resume` on every outcome but `Incomplete`.
                resp::parse_resumed(&self.lin, &LIMITS, sc, &mut sh.argv, &mut self.lin_resume)
            };
            match result {
                Ok(Parsed::Command { argc, consumed }) => {
                    debug_assert_eq!(consumed, self.lin.len(), "kv: linearized past a request");
                    self.lin_active = false;
                    let used = scratch.is_some() && sh.argv[..argc].iter().any(|a| a.in_scratch());
                    // From here the buffer is reached through its own pointer only: `dispatch` may hand it to the
                    // request (its arguments then lent in place, no second copy).
                    let mut lin = ManuallyDrop::new(core::mem::take(&mut self.lin));
                    let buf = LinBuf { base: lin.as_mut_ptr(), len: lin.len(), cap: lin.capacity() };
                    // SAFETY: the vector's `len` initialized bytes, read through its pointer while the vector itself
                    // is not touched (it is rebuilt below only if `dispatch` did not keep the buffer).
                    let input = unsafe { slice::from_raw_parts(buf.base, buf.len) };
                    let d = self.dispatch(sh, argc, input, scratch.as_deref().unwrap_or(&[]), Some(buf), used);
                    if d == Dispatch::Retry {
                        // Only a WAL-busy request (`wal_busy`; the arena never refuses a linearized one): it stays
                        // whole in its buffer and is parsed again on a later pass.
                        debug_assert!(self.wal_busy_last, "kv: a linearized request is always taken");
                        self.lin = ManuallyDrop::into_inner(lin);
                        self.lin_active = true;
                        self.scratch = scratch;
                        return Some(false);
                    }
                    if d != Dispatch::TookLin {
                        let mut v = ManuallyDrop::into_inner(lin);
                        v.clear();
                        // A large buffer is freed, not kept.
                        self.lin = if v.capacity() > LIN_KEEP { Vec::new() } else { v };
                    }
                    self.scratch = scratch;
                    return Some(true);
                }
                Ok(Parsed::Empty { .. }) => {
                    self.scratch = scratch;
                    self.lin.clear();
                    self.lin_active = false;
                    return Some(true);
                }
                Ok(Parsed::Incomplete { min_len }) => {
                    self.scratch = scratch;
                    let have = self.lin.len();
                    let queued = pipe.rx_queued();
                    let front = pipe.rx_front();
                    if queued == 0 {
                        return Some(false);
                    }
                    // Never past the request; a header line that does not end is not taken byte by byte.
                    let want = self.lin_resume.take(&self.lin, front, min_len, &LIMITS);
                    let want = want.min(queued);
                    // `LIN_SLACK` more: the request's records fit after it if the buffer is handed over. It at least
                    // doubles (within the largest request's): a large request arrives a ring's fill or less at a time.
                    let need = have + want + LIN_SLACK;
                    if self.lin.capacity() < need {
                        let room = need.max((2 * self.lin.capacity()).min(MAX_FRAME + LIN_SLACK));
                        if self.lin.try_reserve_exact(room - have).is_err()
                            && self.lin.try_reserve_exact(need - have).is_err()
                        {
                            self.fail_oom();
                            return None;
                        }
                    }
                    self.lin.resize(have + want, 0);
                    let got = pipe.rx_take(&mut self.lin[have..]);
                    self.lin.truncate(have + got);
                    if got == 0 {
                        return Some(false);
                    }
                }
                Err(ProtoError::ScratchTooSmall) if scratch.is_none() => {
                    let mut v = Vec::new();
                    if v.try_reserve_exact(LIMITS.max_inline).is_err() {
                        self.fail_oom();
                        return None;
                    }
                    v.resize(LIMITS.max_inline, 0);
                    self.scratch = Some(v.into_boxed_slice());
                }
                Err(e) => {
                    self.scratch = scratch;
                    self.protocol_error(sh, e);
                    return None;
                }
            }
        }
    }

    /// Queues `-ERR <protocol error>` and closes after it.
    fn protocol_error(&mut self, sh: &mut Shared, e: ProtoError) {
        sh.stats.protocol_errors += 1;
        let mut text = ErrText::new();
        text.push(b"ERR ");
        let mut w = FmtText(&mut text);
        let _ = core::fmt::write(&mut w, format_args!("{e}"));
        let idx = self.push_slot();
        let slot = &mut self.slots[idx];
        slot.error(text.as_bytes());
        slot.close_after = true;
        self.stop_parsing();
    }

    /// Out of memory for a request's own buffers: `-OOM ...` and close (the request cannot be skipped).
    fn fail_oom(&mut self) {
        let idx = self.push_slot();
        self.slot_oom(idx);
    }

    /// Slot `idx` answers `-OOM ...` and closes the connection.
    fn slot_oom(&mut self, idx: usize) {
        let slot = &mut self.slots[idx];
        slot.error(command::ERR_OOM);
        slot.close_after = true;
        self.stop_parsing();
    }

    /// Takes no more requests: the connection closes after the replies queued.
    fn stop_parsing(&mut self) {
        self.closing = true;
        self.lin_active = false;
        self.lin_resume = Resume::default();
    }

    /// Takes the next slot (the caller checked there is one).
    fn push_slot(&mut self) -> usize {
        debug_assert!(self.len < DEPTH);
        let idx = self.slot_index(self.len);
        self.len += 1;
        idx
    }

    /// Gives back the slot just taken (its request waits for arena room).
    fn unpush_slot(&mut self, sh: &mut Shared) {
        self.len -= 1;
        sh.stats.commands -= 1;
        let idx = self.slot_index(self.len);
        self.slots[idx].state = SlotState::Free;
    }

    /// Owned memory for `need` bytes of a request's lent arguments, `records` of them its records (with alignment):
    /// the arena if it fits, else (a linearized request without scratch arguments) its own buffer, else a block.
    fn place(&mut self, need: usize, records: usize, lin: Option<LinBuf>, scratch_used: bool) -> Placed {
        if need <= ARENA {
            if self.arena.is_none() {
                match Arena::try_new() {
                    Some(a) => self.arena = Some(a),
                    None => return Placed::Oom,
                }
            }
            if let Some(a) = self.arena.as_mut()
                && let Some((start, end)) = a.fifo.alloc(need)
            {
                let base = a.base.as_ptr().wrapping_add(start);
                return Placed::At(Writer { base, at: 0, end: end - start, own: None }, Home::Arena { end }, false);
            }
            if lin.is_none() {
                return Placed::Full;
            }
        }
        if let Some(l) = lin
            && !scratch_used
            && l.cap - l.len >= records
            && let Some(ptr) = NonNull::new(l.base)
        {
            let w = Writer { base: l.base, at: l.len, end: l.cap, own: Some((l.base as usize, l.len)) };
            return Placed::At(w, Home::Block { ptr, cap: l.cap }, true);
        }
        let mut v = Vec::<u8>::new();
        if v.try_reserve_exact(need).is_err() {
            return Placed::Oom;
        }
        let mut v = ManuallyDrop::new(v);
        let (base, cap) = (v.as_mut_ptr(), v.capacity());
        match NonNull::new(base) {
            Some(ptr) => Placed::At(Writer { base, at: 0, end: cap, own: None }, Home::Block { ptr, cap }, false),
            None => Placed::Oom,
        }
    }

    /// Slot `idx` keeps `home` until it retires.
    fn set_home(&mut self, idx: usize, home: Home) {
        let slot = &mut self.slots[idx];
        slot.home = home;
        if matches!(home, Home::Block { .. }) && !slot.lends {
            slot.lends = true;
            self.lent += 1;
        }
    }

    /// Runs or forwards one parsed request (`argv[..argc]` of `input`/`scratch`) in a new slot. `lin`: it was
    /// linearized into that buffer; `scratch_used`: an argument lives in the scratch buffer.
    fn dispatch(
        &mut self,
        sh: &mut Shared,
        argc: usize,
        input: &[u8],
        scratch: &[u8],
        lin: Option<LinBuf>,
        scratch_used: bool,
    ) -> Dispatch {
        sh.stats.commands += 1;
        self.wal_busy_last = false;
        let idx = self.push_slot();
        let argv = &sh.argv;
        let a = |i: usize| argv[i].get(input, scratch);
        let spec = match shard::lookup(a(0), (argc > 1).then(|| a(1)), argc) {
            Ok(spec) => spec,
            Err(e) => {
                let mut text = ErrText::new();
                e.write(argc, a, &mut text);
                self.slots[idx].error(text.as_bytes());
                return Dispatch::Done;
            }
        };
        let slot = &mut self.slots[idx];
        const NONE: &[u8] = &[];
        let keyed = match spec.cmd {
            Cmd::Ping if argc == 1 => {
                slot.simple(b"PONG");
                None
            }
            Cmd::Ping if argc == 2 => return self.bulk_reply(sh, idx, a(1), lin, scratch_used),
            Cmd::Ping => {
                slot.error(b"ERR wrong number of arguments for 'ping' command");
                None
            }
            Cmd::Echo => return self.bulk_reply(sh, idx, a(1), lin, scratch_used),
            Cmd::Quit => {
                slot.simple(b"OK");
                slot.close_after = true;
                self.closing = true;
                None
            }
            Cmd::Select => {
                match resp::parse_i64(a(1)) {
                    None => slot.error(command::ERR_NOT_INTEGER),
                    Some(v) if i32::try_from(v).is_err() => slot.error(command::ERR_INT_RANGE),
                    Some(0) => slot.simple(b"OK"),
                    Some(_) => slot.error(command::ERR_DB_INDEX),
                }
                None
            }
            Cmd::Hello => {
                hello(slot, argc, a, self.id);
                None
            }
            Cmd::Command | Cmd::CommandDocs => {
                slot.put(|e| e.array(0));
                None
            }
            Cmd::CommandCount => {
                slot.integer(command::COMMAND_COUNT as i64);
                None
            }
            Cmd::Get => Some((Op::Get, NONE, 0)),
            Cmd::Set => {
                let mut op = Some(Op::Set);
                for i in 3..argc {
                    let opt = a(i);
                    op = match op {
                        Some(Op::Set | Op::SetNx) if opt.eq_ignore_ascii_case(b"nx") => Some(Op::SetNx),
                        Some(Op::Set | Op::SetXx) if opt.eq_ignore_ascii_case(b"xx") => Some(Op::SetXx),
                        _ => None,
                    };
                }
                match op {
                    Some(op) => Some((op, a(2), 0)),
                    None => {
                        slot.error(command::ERR_SYNTAX);
                        None
                    }
                }
            }
            Cmd::GetSet => Some((Op::GetSet, a(2), 0)),
            Cmd::Del if argc == 2 => Some((Op::Del, NONE, 0)),
            Cmd::Exists if argc == 2 => Some((Op::Exists, NONE, 0)),
            Cmd::Del | Cmd::Exists | Cmd::MSet | Cmd::MSetNx | Cmd::MGet => {
                let op = match spec.cmd {
                    Cmd::Del => Op::DelMany,
                    Cmd::MSet => Op::MSet,
                    Cmd::MSetNx => Op::MSetNx,
                    Cmd::MGet => Op::GetMany,
                    _ => Op::ExistsMany,
                };
                return self.fan_keys(sh, idx, op, argc, input, scratch, lin, scratch_used);
            }
            Cmd::Incr => Some((Op::IncrBy, NONE, 1)),
            Cmd::Decr => Some((Op::IncrBy, NONE, -1)),
            Cmd::IncrBy => match resp::parse_i64(a(2)) {
                Some(n) => Some((Op::IncrBy, NONE, n)),
                None => {
                    slot.error(command::ERR_NOT_INTEGER);
                    None
                }
            },
            Cmd::DecrBy => match resp::parse_i64(a(2)) {
                Some(i64::MIN) => {
                    slot.error(command::ERR_DECR_OVERFLOW);
                    None
                }
                Some(n) => Some((Op::IncrBy, NONE, -n)),
                None => {
                    slot.error(command::ERR_NOT_INTEGER);
                    None
                }
            },
            Cmd::Append => Some((Op::Append, a(2), 0)),
            Cmd::Strlen => Some((Op::Strlen, NONE, 0)),
            Cmd::DbSize => return self.fan_all(sh, idx, Op::DbSize, None, lin, scratch_used),
            Cmd::Keys => return self.fan_all(sh, idx, Op::Keys, Some(a(1)), lin, scratch_used),
            Cmd::FlushAll => {
                let ok = argc == 1
                    || (argc == 2 && (a(1).eq_ignore_ascii_case(b"sync") || a(1).eq_ignore_ascii_case(b"async")));
                if ok {
                    return self.fan_all(sh, idx, Op::FlushAll, None, lin, scratch_used);
                }
                slot.error(command::ERR_SYNTAX);
                None
            }
        };
        let Some((op, value, n)) = keyed else { return Dispatch::Done };
        debug_assert!(matches!(spec.route, Route::Key | Route::Keys));
        let key = a(1);
        let hash = sh.hasher.hash(key);
        let owner = shard::owner(hash, sh.cores);
        if owner == sh.me {
            // Runs now, on the request's bytes where they are.
            match execute(op, Args::Key { hash, key, value, n }) {
                Ran::Done(outcome) => {
                    self.slots[idx].outcome(outcome, sh);
                    self.slots[idx].tag(super::wal::tag());
                    return Dispatch::Done;
                }
                Ran::Busy => return self.wal_busy(sh),
                Ran::Defer(p) => {
                    // Deferred: its arguments must outlive the request's bytes in the socket, as a remote one's.
                    return match self.key_request(sh, idx, op, hash, key, value, n, lin, scratch_used) {
                        Ok((msg, took)) => {
                            jobs::submit(p, msg, jobs::Target::Local);
                            self.slots[idx].state = SlotState::Job(p);
                            if took { Dispatch::TookLin } else { Dispatch::Done }
                        }
                        Err(d) => {
                            jobs::cancel(p);
                            d
                        }
                    };
                }
            }
        }
        match self.key_request(sh, idx, op, hash, key, value, n, lin, scratch_used) {
            Ok((msg, took)) => {
                self.slots[idx].state = SlotState::Waiting { dst: owner, msg };
                if took { Dispatch::TookLin } else { Dispatch::Done }
            }
            Err(d) => d,
        }
    }

    /// The request message of a one-key command, its lent arguments placed in slot `idx`'s home (module docs), and
    /// whether the linearization buffer was handed over. `Err`: the arena is full (the slot is given back: `Retry`)
    /// or memory ran out (the slot answers `-OOM`).
    #[allow(clippy::too_many_arguments)]
    fn key_request(
        &mut self,
        sh: &mut Shared,
        idx: usize,
        op: Op,
        hash: u64,
        key: &[u8],
        value: &[u8],
        n: i64,
        lin: Option<LinBuf>,
        scratch_used: bool,
    ) -> Result<(Message, bool), Dispatch> {
        let long_key = key.len() > INLINE_KEY;
        let records = if value.is_empty() { 0 } else { size_of::<Lent>() + 8 };
        let need = records
            + if long_key { lent_size(key.len()) } else { 0 }
            + if value.is_empty() { 0 } else { lent_size(value.len()) };
        if need == 0 {
            return Ok((key_message(op, hash, KeyArg::Inline(key), ptr::null(), n), false));
        }
        match self.place(need, records, lin, scratch_used) {
            Placed::At(mut w, home, took) => {
                let karg =
                    if long_key { KeyArg::Lent { ptr: w.bytes(key), len: key.len() } } else { KeyArg::Inline(key) };
                let record = if value.is_empty() {
                    ptr::null()
                } else {
                    let ptr = w.bytes(value);
                    let r = w.reserve::<Lent>(1);
                    // SAFETY: `reserve` gave an aligned, in-bounds place for one `Lent` in the request's home.
                    unsafe { r.write(Lent { ptr, len: value.len() }) };
                    r.cast_const()
                };
                self.set_home(idx, home);
                Ok((key_message(op, hash, karg, record, n), took))
            }
            Placed::Full => {
                self.unpush_slot(sh);
                Err(Dispatch::Retry)
            }
            Placed::Oom => {
                self.slot_oom(idx);
                Err(Dispatch::Done)
            }
        }
    }

    /// PING/ECHO's bulk reply of `data`: copied into the slot if small, else into the request's home and streamed.
    fn bulk_reply(
        &mut self,
        sh: &mut Shared,
        idx: usize,
        data: &[u8],
        lin: Option<LinBuf>,
        scratch_used: bool,
    ) -> Dispatch {
        if data.len() + 24 <= SLOT_BUF {
            self.slots[idx].put(|e| e.bulk(data));
            return Dispatch::Done;
        }
        match self.place(lent_size(data.len()), 0, lin, scratch_used) {
            Placed::At(mut w, home, took) => {
                let ptr = w.bytes(data);
                let slot = &mut self.slots[idx];
                slot.reply = Reply::Bulk { ptr, len: data.len(), loan: None };
                slot.state = SlotState::Ready;
                self.set_home(idx, home);
                if took { Dispatch::TookLin } else { Dispatch::Done }
            }
            Placed::Full => {
                self.unpush_slot(sh);
                Dispatch::Retry
            }
            Placed::Oom => {
                self.slot_oom(idx);
                Dispatch::Done
            }
        }
    }

    /// A multi-key command (DEL, EXISTS, MSET, MSETNX, MGET). Keys of this core only: run here and now. A write or an
    /// MGET whose keys one other core owns: one plain request (a write's owner runs it in one step: no hold). Else
    /// EXISTS and MGET run the local keys at once and send the others in one request per owner core, and a write walks
    /// its owners (`Fan`).
    #[allow(clippy::too_many_arguments)]
    fn fan_keys(
        &mut self,
        sh: &mut Shared,
        idx: usize,
        op: Op,
        argc: usize,
        input: &[u8],
        scratch: &[u8],
        lin: Option<LinBuf>,
        scratch_used: bool,
    ) -> Dispatch {
        let pairs = matches!(op, Op::MSet | Op::MSetNx);
        // The arity check let only whole pairs through.
        let step = if pairs { 2 } else { 1 };
        let n = (argc - 1) / step;
        let mut remote = Blocked([0; 4]);
        let mut remotes = 0;
        let mut last_remote = sh.me;
        let mut any_local = false;
        let mut bytes = 0;
        for (i, k) in self.keys[..n].iter_mut().enumerate() {
            let key = sh.argv[1 + i * step].get(input, scratch);
            let hash = sh.hasher.hash(key);
            *k = KeyRef { ptr: key.as_ptr(), len: key.len(), hash };
            bytes += lent_size(key.len());
            if pairs {
                let v = sh.argv[2 + i * step].get(input, scratch);
                sh.values[i] = Lent { ptr: v.as_ptr(), len: v.len() };
                bytes += lent_size(v.len());
            }
            let owner = shard::owner(hash, sh.cores);
            if owner == sh.me {
                any_local = true;
            } else if !remote.has(owner) {
                remote.set(owner);
                remotes += 1;
                last_remote = owner;
            }
        }
        // Only this core's keys: run here and now, from the request's bytes.
        let mut deferred = None;
        if remotes == 0 {
            let (keys, cores) = (&self.keys[..n], sh.cores);
            let args =
                if pairs { Args::Pairs { keys, values: &sh.values[..n], cores } } else { Args::Keys { keys, cores } };
            match execute(op, args) {
                Ran::Done(local) => {
                    self.slots[idx].outcome(local, sh);
                    self.slots[idx].tag(super::wal::tag());
                    return Dispatch::Done;
                }
                Ran::Busy => return self.wal_busy(sh),
                // A job of this core runs it, once its arguments are placed (below): they must outlive the request's
                // bytes in the socket.
                Ran::Defer(p) => deferred = Some(p),
            }
        }
        // A read's local part runs below, after its home is taken: a job for it first (log on or off) should it be
        // deferred or find no room, so nothing placed has to be taken back. (A walk's local part runs in its turn,
        // `walk_progress`.)
        if any_local && !op.writes() && deferred.is_none() && !jobs::job_free() {
            return self.wal_busy(sh);
        }
        let records = n * (size_of::<KeyRef>() + if pairs { size_of::<Lent>() } else { 0 }) + 8;
        let (mut w, home, took) = match self.place(records + bytes, records, lin, scratch_used) {
            Placed::At(w, home, took) => (w, home, took),
            refused => {
                if let Some(p) = deferred {
                    jobs::cancel(p);
                }
                if matches!(refused, Placed::Full) {
                    self.unpush_slot(sh);
                    return Dispatch::Retry;
                }
                self.slot_oom(idx);
                return Dispatch::Done;
            }
        };
        let list = w.reserve::<KeyRef>(n);
        let values = if pairs { w.reserve::<Lent>(n) } else { ptr::null_mut() };
        for i in 0..n {
            let key = sh.argv[1 + i * step].get(input, scratch);
            let ptr = w.bytes(key);
            // SAFETY: `reserve` gave aligned, in-bounds room for `n` entries in the request's home.
            unsafe { list.add(i).write(KeyRef { ptr, len: key.len(), hash: self.keys[i].hash }) };
            if pairs {
                let v = sh.argv[2 + i * step].get(input, scratch);
                let ptr = w.bytes(v);
                // SAFETY: as above, for the `n` values (reserved because `pairs`).
                unsafe { values.add(i).write(Lent { ptr, len: v.len() }) };
            }
        }
        // From here the lists are only read (here and by the owners) until the slot retires.
        self.set_home(idx, home);
        let single = remotes == 1 && !any_local && (op.writes() || op == Op::GetMany);
        // MSETNX's walk starts with its check.
        let walk = op.writes() && !single && deferred.is_none();
        let sent = if walk && op == Op::MSetNx { Op::NoneExist } else { op };
        let mut msg = if pairs {
            super::pairs_message(sent, list.cast_const(), values.cast_const(), n, sh.cores)
        } else {
            keys_message(sent, list.cast_const(), n, sh.cores)
        };
        if let Some(p) = deferred {
            jobs::submit(p, msg, jobs::Target::Local);
            self.slots[idx].state = SlotState::Job(p);
        } else if single {
            self.slots[idx].state = SlotState::Waiting { dst: last_remote, msg };
        } else if walk {
            msg.flags |= HOLD_FLAG;
            let me = sh.me;
            self.start_walk(idx, op, |c| remote.has(c) || (c == me && any_local), msg);
        } else if !any_local {
            self.start_fan(idx, op, LocalPart::Done(Outcome::Ok), |c| remote.has(c), msg);
        } else {
            // SAFETY: the `n` entries were just written, and nothing writes them until the slot retires.
            let keys = unsafe { slice::from_raw_parts(list.cast_const(), n) };
            let args = Args::Keys { keys, cores: sh.cores };
            let seq = super::seq_keys(op, &args, sh.me);
            let local = self.local_part(execute(op, args), msg, &seq);
            self.slots[idx].tag(super::wal::tag());
            self.start_fan(idx, op, local, |c| remote.has(c), msg);
        }
        if took { Dispatch::TookLin } else { Dispatch::Done }
    }

    /// A fan-out's local part as `execute` ran it (`msg`: its request with owned arguments, `keys` the keys it holds
    /// in the sequencer): a job if deferred, or queued to run again when room frees (`jobs::submit_retry`, which holds
    /// its keys so that no later command on them overtakes it; the caller made sure a job is free).
    fn local_part(&mut self, ran: Ran, msg: Message, keys: &jobs::SeqKeys<'_>) -> LocalPart {
        match ran {
            Ran::Done(o) => LocalPart::Done(o),
            Ran::Defer(p) => {
                jobs::submit(p, msg, jobs::Target::Local);
                LocalPart::Job(p)
            }
            Ran::Busy => match jobs::submit_retry(keys, msg, jobs::Target::Local) {
                Some(p) => LocalPart::Job(p),
                None => LocalPart::Done(Outcome::Err(Fail::Internal)),
            },
        }
    }

    /// DBSIZE / KEYS of `pattern`: this core's part at once (or deferred), every other core's by request. FLUSHALL:
    /// a walk over every core (`Fan`).
    fn fan_all(
        &mut self,
        sh: &mut Shared,
        idx: usize,
        op: Op,
        pattern: Option<&[u8]>,
        lin: Option<LinBuf>,
        scratch_used: bool,
    ) -> Dispatch {
        if op == Op::FlushAll {
            let mut msg = bare_message(op);
            msg.flags |= HOLD_FLAG;
            self.start_walk(idx, op, |_| true, msg);
            return Dispatch::Done;
        }
        let args = match pattern {
            Some(p) => Args::Key { hash: 0, key: p, value: &[], n: 0 },
            None => Args::None,
        };
        let ran = execute(op, args);
        if matches!(ran, Ran::Busy) {
            return self.wal_busy(sh);
        }
        let cancel = |ran: &Ran| {
            if let Ran::Defer(p) = *ran {
                jobs::cancel(p);
            }
        };
        // KEYS's pattern travels inline or is lent from the request's home.
        let mut took = false;
        let msg = match pattern {
            None => bare_message(op),
            Some(p) if p.len() <= INLINE_KEY => key_message(op, 0, KeyArg::Inline(p), ptr::null(), 0),
            Some(p) => match self.place(lent_size(p.len()), 0, lin, scratch_used) {
                Placed::At(mut w, home, t) => {
                    let ptr = w.bytes(p);
                    self.set_home(idx, home);
                    took = t;
                    key_message(op, 0, KeyArg::Lent { ptr, len: p.len() }, ptr::null(), 0)
                }
                Placed::Full => {
                    cancel(&ran);
                    self.unpush_slot(sh);
                    return Dispatch::Retry;
                }
                Placed::Oom => {
                    cancel(&ran);
                    self.slot_oom(idx);
                    return Dispatch::Done;
                }
            },
        };
        self.slots[idx].tag(super::wal::tag());
        let local = self.local_part(ran, msg, &jobs::SeqKeys::All);
        let me = sh.me;
        self.start_fan(idx, op, local, |c| c != me, msg);
        if took { Dispatch::TookLin } else { Dispatch::Done }
    }

    /// The request just taken found no room in the WAL (`kv::Busy`): its slot is given back and it is parsed again on
    /// a later pass (module docs, "Durability").
    fn wal_busy(&mut self, sh: &mut Shared) -> Dispatch {
        // Its slot and its count back (`unpush_slot`): counted once, when it runs.
        self.unpush_slot(sh);
        self.wal_wait = true;
        self.wal_busy_last = true;
        super::wal::count_local_busy();
        Dispatch::Retry
    }

    /// Starts slot `idx`'s walk of `op` over the cores `to` names (`msg`: each part's request, with `HOLD_FLAG`).
    fn start_walk(&mut self, idx: usize, op: Op, to: impl Fn(usize) -> bool, msg: Message) {
        let me = get_cpu_id();
        self.start_fan(idx, op, LocalPart::Done(Outcome::Ok), |c| c != me && to(c), msg);
        let fan = &mut self.fan;
        fan.walk = true;
        if to(me)
            && let Some(part) = fan.parts.get_mut(me)
        {
            *part = Part::Here(msg);
            fan.open += 1;
        }
    }

    fn start_fan(&mut self, idx: usize, op: Op, local: LocalPart, to: impl Fn(usize) -> bool, msg: Message) {
        let me = get_cpu_id();
        let fan = &mut self.fan;
        fan.op = op;
        fan.msg = msg;
        fan.walk = false;
        fan.phase = Phase::Parts;
        fan.found = false;
        fan.busy_until = 0;
        fan.busy_ns = 0;
        fan.holds.iter_mut().for_each(|h| *h = None);
        fan.lsns.iter_mut().for_each(|l| *l = 0);
        fan.fail = None;
        fan.sum = 0;
        fan.open = 0;
        fan.lsn = 0;
        fan.count = 0;
        fan.item = 0;
        fan.keys.iter_mut().for_each(|k| *k = None);
        match local {
            LocalPart::Done(o) => fan.take(me, o),
            LocalPart::Job(p) => {
                if let Some(part) = fan.parts.get_mut(me) {
                    *part = Part::Local(p);
                    fan.open += 1;
                }
            }
        }
        for (c, part) in fan.parts.iter_mut().enumerate() {
            if c != me && to(c) {
                *part = Part::Waiting(msg);
                fan.open += 1;
            }
        }
        let slot = &mut self.slots[idx];
        slot.state = SlotState::Fan;
        // One fan-out per connection: no parsing until every part is answered.
        if !slot.lends {
            slot.lends = true;
            self.lent += 1;
        }
    }
}

/// HELLO: protocol 2 only (RESP3 is roadmap M8). Redis 7 `helloCommand`'s checks and its reply's fields.
fn hello<'a>(slot: &mut Slot, argc: usize, a: impl Fn(usize) -> &'a [u8], id: u64) {
    if argc >= 2 {
        match resp::parse_i64(a(1)) {
            None => return slot.error(command::ERR_HELLO_VERSION),
            Some(2) => {}
            Some(_) => return slot.error(command::ERR_NOPROTO),
        }
    }
    if argc > 2 {
        let mut text = ErrText::new();
        text.push(b"ERR Syntax error in HELLO option '");
        let opt = a(2);
        text.push(&opt[..opt.iter().position(|&b| b == 0).unwrap_or(opt.len()).min(128)]);
        text.push(b"'");
        return slot.error(text.as_bytes());
    }
    slot.put(|e| {
        e.array(14)?;
        e.bulk(b"server")?;
        e.bulk(b"sifrdb")?;
        e.bulk(b"version")?;
        e.bulk(env!("CARGO_PKG_VERSION").as_bytes())?;
        e.bulk(b"proto")?;
        e.integer(2)?;
        e.bulk(b"id")?;
        e.integer(id as i64)?;
        e.bulk(b"mode")?;
        e.bulk(b"standalone")?;
        e.bulk(b"role")?;
        e.bulk(b"master")?;
        e.bulk(b"modules")?;
        e.array(0)
    });
}

/// `core::fmt::Write` into an `ErrText` (for `ProtoError`'s `Display`).
struct FmtText<'a>(&'a mut ErrText);

impl core::fmt::Write for FmtText<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.push(s.as_bytes());
        Ok(())
    }
}

/// The pipe type of `drain` (never used: a dead connection writes nothing).
enum NoPipe {}

impl Pipe for NoPipe {
    fn rx_front(&mut self) -> &[u8] {
        match *self {}
    }
    fn rx_queued(&self) -> usize {
        match *self {}
    }
    fn rx_capacity(&self) -> usize {
        match *self {}
    }
    fn rx_consume(&mut self, _: usize) {
        match *self {}
    }
    fn rx_take(&mut self, _: &mut [u8]) -> usize {
        match *self {}
    }
    fn tx_room(&self) -> usize {
        match *self {}
    }
    fn tx_write(&mut self, _: &[u8]) -> usize {
        match *self {}
    }
}

/// The Redis server's sockets and connections (an [`App`]).
pub struct KvServer {
    handles: [SocketHandle; KV_SOCKETS],
    conns: Box<[Conn]>,
    shared: Shared,
    /// The connection the next pass starts at (rotates: none is always first to take freed credits).
    start: usize,
}

/// Socket settings: no Nagle, no delayed ACK, keep-alive and timeout (as the echo server).
fn configure(socket: &mut tcp::Socket) {
    socket.set_nagle_enabled(false);
    socket.set_ack_delay(None);
    socket.set_keep_alive(Some(crate::net::echo::KEEP_ALIVE));
    socket.set_timeout(Some(crate::net::echo::TIMEOUT));
}

impl KvServer {
    /// Adds `KV_SOCKETS` sockets to `stack`, listening on `KV_PORT`. Needs `kv::init` first (the key hash). On failure
    /// every socket it added is removed again.
    pub fn new(stack: &mut Stack) -> Result<KvServer, StackError> {
        const _: () = assert!(KV_SOCKETS + crate::net::echo::ECHO_SOCKETS <= MAX_SOCKETS);
        if stack.sockets_left() < KV_SOCKETS {
            return Err(StackError::NoSocket);
        }
        let mut handles = [None; KV_SOCKETS];
        let mut result = Ok(());
        for slot in handles.iter_mut() {
            let handle = match stack.tcp_socket() {
                Ok(h) => h,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            *slot = Some(handle);
            if let Err(e) = stack.with_sockets(|sockets| {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                configure(socket);
                socket.listen(KV_PORT)
            }) {
                result = Err(StackError::Listen(e));
                break;
            }
        }
        if let Err(e) = result {
            for handle in handles.into_iter().flatten() {
                stack.remove_socket(handle);
            }
            return Err(e);
        }
        let handles = handles.map(|h| h.expect("kv: a socket slot left empty"));
        let cores = cpu_count().max(1);
        Ok(KvServer {
            handles,
            conns: (0..KV_SOCKETS).map(|_| Conn::new(cores)).collect(),
            shared: Shared::new(),
            start: 0,
        })
    }

    pub fn stats(&self) -> KvStats {
        self.shared.stats
    }

    /// Connection `k`, the shared state and its socket (tests: a connection driven by hand, then cut).
    #[cfg(test)]
    pub(crate) fn parts(&mut self, k: usize) -> (&mut Conn, &mut Shared, SocketHandle) {
        (&mut self.conns[k], &mut self.shared, self.handles[k])
    }
}

impl App for KvServer {
    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
        let t0 = crate::time::now();
        let mut worked = false;
        let sh = &mut self.shared;
        sh.moved = false;
        let start = self.start;
        self.start = (start + 1) % KV_SOCKETS;
        for i in 0..KV_SOCKETS {
            let k = (start + i) % KV_SOCKETS;
            let (conn, handle) = (&mut self.conns[k], self.handles[k]);
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            let state = socket.state();
            match state {
                tcp::State::Listen | tcp::State::SynReceived | tcp::State::SynSent => {}
                tcp::State::Established | tcp::State::CloseWait if !conn.dead && !conn.close => {
                    if !conn.counted {
                        conn.counted = true;
                        sh.stats.accepted += 1;
                        conn.progress_at = now;
                    }
                    worked |= conn.poll(socket, sh);
                    if conn.close || (state == tcp::State::CloseWait && conn.queued() == 0) {
                        // After the closing reply (QUIT, protocol error), or the peer finished and all is answered:
                        // FIN after the queued replies.
                        conn.close = true;
                        socket.close();
                        worked = true;
                    } else if stalled(conn, socket, now) {
                        socket.abort();
                        sh.stats.stalled += 1;
                        worked = true;
                    }
                }
                _ => {
                    if conn.queued() > 0 {
                        worked |= conn.drain(sh);
                        if conn.queued() > 0 {
                            let since = *conn.dead_at.get_or_insert(now);
                            if !conn.stuck && now >= since + STALL {
                                // An owner that never answers: the socket stays out of service (its requests may
                                // still be read); counted and said once.
                                conn.stuck = true;
                                sh.stats.stuck_drains += 1;
                                warn!(
                                    "kv: a closed connection still waits for {} requests after {} s; its socket stays \
                                     out of service",
                                    conn.queued(),
                                    STALL.secs()
                                );
                            }
                        }
                    }
                    // Also in the pass whose drain retired the last request: no later pass may come (a closed socket
                    // has no smoltcp deadline, so the core may sleep), and until it listens a SYN gets RST.
                    if conn.queued() == 0 && !socket.is_open() {
                        conn.reset();
                        // Cannot fail: the socket is closed and the port is nonzero.
                        let _ = socket.listen(KV_PORT);
                        sh.stats.relistens += 1;
                        worked = true;
                    }
                }
            }
        }
        sh.flush_releases();
        if sh.moved {
            let took = crate::time::now().as_nanos().saturating_sub(t0.as_nanos());
            sh.stats.passes += 1;
            sh.stats.pass_ns += took;
            sh.stats.pass_max_ns = sh.stats.pass_max_ns.max(took);
        }
        worked || sh.pending_releases() != 0
    }
}

/// Whether a connection with replies queued in its transmit buffer has moved nothing for `STALL` (then reset).
fn stalled(conn: &mut Conn, socket: &tcp::Socket, now: Instant) -> bool {
    let w = (socket.send_queue(), conn.len, socket.recv_queue());
    if w != conn.watch {
        conn.watch = w;
        conn.progress_at = now;
        return false;
    }
    w.0 > 0 && now >= conn.progress_at + STALL
}
