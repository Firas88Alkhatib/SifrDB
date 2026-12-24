//! Tests of the echo server's socket handling (`Echo::poll`) against smoltcp TCP clients over a simulated Ethernet
//! wire, on a fake clock: no device, no slirp, every frame delivered in order, time advanced by the test. This is where
//! the rules that need many connections, tiny buffers or minutes of time are checked byte-exactly and deterministically
//! (partial echoes, FIN handling, re-listening, more clients than sockets, the `STALL` reaper), which the host E2E test
//! cannot do (slirp's quirks, `cargo xtask e2e`).
//!
//! Memory: the socket storage and buffers are leaked (`Box::leak`, a few KiB to ~100 KiB per test): the simulated
//! sets borrow them for as long as the test runs, with no stack to own them; the kernel heap takes them from the frame allocator.

use alloc::{boxed::Box, collections::VecDeque, rc::Rc, vec, vec::Vec};
use core::cell::RefCell;

use smoltcp::{
    iface::{Config, Interface, SocketHandle, SocketSet, SocketStorage},
    phy::{self, Device, DeviceCapabilities},
    socket::tcp,
    time::{Duration, Instant},
    wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address},
};

use super::{App, CHUNK, ECHO_PORT, ECHO_SOCKETS, Echo, EchoStats, KEEP_ALIVE, STALL, Watch, configure};
use crate::net::{OUR_IP, device::capabilities};

type Queue = Rc<RefCell<VecDeque<Vec<u8>>>>;

/// One end of the wire: frames it sends go to `tx`, frames it receives come from `rx`.
struct End {
    rx: Queue,
    tx: Queue,
}

struct WireRx(Vec<u8>);

impl phy::RxToken for WireRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct WireTx<'a>(&'a Queue);

impl phy::TxToken for WireTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        assert!(len <= capabilities().max_transmission_unit, "smoltcp built a {len}-byte frame");
        let mut frame = vec![0u8; len];
        let r = f(&mut frame);
        self.0.borrow_mut().push_back(frame);
        r
    }
}

impl Device for End {
    type RxToken<'a> = WireRx;
    type TxToken<'a> = WireTx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(WireRx, WireTx<'_>)> {
        let frame = self.rx.borrow_mut().pop_front()?;
        Some((WireRx(frame), WireTx(&self.tx)))
    }

    fn transmit(&mut self, _: Instant) -> Option<WireTx<'_>> {
        Some(WireTx(&self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        // The adapter's own capabilities (Ethernet, MTU 1514, software checksums).
        capabilities()
    }
}

fn wire() -> (End, End) {
    let (a, b): (Queue, Queue) = (Rc::default(), Rc::default());
    (End { rx: a.clone(), tx: b.clone() }, End { rx: b, tx: a })
}

fn leak_buffer(len: usize) -> &'static mut [u8] {
    Box::leak(vec![0u8; len].into_boxed_slice())
}

fn leak_storage(n: usize) -> &'static mut [SocketStorage<'static>] {
    Box::leak((0..n).map(|_| SocketStorage::EMPTY).collect::<Vec<_>>().into_boxed_slice())
}

fn iface(dev: &mut End, mac: [u8; 6], ip: [u8; 4], seed: u64, now: Instant) -> Interface {
    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    config.random_seed = seed;
    let mut iface = Interface::new(config, dev, now);
    iface.update_ip_addrs(|a| {
        let _ = a.push(IpCidr::new(Ipv4Address::from_octets(ip).into(), 24));
    });
    iface
}

const CLIENT_IP: [u8; 4] = [10, 0, 2, 2];
/// Time per simulation step.
const TICK: Duration = Duration::from_millis(1);

/// The echo server (6 listening sockets with `server_rx`/`server_tx`-byte buffers) and `clients` smoltcp clients
/// (each with `client_rx`/`client_tx`-byte buffers) on one wire, on a fake clock.
struct Sim {
    now: Instant,
    server: Interface,
    server_dev: End,
    server_sockets: SocketSet<'static>,
    echo: Box<Echo>,
    client: Interface,
    client_dev: End,
    client_sockets: SocketSet<'static>,
    clients: Vec<SocketHandle>,
    /// Next client port.
    port: u16,
}

impl Sim {
    fn new(server_rx: usize, server_tx: usize, clients: usize, client_rx: usize, client_tx: usize) -> Sim {
        let now = Instant::from_secs(1000);
        let (mut server_dev, mut client_dev) = wire();
        let server = iface(&mut server_dev, [2, 0, 0, 0, 0, 1], OUR_IP, 0x5eed_0001, now);
        let client = iface(&mut client_dev, [2, 0, 0, 0, 0, 2], CLIENT_IP, 0x5eed_0002, now);
        let mut server_sockets = SocketSet::new(leak_storage(ECHO_SOCKETS));
        let handles = [(); ECHO_SOCKETS].map(|()| {
            let mut s = tcp::Socket::new(
                tcp::SocketBuffer::new(leak_buffer(server_rx)),
                tcp::SocketBuffer::new(leak_buffer(server_tx)),
            );
            configure(&mut s);
            s.listen(ECHO_PORT).expect("listen");
            server_sockets.add(s)
        });
        let watch = Watch { last: (tcp::State::Listen, 0, 0), progress_at: now };
        let echo = Box::new(Echo {
            handles,
            counted: [false; ECHO_SOCKETS],
            watch: [watch; ECHO_SOCKETS],
            next_stall: None,
            stats: EchoStats::default(),
            bounce: crate::net::zeroed_array::<CHUNK>(),
        });
        let mut client_sockets = SocketSet::new(leak_storage(clients));
        let clients = (0..clients)
            .map(|_| {
                let rx = tcp::SocketBuffer::new(leak_buffer(client_rx));
                let tx = tcp::SocketBuffer::new(leak_buffer(client_tx));
                let mut s = tcp::Socket::new(rx, tx);
                s.set_nagle_enabled(false);
                s.set_ack_delay(None);
                client_sockets.add(s)
            })
            .collect();
        Sim { now, server, server_dev, server_sockets, echo, client, client_dev, client_sockets, clients, port: 50000 }
    }

    /// One step: the client side (unless `client_alive` is false: it then neither sends nor receives, its frames
    /// pile up unread), the server's ingress, the echo app, the server's egress; then the clock moves by `dt`.
    fn tick_by(&mut self, dt: Duration, client_alive: bool) {
        if client_alive {
            self.client.poll(self.now, &mut self.client_dev, &mut self.client_sockets);
        } else {
            // A host that vanished: what the server sends is lost.
            self.server_dev.tx.borrow_mut().clear();
        }
        self.server.poll(self.now, &mut self.server_dev, &mut self.server_sockets);
        self.echo.poll(&mut self.server_sockets, self.now);
        self.server.poll(self.now, &mut self.server_dev, &mut self.server_sockets);
        self.now += dt;
    }

    fn tick(&mut self) {
        self.tick_by(TICK, true);
    }

    /// Ticks until `done` or `limit` of fake time passed; whether `done` held.
    fn run_until(&mut self, limit: Duration, mut done: impl FnMut(&mut Sim) -> bool) -> bool {
        let end = self.now + limit;
        while self.now < end {
            if done(self) {
                return true;
            }
            self.tick();
        }
        done(self)
    }

    fn client(&mut self, i: usize) -> &mut tcp::Socket<'static> {
        self.client_sockets.get_mut::<tcp::Socket>(self.clients[i])
    }

    fn connect(&mut self, i: usize) {
        self.port += 1;
        let port = self.port;
        let handle = self.clients[i];
        let socket = self.client_sockets.get_mut::<tcp::Socket>(handle);
        socket
            .connect(self.client.context(), (IpAddress::Ipv4(Ipv4Address::from_octets(OUR_IP)), ECHO_PORT), port)
            .expect("connect");
    }

    fn server_states(&self) -> Vec<tcp::State> {
        self.echo.handles.iter().map(|&h| self.server_sockets.get::<tcp::Socket>(h).state()).collect()
    }

    fn listening(&self) -> usize {
        self.server_states().iter().filter(|&&s| s == tcp::State::Listen).count()
    }
}

/// xorshift64* bytes (deterministic per seed).
fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

/// A client's transfer: sends `data`, reads the echo into `back`; closes once everything is queued if `close`.
struct Transfer {
    data: Vec<u8>,
    sent: usize,
    back: Vec<u8>,
    close: bool,
    closed: bool,
}

impl Transfer {
    fn new(data: Vec<u8>, close: bool) -> Transfer {
        Transfer { back: Vec::with_capacity(data.len()), data, sent: 0, close, closed: false }
    }

    /// Moves what it can on socket `s`; reads at most `read_max` bytes.
    fn pump(&mut self, s: &mut tcp::Socket, read_max: usize) {
        if s.can_send() && self.sent < self.data.len() {
            self.sent += s.send_slice(&self.data[self.sent..]).expect("send_slice");
        }
        if self.close && !self.closed && self.sent == self.data.len() {
            s.close();
            self.closed = true;
        }
        let mut buf = [0u8; 512];
        let want = read_max.min(buf.len());
        if want > 0
            && s.can_recv()
            && let Ok(n) = s.recv_slice(&mut buf[..want])
        {
            self.back.extend_from_slice(&buf[..n]);
        }
    }

    fn done(&self) -> bool {
        self.back.len() >= self.data.len()
    }
}

/// Echoes `t` on client 0 until done (and, with `close`, until the server's FIN arrived); returns the client's state.
fn echo_through(sim: &mut Sim, t: &mut Transfer, limit: Duration) -> tcp::State {
    let ok = sim.run_until(limit, |sim| {
        t.pump(sim.client(0), usize::MAX);
        t.done() && (!t.close || !sim.client(0).may_recv())
    });
    assert!(
        ok,
        "transfer stuck: {} of {} sent, {} back, client {:?}, server {:?}, {:?}",
        t.sent,
        t.data.len(),
        t.back.len(),
        sim.client(0).state(),
        sim.server_states(),
        sim.echo.stats
    );
    let at = t.back.iter().zip(&t.data).position(|(a, b)| a != b);
    assert_eq!(at, None, "echo differs at byte {at:?}");
    assert_eq!(t.back.len(), t.data.len(), "extra bytes echoed");
    sim.client(0).state()
}

/// Server buffers far smaller than the stream (13-byte receive, 7-byte transmit: every echo is partial, both rings wrap
/// thousands of times): every byte comes back once, in order; then the client's FIN (sent right behind the last byte,
/// while most of the echo is still to come) is answered only after everything is echoed, and the socket listens
/// again.
#[test_case]
fn partial_echoes_with_tiny_buffers_lose_and_reorder_nothing_and_fin_waits_for_the_data() {
    let mut sim = Sim::new(13, 7, 1, 1024, 1024);
    sim.connect(0);
    let mut t = Transfer::new(payload(20_000, 7), true);
    let state = echo_through(&mut sim, &mut t, Duration::from_secs(120));
    assert!(matches!(state, tcp::State::TimeWait | tcp::State::Closed), "client in {state:?} after the server's FIN");
    let stats = sim.echo.stats;
    assert_eq!(stats.bytes, 20_000);
    assert_eq!((stats.accepted, stats.stalled), (1, 0), "{stats:?}");
    // The server's side closes (LAST-ACK → CLOSED) and listens again.
    assert!(sim.run_until(Duration::from_secs(5), |s| s.listening() == ECHO_SOCKETS), "{:?}", sim.server_states());
    assert!(sim.echo.stats.relistens >= 1);
}

/// The same stream through 64 KiB server buffers (echoes are bounded by the 16 KiB bounce buffer instead), client
/// reading slowly in small pieces: byte-exact.
#[test_case]
fn large_buffers_echo_in_bounce_sized_chunks_byte_exact() {
    let mut sim = Sim::new(64 * 1024, 64 * 1024, 1, 4096, 64 * 1024);
    sim.connect(0);
    let mut t = Transfer::new(payload(200_000, 11), false);
    let ok = sim.run_until(Duration::from_secs(120), |sim| {
        t.pump(sim.client(0), 300);
        t.done()
    });
    assert!(ok, "stuck at {} of {} back", t.back.len(), t.data.len());
    assert!(t.back == t.data, "echo differs");
    assert_eq!(sim.echo.stats.bytes, 200_000);
    assert_eq!(sim.echo.stats.stalled, 0);
}

/// A FIN with nothing outstanding: the server answers it at once (empty echo), and listens again.
#[test_case]
fn an_empty_connection_is_closed_back_and_the_socket_relistens() {
    let mut sim = Sim::new(256, 256, 1, 256, 256);
    sim.connect(0);
    assert!(sim.run_until(Duration::from_secs(5), |s| s.client(0).may_send()), "no connection");
    let mut t = Transfer::new(Vec::new(), true);
    echo_through(&mut sim, &mut t, Duration::from_secs(5));
    assert!(sim.run_until(Duration::from_secs(5), |s| s.listening() == ECHO_SOCKETS), "{:?}", sim.server_states());
    assert_eq!((sim.echo.stats.accepted, sim.echo.stats.bytes), (1, 0));
}

/// Seven clients for six sockets: six are served, the seventh is reset (no listening socket); once one client closes,
/// its socket listens again and a new connection (the seventh, retried) is served. Each socket serves more than one
/// connection over the test.
#[test_case]
fn more_clients_than_sockets_the_extra_is_reset_and_a_freed_socket_serves_it() {
    let n = ECHO_SOCKETS + 1;
    let mut sim = Sim::new(512, 512, n, 512, 512);
    for i in 0..n {
        sim.connect(i);
    }
    let settled = sim.run_until(Duration::from_secs(5), |s| {
        (0..n).all(|i| matches!(s.client(i).state(), tcp::State::Established | tcp::State::Closed))
    });
    assert!(settled, "clients did not settle");
    let established = (0..n).filter(|&i| sim.client(i).state() == tcp::State::Established).count();
    assert_eq!(established, ECHO_SOCKETS, "only one connection per socket");
    let refused = (0..n).find(|&i| sim.client(i).state() == tcp::State::Closed).expect("one refused");
    assert_eq!(sim.listening(), 0, "a socket still listens with every socket taken");
    // Every established client is echoed.
    for i in (0..n).filter(|&i| i != refused) {
        let msg = [i as u8; 40];
        assert_eq!(sim.client(i).send_slice(&msg), Ok(40));
        let mut back = Vec::new();
        let ok = sim.run_until(Duration::from_secs(5), |s| {
            let mut buf = [0u8; 64];
            if let Ok(k) = s.client(i).recv_slice(&mut buf) {
                back.extend_from_slice(&buf[..k]);
            }
            back.len() >= 40
        });
        assert!(ok && back == msg, "client {i}: {back:?}");
    }
    // Client 0 (or 1) leaves; its server socket relistens and takes the refused client's retry.
    let leaver = if refused == 0 { 1 } else { 0 };
    sim.client(leaver).close();
    assert!(sim.run_until(Duration::from_secs(5), |s| s.listening() == 1), "no socket listened again");
    let relistens = sim.echo.stats.relistens;
    assert!(relistens >= 1);
    sim.connect(refused);
    assert!(sim.run_until(Duration::from_secs(5), |s| s.client(refused).may_send()), "the retry was not accepted");
    assert_eq!(sim.client(refused).send_slice(b"retry"), Ok(5));
    let mut back = Vec::new();
    let ok = sim.run_until(Duration::from_secs(5), |s| {
        let mut buf = [0u8; 8];
        if let Ok(k) = s.client(refused).recv_slice(&mut buf) {
            back.extend_from_slice(&buf[..k]);
        }
        back.len() >= 5
    });
    assert!(ok && back == b"retry", "{back:?}");
    assert_eq!(sim.echo.stats.accepted, n as u64);
}

/// The reaper end to end: a client sends more than every buffer on the path holds and stops reading, so both windows
/// close; nothing moves. The server's socket is not reaped before `STALL` without progress, is aborted (a RST reaches
/// the client) once it passes, listens again and serves the next connection. `App::poll_at` names the deadline while
/// the connection is stuck.
#[test_case]
fn a_connection_stuck_with_both_windows_closed_is_reaped_after_stall() {
    let mut sim = Sim::new(256, 128, 1, 64, 4096);
    sim.connect(0);
    let mut t = Transfer::new(payload(4096, 3), false);
    // Send everything, read nothing: run until nothing changes any more (buffers full, windows zero).
    let mut last = (usize::MAX, usize::MAX, usize::MAX);
    let mut still = 0;
    let filled = sim.run_until(Duration::from_secs(3), |s| {
        t.pump(s.client(0), 0);
        let h = s.echo.handles[0];
        let srv = s.server_sockets.get::<tcp::Socket>(h);
        let now = (t.sent, srv.recv_queue(), srv.send_queue());
        still = if now == last { still + 1 } else { 0 };
        last = now;
        still > 200
    });
    assert!(filled, "the path never filled");
    let (_, received, queued) = last;
    assert!(received > 0 && queued > 0, "the server holds nothing (rx {received}, tx {queued}): no stall to reap");
    let stuck_since = sim.echo.watch[0].progress_at;
    let deadline = stuck_since + STALL;
    assert_eq!(sim.echo.poll_at(), Some(deadline), "the app does not ask to run at its stall deadline");
    assert_eq!(sim.client(0).state(), tcp::State::Established);
    // Just before the deadline (the client still alive, acknowledging zero-window probes): not reaped.
    while sim.now + TICK < deadline {
        let dt = (deadline - sim.now - TICK).min(Duration::from_millis(50)).max(TICK);
        t.pump(sim.client(0), 0);
        sim.tick_by(dt, true);
    }
    assert_eq!(sim.echo.stats.stalled, 0, "reaped before STALL ({:?} early)", deadline - sim.now);
    assert_eq!(sim.client(0).state(), tcp::State::Established);
    let reaped = sim.run_until(Duration::from_secs(1), |s| s.echo.stats.stalled == 1);
    assert!(reaped, "not reaped {} ms after the deadline", (sim.now - deadline).total_millis());
    assert!(sim.now <= deadline + Duration::from_millis(5), "reaped late");
    // The RST reached the client, the socket listens again and serves the next connection.
    assert!(sim.run_until(Duration::from_secs(1), |s| s.client(0).state() == tcp::State::Closed), "no RST");
    assert!(sim.run_until(Duration::from_secs(1), |s| s.listening() == ECHO_SOCKETS), "{:?}", sim.server_states());
    sim.connect(0);
    let mut t = Transfer::new(payload(1000, 4), true);
    echo_through(&mut sim, &mut t, Duration::from_secs(10));
    assert_eq!(sim.echo.stats.stalled, 1);
}

/// A peer that vanished (nothing it sends arrives, nothing reaches it) with echo outstanding is abandoned: by the
/// `STALL` reaper or by the socket's own `TIMEOUT` (unacknowledged data), whichever is shorter, never before.
#[test_case]
fn a_vanished_peer_with_unacknowledged_echo_is_reaped() {
    let mut sim = Sim::new(256, 256, 1, 256, 256);
    sim.connect(0);
    let mut t = Transfer::new(payload(100, 5), false);
    assert!(sim.run_until(Duration::from_secs(5), |s| {
        t.pump(s.client(0), usize::MAX);
        t.done()
    }));
    // The client sends 50 more bytes and vanishes as the server echoes them: the echo is never acknowledged.
    assert_eq!(sim.client(0).send_slice(&[7; 50]), Ok(50));
    sim.tick();
    let start = sim.now;
    let limit = STALL.min(super::TIMEOUT);
    let h = sim.echo.handles[0];
    let gone = |s: &Sim| {
        s.echo.stats.stalled == 1 || s.server_sockets.get::<tcp::Socket>(h).state() != tcp::State::Established
    };
    let end = start + limit + Duration::from_secs(1);
    while sim.now < end && !gone(&sim) {
        sim.tick_by(Duration::from_millis(10), false);
    }
    assert!(gone(&sim), "a vanished peer with unacknowledged data was kept for {:?}", sim.now - start);
    assert!(sim.now >= start + limit - Duration::from_millis(20), "abandoned after only {:?}", sim.now - start);
    // Its socket listens again.
    assert!(sim.run_until(Duration::from_secs(1), |s| s.listening() == ECHO_SOCKETS), "{:?}", sim.server_states());
}

/// Neither an idle connection (nothing waiting, keep-alives answered) nor a slow reader that keeps making progress is
/// ever reaped, even over many `STALL` periods.
#[test_case]
fn idle_and_slow_but_progressing_connections_are_never_reaped() {
    let mut sim = Sim::new(256, 128, 2, 64, 4096);
    sim.connect(0);
    sim.connect(1);
    assert!(sim.run_until(Duration::from_secs(5), |s| s.client(0).may_send() && s.client(1).may_send()));
    // Client 1 idles; client 0 floods and reads 8 bytes every 4 s (less often than STALL would allow if progress were
    // not tracked as it happens, more often than STALL).
    let mut t = Transfer::new(payload(4096, 9), false);
    let reads = 3 * (STALL.total_millis() / 4000 + 1) as usize;
    // Several `STALL` periods, and at least two keep-alive periods for the idle client.
    let span = (STALL * 3 + Duration::from_secs(20)).max(KEEP_ALIVE * 2);
    let end = sim.now + span;
    let mut next_read = sim.now + Duration::from_secs(4);
    let mut read_rounds = 0;
    while sim.now < end {
        let read = if sim.now >= next_read {
            next_read = sim.now + Duration::from_secs(4);
            read_rounds += 1;
            8
        } else {
            0
        };
        t.pump(sim.client(0), read);
        sim.tick_by(Duration::from_millis(5), true);
    }
    assert!(read_rounds >= reads, "{read_rounds} reads");
    assert!(!t.back.is_empty() && t.back[..] == t.data[..t.back.len()], "echo differs");
    assert_eq!(sim.echo.stats.stalled, 0, "a connection making progress (or idle) was reaped");
    assert_eq!(sim.client(0).state(), tcp::State::Established);
    assert_eq!(sim.client(1).state(), tcp::State::Established, "the idle connection died");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 4.3b): starting a stack on another core

mod start_on_ap {
    use super::super::{ApStart, serve_on};
    use crate::{
        cpu::cpu_count,
        drivers::virtio_net,
        net::{NetConfig, StackError, forward::Inbox},
        reactor, run_on,
    };

    /// On the AP: 1 if it has a device poll (it is put back), else 0.
    fn has_device_poll(_: usize) -> u64 {
        match reactor::take_device_poll(reactor::DeviceSlot::Net) {
            Ok(poll) => {
                let _ = reactor::set_device_poll(reactor::DeviceSlot::Net, poll);
                1
            }
            Err(_) => 0,
        }
    }

    /// On the AP: 1 if its inbox slot is free (a registration succeeds; undone at once), else 0.
    fn inbox_slot_free(_: usize) -> u64 {
        match Inbox::register() {
            Some(inbox) => {
                // SAFETY: registered just above on this core, unregistered once, no reference to it.
                unsafe { crate::net::forward::unregister(inbox) };
                1
            }
            None => 0,
        }
    }

    /// Pair 0 of a device taken out and the device dropped (reset), its buffers given back, so the pair can be lost
    /// on another core without leaking pool buffers (only its rings, a few pages).
    fn stale_pair() -> (crate::drivers::virtio_net::QueuePair, [u8; 6]) {
        let mut net = virtio_net::init().expect("virtio-net");
        let mac = net.mac();
        let mut pair = net.take_pair(0).expect("pair 0");
        drop(net);
        // SAFETY: the device was just dropped (reset); no device gets this pair's rings again.
        unsafe { virtio_net::release_stale_pair_buffers(&mut pair) };
        (pair, mac)
    }

    /// Pair `i` serves core `i` only (`Stack::with_pair`): pair 0 sent to an AP while several cores serve fails there
    /// with `WrongCore` (`serve_on` reports it as `Remote` code 6, with the pair handed back), leaving the AP without
    /// a device poll and with its inbox slot free. The pair is a stale one (`stale_pair`).
    #[test_case]
    fn a_pair_started_on_a_core_that_is_not_its_own_fails_with_wrong_core() {
        let cores = cpu_count();
        assert!(cores >= 2, "needs an AP");
        let (pair, mac) = stale_pair();
        let job = ApStart { pair: Some(pair), mac, config: NetConfig::SLIRP, cores, kv: true };
        let Err((e, back)) = serve_on(1, job) else { panic!("pair 0 started on CPU 1") };
        assert_eq!(e, StackError::Remote { core: 1, code: 6 });
        assert!(back.is_some_and(|p| p.index() == 0), "the refused pair did not come back");
        assert_eq!(run_on(1, has_device_poll, 0), Ok(0), "a failed start left a device poll on CPU 1");
        assert_eq!(run_on(1, inbox_slot_free, 0), Ok(1), "a failed start left an inbox registered on CPU 1");
        drop(virtio_net::init().expect("the claim was not released"));
    }

    /// A core that does not exist: the call never runs, `serve_on` reports `Remote` with `u64::MAX` and hands the pair
    /// back.
    #[test_case]
    fn starting_on_a_core_that_does_not_exist_fails_without_running() {
        let (pair, mac) = stale_pair();
        let core = cpu_count();
        let job = ApStart { pair: Some(pair), mac, config: NetConfig::SLIRP, cores: 1, kv: true };
        let Err((e, back)) = serve_on(core, job) else { panic!("started on a core that does not exist") };
        assert_eq!(e, StackError::Remote { core, code: u64::MAX });
        assert!(back.is_some(), "the pair of a call that never ran did not come back");
    }
}
