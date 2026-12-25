//! TCP echo server on port 7 (roadmap 4.2): the first end-to-end service, tested from the host by `cargo xtask e2e`
//! over QEMU user networking (`hostfwd` to 10.0.2.15:7) or a host tap device (10.0.3.2:7, `--net tap`).
//!
//! [`ECHO_SOCKETS`] sockets listen on port 7; each takes one connection, echoes every byte back in order, closes after
//! the peer's FIN once everything is echoed, and listens again once closed (also after a reset or a timeout). Nagle and
//! delayed ACKs are off (an echo is latency bound); keep-alive probes find dead peers, and the retransmission timeout
//! aborts them. A connection with data waiting (to echo, or unacknowledged) that makes no progress for [`STALL`] is
//! reset too: a peer that stopped reading and went away can leave both windows at zero for ever (QEMU's slirp does
//! when the host client resets a connection whose buffers are full), and zero-window probes keep it alive otherwise.
//! The price: a live client that pauses reading for `STALL` while it still has bytes in flight is reset as well, so
//! `STALL` is as long as the retransmission `TIMEOUT` (a peer that does not acknowledge for that long is dropped
//! anyway).
//!
//! Echoing moves at most the transmit buffer's free room per socket and pass: the bytes are copied out of the receive
//! buffer (`peek_slice`) into a bounce buffer, queued (`send_slice`, which takes all of them: they fit the room), and
//! only then dequeued from the receive buffer, so no byte is ever lost. smoltcp cannot lend a socket's receive and
//! transmit buffers at once, hence the one bounce copy; a later RESP server parses in place from `peek` instead.
//!
//! The kernel's normal boot runs it on every serving core ([`serve_forever`], from `main.rs`: one per virtio-net queue
//! pair, roadmap 4.3b), always, on the same stack as the Redis server on port 6379 (`kv::server`, roadmap 4.5).

#[cfg(test)]
mod tests;

use smoltcp::{
    iface::{SocketHandle, SocketSet},
    socket::tcp,
    time::{Duration, Instant},
};

use alloc::boxed::Box;

use super::{App, MAX_SOCKETS, NetConfig, Served, Stack, StackError, config, forward, zeroed_array};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::run_on},
    drivers::virtio_net::{self, MAX_PAIRS, MacDisplay, QueuePair},
    kv::{
        self,
        server::{KV_PORT, KvServer},
    },
    reactor::{self, DevicePoll, DeviceSleep},
    time,
};

pub const ECHO_PORT: u16 = 7;
/// Listening sockets (connections served at once). A connection beyond them gets a reset until one is free again.
pub const ECHO_SOCKETS: usize = 6;
const _: () = assert!(ECHO_SOCKETS <= MAX_SOCKETS);
/// Bytes moved per socket per pass at most (the bounce buffer).
const CHUNK: usize = 16 * 1024;
/// Idle time before a keep-alive probe.
pub const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// A connection whose sent data (or keep-alive) stays unacknowledged this long is aborted.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// A connection with bytes waiting that moves none of them for this long is reset (module docs): also a live client
/// that stops reading for this long.
pub const STALL: Duration = Duration::from_secs(60);
const _: () = assert!(STALL.total_millis() >= TIMEOUT.total_millis());

/// Counters of the echo server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EchoStats {
    /// Connections that reached the established state.
    pub accepted: u64,
    pub bytes: u64,
    /// Times a socket went back to listening (after a close, reset or timeout).
    pub relistens: u64,
    /// Connections aborted after `STALL` without progress.
    pub stalled: u64,
}

/// Progress tracking of one socket.
#[derive(Clone, Copy)]
struct Watch {
    /// (state, received, queued to send) after the last app run.
    last: (tcp::State, usize, usize),
    /// When the socket last moved a byte or changed state.
    progress_at: Instant,
}

/// The echo server's sockets (an [`App`]).
pub struct Echo {
    handles: [SocketHandle; ECHO_SOCKETS],
    /// Whether each socket's current connection was counted in `accepted`.
    counted: [bool; ECHO_SOCKETS],
    watch: [Watch; ECHO_SOCKETS],
    /// The earliest moment a busy socket stalls (`App::poll_at`).
    next_stall: Option<Instant>,
    stats: EchoStats,
    /// On the heap (`zeroed_array`): an `Echo` is moved during setup, and 16 KiB in it would be copied through
    /// stack frames (debug builds keep every copy).
    bounce: Box<[u8; CHUNK]>,
}

impl Echo {
    /// Adds `ECHO_SOCKETS` sockets to `stack`, configured and listening on `ECHO_PORT`. On failure (`NoSocket`:
    /// not enough room, nothing taken; `Listen`) every socket it added is removed again: none is left listening on
    /// port 7 without a server.
    pub fn new(stack: &mut Stack) -> Result<Echo, StackError> {
        if stack.sockets_left() < ECHO_SOCKETS {
            return Err(StackError::NoSocket);
        }
        let mut handles = [None; ECHO_SOCKETS];
        if let Err(e) = add_listeners(stack, &mut handles) {
            for handle in handles.into_iter().flatten() {
                stack.remove_socket(handle);
            }
            return Err(e);
        }
        // Every slot was filled above (or `add_listeners` failed).
        let handles = handles.map(|h| h.expect("echo: a socket slot left empty"));
        let watch = Watch { last: (tcp::State::Listen, 0, 0), progress_at: super::now() };
        Ok(Echo {
            handles,
            counted: [false; ECHO_SOCKETS],
            watch: [watch; ECHO_SOCKETS],
            next_stall: None,
            stats: EchoStats::default(),
            bounce: zeroed_array(),
        })
    }

    pub fn stats(&self) -> EchoStats {
        self.stats
    }
}

/// Fills `handles` with configured sockets listening on `ECHO_PORT`, as far as it gets.
fn add_listeners(stack: &mut Stack, handles: &mut [Option<SocketHandle>; ECHO_SOCKETS]) -> Result<(), StackError> {
    for slot in handles {
        let handle = stack.tcp_socket()?;
        *slot = Some(handle);
        stack
            .with_sockets(|sockets| {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                configure(socket);
                socket.listen(ECHO_PORT)
            })
            .map_err(StackError::Listen)?;
    }
    Ok(())
}

/// Echo settings: no Nagle, no delayed ACK, keep-alive and timeout.
fn configure(socket: &mut tcp::Socket) {
    socket.set_nagle_enabled(false);
    socket.set_ack_delay(None);
    socket.set_keep_alive(Some(KEEP_ALIVE));
    socket.set_timeout(Some(TIMEOUT));
}

/// What one socket should do this pass, from its state (pure, so the rules are easy to read and test).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Closed (or in TIME-WAIT): listen again.
    Listen,
    /// Move this many bytes from the receive to the transmit buffer.
    Echo(usize),
    /// The peer sent FIN and everything it sent is echoed: send ours.
    Close,
    Idle,
}

/// `open`: `is_open()`; `peer_closed`: in CLOSE-WAIT (the peer sent FIN, we have not); `received`: bytes waiting in
/// the receive buffer; `room`: free bytes in the transmit buffer (0 if it may not send); `chunk`: the bounce buffer's
/// size.
pub(crate) fn step(open: bool, peer_closed: bool, received: usize, room: usize, chunk: usize) -> Step {
    if !open {
        Step::Listen
    } else if received > 0 {
        let n = received.min(room).min(chunk);
        if n > 0 { Step::Echo(n) } else { Step::Idle }
    } else if peer_closed {
        Step::Close
    } else {
        Step::Idle
    }
}

/// Whether a socket with `received` bytes to echo and `queued` bytes unacknowledged, last moving at `progress_at`, has
/// stalled by `now`.
pub(crate) fn stalled(received: usize, queued: usize, progress_at: Instant, now: Instant, stall: Duration) -> bool {
    (received > 0 || queued > 0) && now >= progress_at + stall
}

impl App for Echo {
    fn poll_at(&self) -> Option<Instant> {
        self.next_stall
    }

    fn poll(&mut self, sockets: &mut SocketSet<'_>, now: Instant) -> bool {
        let mut worked = false;
        self.next_stall = None;
        for (i, &handle) in self.handles.iter().enumerate() {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if socket.may_send() && !self.counted[i] {
                self.counted[i] = true;
                self.stats.accepted += 1;
            }
            // This socket moved bytes or changed state in this run.
            let mut moved = false;
            let room = if socket.may_send() { socket.send_capacity() - socket.send_queue() } else { 0 };
            // LISTEN, SYN-RECEIVED, LAST-ACK and the like are open with nothing to do until a segment moves them on.
            let peer_closed = socket.state() == tcp::State::CloseWait;
            match step(socket.is_open(), peer_closed, socket.recv_queue(), room, CHUNK) {
                Step::Listen => {
                    // Cannot fail: the socket is not open and the port is nonzero.
                    let _ = socket.listen(ECHO_PORT);
                    self.counted[i] = false;
                    self.stats.relistens += 1;
                    moved = true;
                }
                Step::Echo(n) => {
                    let bounce = &mut self.bounce[..n];
                    let peeked = socket.peek_slice(bounce).unwrap_or(0);
                    let sent = socket.send_slice(&bounce[..peeked]).unwrap_or(0);
                    // `sent == peeked` (they fit the room); dequeue exactly what was queued, so nothing is lost.
                    let mut left = sent;
                    while left > 0 {
                        match socket.recv(|data| {
                            let k = data.len().min(left);
                            (k, k)
                        }) {
                            Ok(k) if k > 0 => left -= k,
                            _ => break,
                        }
                    }
                    debug_assert_eq!(left, 0, "echo: queued bytes not dequeued");
                    self.stats.bytes += sent as u64;
                    moved = sent > 0;
                }
                Step::Close => {
                    socket.close();
                    moved = true;
                }
                Step::Idle => {}
            }
            let watch = &mut self.watch[i];
            let now_state = (socket.state(), socket.recv_queue(), socket.send_queue());
            if now_state != watch.last || moved {
                watch.last = now_state;
                watch.progress_at = now;
            }
            let (_, received, queued) = now_state;
            if stalled(received, queued, watch.progress_at, now, STALL) {
                // Sends a reset; the socket is closed and listens again in the next pass.
                socket.abort();
                self.stats.stalled += 1;
                watch.progress_at = now;
                moved = true;
            } else if received > 0 || queued > 0 {
                let at = watch.progress_at + STALL;
                self.next_stall = Some(self.next_stall.map_or(at, |t| t.min(at)));
            }
            worked |= moved;
        }
        worked
    }
}

/// The kernel's services (from `main.rs`): brings up the key-value stores (`kv::init`), virtio-net with one queue pair
/// per core if the device offers multiqueue (`virtio_net::init_multi`; one pair otherwise, e.g. on slirp), our
/// address from fw_cfg (`config::from_fw_cfg`, slirp's without the file), and on every core with a pair its own
/// stack with the echo and Redis servers as its reactor's device poll (pair `i` on core `i`; the APs first, through
/// `run_on`, so their stacks take the copy of the gateway's ARP reply the boot CPU's announce brings: receive
/// steering hands ARP replies to every core). Then the boot CPU announces us to the gateway, prints
/// `kv: listening on <ip>:6379` and then `echo: listening on <ip>:7` (the marker `cargo xtask e2e` and `bench` wait
/// for: every core serves from then on) and makes its own reactor poll its stack for ever. Returns only if something
/// failed (with the reason).
pub fn serve_forever() -> StackError {
    let served = match start() {
        Ok(served) => served,
        Err(e) => return e,
    };
    let [a, b, c, d] = served.served.stack.config().ip;
    let kv = served.served.app.1.is_some();
    if let Err(refused) = reactor::set_device_poll(reactor::DeviceSlot::Net, served) {
        return StackError::Reactor(refused.error);
    }
    if kv {
        s_println!("kv: listening on {a}.{b}.{c}.{d}:{KV_PORT}");
    }
    // The marker `cargo xtask e2e` waits for.
    s_println!("echo: listening on {a}.{b}.{c}.{d}:{ECHO_PORT}");
    // Never completes: this core's loop polls the stack from now on, below this frame.
    reactor::block_on(core::future::pending::<StackError>())
}

/// The setup half of `serve_forever`, in its own frame (`inline(never)`): the values it moves (the stack and the echo
/// server, until they are boxed) take stack only while it runs, not for ever under the reactor loop that
/// `serve_forever` then runs.
#[inline(never)]
fn start() -> Result<Box<Reported>, StackError> {
    // First: a bad fw_cfg file stops the boot (with the reason) before anything else is set up.
    let (config, source) = match config::from_fw_cfg() {
        Some(c) => (c, "from fw_cfg"),
        None => (NetConfig::SLIRP, "slirp default"),
    };
    // Before anything is served: the stores, and with the WAL on every core's log recovered into them. Refused (a disk
    // it must not touch, no storage): the echo server still runs, the Redis server does not (no write would be
    // durable).
    let kv = match kv::init() {
        Ok(()) => true,
        Err(e) => {
            s_println!("[ERROR] kv: not serving: {e}");
            false
        }
    };
    let wanted = cpu_count().clamp(1, usize::from(MAX_PAIRS)) as u16;
    let mut net = virtio_net::init_multi(wanted).map_err(StackError::Device)?;
    let mac = net.mac();
    let pairs = net.pairs();
    // Pair `i` serves core `i` (`Stack::with_pair` checks it): the APs' stacks first (function docs).
    start_aps(&mut net, mac, config, pairs, kv)?;
    let mut stack = Stack::new(net, config)?;
    let mut apps = apps(&mut stack, kv)?;
    match announce(&mut stack, &mut apps) {
        Ok(gateway) => {
            info!(
                "net: {} at {config} ({source}), {pairs} serving cores; the gateway is {}",
                MacDisplay(mac),
                MacDisplay(gateway)
            );
        }
        // Not fatal: the gateway learnt our MAC from the request, or asks for it itself.
        Err(e) => {
            warn!(
                "net: {} at {config} ({source}), {pairs} serving cores: no ARP reply from the gateway ({e:?}); serving \
                 anyway",
                MacDisplay(mac)
            );
        }
    }
    Ok(Box::new(Reported::new(Served { stack, app: apps })))
}

/// `Stack::announce_and_wait` with each pass inside this core's reactor loop (`block_on`): its mesh poll delivers the
/// copies of ARP replies that landed on other cores' queues (receive steering) to this stack's inbox.
fn announce(stack: &mut Stack, apps: &mut impl App) -> Result<[u8; 6], StackError> {
    let deadline = stack.announce(stack.config().gateway, super::ANNOUNCE_TIMEOUT)?;
    reactor::block_on(core::future::poll_fn(|cx| match stack.announce_step(apps, deadline) {
        Some(result) => core::task::Poll::Ready(result),
        None => {
            // Polled again after one more reactor pass.
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    }))
}

/// What an AP needs to serve: its queue pair (from the boot CPU's device; the AP takes it, and puts it back if it
/// cannot use it), the device's MAC, our address, and how many cores serve (receive steering).
struct ApStart {
    pair: Option<QueuePair>,
    mac: [u8; 6],
    config: NetConfig,
    cores: usize,
    /// Whether the Redis server runs (`kv::init` succeeded).
    kv: bool,
}

/// Starts `job`'s stack and servers on core `core` (a control call; it then serves from its reactor loop). On failure
/// also the pair, if the core handed it back (it does when `Stack::with_pair` refused it; never after a timeout).
#[allow(
    clippy::result_large_err,
    reason = "control path, once per AP at boot; the pair is moved back, not copied twice"
)]
fn serve_on(core: usize, job: ApStart) -> Result<(), (StackError, Option<QueuePair>)> {
    let job = Box::into_raw(Box::new(job));
    let result = run_on(core, serve_here, job as usize);
    if let Err(crate::cpu::smp::call::CallError::Timeout(_)) = result {
        // The core may still run the call later (and use the job), so the job and its pair are leaked.
        error!("net: starting the stack on CPU {core}: timed out");
        return Err((StackError::Remote { core, code: u64::MAX }, None));
    }
    // SAFETY: from `Box::into_raw` above; the call ended (it only borrowed the job) or never ran, and no core keeps a
    // reference to it.
    let job = unsafe { Box::from_raw(job) };
    match result {
        Ok(0) => Ok(()),
        Ok(code) => Err((StackError::Remote { core, code }, job.pair)),
        Err(e) => {
            error!("net: starting the stack on CPU {core}: {e}");
            Err((StackError::Remote { core, code: u64::MAX }, job.pair))
        }
    }
}

/// Takes back (and drops, on that core) the device poll `serve_on` installed on `core`; logs a failure.
#[cold]
fn stop_on(core: usize) {
    let stopped = run_on(core, |_| u64::from(reactor::take_device_poll(reactor::DeviceSlot::Net).is_ok()), 0);
    if stopped != Ok(1) {
        error!("net: stopping CPU {core}'s stack: {stopped:?}");
    }
}

/// On the AP (inside `run_on`): takes the pair out of the job, builds its stack and servers and installs them as its
/// device poll. 0 on success, else a code for the error (`remote_code`), with the pair back in the job if
/// `Stack::with_pair` refused it.
fn serve_here(job: usize) -> u64 {
    // SAFETY: `job` came from `Box::into_raw` in `serve_on`, which touches it again only after this call (run once)
    // ended, or never (timeout); nothing else references it meanwhile.
    let job = unsafe { &mut *(job as *mut ApStart) };
    let Some(pair) = job.pair.take() else { return remote_code(StackError::Busy) };
    match start_here(pair, job) {
        Ok(()) => 0,
        Err(e) => {
            error!("net: CPU {} cannot serve: {e:?}", get_cpu_id());
            remote_code(e)
        }
    }
}

/// `StackError` as `serve_here`'s result (nonzero).
fn remote_code(e: StackError) -> u64 {
    match e {
        StackError::Busy => 1,
        StackError::NoMemory => 2,
        StackError::NoSocket => 3,
        StackError::Listen(_) => 4,
        StackError::Reactor(_) => 5,
        StackError::WrongCore { .. } => 6,
        _ => 7,
    }
}

/// `serve_here`'s work in its own frame (the stack and servers move through it until boxed).
#[inline(never)]
fn start_here(pair: QueuePair, job: &mut ApStart) -> Result<(), StackError> {
    let mut stack = match Stack::with_pair(pair, job.mac, job.config, job.cores) {
        Ok(stack) => stack,
        Err(refused) => {
            job.pair = Some(*refused.pair);
            return Err(refused.error);
        }
    };
    let apps = apps(&mut stack, job.kv)?;
    let served = Box::new(Reported::new(Served { stack, app: apps }));
    reactor::set_device_poll(reactor::DeviceSlot::Net, served).map_err(|refused| StackError::Reactor(refused.error))
}

/// Starts the stacks of cores `1..pairs` on their pairs (the setup half of `start`, own frame: each `ApStart` and
/// `serve_on`'s temporaries take stack only while it runs). On failure the cores already serving are stopped and a
/// refused pair goes back into `net`.
#[inline(never)]
fn start_aps(
    net: &mut virtio_net::VirtioNet,
    mac: [u8; 6],
    config: NetConfig,
    pairs: u16,
    kv: bool,
) -> Result<(), StackError> {
    for core in 1..pairs {
        let Some(pair) = net.take_pair(core) else { unreachable!("net: active pair {core} is out already") };
        let job = ApStart { pair: Some(pair), mac, config, cores: usize::from(pairs), kv };
        if let Err((e, back)) = serve_on(usize::from(core), job) {
            // A pair the core handed back goes into the device again (freed with it on return). The cores already
            // serving stop (their stacks are dropped there, their pairs leak: `with_pair`), so none keeps polling a
            // queue of the device dropped on return.
            if let Some(pair) = back {
                let _refused = net.return_pair(pair);
            }
            (1..core).for_each(|started| stop_on(usize::from(started)));
            return Err(e);
        }
    }
    Ok(())
}

/// The echo and (if `kv`) Redis servers on `stack`, on the heap (own frame: their setup's temporaries are released
/// here).
#[inline(never)]
fn apps(stack: &mut Stack, kv: bool) -> Result<Box<(Echo, Option<KvServer>)>, StackError> {
    let echo = Echo::new(stack)?;
    let server = if kv { Some(KvServer::new(stack)?) } else { None };
    Ok(Box::new((echo, server)))
}

/// Quiet time after traffic before the server prints its counters (`Report`).
pub const REPORT_AFTER: time::Duration = time::Duration::from_millis(500);

/// Prints a core's counters once its traffic stopped for `REPORT_AFTER` (so the slow serial port never delays a
/// reply): `cargo xtask e2e` reads the boot CPU's last echo line to tell the guest's share of a round trip from what
/// the host measures, and the `net: core` lines to see which cores served.
struct Report {
    /// Traffic since the last report, and when the stack last did anything.
    pending: bool,
    last_work: time::Instant,
}

/// The echo and Redis servers as a core's device poll, with the `Report`.
struct Reported {
    served: Served<Box<(Echo, Option<KvServer>)>>,
    report: Report,
}

impl Reported {
    fn new(served: Served<Box<(Echo, Option<KvServer>)>>) -> Reported {
        Reported { served, report: Report { pending: false, last_work: time::now() } }
    }
}

impl DevicePoll for Reported {
    fn arm(&mut self) -> DeviceSleep {
        match self.served.arm() {
            DeviceSleep::Until(at) if self.report.pending => {
                // The report is due `REPORT_AFTER` after the last work: wake for it.
                let report = self.report.last_work + REPORT_AFTER;
                DeviceSleep::Until(Some(at.map_or(report, |at| at.min(report))))
            }
            other => other,
        }
    }

    fn has_pending(&self) -> bool {
        self.served.has_pending()
    }

    fn disarm(&mut self) {
        self.served.disarm();
    }

    #[inline]
    fn poll(&mut self) -> bool {
        let worked = self.served.poll();
        if worked {
            self.report.pending = true;
            self.report.last_work = time::now();
        } else if self.report.pending && time::now() >= self.report.last_work + REPORT_AFTER {
            self.report.pending = false;
            print_report(&mut self.served);
        }
        worked
    }
}

/// The prefix of a core's network report line (`cargo xtask e2e`'s tap stage parses it: `NET_REPORT` in
/// `xtask/src/e2e.rs`).
pub const NET_REPORT: &str = "net: core ";

#[cold]
fn print_report(served: &mut Served<Box<(Echo, Option<KvServer>)>>) {
    let s = served.stack.stats();
    let e = served.app.0.stats();
    let k = served.app.1.as_ref().map(KvServer::stats).unwrap_or_default();
    let p = served.stack.device().stats();
    let me = get_cpu_id();
    let f = forward::stats(me);
    let mean = s.rx_pass_ns.checked_div(s.rx_passes).unwrap_or(0);
    let c = reactor::sleep_calloffs(me);
    // Per core: what it received and forwarded, the connections it accepted (`cargo xtask e2e`'s tap stage checks
    // that several cores accepted some), and how it slept (ADR 0009: halts, those its device's interrupt ended, of
    // those the ones that found nothing, and the sleeps called off by reason).
    s_println!(
        "{NET_REPORT}{me}: {} frames in, {} steered out, {} ARP copies out, {} forwarded in, {} send drops, {} receive \
         drops; {} kv connections, {} echo connections; {} halts, {} device wakes, {} spurious wakes; sleeps called \
         off: {} busy, {} cannot arm, {} work, {} past deadline",
        p.rx_frames,
        p.rx_steered_out,
        p.rx_copies_out,
        f.in_taken,
        f.out_dropped,
        f.in_dropped,
        k.accepted,
        e.accepted,
        reactor::halts(me),
        reactor::device_wakes(me),
        reactor::spurious_wakes(me),
        c.busy,
        c.cannot_arm,
        c.work,
        c.past_deadline
    );
    // The Redis server's own passes (its share of a KV round trip, without the stack's ingress), printed first so the
    // echo line below, which `cargo xtask e2e` waits for, finds it complete.
    s_println!(
        "kv: report: {} connections, {} commands, {} forwarded, {} linearized, {} protocol errors, {} stuck; server \
         pass mean {} ns, max {} ns over {} passes",
        k.accepted,
        k.commands,
        k.forwarded,
        k.linearized,
        k.protocol_errors,
        k.stuck_drains,
        k.pass_ns.checked_div(k.passes).unwrap_or(0),
        k.pass_max_ns,
        k.passes
    );
    // With durability on, every core's WAL and LSM lines (`kv::report_storage`; `cargo xtask bench --wal on` parses
    // them), asked for by the boot CPU only, which serves alone on slirp, so each quiet period prints one set.
    if me == 0 {
        crate::kv::report_storage();
    }
    // The line `cargo xtask e2e` parses (`xtask/src/e2e.rs`, `REPORT`); only the boot CPU's, which serves alone on
    // slirp, so a report of another core cannot be taken for it.
    if me == 0 {
        s_println!(
            "echo: report: {} connections, {} bytes, {} passes with input, guest pass mean {} ns, max {} ns",
            e.accepted,
            e.bytes,
            s.rx_passes,
            mean,
            s.rx_pass_max_ns
        );
    }
}
