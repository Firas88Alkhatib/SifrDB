//! In-QEMU tests of the key-value service (`-smp 4`): commands run on their key's owner (every core), many requests
//! in flight from the boot CPU to every core at once, pipelined replies in request order across cores, a large value
//! through a small ring (linearization and streaming), the memory cap, protocol errors closing the connection, a
//! dead connection draining its requests, and loans going back to their owners.
//!
//! The server's connection logic (`server::Conn`) runs over an in-memory pipe (`MemPipe`: smoltcp's own ring buffer,
//! so wrapping behaves like a socket's) inside `reactor::block_on` on the boot CPU, with the real mesh and the real
//! stores on every core. The socket handling around it is covered by `cargo xtask e2e` (redis-cli over slirp).

use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use smoltcp::storage::RingBuffer;

mod expiry;
mod group;
mod hardening;
mod holds;
mod lsm;
mod mget;
mod mset;
mod readers;
mod resume;
mod wal;

use super::{
    KeyArg, Op, Outcome, executed, hasher, init, key_message,
    server::{Conn, DEPTH, Pipe, Shared},
    set_memory_cap,
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    reactor::{self, block_on},
    time::{self, Duration},
};

/// A connection's byte stream in memory: a receive ring of `rx` bytes (smoltcp's `RingBuffer`, as in a socket) and
/// a transmit side with `tx_cap` bytes of room per pass.
struct MemPipe {
    rx: RingBuffer<'static, u8>,
    /// The ring's storage, freed on drop (after the ring lets go of it).
    storage: *mut [u8],
    tx: Vec<u8>,
    tx_cap: usize,
}

impl MemPipe {
    fn new(rx: usize, tx_cap: usize) -> MemPipe {
        // The ring borrows its storage for `'static`: leaked here, given back in `drop`.
        let storage = Box::into_raw(vec![0u8; rx].into_boxed_slice());
        // SAFETY: `storage` is a fresh allocation only the ring uses until `drop`, which takes the ring off it first.
        MemPipe { rx: RingBuffer::new(unsafe { &mut *storage }), storage, tx: Vec::new(), tx_cap }
    }

    /// Receives as much of `data` as fits; how much.
    fn feed(&mut self, data: &[u8]) -> usize {
        self.rx.enqueue_slice(data)
    }
}

impl Drop for MemPipe {
    fn drop(&mut self) {
        // The ring onto an empty slice first: nothing refers to `storage` any more.
        self.rx = RingBuffer::new(&mut [][..]);
        // SAFETY: `storage` came from `Box::into_raw` in `new` and nothing else refers to it (above).
        drop(unsafe { Box::from_raw(self.storage) });
    }
}

impl Pipe for MemPipe {
    fn rx_front(&mut self) -> &[u8] {
        self.rx.get_allocated(0, usize::MAX)
    }
    fn rx_queued(&self) -> usize {
        self.rx.len()
    }
    fn rx_capacity(&self) -> usize {
        self.rx.capacity()
    }
    fn rx_consume(&mut self, n: usize) {
        self.rx.dequeue_allocated(n);
    }
    fn rx_take(&mut self, dst: &mut [u8]) -> usize {
        self.rx.dequeue_slice(dst)
    }
    fn tx_room(&self) -> usize {
        self.tx_cap - self.tx.len()
    }
    fn tx_write(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.tx_room());
        self.tx.extend_from_slice(&data[..n]);
        n
    }
}

/// Yields once to the reactor loop (one pass: the mesh is polled, so owners' replies arrive).
struct YieldNow(bool);

impl Future for YieldNow {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

fn setup() -> (Conn, Shared) {
    init().expect("kv::init");
    assert!(cpu_count() >= 2, "no APs: the tests would be vacuous");
    (Conn::new(cpu_count()), Shared::new())
}

/// Feeds `input` through the connection until `done(output)` (or panics after 20 s), taking every reply byte out of the
/// pipe; returns the output and whether the connection asked to be closed.
fn serve(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe, input: &[u8], done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        let mut fed = 0;
        let mut out = Vec::new();
        loop {
            fed += pipe.feed(&input[fed..]);
            conn.poll(pipe, sh);
            sh.flush_releases();
            out.append(&mut pipe.tx);
            if fed == input.len() && done(&out) {
                return out;
            }
            assert!(
                time::now() < deadline,
                "kv: no complete reply after 20 s: fed {fed} of {}, got {} bytes: {:?}",
                input.len(),
                out.len(),
                String::from_utf8_lossy(&out[..out.len().min(300)])
            );
            YieldNow(false).await;
        }
    })
}

/// A request in RESP (multibulk).
fn cmd(args: &[&[u8]]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        v.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        v.extend_from_slice(a);
        v.extend_from_slice(b"\r\n");
    }
    v
}

fn bulk(data: &[u8]) -> Vec<u8> {
    let mut v = format!("${}\r\n", data.len()).into_bytes();
    v.extend_from_slice(data);
    v.extend_from_slice(b"\r\n");
    v
}

/// Keys owned by core `core`, `n` of them, with `tag` in their names.
fn keys_of(core: usize, n: usize, tag: &str) -> Vec<Vec<u8>> {
    let h = hasher();
    (0..)
        .map(|i| format!("{tag}:{i}").into_bytes())
        .filter(|k| shard::owner(h.hash(k), cpu_count()) == core)
        .take(n)
        .collect()
}

/// `done` for `serve`: at least `n` CRLF-terminated lines (a bulk reply has two).
fn ends_with_n_replies(n: usize) -> impl Fn(&[u8]) -> bool {
    move |out| out.windows(2).filter(|w| w == b"\r\n").count() >= n
}

/// Every core executes the commands on its own keys: its executed-count rises by exactly the commands sent to it, and
/// the reply to a raw request says which core ran it.
#[test_case]
fn commands_run_on_the_owner_core() {
    let (mut conn, mut sh) = setup();
    for core in 0..cpu_count() {
        let keys = keys_of(core, 5, "own");
        let before: Vec<u64> = (0..cpu_count()).map(executed).collect();
        let mut input = Vec::new();
        let mut want = Vec::new();
        for k in &keys {
            input.extend(cmd(&[b"SET", k, b"v"]));
            input.extend(cmd(&[b"GET", k]));
            input.extend(cmd(&[b"DEL", k]));
            want.extend_from_slice(b"+OK\r\n$1\r\nv\r\n:1\r\n");
        }
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
        assert_eq!(out, want, "core {core}");
        for (c, &was) in before.iter().enumerate() {
            let ran = executed(c) - was;
            assert_eq!(ran, if c == core { 15 } else { 0 }, "core {c} ran {ran} commands for keys of core {core}");
        }
        // The reply's flags name the executing core (a raw request, as the server sends it).
        if core != get_cpu_id() {
            let key = &keys[0];
            let hash = hasher().hash(key);
            let m = key_message(Op::Exists, hash, KeyArg::Inline(key), core::ptr::null(), 0);
            let reply = block_on(reactor::request(core, m)).expect("request");
            assert_eq!(reply.flags & 0xFFFF, core as u32);
            assert!(matches!(Outcome::from_reply(core, &reply), Outcome::Int(0)));
        }
    }
}

/// Many requests in flight at once from the boot CPU to every core: several connections with full pipelines of
/// INCRs on keys of every core; every counter ends exact and every reply is in order.
#[test_case]
fn concurrent_requests_to_every_core() {
    init().expect("kv::init");
    let cores = cpu_count();
    let conns = 4;
    let per_conn = 400;
    let mut state: Vec<(Conn, MemPipe, Vec<u8>, usize)> = (0..conns)
        .map(|c| {
            let mut input = Vec::new();
            for i in 0..per_conn {
                let key = format!("conc:{c}:{}", i % 37);
                input.extend(cmd(&[b"INCR", key.as_bytes()]));
            }
            (Conn::new(cores), MemPipe::new(8192, usize::MAX), input, 0)
        })
        .collect();
    let mut sh = Shared::new();
    // Clear the counters (an earlier run of this test in the same boot cannot exist, but keys are cheap to drop).
    let before: Vec<u64> = (0..cores).map(executed).collect();
    let deadline = time::now() + Duration::from_secs(30);
    let outs = block_on(async {
        let mut outs: Vec<Vec<u8>> = vec![Vec::new(); conns];
        let mut max_in_flight = 0;
        loop {
            let mut in_flight = 0;
            for (i, (conn, pipe, input, fed)) in state.iter_mut().enumerate() {
                *fed += pipe.feed(&input[*fed..]);
                conn.poll(pipe, &mut sh);
                in_flight += conn.queued();
                outs[i].append(&mut pipe.tx);
            }
            max_in_flight = max_in_flight.max(in_flight);
            if outs.iter().all(|o| ends_with_n_replies(per_conn)(o)) {
                assert!(max_in_flight > conns * 4, "the pipelines never filled: {max_in_flight} at most in flight");
                return outs;
            }
            assert!(time::now() < deadline, "kv: concurrent requests did not finish");
            YieldNow(false).await;
        }
    });
    for (c, out) in outs.iter().enumerate() {
        let mut want = Vec::new();
        let mut counts = [0i64; 37];
        for i in 0..per_conn {
            counts[i % 37] += 1;
            want.extend(format!(":{}\r\n", counts[i % 37]).into_bytes());
        }
        assert_eq!(out, &want, "connection {c}");
    }
    let ran: Vec<u64> = (0..cores).map(|c| executed(c) - before[c]).collect();
    assert_eq!(ran.iter().sum::<u64>(), (conns * per_conn) as u64);
    assert!(ran.iter().filter(|&&n| n > 0).count() == cores, "not every core took part: {ran:?}");
    // Clean up.
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"FLUSHALL"]), |o| o == b"+OK\r\n");
}

/// A pipeline over keys of every core (and keyless commands in between) is answered in request order, though the
/// owners answer in any order; a slow core (the boot CPU's own local work is immediate) does not reorder anything.
#[test_case]
fn pipelined_replies_keep_request_order_across_cores() {
    let (mut conn, mut sh) = setup();
    let cores = cpu_count();
    let keys: Vec<Vec<Vec<u8>>> = (0..cores).map(|c| keys_of(c, 8, "order")).collect();
    let mut input = Vec::new();
    let mut want = Vec::new();
    for round in 0..8 {
        for (c, ks) in keys.iter().enumerate() {
            let k = &ks[round];
            let v = format!("v{c}.{round}");
            input.extend(cmd(&[b"SET", k, v.as_bytes()]));
            want.extend_from_slice(b"+OK\r\n");
            input.extend(cmd(&[b"PING"]));
            want.extend_from_slice(b"+PONG\r\n");
            input.extend(cmd(&[b"APPEND", k, b"!"]));
            want.extend(format!(":{}\r\n", v.len() + 1).into_bytes());
            input.extend(cmd(&[b"GET", k]));
            want.extend(bulk(format!("{v}!").as_bytes()));
            input.extend(cmd(&[b"EXISTS", k, &keys[(c + 1) % cores][round], b"nokey"]));
            want.extend_from_slice(if c + 1 == cores { b":2\r\n" } else { b":1\r\n" });
        }
    }
    // A small ring: the pipeline arrives in pieces, requests wrap, slots run out and refill.
    let mut pipe = MemPipe::new(512, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
    assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(&want));
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DBSIZE"]), ends_with_n_replies(1));
    assert_eq!(out, format!(":{}\r\n", cores * 8).into_bytes());
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"FLUSHALL"]), ends_with_n_replies(1));
}

/// A 4 MiB value through a 4 KiB receive ring (linearized as it arrives) and a 1 KiB-per-pass transmit side (streamed
/// from the owner's memory), on a key of another core and on a local one; byte-exact both ways. The loans go back.
#[test_case]
fn a_large_value_round_trips_through_small_buffers() {
    let (mut conn, mut sh) = setup();
    let value: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    let me = get_cpu_id();
    for core in [(me + 1) % cpu_count(), me] {
        let key = &keys_of(core, 1, "big")[0];
        let before = sh.stats.linearized;
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", key, &value]), |o| o.len() >= 5);
        assert_eq!(out, b"+OK\r\n");
        assert_eq!(sh.stats.linearized, before + 1, "the request was larger than the ring");
        let want = bulk(&value);
        let mut pipe = MemPipe::new(4096, 1024);
        let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"GET", key]), |o| o.len() >= want.len());
        assert!(out == want, "core {core}: {} bytes back of {}", out.len(), want.len());
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"STRLEN", key]), ends_with_n_replies(1));
        assert_eq!(out, format!(":{}\r\n", value.len()).into_bytes());
        serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DEL", key]), ends_with_n_replies(1));
    }
    assert_eq!(sh.pending_releases(), 0, "a loan was not given back");
}

/// A request that wraps around the receive ring's end is linearized and answered like any other; so is an inline
/// request that needs the scratch buffer.
#[test_case]
fn a_request_across_the_ring_end_is_linearized() {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(64, usize::MAX);
    // The first request (37 bytes) is answered and dequeued while the second is in the ring behind it, so the rest of
    // the second lands at the ring's start: it wraps.
    let mut input = cmd(&[b"PING", b"0123456789012345"]);
    assert_eq!(input.len(), 37);
    input.extend(cmd(&[b"ECHO", b"abcdefghijklmnopqrstuvwxyz"]));
    input.extend_from_slice(b"ECHO \"x\\x41y\" \r\nPING\r\n");
    let before = sh.stats.linearized;
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(7));
    let mut want = bulk(b"0123456789012345");
    want.extend(bulk(b"abcdefghijklmnopqrstuvwxyz"));
    want.extend_from_slice(b"$3\r\nxAy\r\n+PONG\r\n");
    assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(&want));
    assert!(sh.stats.linearized > before, "no request wrapped");
}

/// A request of many arguments larger than the ring, from a sender that sends only whole segments (as TCP does: silly
/// window avoidance): the server takes it out of the ring while a segment still fits, whatever the ring's fill was
/// when the request began. Else both sides wait, until the sender's persist timer (5 s with slirp).
#[test_case]
fn a_large_request_never_waits_with_less_than_a_segment_free() {
    const SEGMENT: usize = 1460;
    let (mut conn, mut sh) = setup();
    let keys = keys_of(get_cpu_id(), 400, "seg");
    let mut args: Vec<&[u8]> = vec![b"MSET"];
    let value = [b'v'; 300];
    keys.iter().for_each(|k| args.extend([k.as_slice(), &value]));
    let request = cmd(&args);
    assert!(request.len() > crate::net::SOCKET_BUFFER);
    for before in [0, 1, 700, 5000, 40_000] {
        let mut pipe = MemPipe::new(crate::net::SOCKET_BUFFER, usize::MAX);
        // Empty inline requests move the ring's read position first.
        pipe.feed(&vec![b'\n'; before]);
        conn.poll(&mut pipe, &mut sh);
        let mut left = request.as_slice();
        while !left.is_empty() {
            let n = left.len().min(SEGMENT);
            assert!(
                pipe.rx.window() >= n,
                "{before} bytes before: {} free, the server waits for more",
                pipe.rx.window()
            );
            // The sender fills the window with whole segments.
            while !left.is_empty() && pipe.rx.window() >= left.len().min(SEGMENT) {
                let n = pipe.feed(&left[..left.len().min(SEGMENT)]);
                left = &left[n..];
            }
            conn.poll(&mut pipe, &mut sh);
        }
        block_on_reply(&mut conn, &mut sh, &mut pipe);
        assert_eq!(pipe.tx, b"+OK\r\n");
    }
}

/// Polls until a reply is out.
fn block_on_reply(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe) {
    let deadline = crate::time::now() + core::time::Duration::from_secs(5);
    while pipe.tx.is_empty() {
        assert!(crate::time::now() < deadline, "no reply");
        conn.poll(pipe, sh);
    }
}

/// The memory cap: a core over its cap refuses writes with Redis's OOM text; reads and DEL still work.
#[test_case]
fn a_core_over_its_cap_replies_oom() {
    let (mut conn, mut sh) = setup();
    let core = (get_cpu_id() + 1) % cpu_count();
    let keys = keys_of(core, 2, "oom");
    let old = set_memory_cap(core, 300);
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let mut input = cmd(&[b"SET", &keys[0], b"small"]);
    input.extend(cmd(&[b"SET", &keys[1], &[b'x'; 400]]));
    input.extend(cmd(&[b"APPEND", &keys[0], &[b'y'; 400]]));
    input.extend(cmd(&[b"GET", &keys[0]]));
    input.extend(cmd(&[b"DEL", &keys[0]]));
    let want: &[u8] = b"+OK\r\n-OOM command not allowed when used memory > 'maxmemory'.\r\n\
        -OOM command not allowed when used memory > 'maxmemory'.\r\n$5\r\nsmall\r\n:1\r\n";
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
    set_memory_cap(core, old);
    assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(want));
}

/// A protocol error is answered with Redis's text and closes the connection: nothing after it is parsed, the replies
/// before it still go out first.
#[test_case]
fn a_protocol_error_replies_and_closes() {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let mut input = cmd(&[b"PING"]);
    input.extend_from_slice(b"*1\r\n$x\r\nPING\r\n");
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(2));
    assert_eq!(String::from_utf8_lossy(&out), "+PONG\r\n-ERR Protocol error: invalid bulk length\r\n");
    assert!(conn.wants_close());
    // Nothing more is parsed.
    pipe.feed(&cmd(&[b"PING"]));
    block_on(async {
        for _ in 0..10 {
            conn.poll(&mut pipe, &mut sh);
            YieldNow(false).await;
        }
    });
    assert!(pipe.tx.is_empty());
}

/// A connection that dies with requests in flight lets them finish (the owners still read its bytes) and gives every
/// loan back, writing nothing.
#[test_case]
fn a_dead_connection_drains_its_requests() {
    let (mut conn, mut sh) = setup();
    let core = (get_cpu_id() + 1) % cpu_count();
    let key = &keys_of(core, 1, "dead")[0];
    let value = [7u8; 1000];
    let mut pipe = MemPipe::new(8192, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", key, &value]), ends_with_n_replies(1));
    let mut input = Vec::new();
    for _ in 0..DEPTH {
        input.extend(cmd(&[b"GET", key]));
    }
    pipe.feed(&input);
    // No room to write: the replies (lent values) pile up.
    pipe.tx_cap = 0;
    block_on(async {
        conn.poll(&mut pipe, &mut sh);
        assert!(conn.queued() > 0);
        let deadline = time::now() + Duration::from_secs(10);
        while conn.drain(&mut sh) {
            assert!(time::now() < deadline, "kv: a dead connection did not drain");
            YieldNow(false).await;
        }
        let deadline = time::now() + Duration::from_secs(10);
        while sh.pending_releases() > 0 {
            sh.flush_releases();
            assert!(time::now() < deadline);
            YieldNow(false).await;
        }
    });
    assert!(pipe.tx.is_empty());
    assert_eq!(conn.queued(), 0);
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DEL", key]), ends_with_n_replies(1));
}

/// A connection cut by its peer with a pipeline in flight to another core (its socket closed while requests wait for
/// their owner): the server pass that retires the last of them also listens again, so a core that sleeps right after
/// (a closed socket has no smoltcp deadline, and no frame comes) does not leave the socket out of service, where the
/// next SYN would be reset. Every socket is listening at the end, without new ingress.
#[test_case]
fn a_pipeline_cut_mid_flight_listens_again_in_the_pass_that_drains_it() {
    use smoltcp::socket::tcp;

    use super::server::{KV_SOCKETS, KvServer};
    use crate::net::{App, NetConfig, Stack};

    init().expect("kv::init");
    let net = crate::drivers::virtio_net::init().unwrap_or_else(|e| panic!("virtio-net init failed: {e:?}"));
    let mut stack = Stack::new(net, NetConfig::SLIRP).expect("stack");
    let mut server = KvServer::new(&mut stack).expect("kv server");
    let core = (get_cpu_id() + 1) % cpu_count();
    let key = &keys_of(core, 1, "cut")[0];
    let mut input = Vec::new();
    for _ in 0..DEPTH {
        input.extend(cmd(&[b"GET", key]));
    }
    // No room to write: every reply stays queued until the connection is cut.
    let mut pipe = MemPipe::new(8192, 0);
    pipe.feed(&input);
    let (conn, sh, handle) = server.parts(0);
    conn.poll(&mut pipe, sh);
    assert!(conn.queued() > 0, "nothing in flight");
    stack.with_sockets(|sockets| sockets.get_mut::<tcp::Socket>(handle).abort());
    let state = |stack: &mut Stack, h| stack.with_sockets(|sockets| sockets.get::<tcp::Socket>(h).state());
    assert_eq!(state(&mut stack, handle), tcp::State::Closed);
    let deadline = time::now() + Duration::from_secs(10);
    let passes = block_on(async {
        let mut passes = 0;
        loop {
            let at = smoltcp::time::Instant::from_micros((time::now().as_nanos() / 1000) as i64);
            stack.with_sockets(|sockets| server.poll(sockets, at));
            passes += 1;
            if server.parts(0).0.queued() == 0 {
                return passes;
            }
            assert!(time::now() < deadline, "kv: the cut connection did not drain");
            YieldNow(false).await;
        }
    });
    // Right after the pass that drained it: no further pass, no ingress.
    assert_eq!(state(&mut stack, handle), tcp::State::Listen, "not listening after the draining pass ({passes})");
    assert_eq!(server.stats().relistens, 1);
    for k in 0..KV_SOCKETS {
        let h = server.parts(k).2;
        assert_eq!(state(&mut stack, h), tcp::State::Listen, "socket {k}");
    }
}

/// Redis's replies to every supported command and its errors, through the whole dispatch path (the exact texts are
/// compared against redis-cli in `cargo xtask e2e` too).
#[test_case]
fn every_command_and_its_errors() {
    let (mut conn, mut sh) = setup();
    let cases: &[(&[&[u8]], &[u8])] = &[
        (&[b"FLUSHALL"], b"+OK\r\n"),
        (&[b"PING"], b"+PONG\r\n"),
        (&[b"ping", b"hi"], b"$2\r\nhi\r\n"),
        (&[b"PING", b"a", b"b"], b"-ERR wrong number of arguments for 'ping' command\r\n"),
        (&[b"ECHO", b""], b"$0\r\n\r\n"),
        (&[b"ECHO"], b"-ERR wrong number of arguments for 'echo' command\r\n"),
        (&[b"SELECT", b"0"], b"+OK\r\n"),
        (&[b"SELECT", b"1"], b"-ERR DB index is out of range\r\n"),
        (&[b"SELECT", b"x"], b"-ERR value is not an integer or out of range\r\n"),
        (&[b"SELECT", b"9999999999"], b"-ERR value is out of range\r\n"),
        (&[b"COMMAND"], b"*0\r\n"),
        (&[b"COMMAND", b"DOCS"], b"*0\r\n"),
        (&[b"COMMAND", b"COUNT"], b":23\r\n"),
        (&[b"COMMAND", b"INFO"], b"-ERR unknown subcommand 'INFO'. Try COMMAND HELP.\r\n"),
        (&[b"HELLO", b"3"], b"-NOPROTO unsupported protocol version\r\n"),
        (&[b"HELLO", b"x"], b"-ERR Protocol version is not an integer or out of range\r\n"),
        (&[b"NOPE", b"a"], b"-ERR unknown command 'NOPE', with args beginning with: 'a' \r\n"),
        (&[b"GET", b"t:k"], b"$-1\r\n"),
        (&[b"SET", b"t:k", b"1", b"NX"], b"+OK\r\n"),
        (&[b"SET", b"t:k", b"2", b"nx"], b"$-1\r\n"),
        (&[b"SET", b"t:k", b"3", b"XX"], b"+OK\r\n"),
        (&[b"SET", b"t:k", b"3", b"NX", b"XX"], b"-ERR syntax error\r\n"),
        (&[b"SET", b"t:k", b"3", b"EX", b"10"], b"-ERR syntax error\r\n"),
        (&[b"SET", b"t:k"], b"-ERR wrong number of arguments for 'set' command\r\n"),
        (&[b"GETSET", b"t:k", b"4"], b"$1\r\n3\r\n"),
        (&[b"INCR", b"t:k"], b":5\r\n"),
        (&[b"INCRBY", b"t:k", b"-10"], b":-5\r\n"),
        (&[b"DECR", b"t:k"], b":-6\r\n"),
        (&[b"DECRBY", b"t:k", b"4"], b":-10\r\n"),
        (&[b"INCRBY", b"t:k", b"1.5"], b"-ERR value is not an integer or out of range\r\n"),
        (&[b"DECRBY", b"t:k", b"-9223372036854775808"], b"-ERR decrement would overflow\r\n"),
        (&[b"SET", b"t:m", b"9223372036854775807"], b"+OK\r\n"),
        (&[b"INCR", b"t:m"], b"-ERR increment or decrement would overflow\r\n"),
        (&[b"APPEND", b"t:m", b"x"], b":20\r\n"),
        (&[b"INCR", b"t:m"], b"-ERR value is not an integer or out of range\r\n"),
        (&[b"STRLEN", b"t:m"], b":20\r\n"),
        (&[b"STRLEN", b"t:none"], b":0\r\n"),
        (&[b"EXISTS", b"t:k", b"t:m", b"t:k", b"t:none"], b":3\r\n"),
        (&[b"DEL", b"t:k", b"t:k", b"t:none"], b":1\r\n"),
        (&[b"DBSIZE"], b":1\r\n"),
        (&[b"MSET", b"t:a", b"1", b"t:b"], b"-ERR wrong number of arguments for 'mset' command\r\n"),
        (&[b"MSETNX", b"t:a"], b"-ERR wrong number of arguments for 'msetnx' command\r\n"),
        (&[b"MSET", b"t:a", b"1", b"t:b", b"2", b"t:a", b"3"], b"+OK\r\n"),
        (&[b"GET", b"t:a"], b"$1\r\n3\r\n"),
        (&[b"MSETNX", b"t:c", b"1", b"t:b", b"9"], b":0\r\n"),
        (&[b"MSETNX", b"t:c", b"1", b"t:d", b"2"], b":1\r\n"),
        (&[b"MGET"], b"-ERR wrong number of arguments for 'mget' command\r\n"),
        (&[b"MGET", b"t:none"], b"*1\r\n$-1\r\n"),
        (&[b"mget", b"t:c", b"t:none", b"t:a", b"t:c"], b"*4\r\n$1\r\n1\r\n$-1\r\n$1\r\n3\r\n$1\r\n1\r\n"),
        (&[b"DEL", b"t:a", b"t:b", b"t:c", b"t:d"], b":4\r\n"),
        (&[b"FLUSHALL", b"bad"], b"-ERR syntax error\r\n"),
        (&[b"FLUSHALL", b"ASYNC"], b"+OK\r\n"),
        (&[b"DBSIZE"], b":0\r\n"),
        (&[b"QUIT"], b"+OK\r\n"),
    ];
    let mut input = Vec::new();
    let mut want = Vec::new();
    for (args, reply) in cases {
        input.extend(cmd(args));
        want.extend_from_slice(reply);
    }
    let mut pipe = MemPipe::new(8192, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
    // Line by line, so a mismatch names its command.
    let got = String::from_utf8_lossy(&out);
    let exp = String::from_utf8_lossy(&want);
    for (i, (g, e)) in got.split("\r\n").zip(exp.split("\r\n")).enumerate() {
        assert_eq!(g, e, "reply line {i}");
    }
    assert_eq!(got, exp);
    assert!(conn.wants_close(), "QUIT closes");
}

/// No allocation on the request path, on any core, once the keys exist: GETs (small values copied, large ones lent
/// and given back), in-place INCRs, EXISTS, multi-key EXISTS across cores, PING and errors, pipelined over keys of
/// every core. A first run warms up: a request that wraps the ring allocates the connection's linearization buffer
/// once (it is kept for the connection slot's life).
#[test_case]
fn the_request_path_does_not_allocate() {
    use crate::memory::heap_allocations;
    let (mut conn, mut sh) = setup();
    let cores = cpu_count();
    let keys: Vec<Vec<u8>> = (0..cores).flat_map(|c| keys_of(c, 3, "noalloc")).collect();
    let mut setup_input = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        let value: &[u8] = if i % 3 == 0 { &[b'L'; 500] } else { b"10" };
        setup_input.extend(cmd(&[b"SET", k, value]));
    }
    let mut pipe = MemPipe::new(16384, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &setup_input, |o| o.len() >= 5 * keys.len());
    let mut input = Vec::new();
    let mut replies = 0;
    for _ in 0..4 {
        for (i, k) in keys.iter().enumerate() {
            input.extend(cmd(&[b"GET", k]));
            if i % 3 != 0 {
                input.extend(cmd(&[b"INCR", k]));
                replies += 1;
            }
            input.extend(cmd(&[b"EXISTS", k, &keys[(i + 1) % keys.len()]]));
            input.extend(cmd(&[b"PING"]));
            input.extend(cmd(&[b"NOPE"]));
            // Lines: GET's bulk has two, the others one.
            replies += 5;
        }
    }
    let mut pipe = MemPipe::new(16384, usize::MAX);
    pipe.tx.reserve(1 << 20);
    let mut out: Vec<u8> = Vec::with_capacity(1 << 20);
    let warm = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(replies));
    let mut pipe = MemPipe::new(16384, usize::MAX);
    pipe.tx.reserve(1 << 20);
    let before: Vec<u64> = (0..cores).map(heap_allocations).collect();
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        let mut fed = 0;
        loop {
            fed += pipe.feed(&input[fed..]);
            conn.poll(&mut pipe, &mut sh);
            sh.flush_releases();
            out.extend_from_slice(&pipe.tx);
            pipe.tx.clear();
            if fed == input.len() && ends_with_n_replies(replies)(&out) && sh.pending_releases() == 0 {
                break;
            }
            assert!(time::now() < deadline, "kv: no-allocation pipeline did not finish");
            YieldNow(false).await;
        }
    });
    // Read every counter before anything allocates (a `collect` would count itself).
    let mut allocated = [0u64; crate::cpu::smp::call::MAX_CPUS];
    for (c, a) in allocated.iter_mut().enumerate().take(cores) {
        *a = heap_allocations(c) - before[c];
    }
    let allocated = &allocated[..cores];
    assert!(allocated.iter().all(|&n| n == 0), "allocations per core on the request path: {allocated:?}");
    // INCRs moved on by one round; everything else is answered the same.
    assert_eq!(out.len(), warm.len(), "the measured run answered differently from the warm-up");
    assert!(out.windows(5).filter(|w| w == b"$500\r").count() >= 4 * cores, "large values were not served");
    serve(&mut conn, &mut sh, &mut MemPipe::new(4096, usize::MAX), &cmd(&[b"FLUSHALL"]), ends_with_n_replies(1));
}
