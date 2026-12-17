//! In-QEMU tests of the network stack on QEMU user networking (slirp: we are 10.0.2.15, the gateway 10.0.2.2 answers
//! ARP from 52:55:0a:00:02:02 and stands for the host's loopback). Every test brings the device up and drops it (with
//! its stack) before it ends. Frames the tests do not expect are skipped, never asserted on.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use smoltcp::{
    iface::SocketSet,
    phy::{Device, Medium, RxToken as _, TxToken as _},
    socket::tcp,
    time::Instant,
    wire::{IpAddress, Ipv4Address},
};
use virtio_core::net::MAX_FRAME;

use super::{
    App, GATEWAY_IP, MAX_SOCKETS, MemoryClaim, NetConfig, NetDevice, OUR_IP, SOCKET_BUFFER, Stack, StackError,
    device::{Dir, MTU, arp_reply_from, capabilities, write_arp_request},
    echo::{self, Echo, Step, stalled, step},
    now, random_seed,
};
use crate::{
    dma::{self, SizeClass},
    drivers::virtio_net::{self, TxFrame, VirtioNet},
    time::{self, Duration},
};

const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
/// Generous for TCG.
const TIMEOUT: Duration = Duration::from_secs(5);

fn up() -> VirtioNet {
    virtio_net::init().unwrap_or_else(|e| panic!("virtio-net init failed: {e:?}"))
}

/// An app that does nothing.
struct NoApp;

impl App for NoApp {
    fn poll(&mut self, _: &mut SocketSet<'_>, _: Instant) -> bool {
        false
    }
}

/// Receives through the adapter until `f` accepts a frame (returns `Some`) or the timeout passes.
fn receive_until<T>(dev: &mut NetDevice, mut f: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
    let deadline = time::now() + TIMEOUT;
    while time::now() < deadline {
        if let Some((rx, _tx)) = dev.receive(now()) {
            if let Some(t) = rx.consume(&mut f) {
                return Some(t);
            }
        } else {
            core::hint::spin_loop();
        }
    }
    None
}

#[test_case]
fn capabilities_are_ethernet_with_a_1514_byte_mtu_and_software_checksums() {
    let caps = capabilities();
    assert_eq!(caps.medium, Medium::Ethernet);
    assert_eq!(caps.max_transmission_unit, 1514);
    assert_eq!(MTU, MAX_FRAME);
    assert_eq!(caps.ip_mtu(), 1500);
    assert_eq!(caps.max_burst_size, None);
    let c = &caps.checksum;
    for (name, sum) in [("ipv4", c.ipv4), ("tcp", c.tcp), ("udp", c.udp), ("icmpv4", c.icmpv4)] {
        assert!(sum.rx() && sum.tx(), "{name}: checksums must be computed and checked in software");
    }
    // The device reports the same.
    let dev = NetDevice::new(up());
    assert_eq!(dev.capabilities().max_transmission_unit, 1514);
}

/// The receive token lends smoltcp the frame inside the device's DMA buffer (no copy), after the virtio-net header.
#[test_case]
fn the_receive_token_lends_the_frame_in_place() {
    let mut dev = NetDevice::new(up());
    dev.announce(OUR_IP, GATEWAY_IP).expect("announce");
    let deadline = time::now() + TIMEOUT;
    let (rx, buffer) = loop {
        assert!(time::now() < deadline, "no ARP reply");
        if let Some((rx, _)) = dev.receive(now())
            && arp_reply_from(rx.frame().frame(), GATEWAY_IP, dev.mac()).is_some()
        {
            let buffer = (rx.frame().buf().as_bytes().as_ptr() as usize, rx.frame().buf().len());
            break (rx, buffer);
        }
    };
    let expected_len = rx.frame().len();
    let (ptr, len) = rx.consume(|f| (f.as_ptr() as usize, f.len()));
    assert_eq!(ptr, buffer.0 + 12, "the frame was copied (or the header not skipped)");
    assert_eq!(len, expected_len);
    assert!(len >= 42 && len <= buffer.1 - 12);
    // `receive` saw the reply too (`announce` watches for it).
    assert_eq!(dev.arp_reply(), Some(GATEWAY_MAC));
    assert!(dev.stats().rx_frames >= 1);
}

/// A transmit token writes straight into a DMA buffer that is queued but not published until `flush`; one flush
/// publishes the batch with at most one notification.
#[test_case]
fn transmit_tokens_write_in_place_and_one_flush_publishes_the_batch() {
    let mut dev = NetDevice::new(up());
    let mac = dev.mac();
    for _ in 0..4 {
        let tx = dev.transmit(now()).expect("no transmit token with an empty ring");
        tx.consume(42, |f| {
            assert_eq!(f.len(), 42);
            write_arp_request(f, mac, OUR_IP, GATEWAY_IP);
        });
    }
    assert_eq!(dev.queues().tx_in_flight(), 4, "frames not queued");
    assert_eq!(dev.queues().stats().tx_notifies, 0, "notified before flush");
    dev.flush();
    let stats = dev.stats();
    assert_eq!((stats.tx_frames, stats.flushes, stats.tx_no_buffer), (4, 1, 0));
    assert!(stats.tx_notifies <= 1);
    // A flush with nothing queued does nothing.
    dev.flush();
    assert_eq!(dev.stats().flushes, 1);
    let replies = receive_until(&mut dev, |f| arp_reply_from(f, GATEWAY_IP, mac));
    assert_eq!(replies, Some(GATEWAY_MAC), "slirp did not answer the frames smoltcp would have written");
}

/// With every transmit descriptor taken (queued, unpublished), `transmit` and `receive` refuse; after a flush and the
/// device's completions, both work again.
#[test_case]
fn tokens_are_refused_while_the_transmit_ring_is_full() {
    let mut dev = NetDevice::new(up());
    let mac = dev.mac();
    let size = usize::from(dev.queues().sizes().1);
    for i in 0..size {
        let mut f = TxFrame::new(60).expect("no transmit buffer");
        // An ethertype slirp ignores.
        f.frame_mut()[..6].fill(0xff);
        f.frame_mut()[6..12].copy_from_slice(&mac);
        f.frame_mut()[12..14].copy_from_slice(&[0x88, 0xB5]);
        f.frame_mut()[14..18].copy_from_slice(&(i as u32).to_be_bytes());
        dev.queues().send(f).map_err(|e| e.error).expect("send below the queue size");
    }
    assert!(dev.transmit(now()).is_none(), "a transmit token with the ring full");
    let held = dev.stats().rx_held;
    assert!(dev.receive(now()).is_none(), "a receive token with no room for a reply");
    assert_eq!(dev.stats().rx_held, held + 1);
    // Publish: the device completes them and room comes back.
    dev.queues().flush().expect("flush");
    let deadline = time::now() + TIMEOUT;
    while dev.transmit(now()).is_none() {
        assert!(time::now() < deadline, "the transmit ring never drained");
        core::hint::spin_loop();
    }
    assert_eq!(dev.error(), None);
}

/// With this core's packet pool empty, a transmit token still runs smoltcp's closure (it must) on a scratch buffer
/// and drops the frame, counting it.
#[test_case]
fn a_transmit_without_a_pool_buffer_drops_the_frame_and_counts_it() {
    let mut dev = NetDevice::new(up());
    let mut hoard = Vec::new();
    while let Ok(buf) = dma::alloc(SizeClass::Packet) {
        hoard.push(buf);
    }
    let tx = dev.transmit(now()).expect("a descriptor is free");
    let wrote = tx.consume(100, |f| {
        f.fill(0xAB);
        f.len()
    });
    assert_eq!(wrote, 100, "the closure did not run on a buffer of the requested length");
    let stats = dev.stats();
    assert_eq!((stats.tx_no_buffer, stats.tx_frames), (1, 0));
    assert_eq!(dev.queues().tx_in_flight(), 0);
    drop(hoard);
    let tx = dev.transmit(now()).expect("a descriptor is free");
    tx.consume(60, |f| f.fill(0));
    assert_eq!(dev.stats().tx_frames, 1, "no recovery once buffers are back");
}

/// What the tap saw, in order (frames of interest only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// smoltcp's own ARP request for the gateway.
    ArpRequestForGateway,
    ArpReplyFromGateway,
    /// A SYN to 10.0.2.2:`CLOSED_PORT` and its destination MAC.
    Syn([u8; 6]),
    /// A RST from 10.0.2.2:`CLOSED_PORT`.
    Rst,
}

/// A host port nothing listens on (tcpmux, root only, unused on any normal host).
const CLOSED_PORT: u16 = 1;
const LOG_LEN: usize = 32;
static LOG: [AtomicU64; LOG_LEN] = [const { AtomicU64::new(0) }; LOG_LEN];
static LOGGED: AtomicUsize = AtomicUsize::new(0);

fn encode(seen: Seen) -> u64 {
    match seen {
        Seen::ArpRequestForGateway => 1,
        Seen::ArpReplyFromGateway => 2,
        Seen::Syn(mac) => 3 | mac.iter().fold(0u64, |acc, &b| acc << 8 | u64::from(b)) << 8,
        Seen::Rst => 4,
    }
}

fn decode(v: u64) -> Seen {
    match v & 0xff {
        1 => Seen::ArpRequestForGateway,
        2 => Seen::ArpReplyFromGateway,
        3 => {
            let m = (v >> 8).to_be_bytes();
            Seen::Syn([m[2], m[3], m[4], m[5], m[6], m[7]])
        }
        _ => Seen::Rst,
    }
}

fn classify(dir: Dir, f: &[u8]) -> Option<Seen> {
    if f.len() < 42 {
        return None;
    }
    match (dir, &f[12..14]) {
        (Dir::Tx, [0x08, 0x06]) if f[20..22] == [0, 1] && f[38..42] == GATEWAY_IP => Some(Seen::ArpRequestForGateway),
        (Dir::Rx, [0x08, 0x06]) if f[20..22] == [0, 2] && f[28..32] == GATEWAY_IP => Some(Seen::ArpReplyFromGateway),
        (_, [0x08, 0x00]) if f[23] == 6 && f.len() >= 54 => {
            let ihl = usize::from(f[14] & 0xf) * 4;
            let tcp = f.get(14 + ihl..)?;
            let flags = *tcp.get(13)?;
            let (src_port, dst_port) = (u16::from_be_bytes([tcp[0], tcp[1]]), u16::from_be_bytes([tcp[2], tcp[3]]));
            match dir {
                Dir::Tx if flags & 0x02 != 0 && f[30..34] == GATEWAY_IP && dst_port == CLOSED_PORT => {
                    Some(Seen::Syn(f[..6].try_into().ok()?))
                }
                Dir::Rx if flags & 0x04 != 0 && f[26..30] == GATEWAY_IP && src_port == CLOSED_PORT => Some(Seen::Rst),
                _ => None,
            }
        }
        _ => None,
    }
}

fn tap(dir: Dir, f: &[u8]) {
    if let Some(seen) = classify(dir, f) {
        let i = LOGGED.fetch_add(1, Ordering::Relaxed);
        if let Some(slot) = LOG.get(i) {
            slot.store(encode(seen), Ordering::Relaxed);
        }
    }
}

fn seen() -> Vec<Seen> {
    let n = LOGGED.load(Ordering::Relaxed).min(LOG_LEN);
    LOG[..n].iter().map(|v| decode(v.load(Ordering::Relaxed))).collect()
}

/// The whole stack in the guest: a smoltcp TCP client connects to 10.0.2.2:1. smoltcp first resolves the gateway
/// with its own ARP request (the neighbor cache is empty: no announce), sends the SYN to the gateway's MAC, and slirp
/// (whose host connect to 127.0.0.1:1 is refused) answers with a RST, which closes the socket.
#[test_case]
fn smoltcp_resolves_the_gateway_and_a_connect_to_a_closed_host_port_is_reset() {
    LOGGED.store(0, Ordering::Relaxed);
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    stack.device().tap = Some(tap);
    let handle = stack.tcp_socket().expect("socket");
    stack.with_context_and_sockets(|cx, sockets| {
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        let gateway = IpAddress::Ipv4(Ipv4Address::from_octets(GATEWAY_IP));
        socket.connect(cx, (gateway, CLOSED_PORT), 49152).expect("connect");
        assert_eq!(socket.state(), tcp::State::SynSent);
    });
    let deadline = time::now() + TIMEOUT;
    let mut passes = 0;
    while stack.sockets().get::<tcp::Socket>(handle).state() != tcp::State::Closed {
        assert!(time::now() < deadline, "no reset from 10.0.2.2:{CLOSED_PORT} (saw {:?})", seen());
        stack.poll(&mut NoApp);
        passes += 1;
    }
    let log = seen();
    let at = |s: Seen| log.iter().position(|&x| x == s);
    let arp = at(Seen::ArpRequestForGateway).expect("smoltcp sent no ARP request for the gateway");
    let reply = at(Seen::ArpReplyFromGateway).expect("no ARP reply");
    let syn = at(Seen::Syn(GATEWAY_MAC)).expect("no SYN to the gateway's MAC");
    let rst = at(Seen::Rst).expect("closed without a RST");
    assert!(arp < reply && reply < syn && syn < rst, "out of order: {log:?}");
    assert!(log.iter().all(|s| !matches!(s, Seen::Syn(m) if *m != GATEWAY_MAC)), "a SYN to another MAC: {log:?}");
    let stats = stack.stats();
    assert!(stats.ingress >= 2 && stats.egress_passes >= 2, "{stats:?}");
    assert_eq!(stack.device().error(), None);
    crate::s_println!("net: SYN refused after {passes} passes ({log:?})");
}

/// `announce_and_wait` sends our ARP request and returns the gateway's MAC from the reply.
#[test_case]
fn announce_learns_the_gateways_mac() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC));
    assert_eq!(stack.device().arp_reply(), Some(GATEWAY_MAC));
}

#[test_case]
fn arp_reply_matching_checks_every_field() {
    let mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    let mut f = [0u8; 42];
    write_arp_request(&mut f, GATEWAY_MAC, GATEWAY_IP, OUR_IP);
    assert_eq!(arp_reply_from(&f, GATEWAY_IP, mac), None, "a request is no reply");
    f[21] = 2; // reply
    f[32..38].copy_from_slice(&mac);
    assert_eq!(arp_reply_from(&f, GATEWAY_IP, mac), Some(GATEWAY_MAC));
    assert_eq!(arp_reply_from(&f, [10, 0, 2, 3], mac), None, "another sender");
    assert_eq!(arp_reply_from(&f, GATEWAY_IP, [2; 6]), None, "to another MAC");
    assert_eq!(arp_reply_from(&f[..41], GATEWAY_IP, mac), None, "short");
    f[12] = 0x86;
    assert_eq!(arp_reply_from(&f, GATEWAY_IP, mac), None, "not ARP");
}

/// One stack per core: a second claim of this core's memory is `Busy` until the first is dropped, and the memory is
/// reused (allocated once).
#[test_case]
fn one_stack_memory_per_core_claimed_once_and_reused() {
    let first = MemoryClaim::take().expect("claim");
    let at = first.memory;
    assert!(matches!(MemoryClaim::take(), Err(StackError::Busy)));
    drop(first);
    let again = MemoryClaim::take().expect("claim after release");
    assert_eq!(again.memory, at, "the memory was allocated again");
    drop(again);
    // A stack holds the claim too.
    let stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert!(matches!(MemoryClaim::take(), Err(StackError::Busy)));
    drop(stack);
    drop(MemoryClaim::take().expect("claim after the stack"));
}

/// `MAX_SOCKETS` sockets with their own buffers, then `NoSocket`; a later stack gets all of them again.
#[test_case]
fn sockets_run_out_and_come_back_with_the_next_stack() {
    for round in 0..2 {
        let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
        let mut buffers = Vec::new();
        for _ in 0..MAX_SOCKETS {
            let h = stack.tcp_socket().expect("socket");
            let s = stack.sockets().get::<tcp::Socket>(h);
            assert_eq!((s.recv_capacity(), s.send_capacity()), (SOCKET_BUFFER, SOCKET_BUFFER));
            assert_eq!(s.state(), tcp::State::Closed);
            buffers.push(h);
        }
        assert_eq!(stack.tcp_socket(), Err(StackError::NoSocket), "round {round}");
        assert_eq!(stack.sockets().iter().count(), MAX_SOCKETS);
    }
}

/// The echo server's sockets listen on port 7 with Nagle and delayed ACKs off, keep-alive and a timeout set.
#[test_case]
fn echo_sockets_listen_on_port_7_with_latency_settings() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let mut app = Echo::new(&mut stack).expect("echo");
    let listening: Vec<_> = stack.sockets().iter().map(|(h, _)| h).collect();
    assert_eq!(listening.len(), echo::ECHO_SOCKETS);
    for h in listening {
        let s = stack.sockets().get::<tcp::Socket>(h);
        assert_eq!(s.state(), tcp::State::Listen);
        assert_eq!(s.listen_endpoint().port, echo::ECHO_PORT);
        assert!(!s.nagle_enabled());
        assert_eq!(s.ack_delay(), None);
        assert_eq!(s.keep_alive(), Some(echo::KEEP_ALIVE));
        assert_eq!(s.timeout(), Some(echo::TIMEOUT));
    }
    // Idle passes: the app runs once (the stack starts dirty) and finds nothing to do.
    for _ in 0..3 {
        assert!(!stack.poll(&mut app));
    }
    assert_eq!(app.stats(), echo::EchoStats::default());
    assert_eq!(stack.stats().app_runs, 1, "the app ran on passes with nothing to do");
}

#[test_case]
fn echo_steps() {
    // Closed or TIME-WAIT: listen again.
    assert_eq!(step(false, false, 0, 0, 16), Step::Listen);
    assert_eq!(step(false, true, 5, 5, 16), Step::Listen);
    // Echo at most the room and the chunk; nothing when there is no room.
    assert_eq!(step(true, false, 100, 30, 16), Step::Echo(16));
    assert_eq!(step(true, false, 10, 30, 16), Step::Echo(10));
    assert_eq!(step(true, false, 100, 7, 16), Step::Echo(7));
    assert_eq!(step(true, false, 100, 0, 16), Step::Idle);
    // After the peer's FIN: echo what is left first, then close.
    assert_eq!(step(true, true, 3, 30, 16), Step::Echo(3));
    assert_eq!(step(true, true, 3, 0, 16), Step::Idle);
    assert_eq!(step(true, true, 0, 30, 16), Step::Close);
    // Listening or established with nothing received: idle.
    assert_eq!(step(true, false, 0, 30, 16), Step::Idle);
}

/// A connection is reaped only with bytes waiting (to echo or unacknowledged) and no progress for the whole `STALL`.
#[test_case]
fn stall_rule() {
    let t0 = Instant::from_millis(1_000);
    let stall = echo::STALL;
    let at = |ms: i64| t0 + smoltcp::time::Duration::from_millis(ms as u64);
    let stall_ms = stall.total_millis() as i64;
    assert!(!stalled(0, 0, t0, at(10 * stall_ms), stall), "an idle connection is never reaped");
    assert!(!stalled(5, 0, t0, at(stall_ms - 1), stall), "reaped before STALL");
    assert!(stalled(5, 0, t0, at(stall_ms), stall), "bytes to echo, no progress");
    assert!(stalled(0, 7, t0, at(stall_ms), stall), "unacknowledged bytes, no progress");
}

#[test_case]
fn clock_and_seed() {
    let a = now();
    let b = now();
    assert!(b >= a && a.total_micros() > 0);
    let t = time::now();
    let c = now();
    assert!((c.total_micros() - (t.as_nanos() / 1000) as i64).abs() < 1_000_000, "not the kernel clock in µs");
    let seeds: Vec<u64> = (0..4).map(|_| random_seed()).collect();
    assert!(seeds.windows(2).all(|w| w[0] != w[1]), "repeated seeds {seeds:?}");
}

/// Measurement (logged): the cost of an idle pass of the stack with the echo server (no frame, nothing due), which a
/// core that owns the NIC runs back to back, and of an idle reactor pass with it installed.
#[test_case]
fn measure_idle_pass_cost() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let mut app = Echo::new(&mut stack).expect("echo");
    // Settle: the first pass runs the app; let any frame slirp sends on link-up arrive and be handled.
    let deadline = time::now() + Duration::from_millis(50);
    while time::now() < deadline {
        stack.poll(&mut app);
    }
    const PASSES: u64 = 100_000;
    let before = stack.stats();
    let start = time::now();
    let mut worked = 0;
    for _ in 0..PASSES {
        worked += u64::from(stack.poll(&mut app));
    }
    let ns = (time::now() - start).as_nanos() as u64 / PASSES;
    let after = stack.stats();
    assert_eq!(after.passes - before.passes, PASSES);
    crate::s_println!(
        "net: idle stack pass {ns} ns ({worked} of {PASSES} passes had work, {} app runs, {} egress passes)",
        after.app_runs - before.app_runs,
        after.egress_passes - before.egress_passes
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): budget, deadlines, MTU, faults, memory

/// This core's packet buffers in use (as in the virtio-net tests).
fn packets_in_use() -> usize {
    dma::reclaim(SizeClass::Packet);
    let s = dma::stats(SizeClass::Packet).expect("dma pools up");
    s.carved - s.free_local
}

/// An ARP request for the gateway, sent straight to the queue pair (unpublished).
fn queue_arp_request(dev: &mut NetDevice) {
    let mac = dev.mac();
    let mut f = TxFrame::new(42).expect("no transmit buffer");
    write_arp_request(f.frame_mut(), mac, OUR_IP, GATEWAY_IP);
    dev.queues().send(f).map_err(|e| e.error).expect("send");
}

/// A frame waiting while no transmit descriptor is free stays in the receive ring: `receive` refuses without taking
/// it (the queue pair's received count does not move) and hands it over once room is back.
#[test_case]
fn a_frame_held_for_lack_of_transmit_room_is_not_lost() {
    let mut dev = NetDevice::new(up());
    let mac = dev.mac();
    queue_arp_request(&mut dev);
    dev.queues().flush().expect("flush");
    // Let slirp answer (it does in microseconds; the reply then waits in the receive ring).
    let settle = time::now() + Duration::from_millis(50);
    while time::now() < settle {
        core::hint::spin_loop();
    }
    // Take every transmit descriptor (queued, unpublished).
    let mut queued = 0;
    loop {
        let mut f = TxFrame::new(60).expect("no transmit buffer");
        f.frame_mut()[..6].fill(0xff);
        f.frame_mut()[6..12].copy_from_slice(&mac);
        f.frame_mut()[12..14].copy_from_slice(&[0x88, 0xB5]);
        match dev.queues().send(f) {
            Ok(()) => queued += 1,
            Err(e) => {
                assert_eq!(e.error, virtio_net::NetError::TxFull);
                break;
            }
        }
    }
    assert!(queued > 0);
    let rx_before = dev.queues().stats().rx_frames;
    assert!(dev.receive(now()).is_none(), "a receive token with no room for a reply");
    assert_eq!(dev.queues().stats().rx_frames, rx_before, "the refused receive took a frame");
    dev.queues().flush().expect("flush");
    assert_eq!(
        receive_until(&mut dev, |f| arp_reply_from(f, GATEWAY_IP, mac)),
        Some(GATEWAY_MAC),
        "the held reply was lost"
    );
}

/// `TxToken::consume(len)` hands smoltcp exactly `len` bytes for every length up to the MTU and queues a frame of
/// exactly that length with exactly those bytes (seen by the tap); a length above the MTU is never queued.
#[test_case]
fn transmit_tokens_lend_exactly_len_bytes_and_never_queue_more_than_the_mtu() {
    static LAST_LEN: AtomicUsize = AtomicUsize::new(0);
    static LAST_SUM: AtomicU64 = AtomicU64::new(0);
    fn sum(f: &[u8]) -> u64 {
        f.iter().enumerate().fold(0u64, |a, (i, &b)| a.wrapping_mul(31).wrapping_add(u64::from(b) ^ i as u64))
    }
    fn record(dir: Dir, f: &[u8]) {
        if dir == Dir::Tx {
            LAST_LEN.store(f.len(), Ordering::Relaxed);
            LAST_SUM.store(sum(f), Ordering::Relaxed);
        }
    }
    let mut dev = NetDevice::new(up());
    dev.tap = Some(record);
    for len in [14, 42, 59, 60, 61, 1000, MTU - 1, MTU] {
        let tx = dev.transmit(now()).expect("a descriptor is free");
        let written = tx.consume(len, |f| {
            assert_eq!(f.len(), len, "smoltcp got a frame of another length");
            f.iter_mut().enumerate().for_each(|(i, b)| *b = (i * 7 + len) as u8);
            sum(f)
        });
        assert_eq!(LAST_LEN.load(Ordering::Relaxed), len);
        assert_eq!(LAST_SUM.load(Ordering::Relaxed), written, "queued bytes differ from what smoltcp wrote");
        dev.flush();
    }
    let stats = dev.stats();
    assert_eq!((stats.tx_frames, stats.tx_no_buffer), (8, 0));
    // Longer than the MTU: smoltcp never asks, and the adapter queues nothing if it did.
    let in_flight = dev.queues().tx_in_flight();
    let tx = dev.transmit(now()).expect("a descriptor is free");
    tx.consume(MTU + 1, |f| assert!(f.len() <= MTU));
    assert_eq!(dev.stats().tx_frames, 8, "a frame above the MTU was queued");
    assert_eq!(dev.stats().tx_dropped, 1, "a frame above the MTU was not counted as dropped");
    assert!(dev.queues().tx_in_flight() <= in_flight);
    dev.flush();
    assert_eq!(dev.error(), None);
}

/// RFC 1071 checksum.
fn inet_checksum(data: &[u8]) -> u16 {
    let mut s: u32 = data.chunks(2).map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]))).sum();
    while s > 0xffff {
        s = (s & 0xffff) + (s >> 16);
    }
    !(s as u16)
}

/// A full-MTU frame (1514 bytes: an ICMP echo request with 1472 bytes of data) built through a transmit token reaches
/// slirp intact (it checks the IPv4 and ICMP checksums) and its 1514-byte reply comes back through a receive token
/// with the same data: the full MTU works both ways.
#[test_case]
fn a_full_mtu_frame_crosses_both_ways() {
    const DATA: usize = MTU - 14 - 20 - 8;
    let mut dev = NetDevice::new(up());
    let mac = dev.mac();
    let tx = dev.transmit(now()).expect("a descriptor is free");
    tx.consume(MTU, |f| {
        f[..6].copy_from_slice(&GATEWAY_MAC);
        f[6..12].copy_from_slice(&mac);
        f[12..14].copy_from_slice(&[0x08, 0x00]);
        let ip = &mut f[14..34];
        ip.copy_from_slice(&[0x45, 0, 0, 0, 0x12, 0x34, 0x40, 0, 64, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        ip[2..4].copy_from_slice(&((MTU - 14) as u16).to_be_bytes());
        ip[12..16].copy_from_slice(&OUR_IP);
        ip[16..20].copy_from_slice(&GATEWAY_IP);
        let c = inet_checksum(ip);
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        let icmp = &mut f[34..];
        icmp[..8].copy_from_slice(&[8, 0, 0, 0, 0xbe, 0xef, 0, 1]);
        icmp[8..].iter_mut().enumerate().for_each(|(i, b)| *b = (i * 13 + 5) as u8);
        let c = inet_checksum(icmp);
        icmp[2..4].copy_from_slice(&c.to_be_bytes());
    });
    dev.flush();
    let reply = receive_until(&mut dev, |f| {
        let is_reply =
            f.len() >= 42 && f[12..14] == [0x08, 0x00] && f[23] == 1 && f[34] == 0 && f[38..42] == [0xbe, 0xef, 0, 1];
        is_reply.then(|| (f.len(), f[42..].iter().enumerate().all(|(i, &b)| b == (i * 13 + 5) as u8), f[42..].len()))
    });
    assert_eq!(reply, Some((MTU, true, DATA)), "no intact 1514-byte echo reply (slirp dropped the request?)");
}

/// One pass hands smoltcp at most `RX_BUDGET` frames, however many wait: about 100 ARP replies arrive at once and
/// take several passes, the first one exactly `RX_BUDGET`.
#[test_case]
fn a_stack_pass_takes_at_most_rx_budget_frames() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    const REQUESTS: usize = 100;
    let mut best = 0;
    for _round in 0..3 {
        for _ in 0..REQUESTS {
            queue_arp_request(stack.device());
        }
        stack.device().queues().flush().expect("flush");
        // Let the replies pile up in the receive ring (slirp answers within microseconds under KVM).
        let settle = time::now() + Duration::from_millis(100);
        while time::now() < settle {
            core::hint::spin_loop();
        }
        let mut per_pass = Vec::new();
        let deadline = time::now() + TIMEOUT;
        let mut total = 0;
        while total < REQUESTS && time::now() < deadline {
            let before = stack.stats().ingress;
            stack.poll(&mut NoApp);
            let n = (stack.stats().ingress - before) as usize;
            assert!(n <= super::RX_BUDGET, "a pass took {n} frames");
            if n > 0 {
                per_pass.push(n);
            }
            total += n;
        }
        assert!(total >= REQUESTS, "only {total} of {REQUESTS} replies arrived ({per_pass:?})");
        best = best.max(per_pass.first().copied().unwrap_or(0));
        crate::s_println!("net: {total} frames in passes of {per_pass:?}");
        if best == super::RX_BUDGET {
            break;
        }
    }
    assert_eq!(best, super::RX_BUDGET, "the budget was never reached: the test proves nothing");
}

/// An app with a deadline (`App::poll_at`) runs on passes with no frame once it is due, and not before.
#[test_case]
fn the_apps_own_deadline_runs_it_without_input() {
    struct Timed {
        at: Instant,
        runs: u64,
    }
    impl App for Timed {
        fn poll(&mut self, _: &mut SocketSet<'_>, _: Instant) -> bool {
            self.runs += 1;
            false
        }
        fn poll_at(&self) -> Option<Instant> {
            Some(self.at)
        }
    }
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let mut app = Timed { at: now() + smoltcp::time::Duration::from_secs(3600), runs: 0 };
    stack.poll(&mut app); // the first pass runs it (dirty)
    let runs = app.runs;
    for _ in 0..100 {
        stack.poll(&mut app);
    }
    assert_eq!(app.runs, runs, "the app ran before its deadline");
    app.at = now();
    for _ in 0..100 {
        stack.poll(&mut app);
    }
    assert!(app.runs >= runs + 100, "a due app deadline did not run the app ({} runs)", app.runs - runs);
}

/// TEST-NET-1: nothing answers there (slirp's host connect never completes within the test).
const BLACKHOLE: [u8; 4] = [192, 0, 2, 1];
static SYNS: AtomicUsize = AtomicUsize::new(0);
static RX_SEEN: AtomicUsize = AtomicUsize::new(0);
/// Frames received when the first and the second SYN to the blackhole left.
static RX_AT_SYN: [AtomicUsize; 2] = [const { AtomicUsize::new(usize::MAX) }; 2];

fn syn_tap(dir: Dir, f: &[u8]) {
    match dir {
        Dir::Rx => {
            RX_SEEN.fetch_add(1, Ordering::Relaxed);
        }
        Dir::Tx
            if f.len() >= 54
                && f[12..14] == [0x08, 0x00]
                && f[23] == 6
                && f[30..34] == BLACKHOLE
                && f[47] & 0x02 != 0 =>
        {
            let n = SYNS.fetch_add(1, Ordering::Relaxed);
            if let Some(slot) = RX_AT_SYN.get(n) {
                slot.store(RX_SEEN.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
        Dir::Tx => {}
    }
}

/// smoltcp's own timers drive egress: a SYN to a host that never answers is retransmitted with no frame received in
/// between (the pass runs egress because smoltcp's `poll_at` is due, not because of input).
#[test_case]
fn smoltcps_deadline_retransmits_without_input() {
    SYNS.store(0, Ordering::Relaxed);
    RX_SEEN.store(0, Ordering::Relaxed);
    RX_AT_SYN.iter().for_each(|s| s.store(usize::MAX, Ordering::Relaxed));
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC));
    stack.device().tap = Some(syn_tap);
    let handle = stack.tcp_socket().expect("socket");
    stack.with_context_and_sockets(|cx, sockets| {
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        socket.connect(cx, (IpAddress::Ipv4(Ipv4Address::from_octets(BLACKHOLE)), 80), 49200).expect("connect");
    });
    // smoltcp's first retransmission comes after its initial RTO (1 s here); generous for TCG.
    let deadline = time::now() + Duration::from_secs(10);
    while SYNS.load(Ordering::Relaxed) < 2 {
        assert!(
            time::now() < deadline,
            "{} SYNs, {} frames received, socket {:?}",
            SYNS.load(Ordering::Relaxed),
            RX_SEEN.load(Ordering::Relaxed),
            stack.sockets().get::<tcp::Socket>(handle).state()
        );
        stack.poll(&mut NoApp);
    }
    let (a, b) = (RX_AT_SYN[0].load(Ordering::Relaxed), RX_AT_SYN[1].load(Ordering::Relaxed));
    assert_eq!(a, b, "a frame arrived between the SYNs: the retransmission may have been input-driven");
    assert!(stack.next_poll().is_some(), "smoltcp has no deadline with a SYN outstanding");
}

/// A device fault (the device breaks the used-ring protocol) stops the adapter: the first error is kept (later
/// operations only see `Broken`), no token is handed out, passes keep running harmlessly, `announce_and_wait` reports
/// it; dropping the stack returns every buffer, and a new stack on a fresh `init` works.
#[test_case]
fn a_device_fault_stops_the_adapter_and_a_new_stack_starts_clean() {
    let before = packets_in_use();
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let mac = stack.device().mac();
    virtio_net::inject_tx_used_overrun(stack.device().queues());
    assert_eq!(stack.device().error(), None, "a fault before any operation saw it");
    // Two frames through tokens, then the rest of the ring straight to the queue pair, all unpublished (a published
    // frame would let the device rewrite `used.idx` and hide the fault).
    for _ in 0..2 {
        let tx = stack.device().transmit(now()).expect("a descriptor is free");
        tx.consume(42, |f| write_arp_request(f, mac, OUR_IP, GATEWAY_IP));
    }
    let size = usize::from(stack.device().queues().sizes().1);
    for _ in 2..size {
        queue_arp_request(stack.device());
    }
    // The ring is full: the next token request takes back completions and meets the fault.
    assert!(stack.device().transmit(now()).is_none(), "a transmit token with the ring full");
    let first = stack.device().error();
    assert!(
        matches!(first, Some(virtio_net::NetError::Device(virtio_core::queue::UsedError::IndexOverrun { .. }))),
        "{first:?}"
    );
    // The pass's flush now fails too (`Broken`): the first error stays.
    stack.device().flush();
    assert_eq!(stack.device().error(), first, "the first error was replaced");
    assert!(stack.device().transmit(now()).is_none(), "a transmit token after a fault");
    assert!(stack.device().receive(now()).is_none(), "a receive token after a fault");
    for _ in 0..100 {
        stack.poll(&mut NoApp);
    }
    assert!(matches!(stack.announce_and_wait(&mut NoApp), Err(StackError::Device(_))));
    assert_eq!(stack.device().error(), first, "the first error was replaced");
    drop(stack);
    assert_eq!(packets_in_use(), before, "a faulted stack leaked packet buffers");
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack after a fault");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC), "a new stack after a fault does not work");
    assert_eq!(stack.device().error(), None);
}

/// Encodes a `MemoryClaim::take` result for `run_on`: 0 = Ok, 1 = Busy, 2 = NoMemory, 3 = other.
fn claim_here(_: usize) -> u64 {
    match MemoryClaim::take() {
        Ok(claim) => {
            drop(claim);
            0
        }
        Err(StackError::Busy) => 1,
        Err(StackError::NoMemory) => 2,
        Err(_) => 3,
    }
}

/// The first stack memory of a core comes from the heap: with no heap block that large left, the claim is
/// `NoMemory`, and it is released (a retry is `NoMemory` again, not `Busy`); once memory is back it succeeds.
/// Run on an AP that never had a stack (its slot is still empty); the hoard holds only blocks of the stack memory's
/// size, so small allocations elsewhere still work. The AP keeps its memory afterwards (as every core would).
#[test_case]
fn the_first_claim_on_a_core_without_heap_memory_is_no_memory_and_released() {
    let Some(cpu) = (1..crate::cpu::cpu_count()).find(|&c| super::MEMORY[c].memory.load(Ordering::Relaxed).is_null())
    else {
        panic!("every AP already has stack memory: no core to test on");
    };
    let layout = core::alloc::Layout::new::<super::StackMemory>();
    let mut hoard = Vec::new();
    loop {
        // SAFETY: nonzero size; every block is freed below with the same layout.
        let p = unsafe { alloc::alloc::alloc(layout) };
        if p.is_null() {
            break;
        }
        hoard.push(p);
    }
    assert!(!hoard.is_empty());
    let first = crate::run_on(cpu, claim_here, 0);
    let second = crate::run_on(cpu, claim_here, 0);
    for p in hoard.drain(..) {
        // SAFETY: allocated above with `layout`, freed once.
        unsafe { alloc::alloc::dealloc(p, layout) };
    }
    assert_eq!(first, Ok(2), "the claim without heap memory");
    assert_eq!(second, Ok(2), "a failed first claim was not released");
    assert_eq!(crate::run_on(cpu, claim_here, 0), Ok(0), "no claim once memory is back");
    assert!(!super::MEMORY[cpu].memory.load(Ordering::Relaxed).is_null());
}

/// `Echo::new` on a stack without room for all its sockets fails with `NoSocket` and leaves nothing behind (review
/// checklist: a partial failure releases what it took): no socket of the failed server listens on port 7, where it
/// would accept connections nobody serves.
#[test_case]
fn echo_on_a_stack_without_room_fails_without_leaving_listeners() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let taken = MAX_SOCKETS - echo::ECHO_SOCKETS + 1;
    for _ in 0..taken {
        stack.tcp_socket().expect("socket");
    }
    assert!(matches!(Echo::new(&mut stack), Err(StackError::NoSocket)));
    let orphans = stack
        .sockets()
        .iter()
        .map(|(_, s)| match s {
            smoltcp::socket::Socket::Tcp(t) => t,
        })
        .filter(|t| t.state() == tcp::State::Listen && t.listen_endpoint().port == echo::ECHO_PORT)
        .count();
    assert_eq!(orphans, 0, "a failed Echo::new left {orphans} sockets listening on port 7 with no server");
}

/// An app may remove its sockets (it gets a `SocketSet<'_>` for that): the stack's drop then removes only what is
/// still in the set and does not panic, and the next stack on the core gets every slot and buffer back.
#[test_case]
fn dropping_a_stack_after_the_app_removed_a_socket_does_not_panic() {
    struct Remover(Option<smoltcp::iface::SocketHandle>);
    impl App for Remover {
        fn poll(&mut self, sockets: &mut SocketSet<'_>, _: Instant) -> bool {
            if let Some(h) = self.0.take() {
                let _ = sockets.remove(h);
                return true;
            }
            false
        }
    }
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    let a = stack.tcp_socket().expect("socket");
    let b = stack.tcp_socket().expect("socket");
    let c = stack.tcp_socket().expect("socket");
    // One removed by the app inside a pass, one through `with_sockets`, one left to the drop.
    let mut app = Remover(Some(a));
    stack.poll(&mut app);
    assert!(app.0.is_none(), "the app did not run");
    stack.with_sockets(|sockets| {
        let _ = sockets.remove(b);
    });
    assert_eq!(stack.sockets().iter().map(|(h, _)| h).collect::<Vec<_>>(), [c]);
    assert!(!stack.remove_socket(a), "a socket the app removed was removed again");
    drop(stack);
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack after the drop");
    for _ in 0..MAX_SOCKETS {
        stack.tcp_socket().expect("a slot or buffer was not given back");
    }
}

/// `remove_socket` takes a socket the stack made out of the set once; its buffers stay taken (they could still be
/// lent elsewhere if an app moved sockets around), so `sockets_left` does not grow.
#[test_case]
fn remove_socket_removes_once_and_keeps_the_buffers_taken() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert_eq!(stack.sockets_left(), MAX_SOCKETS);
    let h = stack.tcp_socket().expect("socket");
    stack.with_sockets(|s| s.get_mut::<tcp::Socket>(h).listen(echo::ECHO_PORT)).expect("listen");
    assert_eq!(stack.sockets_left(), MAX_SOCKETS - 1);
    assert!(stack.remove_socket(h));
    assert_eq!(stack.sockets().iter().count(), 0);
    assert!(!stack.remove_socket(h), "removed twice");
    assert_eq!(stack.sockets_left(), MAX_SOCKETS - 1);
}

/// An announce nobody answers is `NoArpReply` after its timeout, and the device stops watching for the reply (so
/// later frames skip the check); a successful announce ends the watch too.
#[test_case]
fn a_missing_arp_reply_is_no_arp_reply_and_ends_the_watch() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    // An address slirp does not own: it never answers.
    let nobody = [10, 0, 2, 200];
    let start = time::now();
    let result = stack.announce_and_wait_for(nobody, Duration::from_millis(300), &mut NoApp);
    assert_eq!(result, Err(StackError::NoArpReply));
    assert!(time::now() - start >= Duration::from_millis(300), "gave up before the timeout");
    assert_eq!(stack.device().arp_watch(), None, "still watching after the timeout");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC));
    assert_eq!(stack.device().arp_watch(), None, "still watching after the reply");
}

/// Sender and target address of the last ARP request the tap saw sent (`spa << 32 | tpa`), for
/// `a_configured_address_is_used_and_a_silent_gateway_only_delays_the_start`.
static LAST_ARP_REQUEST: AtomicU64 = AtomicU64::new(0);

fn arp_request_tap(dir: Dir, f: &[u8]) {
    if dir == Dir::Tx && f.len() >= 42 && f[12..14] == [0x08, 0x06] && f[20..22] == [0, 1] {
        let spa = u32::from_be_bytes([f[28], f[29], f[30], f[31]]);
        let tpa = u32::from_be_bytes([f[38], f[39], f[40], f[41]]);
        LAST_ARP_REQUEST.store(u64::from(spa) << 32 | u64::from(tpa), Ordering::Relaxed);
    }
}

/// A stack with a tap device's configuration (`--net tap`: 10.0.3.2/24 via 10.0.3.1), here on slirp, which owns
/// neither address: the interface takes the configured address, the announce asks for the configured gateway from the
/// configured address, and a gateway that never answers ends the announce after `ANNOUNCE_TIMEOUT` with
/// `NoArpReply` (so a tap whose host side is down delays the boot by that much, never hangs it).
#[test_case]
fn a_configured_address_is_used_and_a_silent_gateway_only_delays_the_start() {
    let tap_config = NetConfig { ip: [10, 0, 3, 2], prefix: 24, gateway: [10, 0, 3, 1] };
    let mut stack = Stack::new(up(), tap_config).expect("stack");
    assert_eq!(stack.config(), tap_config);
    assert_eq!(stack.iface.ipv4_addr(), Some(Ipv4Address::new(10, 0, 3, 2)));
    let cidr = stack.iface.ip_addrs()[0];
    assert_eq!(cidr.prefix_len(), 24);
    LAST_ARP_REQUEST.store(0, Ordering::Relaxed);
    stack.device().tap = Some(arp_request_tap);
    let start = time::now();
    assert_eq!(stack.announce_and_wait(&mut NoApp), Err(StackError::NoArpReply));
    let took = time::now() - start;
    assert!(took >= super::ANNOUNCE_TIMEOUT, "gave up after {} ms", took.as_millis());
    assert!(took < super::ANNOUNCE_TIMEOUT + TIMEOUT, "took {} ms", took.as_millis());
    let request = LAST_ARP_REQUEST.load(Ordering::Relaxed);
    assert_eq!(((request >> 32) as u32).to_be_bytes(), [10, 0, 3, 2], "sender address");
    assert_eq!((request as u32).to_be_bytes(), [10, 0, 3, 1], "target address");
    assert_eq!(stack.device().arp_watch(), None, "still watching after the timeout");
}

/// A token whose descriptor is gone after all (`TxFull` inside `consume`) drops the frame and counts it, without
/// marking the device failed: it keeps working.
#[test_case]
fn a_full_ring_inside_a_transmit_token_drops_the_frame_without_a_fault() {
    let mut dev = NetDevice::new(up());
    let mac = dev.mac();
    let size = usize::from(dev.queues().sizes().1);
    for i in 0..size {
        let mut f = TxFrame::new(60).expect("no transmit buffer");
        f.frame_mut()[..6].fill(0xff);
        f.frame_mut()[6..12].copy_from_slice(&mac);
        f.frame_mut()[12..14].copy_from_slice(&[0x88, 0xB5]);
        f.frame_mut()[14..18].copy_from_slice(&(i as u32).to_be_bytes());
        dev.queues().send(f).map_err(|e| e.error).expect("send below the queue size");
    }
    let before = dev.stats();
    let wrote = super::device::TxToken::unchecked(&mut dev).consume(60, |f| f.len());
    assert_eq!(wrote, 60, "the closure did not run");
    let after = dev.stats();
    assert_eq!((after.tx_dropped, after.tx_frames), (before.tx_dropped + 1, before.tx_frames));
    assert_eq!(after.tx_no_buffer, before.tx_no_buffer, "counted as a missing buffer");
    assert_eq!(dev.error(), None, "a full ring marked the device failed");
    dev.queues().flush().expect("flush");
    let deadline = time::now() + TIMEOUT;
    while dev.transmit(now()).is_none() {
        assert!(time::now() < deadline, "the transmit ring never drained");
        core::hint::spin_loop();
    }
    assert_eq!(dev.error(), None);
}

/// Exactly the passes with input record the guest's time per pass (the e2e report), idle ones do not.
#[test_case]
fn passes_with_input_record_their_time() {
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    stack.device().announce(OUR_IP, GATEWAY_IP).expect("announce");
    let deadline = time::now() + TIMEOUT;
    let mut idle = 0;
    while stack.device().arp_reply().is_none() || idle < 100 {
        assert!(time::now() < deadline, "no ARP reply: {:?}", stack.stats());
        let before = stack.stats();
        stack.poll(&mut NoApp);
        let after = stack.stats();
        let input = after.ingress != before.ingress;
        idle += usize::from(!input);
        assert_eq!(after.rx_passes - before.rx_passes, u64::from(input), "{before:?} -> {after:?}");
        if input {
            let took = after.rx_pass_ns - before.rx_pass_ns;
            assert!(took > 0 && took <= after.rx_pass_max_ns, "{took} ns: {after:?}");
        } else {
            assert_eq!(after.rx_pass_ns, before.rx_pass_ns, "an idle pass counted time");
        }
    }
    let s = stack.stats();
    assert!(s.rx_passes >= 1 && s.rx_pass_max_ns < 1_000_000_000, "{s:?}");
}

/// The stack and the echo server stay small values (their large buffers are on the heap): they are moved during setup,
/// and every move of a large value costs stack (debug builds keep each copy; 4.2's first version needed 115 KiB in
/// `serve_forever` and overflowed the boot CPU's stack). `cargo xtask` checks the frames themselves.
#[test_case]
fn the_served_echo_state_is_small_enough_to_move() {
    let sizes = [
        core::mem::size_of::<Stack>(),
        core::mem::size_of::<NetDevice>(),
        core::mem::size_of::<Echo>(),
        core::mem::size_of::<super::Served<Echo>>(),
    ];
    crate::s_println!(
        "net: sizes: Stack {} B, NetDevice {} B, Echo {} B, Served<Echo> {} B",
        sizes[0],
        sizes[1],
        sizes[2],
        sizes[3]
    );
    assert!(sizes.iter().all(|&s| s <= 2048), "a net value grew past 2 KiB: {sizes:?}");
}

// ---------------------------------------------------------------------------------------------------------------------
// Adaptive idle (roadmap 4.3c, ADR 0009): the BSP's reactor sleeps with the NIC's receive interrupt armed.

/// Woken by the device polls below when their test is done (the only wake source besides the device and its
/// deadlines: no timer-driven future, so a lost wake-up shows as a stall).
struct DoneSignal {
    done: core::cell::Cell<bool>,
    waker: core::cell::RefCell<Option<core::task::Waker>>,
}

impl DoneSignal {
    fn new() -> alloc::rc::Rc<DoneSignal> {
        alloc::rc::Rc::new(DoneSignal { done: core::cell::Cell::new(false), waker: core::cell::RefCell::new(None) })
    }

    fn finish(&self) {
        self.done.set(true);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
    }

    /// Runs the BSP's reactor (with its installed device) until `finish`.
    fn wait(&self) {
        crate::reactor::block_on(core::future::poll_fn(|cx| {
            if self.done.get() {
                return core::task::Poll::Ready(());
            }
            *self.waker.borrow_mut() = Some(cx.waker().clone());
            core::task::Poll::Pending
        }));
    }
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// ARP round trips to slirp's gateway as the BSP's device poll, each request sent at a random moment relative to the
/// core's arm point, so the reply lands before, during or after the arm / re-check / halt sequence. Per round, at
/// random: from `poll` at a deadline the reactor sleeps until, followed by a random busy period (the arm point moves
/// by up to 3 × `IDLE_SPIN`); or from `arm` itself, just before or just after the interrupt is enabled.
struct ArpRounds {
    net: VirtioNet,
    seed: u64,
    rounds: u32,
    left: u32,
    next: Send,
    sent_at: Option<time::Instant>,
    busy_until: time::Instant,
    worst_ns: u64,
    /// Rounds sent from `arm` (before, after enabling the interrupt).
    from_arm: [u32; 2],
    /// Finished on the BSP (`DoneSignal`) or, run on an AP, through a static flag the BSP watches.
    signal: Option<alloc::rc::Rc<DoneSignal>>,
    done: Option<&'static AtomicBool>,
}

/// When the next request goes out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Send {
    None,
    At(time::Instant),
    ArmBefore,
    ArmAfter,
}

/// A reply that takes longer than this was found by the fallback deadline, not by the interrupt (a lost wake-up).
const LOST_WAKE: Duration = Duration::from_millis(500);

impl ArpRounds {
    fn send(&mut self) {
        let mac = self.net.mac();
        let mut tx = TxFrame::new(42).expect("no transmit buffer");
        write_arp_request(tx.frame_mut(), mac, OUR_IP, GATEWAY_IP);
        self.net.queues().send(tx).map_err(|e| e.error).expect("send");
        self.net.queues().flush().expect("flush");
        self.sent_at = Some(time::now());
    }

    fn schedule(&mut self, now: time::Instant) {
        let spin = crate::reactor::IDLE_SPIN.as_nanos() as u64;
        self.next = match xorshift(&mut self.seed) % 4 {
            0 => Send::ArmBefore,
            1 => Send::ArmAfter,
            _ => Send::At(now + Duration::from_nanos(xorshift(&mut self.seed) % (4 * spin))),
        };
    }
}

impl crate::reactor::DevicePoll for ArpRounds {
    fn poll(&mut self) -> bool {
        let now = time::now();
        if let Send::At(at) = self.next
            && now >= at
        {
            self.next = Send::None;
            self.send();
            let spin = crate::reactor::IDLE_SPIN.as_nanos() as u64;
            self.busy_until = now + Duration::from_nanos(xorshift(&mut self.seed) % (3 * spin));
            return true;
        }
        if now < self.busy_until {
            return true;
        }
        let mac = self.net.mac();
        let mut worked = false;
        while let Some(frame) = self.net.queues().receive().expect("receive") {
            worked = true;
            let Some(sent) = self.sent_at else { continue };
            if arp_reply_from(frame.frame(), GATEWAY_IP, mac).is_none() {
                continue;
            }
            self.sent_at = None;
            let took = time::now() - sent;
            self.worst_ns = self.worst_ns.max(took.as_nanos() as u64);
            assert!(took < LOST_WAKE, "round {}: the reply was taken after {took:?}", self.rounds - self.left);
            self.left -= 1;
            if let Some(done) = self.done {
                AP_ARP_LEFT.store(u64::from(self.left), Ordering::Release);
                if self.left == 0 {
                    done.store(true, Ordering::Release);
                }
            }
            if self.left == 0 {
                if let Some(signal) = &self.signal {
                    signal.finish();
                }
            } else {
                self.schedule(now);
            }
        }
        worked
    }

    fn arm(&mut self) -> crate::reactor::DeviceSleep {
        if self.next == Send::ArmBefore {
            self.next = Send::None;
            self.from_arm[0] += 1;
            self.send();
        }
        if !self.net.queues().arm_rx_interrupt() {
            return crate::reactor::DeviceSleep::Poll;
        }
        if self.next == Send::ArmAfter {
            self.next = Send::None;
            self.from_arm[1] += 1;
            self.send();
        }
        // Waiting to send: until then. Waiting for a reply: a fallback well past `LOST_WAKE`, so a lost wake-up fails
        // the round instead of hanging the test.
        let at = match self.next {
            Send::At(at) => Some(at),
            _ => self.sent_at.map(|s| s + Duration::from_secs(2)),
        };
        crate::reactor::DeviceSleep::Until(at)
    }

    fn has_pending(&self) -> bool {
        self.net.queues_ref().rx_pending()
    }

    fn disarm(&mut self) {
        self.net.queues().disarm_rx_interrupt();
    }
}

/// The BSP's reactor with a real NIC as its device: idle, it halts with the receive interrupt armed, and every reply
/// that lands around the arm point (random send times and busy periods) is taken promptly: never lost, and the NIC's
/// interrupt wakes the core (`device_wakes` rises).
#[test_case]
fn replies_landing_around_the_arm_point_always_wake_the_bsp() {
    use crate::reactor::{self, device_wakes, halts, spurious_wakes};
    let me = crate::cpu::get_cpu_id();
    let (halts0, wakes0, spurious0) = (halts(me), device_wakes(me), spurious_wakes(me));
    let seed = time::tsc::read() | 1;
    let rounds = 300;
    let signal = DoneSignal::new();
    let probe = ArpRounds {
        net: up(),
        seed,
        rounds,
        left: rounds,
        next: Send::At(time::now()),
        sent_at: None,
        busy_until: time::now(),
        worst_ns: 0,
        from_arm: [0; 2],
        signal: Some(signal.clone()),
        done: None,
    };
    let probe = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(probe));
    // SAFETY: from `Box::into_raw` just above; the reactor owns it until `take_device_poll` hands it back.
    assert!(reactor::set_device_poll(reactor::DeviceSlot::Net, unsafe { alloc::boxed::Box::from_raw(probe) }).is_ok());
    signal.wait();
    let device = reactor::take_device_poll(reactor::DeviceSlot::Net).expect("the device poll was lost");
    // SAFETY: the box handed back is the `ArpRounds` installed above (the BSP's only device poll in this test).
    let probe = unsafe { alloc::boxed::Box::from_raw(alloc::boxed::Box::into_raw(device).cast::<ArpRounds>()) };
    let (halted, woke, spurious) = (halts(me) - halts0, device_wakes(me) - wakes0, spurious_wakes(me) - spurious0);
    info!(
        "net: {} rounds sent from arm (before, after enabling), worst reply taken after {} ns",
        probe.from_arm[0] + probe.from_arm[1],
        probe.worst_ns
    );
    assert!(probe.from_arm.iter().all(|&n| n > 0), "a send point was never exercised: {:?}", probe.from_arm);
    drop(probe);
    info!(
        "net: {rounds} ARP rounds (seed {seed:#x}) on a sleeping BSP: {halted} halts, {woke} device wakes, \
         {spurious} spurious"
    );
    assert!(halted > 0, "the BSP never halted with its NIC armed");
    assert!(woke > 0, "no reply woke the BSP through its interrupt: the rounds tested nothing");
}

static DEADLINE_SYNS: AtomicUsize = AtomicUsize::new(0);
static DEADLINE_SYN_AT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn deadline_syn_tap(dir: Dir, f: &[u8]) {
    if dir == Dir::Tx && f.len() >= 54 && f[12..14] == [0x08, 0x00] && f[23] == 6 && f[30..34] == BLACKHOLE {
        let n = DEADLINE_SYNS.fetch_add(1, Ordering::Relaxed);
        if let Some(at) = DEADLINE_SYN_AT.get(n) {
            at.store(time::now().as_nanos(), Ordering::Relaxed);
        }
    }
}

/// A stack as the BSP's device sleeps through smoltcp's retransmission timeout and wakes for it: the deadline from
/// `Stack::arm` arms the LAPIC timer (no frame arrives from the blackhole, no other timer runs).
#[test_case]
fn a_sleeping_stack_wakes_for_smoltcps_own_deadline() {
    use crate::reactor::{self, halts};
    struct Watch {
        served: super::Served<NoApp>,
        signal: alloc::rc::Rc<DoneSignal>,
    }
    impl crate::reactor::DevicePoll for Watch {
        fn poll(&mut self) -> bool {
            let worked = self.served.poll();
            if DEADLINE_SYNS.load(Ordering::Relaxed) >= 2 {
                self.signal.finish();
            }
            worked
        }
        fn arm(&mut self) -> crate::reactor::DeviceSleep {
            self.served.arm()
        }
        fn has_pending(&self) -> bool {
            self.served.has_pending()
        }
        fn disarm(&mut self) {
            self.served.disarm();
        }
    }
    DEADLINE_SYNS.store(0, Ordering::Relaxed);
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC));
    stack.device().tap = Some(deadline_syn_tap);
    let handle = stack.tcp_socket().expect("socket");
    stack.with_context_and_sockets(|cx, sockets| {
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        socket.connect(cx, (IpAddress::Ipv4(Ipv4Address::from_octets(BLACKHOLE)), 80), 49201).expect("connect");
    });
    let me = crate::cpu::get_cpu_id();
    let halts0 = halts(me);
    let signal = DoneSignal::new();
    let watch = Watch { served: super::Served { stack, app: NoApp }, signal: signal.clone() };
    assert!(reactor::set_device_poll(reactor::DeviceSlot::Net, alloc::boxed::Box::new(watch)).is_ok());
    signal.wait();
    drop(reactor::take_device_poll(reactor::DeviceSlot::Net).expect("the device poll was lost"));
    let gap = DEADLINE_SYN_AT[1].load(Ordering::Relaxed).saturating_sub(DEADLINE_SYN_AT[0].load(Ordering::Relaxed));
    info!("net: SYN retransmitted after {gap} ns, {} halts meanwhile", halts(me) - halts0);
    assert!(halts(me) > halts0, "the BSP never slept while waiting for the retransmission");
    // smoltcp's initial RTO is 1 s; a missed deadline would leave the core asleep (no other wake source).
    assert!(gap < 3_000_000_000, "the retransmission came {gap} ns after the first SYN");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 4.3c): the lost-wake rounds on an AP, a smoltcp deadline already past at arm.

/// Set by CPU 1's `ArpRounds` when its last round is done; the rounds it still has to do.
static AP_ARP_DONE: AtomicBool = AtomicBool::new(false);
static AP_ARP_LEFT: AtomicU64 = AtomicU64::new(0);
/// What CPU 1's `ArpRounds` reported when it was taken back: rounds sent from `arm` (before, after enabling the
/// interrupt) and the worst time to take a reply (ns).
static AP_ARP_RESULT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const AP_ARP_ROUNDS: u32 = 300;

/// On CPU 1: brings the NIC up there (its receive interrupt then targets CPU 1) and installs the ARP rounds as its
/// device poll. 0 on success.
fn install_arp_rounds_here(seed: usize) -> u64 {
    let now = time::now();
    let probe = ArpRounds {
        net: up(),
        seed: seed as u64 | 1,
        rounds: AP_ARP_ROUNDS,
        left: AP_ARP_ROUNDS,
        next: Send::At(now),
        sent_at: None,
        busy_until: now,
        worst_ns: 0,
        from_arm: [0; 2],
        signal: None,
        done: Some(&AP_ARP_DONE),
    };
    match crate::reactor::set_device_poll(crate::reactor::DeviceSlot::Net, alloc::boxed::Box::new(probe)) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// On CPU 1: takes the ARP rounds back, records their results and drops them (the NIC with them). 0 on success.
fn take_arp_rounds_here(_: usize) -> u64 {
    let Ok(device) = crate::reactor::take_device_poll(crate::reactor::DeviceSlot::Net) else { return 1 };
    // SAFETY: the box is the `ArpRounds` `install_arp_rounds_here` installed (CPU 1's only device poll in this test).
    let probe = unsafe { alloc::boxed::Box::from_raw(alloc::boxed::Box::into_raw(device).cast::<ArpRounds>()) };
    AP_ARP_RESULT[0].store(u64::from(probe.from_arm[0]), Ordering::Relaxed);
    AP_ARP_RESULT[1].store(u64::from(probe.from_arm[1]), Ordering::Relaxed);
    AP_ARP_RESULT[2].store(probe.worst_ns, Ordering::Relaxed);
    0
}

/// The BSP test above on an AP (CPU 1) with the real NIC: init there aims the receive queue's MSI-X entry at CPU 1's
/// LAPIC; replies landing around its arm point always wake it (a lost one fails the round on CPU 1 after
/// `LOST_WAKE`, or leaves it halted until the 2 s fallback, which the BSP's per-round watchdog catches), and the
/// device's interrupt is what wakes it (`device_wakes` of CPU 1 rises; none of the BSP's).
#[test_case]
fn replies_landing_around_the_arm_point_always_wake_an_ap() {
    use crate::reactor::{device_wakes, halts, is_sleeping, spurious_wakes};
    let ap = 1;
    assert!(crate::cpu::cpu_count() >= 2, "no APs");
    AP_ARP_DONE.store(false, Ordering::SeqCst);
    AP_ARP_LEFT.store(u64::from(AP_ARP_ROUNDS), Ordering::SeqCst);
    let (halts0, wakes0, spurious0) = (halts(ap), device_wakes(ap), spurious_wakes(ap));
    let bsp_wakes0 = device_wakes(0);
    let seed = time::tsc::read();
    assert_eq!(crate::run_on(ap, install_arp_rounds_here, seed as usize), Ok(0), "install refused");
    // Per round: at most 4 + 3 IDLE_SPIN of waiting, a reply, and the 2 s lost-wake fallback is what this catches.
    let mut left = u64::from(AP_ARP_ROUNDS);
    while !AP_ARP_DONE.load(Ordering::Acquire) {
        let deadline = time::now() + Duration::from_millis(1500);
        while AP_ARP_LEFT.load(Ordering::Acquire) == left && !AP_ARP_DONE.load(Ordering::Acquire) {
            assert!(
                time::now() < deadline,
                "seed {seed:#x}: CPU {ap} made no progress for 1.5 s with {left} rounds left (sleeping {}): a lost \
                 wake-up",
                is_sleeping(ap)
            );
            core::hint::spin_loop();
        }
        left = AP_ARP_LEFT.load(Ordering::Acquire);
    }
    assert_eq!(crate::run_on(ap, take_arp_rounds_here, 0), Ok(0), "take-back refused");
    let (halted, woke, spurious) = (halts(ap) - halts0, device_wakes(ap) - wakes0, spurious_wakes(ap) - spurious0);
    let from_arm = [AP_ARP_RESULT[0].load(Ordering::Relaxed), AP_ARP_RESULT[1].load(Ordering::Relaxed)];
    info!(
        "net: {AP_ARP_ROUNDS} ARP rounds on CPU {ap} (seed {seed:#x}): {halted} halts, {woke} device wakes, {spurious} \
         spurious; {from_arm:?} sent from arm; worst reply taken after {} ns",
        AP_ARP_RESULT[2].load(Ordering::Relaxed)
    );
    assert!(from_arm.iter().all(|&n| n > 0), "a send point was never exercised: {from_arm:?}");
    assert!(halted > 0, "CPU {ap} never halted with its NIC armed");
    assert!(woke > 0, "no reply woke CPU {ap} through its interrupt: the rounds tested nothing");
    assert_eq!(device_wakes(0), bsp_wakes0, "CPU {ap}'s NIC interrupt woke the BSP");
}

/// A stack whose smoltcp deadline is already past when its core would sleep: `Stack::arm` still arms the receive
/// interrupt and answers that deadline (the reactor then calls the sleep off: tested with a synthetic device in the
/// reactor's tests); the next pass is due, polls, and moves the deadline ahead (or clears it), so the core can sleep
/// at its next idle point instead of polling forever.
#[test_case]
fn a_stack_whose_deadline_is_past_answers_it_and_the_next_pass_moves_it_ahead() {
    use crate::reactor::DeviceSleep;
    let mut stack = Stack::new(up(), NetConfig::SLIRP).expect("stack");
    assert_eq!(stack.announce_and_wait(&mut NoApp), Ok(GATEWAY_MAC));
    // Settle: nothing dirty, nothing due.
    let settle = time::now() + Duration::from_millis(20);
    while time::now() < settle {
        stack.poll(&mut NoApp);
    }
    assert!(!stack.dirty, "the stack stays dirty with nothing to do");
    let past = Instant::from_micros(1);
    stack.next_poll = Some(past);
    let answer = x86_64::instructions::interrupts::without_interrupts(|| {
        let answer = stack.arm(&NoApp);
        stack.dev.disarm_interrupt();
        answer
    });
    let now = time::now();
    match answer {
        DeviceSleep::Until(Some(at)) => assert!(at <= now, "a past deadline answered as {at:?} (now {now:?})"),
        other => panic!("a past smoltcp deadline answered {other:?}"),
    }
    stack.poll(&mut NoApp);
    let next = stack.next_poll;
    assert!(next.is_none_or(|at| at > past), "the due pass left the deadline at {next:?}");
    let answer = x86_64::instructions::interrupts::without_interrupts(|| {
        let answer = stack.arm(&NoApp);
        stack.dev.disarm_interrupt();
        answer
    });
    let now = time::now();
    match answer {
        DeviceSleep::Until(None) => {}
        DeviceSleep::Until(Some(at)) => assert!(at > now, "still past after the due pass: {at:?} (now {now:?})"),
        other => panic!("the stack after its due pass answered {other:?}"),
    }
}

/// ARP round trips to the gateway that progress through `poll` alone (unlike `ArpRounds`, which sends some rounds
/// only from `arm`, i.e. only when its core goes idle): a request at a random gap after the last reply, the reply taken
/// in `poll`; armable (receive interrupt) between rounds. Progress is published in `AP_ARP_LEFT` / `AP_ARP_DONE`.
struct ArpPinger {
    net: VirtioNet,
    seed: u64,
    left: u32,
    sent_at: Option<time::Instant>,
    next_at: time::Instant,
}

impl ArpPinger {
    fn send(&mut self) {
        let mac = self.net.mac();
        let mut tx = TxFrame::new(42).expect("no transmit buffer");
        write_arp_request(tx.frame_mut(), mac, OUR_IP, GATEWAY_IP);
        self.net.queues().send(tx).map_err(|e| e.error).expect("send");
        self.net.queues().flush().expect("flush");
        self.sent_at = Some(time::now());
    }
}

impl crate::reactor::DevicePoll for ArpPinger {
    fn poll(&mut self) -> bool {
        let now = time::now();
        let mut worked = false;
        if self.left > 0 && self.sent_at.is_none() && now >= self.next_at {
            self.send();
            worked = true;
        }
        let mac = self.net.mac();
        while let Some(frame) = self.net.queues().receive().expect("receive") {
            worked = true;
            if self.sent_at.is_none() || arp_reply_from(frame.frame(), GATEWAY_IP, mac).is_none() {
                continue;
            }
            self.sent_at = None;
            self.left -= 1;
            let gap = xorshift(&mut self.seed) % (2 * crate::reactor::IDLE_SPIN.as_nanos() as u64);
            self.next_at = time::now() + Duration::from_nanos(gap);
            AP_ARP_LEFT.store(u64::from(self.left), Ordering::Release);
            if self.left == 0 {
                AP_ARP_DONE.store(true, Ordering::Release);
            }
        }
        worked
    }

    fn arm(&mut self) -> crate::reactor::DeviceSleep {
        if !self.net.queues().arm_rx_interrupt() {
            return crate::reactor::DeviceSleep::Poll;
        }
        let at = match self.sent_at {
            Some(sent) => Some(sent + Duration::from_secs(2)),
            None if self.left > 0 => Some(self.next_at),
            None => None,
        };
        crate::reactor::DeviceSleep::Until(at)
    }

    fn has_pending(&self) -> bool {
        self.net.queues_ref().rx_pending()
    }

    fn disarm(&mut self) {
        self.net.queues().disarm_rx_interrupt();
    }
}

/// On the calling core: brings the NIC up there and installs an `ArpPinger` of `AP_ARP_ROUNDS` rounds in its net slot.
fn install_pinger_here(seed: usize) -> u64 {
    let pinger =
        ArpPinger { net: up(), seed: seed as u64 | 1, left: AP_ARP_ROUNDS, sent_at: None, next_at: time::now() };
    u64::from(crate::reactor::set_device_poll(crate::reactor::DeviceSlot::Net, alloc::boxed::Box::new(pinger)).is_err())
}

/// On the calling core: takes the pinger back and drops it (the NIC with it). 0 on success.
fn take_pinger_here(_: usize) -> u64 {
    u64::from(crate::reactor::take_device_poll(crate::reactor::DeviceSlot::Net).is_err())
}

/// Storage I/Os CPU 1's storage task completed (and verified) while its ARP rounds ran; its failures; its done flag.
static NET_STORAGE_IOS: AtomicU64 = AtomicU64::new(0);
static NET_STORAGE_BAD: AtomicU64 = AtomicU64::new(0);
static NET_STORAGE_DONE: AtomicBool = AtomicBool::new(false);
/// Writes of the held phase that completed.
static NET_HELD_DONE: AtomicU64 = AtomicU64::new(0);

/// A NIC (net slot, with its receive interrupt) and an NVMe queue (storage slot) on the same core (CPU 1), both busy:
/// the ARP rounds all complete with no reply left lying (the per-round watchdog) while a storage task writes and reads
/// back continuously, and the storage task makes progress throughout. Then, with the net slot idle and armable, a
/// storage command in flight (held from the controller) keeps the core awake far past its idle spin (storage answers
/// `Busy`); once it
/// completes, the core sleeps through its NIC again.
#[test_case]
fn net_and_storage_on_one_core_both_progress_and_io_in_flight_keeps_it_awake() {
    use crate::{
        drivers::{
            block::BlockDevice,
            nvme::{self, io as nvme_io, storage},
        },
        reactor::{halts, is_sleeping, sleep_calloffs, spawn_on},
    };
    let ap = 1;
    assert!(crate::cpu::cpu_count() >= 2, "no APs");
    storage::start(nvme::init().expect("nvme init")).expect("storage start");
    AP_ARP_DONE.store(false, Ordering::SeqCst);
    AP_ARP_LEFT.store(u64::from(AP_ARP_ROUNDS), Ordering::SeqCst);
    NET_STORAGE_IOS.store(0, Ordering::SeqCst);
    NET_STORAGE_BAD.store(0, Ordering::SeqCst);
    NET_STORAGE_DONE.store(false, Ordering::SeqCst);
    NET_HELD_DONE.store(0, Ordering::SeqCst);
    async fn storage_loop(_: usize) {
        let d = nvme_io::disk().expect("CPU 1 has a disk");
        let mut k = 0u64;
        while !AP_ARP_DONE.load(Ordering::Acquire) {
            let lba = k % 64 * 8;
            let mut p = [Some(dma::alloc(SizeClass::Block).expect("block"))];
            let stamp = k.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            p[0].as_mut()
                .unwrap()
                .as_bytes_mut()
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .for_each(|c| *c = stamp.to_le_bytes());
            let ok = d.write(lba, 8, &mut p).await.is_ok() && {
                p[0].as_mut().unwrap().as_bytes_mut().fill(0);
                d.read(lba, 8, &mut p).await.is_ok()
                    && p[0]
                        .as_ref()
                        .unwrap()
                        .as_bytes()
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .all(|c| u64::from_le_bytes(*c) == stamp)
            };
            if !ok {
                NET_STORAGE_BAD.fetch_add(1, Ordering::Relaxed);
            }
            NET_STORAGE_IOS.fetch_add(2, Ordering::Release);
            k += 1;
        }
        NET_STORAGE_DONE.store(true, Ordering::Release);
    }
    assert!(spawn_on(ap, storage_loop, 0).is_ok(), "spawn the storage task");
    let ios_at_start = {
        let deadline = time::now() + TIMEOUT;
        while NET_STORAGE_IOS.load(Ordering::Acquire) == 0 {
            assert!(time::now() < deadline, "the storage task never ran");
            core::hint::spin_loop();
        }
        NET_STORAGE_IOS.load(Ordering::Acquire)
    };
    let seed = time::tsc::read();
    assert_eq!(crate::run_on(ap, install_pinger_here, seed as usize), Ok(0), "net install refused");
    let mut left = u64::from(AP_ARP_ROUNDS);
    let mut ios_seen = ios_at_start;
    let mut rounds_with_storage_progress = 0u32;
    while !AP_ARP_DONE.load(Ordering::Acquire) {
        let deadline = time::now() + Duration::from_millis(1500);
        while AP_ARP_LEFT.load(Ordering::Acquire) == left && !AP_ARP_DONE.load(Ordering::Acquire) {
            assert!(time::now() < deadline, "seed {seed:#x}: CPU {ap}'s NIC made no progress for 1.5 s ({left} left)");
            core::hint::spin_loop();
        }
        left = AP_ARP_LEFT.load(Ordering::Acquire);
        let ios = NET_STORAGE_IOS.load(Ordering::Acquire);
        if ios > ios_seen {
            rounds_with_storage_progress += 1;
        }
        ios_seen = ios;
    }
    let deadline = time::now() + TIMEOUT;
    while !NET_STORAGE_DONE.load(Ordering::Acquire) {
        assert!(time::now() < deadline, "the storage task did not end");
        core::hint::spin_loop();
    }
    let ios = NET_STORAGE_IOS.load(Ordering::Acquire);
    info!(
        "net+storage on CPU {ap}: {AP_ARP_ROUNDS} ARP rounds, {} storage I/Os meanwhile, storage progressed in \
         {rounds_with_storage_progress} of the rounds",
        ios - ios_at_start
    );
    assert_eq!(NET_STORAGE_BAD.load(Ordering::Relaxed), 0, "storage I/O failed or read back wrong data");
    assert!(
        rounds_with_storage_progress >= AP_ARP_ROUNDS / 2,
        "storage stalled while the NIC was busy: progress in {rounds_with_storage_progress} of {AP_ARP_ROUNDS} rounds"
    );

    // Phase 2: the NIC is idle (its rounds are done: `arm` arms the receive interrupt, nothing pending).
    let set_hold = |hold: bool| {
        fn on(hold: usize) -> u64 {
            u64::from(nvme_io::with_queue_for_test(|q| q.set_hold_doorbell(hold != 0)).is_some())
        }
        assert_eq!(crate::run_on(ap, on, usize::from(hold)), Ok(1));
    };
    let deadline = time::now() + TIMEOUT;
    while !is_sleeping(ap) {
        assert!(time::now() < deadline, "CPU {ap} never slept with an idle NIC and an idle queue");
        core::hint::spin_loop();
    }
    set_hold(true);
    async fn held_write(_: usize) {
        let d = nvme_io::disk().expect("disk");
        let mut p = [Some(dma::alloc(SizeClass::Block).expect("block"))];
        if d.write(600, 1, &mut p).await.is_ok() {
            NET_HELD_DONE.fetch_add(1, Ordering::Release);
        }
    }
    fn in_flight(_: usize) -> u64 {
        nvme_io::with_queue_for_test(|q| q.in_flight() as u64).unwrap_or(u64::MAX)
    }
    assert!(spawn_on(ap, held_write, 0).is_ok(), "spawn");
    let deadline = time::now() + TIMEOUT;
    while crate::run_on(ap, in_flight, 0) != Ok(1) {
        assert!(time::now() < deadline, "the held write never went in flight");
        core::hint::spin_loop();
    }
    let (halts0, busy0) = (halts(ap), sleep_calloffs(ap).busy);
    let end = time::now() + crate::reactor::IDLE_SPIN * 20;
    while time::now() < end {
        core::hint::spin_loop();
    }
    assert_eq!(halts(ap), halts0, "CPU {ap} halted with a storage command in flight (its NIC idle)");
    // The storage queue answers `Busy` (armed first): the sleep is called off before the NIC's interrupt is armed.
    assert!(sleep_calloffs(ap).busy > busy0, "CPU {ap} never tried to sleep, or not called off as busy");
    assert_eq!(NET_HELD_DONE.load(Ordering::Acquire), 0);
    set_hold(false);
    let deadline = time::now() + TIMEOUT;
    while NET_HELD_DONE.load(Ordering::Acquire) == 0 {
        assert!(time::now() < deadline, "the released write never completed");
        core::hint::spin_loop();
    }
    // Idle again: the core goes back to `hlt` (`halts` counts a sleep when it ends: the take-back call ends it).
    let (halts1, work1) = (halts(ap), sleep_calloffs(ap).work);
    let deadline = time::now() + TIMEOUT;
    while !is_sleeping(ap) {
        assert!(time::now() < deadline, "CPU {ap} never slept again after its storage command completed");
        core::hint::spin_loop();
    }
    assert_eq!(crate::run_on(ap, take_pinger_here, 0), Ok(0), "net take-back refused");
    // It halted, or (the call raced the announce) its re-check called the announced sleep off: either way it got past
    // arming both devices.
    assert!(
        halts(ap) > halts1 || sleep_calloffs(ap).work > work1,
        "CPU {ap} did not sleep after its storage command completed"
    );
    storage::stop().expect("storage stop");
}
