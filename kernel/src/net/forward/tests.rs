//! In-QEMU tests of receive steering's forwarding (roadmap 4.3b) on the test VM: QEMU user networking (slirp, one
//! queue pair) and 4 cores. The device has one pair, so the multi-core paths are driven two ways: frames built here and
//! handed to `forward` on one core, consumed by another core's stack or inbox; and the BSP's single-queue device told
//! to steer as core 0 of `cpu_count()` (`NetDevice::set_steering`), so slirp's real frames get routed to cores that
//! run no stack. Every test drops its device (and any AP's device poll) before it ends.

use core::{
    future::poll_fn,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use smoltcp::{
    iface::SocketSet,
    phy::{Device, RxToken as _},
    socket::tcp,
    time::Instant,
    wire::{IpAddress, Ipv4Address},
};

use super::{INBOX_LEN, Inbox, forward, stats};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    dma::{self, SizeClass},
    drivers::virtio_net::{self, RxFrame, TxFrame},
    mesh::RING_CAPACITY,
    net::{
        App, GATEWAY_IP, NetConfig, NetDevice, OUR_IP, Served, Stack,
        device::{Dir, FORWARD_BUDGET},
        echo::{ECHO_PORT, Echo},
        now,
    },
    reactor, run_on,
    time::{self, Duration},
};

/// Generous for TCG.
const TIMEOUT: Duration = Duration::from_secs(5);
const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];

struct NoApp;

impl App for NoApp {
    fn poll(&mut self, _: &mut SocketSet<'_>, _: Instant) -> bool {
        false
    }
}

/// This core's packet buffers in use, after taking back remote frees.
fn packets_in_use() -> usize {
    dma::reclaim(SizeClass::Packet);
    let s = dma::stats(SizeClass::Packet).expect("dma pools up");
    s.carved - s.free_local
}

fn packets_in_use_here(_: usize) -> u64 {
    packets_in_use() as u64
}

fn packets_in_use_on(cpu: usize) -> usize {
    run_on(cpu, packets_in_use_here, 0).expect("run_on") as usize
}

/// Polls `done` until it holds or `TIMEOUT` passes; whether it held.
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    let deadline = time::now() + TIMEOUT;
    while time::now() < deadline {
        if done() {
            return true;
        }
        core::hint::spin_loop();
    }
    done()
}

/// Runs this core's reactor (its mesh poll delivers forwarded frames) until `done` holds or `TIMEOUT`; whether it held.
fn run_reactor_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = time::now() + TIMEOUT;
    reactor::block_on(poll_fn(|cx| {
        if done() {
            Poll::Ready(true)
        } else if time::now() >= deadline {
            Poll::Ready(false)
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }))
}

fn inet_checksum(data: &[u8]) -> u16 {
    let mut s: u32 = data.chunks(2).map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]))).sum();
    while s > 0xffff {
        s = (s & 0xffff) + (s >> 16);
    }
    !(s as u16)
}

/// A TCP SYN from the gateway (10.0.2.2:`sport`) to us on `dport`, with valid IPv4 and TCP checksums (smoltcp checks
/// both).
fn syn_frame(our_mac: [u8; 6], sport: u16, dport: u16) -> [u8; 54] {
    tcp_syn((GATEWAY_MAC, GATEWAY_IP, sport), (our_mac, OUR_IP, dport))
}

/// A TCP SYN from `(mac, ip, port)` to `(mac, ip, port)`, with valid IPv4 and TCP checksums.
fn tcp_syn(from: ([u8; 6], [u8; 4], u16), to: ([u8; 6], [u8; 4], u16)) -> [u8; 54] {
    let ((src_mac, src_ip, sport), (dst_mac, dst_ip, dport)) = (from, to);
    let mut f = [0u8; 54];
    f[0..6].copy_from_slice(&dst_mac);
    f[6..12].copy_from_slice(&src_mac);
    f[12..14].copy_from_slice(&[0x08, 0x00]);
    let ip = &mut f[14..34];
    ip.copy_from_slice(&[0x45, 0, 0, 40, 0, 1, 0x40, 0, 64, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    ip[12..16].copy_from_slice(&src_ip);
    ip[16..20].copy_from_slice(&dst_ip);
    let c = inet_checksum(ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    let mut tcp = [0u8; 20];
    tcp[0..2].copy_from_slice(&sport.to_be_bytes());
    tcp[2..4].copy_from_slice(&dport.to_be_bytes());
    tcp[4..8].copy_from_slice(&1000u32.to_be_bytes());
    tcp[12] = 5 << 4;
    tcp[13] = 0x02;
    tcp[14..16].copy_from_slice(&65535u16.to_be_bytes());
    let mut pseudo = [0u8; 32];
    pseudo[0..4].copy_from_slice(&src_ip);
    pseudo[4..8].copy_from_slice(&dst_ip);
    pseudo[9] = 6;
    pseudo[10..12].copy_from_slice(&20u16.to_be_bytes());
    pseudo[12..32].copy_from_slice(&tcp);
    let c = inet_checksum(&pseudo);
    tcp[16..18].copy_from_slice(&c.to_be_bytes());
    f[34..54].copy_from_slice(&tcp);
    f
}

// ---------------------------------------------------------------------------------------------------------------------
// A frame forwarded to another core's stack

/// The client port of the synthetic SYN.
const SYN_PORT: u16 = 40001;
/// Set by the AP's transmit tap once its stack answered the forwarded SYN with a SYN-ACK to `SYN_PORT`.
static SYN_ACK_SENT: AtomicBool = AtomicBool::new(false);

fn syn_ack_tap(dir: Dir, f: &[u8]) {
    let tcp = f.get(34..54);
    if dir == Dir::Tx
        && f.get(12..14) == Some(&[0x08, 0x00])
        && f.get(23) == Some(&6)
        && let Some(tcp) = tcp
        && tcp[0..2] == ECHO_PORT.to_be_bytes()
        && tcp[2..4] == SYN_PORT.to_be_bytes()
        && tcp[13] & 0x12 == 0x12
    {
        SYN_ACK_SENT.store(true, Ordering::Relaxed);
    }
}

/// On the AP: the device, a stack with the echo server and the transmit tap, as its device poll. Returns the MAC (low
/// 48 bits), or `u64::MAX` on failure.
fn serve_echo_here(_: usize) -> u64 {
    let Ok(net) = virtio_net::init() else { return u64::MAX };
    let mac = net.mac();
    let Ok(mut stack) = Stack::new(net, NetConfig::SLIRP) else { return u64::MAX };
    stack.device().tap = Some(syn_ack_tap);
    let Ok(echo) = Echo::new(&mut stack) else { return u64::MAX };
    if reactor::set_device_poll(reactor::DeviceSlot::Net, alloc::boxed::Box::new(Served { stack, app: echo })).is_err()
    {
        return u64::MAX;
    }
    let mut word = [0u8; 8];
    word[..6].copy_from_slice(&mac);
    u64::from_le_bytes(word)
}

/// On the AP: removes and drops its device poll (the stack, then the device: reset). 1 if there was one.
fn stop_serving_here(_: usize) -> u64 {
    reactor::take_device_poll(reactor::DeviceSlot::Net).map(drop).is_ok() as u64
}

/// A SYN built on the BSP and forwarded (zero copy, `forward`) to an AP whose stack listens on port 7 reaches that
/// stack through its inbox, and the stack answers it with a SYN-ACK on its own queue: the steering path from one core's
/// receive to another core's smoltcp. The frame's buffer stays the BSP's and comes back to its pool.
#[test_case]
fn a_frame_forwarded_to_another_core_is_answered_by_its_stack() {
    let owner = cpu_count() - 1;
    assert!(owner > 0, "needs an AP");
    SYN_ACK_SENT.store(false, Ordering::Relaxed);
    let mac = run_on(owner, serve_echo_here, 0).expect("run_on");
    assert_ne!(mac, u64::MAX, "the AP could not start its stack");
    let mac: [u8; 6] = mac.to_le_bytes()[..6].try_into().unwrap();
    let base = packets_in_use();
    let before = (stats(0), stats(owner));
    let frame = RxFrame::copy_of(&syn_frame(mac, SYN_PORT, ECHO_PORT)).expect("a packet buffer");
    assert_eq!(frame.buf().owner(), 0);
    assert!(forward(owner, frame), "the ring to the AP had no room");
    let answered = eventually(|| SYN_ACK_SENT.load(Ordering::Relaxed));
    let after = (stats(0), stats(owner));
    let stopped = run_on(owner, stop_serving_here, 0);
    assert!(answered, "no SYN-ACK from the AP's stack ({before:?} -> {after:?})");
    assert_eq!(stopped, Ok(1));
    assert_eq!(after.0.out, before.0.out + 1, "the BSP's sent count");
    assert_eq!(after.1.in_taken, before.1.in_taken + 1, "the AP's inbox did not take it");
    assert_eq!((after.1.in_dropped, after.0.out_dropped), (before.1.in_dropped, before.0.out_dropped));
    assert!(eventually(|| packets_in_use() == base), "the forwarded buffer did not come back to the BSP's pool");
}

// ---------------------------------------------------------------------------------------------------------------------
// Full ring, no stack

/// With no reactor reading the mesh, frames forwarded to an AP fill half its ring (the half `reactor::notify` may use;
/// the rest is for answers); the next one is refused at once, dropped and counted, and its buffer is back in the pool
/// right away (no waiting). Once the mesh is read again, the AP, which runs no stack, drops every frame it got and
/// their buffers come back too.
#[test_case]
fn a_frame_for_a_full_ring_is_dropped_at_once_and_a_core_without_a_stack_frees_what_it_gets() {
    let target = 1;
    let base = packets_in_use();
    let before = (stats(0), stats(target));
    let detached = reactor::detach_mesh();
    let mut sent = 0;
    let refused = loop {
        let frame = RxFrame::copy_of(&[0xAB; 60]).expect("a packet buffer");
        if !forward(target, frame) {
            break sent;
        }
        sent += 1;
        assert!(sent <= RING_CAPACITY, "a full ring took more frames");
    };
    let held = packets_in_use();
    let mid = (stats(0), stats(target));
    drop(detached);
    // The AP may have gone to sleep while its mesh was detached, with the frames already in its ring and no doorbell to
    // come (they were rung while detached): a no-op call wakes it for a pass that reads them (under TCG it otherwise
    // sleeps past the timeout; test-engineer).
    assert_eq!(run_on(target, |_| 0, 0), Ok(0));
    assert_eq!(refused, RING_CAPACITY / 2, "frames that fit before the refusal");
    assert_eq!(mid.0.out, before.0.out + sent as u64);
    assert_eq!(mid.0.out_dropped, before.0.out_dropped + 1, "the refused frame was not counted");
    assert_eq!(held, base + sent, "the refused frame's buffer is not back (or others are)");
    assert!(
        eventually(|| stats(target).in_dropped == before.1.in_dropped + sent as u64),
        "the AP dropped {} of {sent} frames",
        stats(target).in_dropped - before.1.in_dropped
    );
    assert_eq!(stats(target).in_taken, before.1.in_taken, "an AP without a stack queued frames");
    assert!(eventually(|| packets_in_use() == base), "dropped frames did not come back to the pool");
}

// ---------------------------------------------------------------------------------------------------------------------
// The inbox

/// On an AP: forwards `n` 60-byte frames to core 0, frame `i` filled with byte `i`; returns how many were sent.
fn send_to_bsp(n: usize) -> u64 {
    let mut sent = 0;
    for i in 0..n {
        let Ok(frame) = RxFrame::copy_of(&[i as u8; 60]) else { break };
        sent += u64::from(forward(0, frame));
    }
    sent
}

/// The first device on a core registers its inbox (a second registration is refused while it lives); frames
/// forwarded to the core wait there in order until the device's `receive` hands them out (before its own queue's),
/// counted as forwarded in; a full inbox drops the next frame and counts it; dropping the device frees what is still
/// waiting (the sender's pool gets every buffer back).
#[test_case]
fn the_inbox_hands_out_forwarded_frames_in_order_drops_beyond_its_room_and_frees_the_rest() {
    let sender = 1;
    let mut dev = NetDevice::new(virtio_net::init().expect("virtio-net"));
    assert_eq!(dev.forwarded_waiting(), Some(0));
    assert!(Inbox::register().is_none(), "a second inbox was registered on the core");
    let sender_base = packets_in_use_on(sender);
    let before = stats(0);
    assert_eq!(run_on(sender, send_to_bsp, INBOX_LEN), Ok(INBOX_LEN as u64), "the ring took fewer frames");
    assert!(run_reactor_until(|| dev.forwarded_waiting() == Some(INBOX_LEN)), "{:?}", dev.forwarded_waiting());
    assert_eq!(run_on(sender, send_to_bsp, 1), Ok(1));
    assert!(run_reactor_until(|| stats(0).in_dropped == before.in_dropped + 1), "the full inbox took a frame");
    assert_eq!(stats(0).in_taken, before.in_taken + INBOX_LEN as u64);
    assert_eq!(dev.forwarded_waiting(), Some(INBOX_LEN));
    for i in 0..3u8 {
        let (rx, _tx) = dev.receive(now()).expect("no forwarded frame handed out");
        rx.consume(|f| assert_eq!(f, &[i; 60], "frame {i} out of order"));
    }
    assert_eq!(dev.stats().rx_forwarded_in, 3);
    assert_eq!(dev.stats().rx_frames, 3);
    assert_eq!(dev.forwarded_waiting(), Some(INBOX_LEN - 3));
    drop(dev);
    let again = Inbox::register().expect("the dropped device left its inbox registered");
    // SAFETY: registered just above on this core, unregistered once, no reference to it.
    unsafe { super::unregister(again) };
    let deadline = time::now() + TIMEOUT;
    while packets_in_use_on(sender) != sender_base {
        assert!(time::now() < deadline, "frames left in the inbox were not freed");
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Steering on the device's receive path

/// slirp's closed port the connects go to (it resets them).
const CLOSED_PORT: u16 = 1;

/// The first local port from `from` whose connection to 10.0.2.2:`CLOSED_PORT` is owned (`pred`) as wanted.
fn local_port(from: u16, cores: usize, pred: impl Fn(usize) -> bool) -> (u16, usize) {
    (from..u16::MAX)
        .map(|p| (p, steer::owner(steer::flow_hash((GATEWAY_IP, CLOSED_PORT), (OUR_IP, p)), cores)))
        .find(|&(_, o)| pred(o))
        .expect("no such port")
}

/// Connects from `port` to 10.0.2.2:`CLOSED_PORT` and polls until the socket closes or `TIMEOUT`; the final state.
fn connect_and_wait(stack: &mut Stack, port: u16, until_closed: bool) -> tcp::State {
    let handle = stack.tcp_socket().expect("socket");
    stack.with_context_and_sockets(|cx, sockets| {
        let gateway = IpAddress::Ipv4(Ipv4Address::from_octets(GATEWAY_IP));
        sockets.get_mut::<tcp::Socket>(handle).connect(cx, (gateway, CLOSED_PORT), port).expect("connect");
    });
    let deadline = time::now() + if until_closed { TIMEOUT } else { Duration::from_millis(1500) };
    while time::now() < deadline {
        stack.poll(&mut NoApp);
        if stack.sockets().get::<tcp::Socket>(handle).state() == tcp::State::Closed {
            break;
        }
    }
    let state = stack.sockets().get::<tcp::Socket>(handle).state();
    stack.with_sockets(|sockets| sockets.get_mut::<tcp::Socket>(handle).abort());
    state
}

/// The BSP's device steers as core 0 of every core: slirp's ARP reply (to smoltcp's request for the gateway) is
/// delivered here and copied to every other core; the reset slirp sends for a connection another core owns goes to
/// that core (which runs no stack and drops it), so the local socket never sees it and stays in SYN-SENT; the reset of
/// a connection this core owns is delivered here and closes the socket.
#[test_case]
fn the_device_steers_tcp_to_its_owner_and_arp_replies_to_every_core() {
    let cores = cpu_count();
    assert!(cores >= 2 && get_cpu_id() == 0);
    let mut stack = Stack::new(virtio_net::init().expect("virtio-net"), NetConfig::SLIRP).expect("stack");
    stack.device().set_steering(0, cores);
    let before: alloc::vec::Vec<_> = (0..cores).map(stats).collect();
    let (away, owner) = local_port(49152, cores, |o| o != 0);
    let away_state = connect_and_wait(&mut stack, away, false);
    let mid: alloc::vec::Vec<_> = (0..cores).map(stats).collect();
    let (home, _) = local_port(away + 1, cores, |o| o == 0);
    let home_state = connect_and_wait(&mut stack, home, true);
    let phy = stack.device().stats();
    drop(stack);
    assert_eq!(away_state, tcp::State::SynSent, "a reset owned by core {owner} reached core 0's socket");
    assert!(mid[owner].in_dropped > before[owner].in_dropped, "core {owner} got no reset: {before:?} -> {mid:?}");
    for c in 1..cores {
        // The ARP reply's copy (and, on the owner, the resets) reached every other core, which dropped them.
        assert!(mid[c].in_dropped > before[c].in_dropped, "core {c} got no copy of the ARP reply");
        assert_eq!(mid[c].in_taken, before[c].in_taken, "core {c} queued a frame without a stack");
    }
    assert!(mid[0].out >= before[0].out + cores as u64, "{before:?} -> {mid:?}");
    assert_eq!(home_state, tcp::State::Closed, "the reset of a connection core 0 owns did not close it");
    assert!(phy.rx_steered_out >= 1 && phy.rx_forwarded_in == 0, "{phy:?}");
    // ARP copies are counted apart from TCP steering (the e2e tap check reads `rx_steered_out` alone).
    let copies = (cores - 1) as u64;
    assert!(phy.rx_copies_out >= copies && phy.rx_copies_out.is_multiple_of(copies), "{phy:?}");
    assert_eq!(phy.rx_steered_out + phy.rx_copies_out, stats(0).out - before[0].out, "{phy:?}");
    assert_eq!(stats(0).out_dropped, before[0].out_dropped);
}

/// Steering counters are per core and readable from any core; a core index out of range reads zeros.
#[test_case]
fn stats_of_a_core_that_does_not_exist_are_zero() {
    assert_eq!(stats(usize::MAX), super::ForwardStats::default());
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): several cores forwarding to one at once

static ARRIVED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// On every AP at once (`run_on_all`): waits until every AP got here (so their sends collide), then forwards `n`
/// 60-byte frames to core 0, frame `i` tagged `[cpu, i]`. Returns how many were sent (0 on the BSP, which only waits).
fn send_tagged_to_bsp(n: usize) -> u64 {
    let me = get_cpu_id();
    if me == 0 {
        return 0;
    }
    ARRIVED.fetch_add(1, Ordering::AcqRel);
    let deadline = time::now() + TIMEOUT;
    while ARRIVED.load(Ordering::Acquire) < cpu_count() - 1 {
        if time::now() >= deadline {
            return u64::MAX;
        }
        core::hint::spin_loop();
    }
    let mut sent = 0;
    for i in 0..n {
        let mut f = [0u8; 60];
        f[0] = me as u8;
        f[1] = i as u8;
        let Ok(frame) = RxFrame::copy_of(&f) else { break };
        sent += u64::from(forward(0, frame));
    }
    sent
}

/// Every AP forwards to the boot CPU at the same moment: the boot CPU's inbox gets every frame, each sender's frames in
/// the order sent, every sender takes part, and the counters on both sides add up.
#[test_case]
fn frames_from_several_cores_at_once_all_reach_the_owner_in_per_sender_order() {
    let senders = cpu_count() - 1;
    assert!(senders >= 2, "needs at least two APs to collide");
    let per = INBOX_LEN / senders;
    let total = per * senders;
    let mut dev = NetDevice::new(virtio_net::init().expect("virtio-net"));
    let before: alloc::vec::Vec<_> = (0..=senders).map(stats).collect();
    ARRIVED.store(0, Ordering::Release);
    let mut sent = alloc::vec![0u64; senders + 1];
    crate::run_on_all(send_tagged_to_bsp, per, |cpu, n| sent[cpu] = n).expect("run_on_all");
    for (cpu, &n) in sent.iter().enumerate().skip(1) {
        assert_eq!(n, per as u64, "CPU {cpu} sent {n} of {per} (u64::MAX: the barrier timed out)");
    }
    assert!(run_reactor_until(|| dev.forwarded_waiting() == Some(total)), "{:?} of {total}", dev.forwarded_waiting());
    let mut next = alloc::vec![0usize; senders + 1];
    for k in 0..total {
        let (rx, _tx) = dev.receive(now()).expect("a forwarded frame missing");
        rx.consume(|f| {
            let (cpu, i) = (usize::from(f[0]), usize::from(f[1]));
            assert!((1..=senders).contains(&cpu), "frame {k} from CPU {cpu}");
            assert_eq!(i, next[cpu], "CPU {cpu}'s frames out of order");
            next[cpu] += 1;
        });
    }
    assert!(next.iter().skip(1).all(|&n| n == per), "per sender: {next:?}");
    assert_eq!(dev.stats().rx_forwarded_in, total as u64);
    assert_eq!(dev.forwarded_waiting(), Some(0));
    let after: alloc::vec::Vec<_> = (0..=senders).map(stats).collect();
    assert_eq!(after[0].in_taken, before[0].in_taken + total as u64);
    assert_eq!(after[0].in_dropped, before[0].in_dropped);
    for cpu in 1..=senders {
        assert_eq!(after[cpu].out, before[cpu].out + per as u64, "CPU {cpu}'s sent count");
        assert_eq!(after[cpu].out_dropped, before[cpu].out_dropped, "CPU {cpu} dropped");
    }
    drop(dev);
}

/// `Stack::with_pair` refuses a pair that is not the calling core's (pair `i` serves core `i` with several serving
/// cores) and hands it back, so it goes back into its device instead of leaking.
#[test_case]
fn a_pair_for_another_core_is_refused_and_handed_back() {
    assert!(cpu_count() >= 2 && get_cpu_id() == 0);
    let mut net = virtio_net::init().expect("virtio-net");
    let pair = net.take_pair(0).expect("pair 0");
    let job = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Some(pair)));
    let code = run_on(1, try_pair_here, job as usize);
    // SAFETY: from `Box::into_raw` above; the call ended (or never ran), and only borrowed it.
    let back = unsafe { alloc::boxed::Box::from_raw(job) };
    assert_eq!(code, Ok(1), "CPU 1 did not refuse pair 0 with WrongCore (2: other error, 3: accepted)");
    let pair = back.expect("the refused pair did not come back");
    assert!(net.return_pair(pair).is_ok(), "the pair is not its device's");
    assert_eq!(net.pairs_out(), 0);
}

/// On CPU 1: offers the job's pair to `Stack::with_pair` as one of two serving cores; 1 if refused with `WrongCore`
/// (the pair put back into the job), 2 for another refusal, 3 if accepted.
fn try_pair_here(job: usize) -> u64 {
    // SAFETY: `job` is the test's `Box` of the pair, which it touches again only after this call ended.
    let job = unsafe { &mut *(job as *mut Option<virtio_net::QueuePair>) };
    let Some(pair) = job.take() else { return 2 };
    match Stack::with_pair(pair, GATEWAY_MAC, NetConfig::SLIRP, 2) {
        Ok(_stack) => 3,
        Err(refused) => {
            let wrong_core = matches!(refused.error, crate::net::StackError::WrongCore { pair: 0, core: 1 });
            *job = Some(*refused.pair);
            if wrong_core { 1 } else { 2 }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Budgets and back-pressure on the device's receive path

/// Takes every transmit descriptor of `dev` with frames slirp ignores (queued, not published): `receive` then refuses.
fn fill_tx(dev: &mut NetDevice) {
    let mac = dev.mac();
    for i in 0..usize::from(dev.queues().sizes().1) {
        let mut f = TxFrame::new(60).expect("no transmit buffer");
        f.frame_mut()[..6].fill(0xff);
        f.frame_mut()[6..12].copy_from_slice(&mac);
        // An ethertype slirp ignores.
        f.frame_mut()[12..14].copy_from_slice(&[0x88, 0xB5]);
        f.frame_mut()[14..18].copy_from_slice(&(i as u32).to_be_bytes());
        dev.queues().send(f).map_err(|e| e.error).expect("send below the queue size");
    }
}

/// While the transmit ring is full, `receive` takes nothing (no room for a reply): frames forwarded here wait in the
/// inbox, which drops (and counts) what does not fit; once the ring drained, the waiting frames come out in order.
#[test_case]
fn with_the_transmit_ring_full_forwarded_frames_wait_and_a_full_inbox_drops_the_excess() {
    let sender = 1;
    let mut dev = NetDevice::new(virtio_net::init().expect("virtio-net"));
    let sender_base = packets_in_use_on(sender);
    fill_tx(&mut dev);
    let before = stats(0);
    let held = dev.stats().rx_held;
    assert_eq!(run_on(sender, send_to_bsp, INBOX_LEN), Ok(INBOX_LEN as u64));
    assert!(run_reactor_until(|| dev.forwarded_waiting() == Some(INBOX_LEN)), "{:?}", dev.forwarded_waiting());
    assert!(dev.receive(now()).is_none(), "a frame handed out with the transmit ring full");
    assert_eq!(dev.stats().rx_held, held + 1);
    assert_eq!(dev.forwarded_waiting(), Some(INBOX_LEN), "the refused receive took a frame out of the inbox");
    assert_eq!(run_on(sender, send_to_bsp, 2), Ok(2));
    assert!(run_reactor_until(|| stats(0).in_dropped == before.in_dropped + 2), "the full inbox took frames");
    assert_eq!(stats(0).in_taken, before.in_taken + INBOX_LEN as u64);
    // Publish: the device completes the frames and room comes back.
    dev.flush();
    dev.queues().flush().expect("flush");
    assert!(eventually(|| dev.transmit(now()).is_some()), "the transmit ring never drained");
    for i in 0..INBOX_LEN {
        let (rx, _tx) = dev.receive(now()).expect("a waiting frame was not handed out");
        rx.consume(|f| assert_eq!(f, &[i as u8; 60], "frame {i} out of order"));
    }
    assert_eq!(dev.forwarded_waiting(), Some(0));
    assert_eq!(dev.stats().rx_forwarded_in, INBOX_LEN as u64);
    assert_eq!(dev.error(), None);
    drop(dev);
    assert!(eventually(|| packets_in_use_on(sender) == sender_base), "forwarded buffers did not go back to the sender");
}

/// One `receive` forwards at most `FORWARD_BUDGET` of its own queue's frames to other cores, then returns (the
/// reactor's other inputs get their turn); the frames left in the queue are forwarded by the next passes (`flush`
/// starts a new budget), none lost.
#[test_case]
fn a_pass_forwards_at_most_its_budget_and_the_next_passes_forward_the_rest() {
    let cores = cpu_count();
    assert!(cores >= 2 && get_cpu_id() == 0);
    let mut dev = NetDevice::new(virtio_net::init().expect("virtio-net"));
    let mac = dev.mac();
    // slirp learns our MAC from the request (then it answers our SYNs without asking).
    dev.announce(OUR_IP, GATEWAY_IP).expect("announce");
    assert!(
        eventually(|| {
            while dev.receive(now()).is_some() {}
            dev.arp_reply().is_some()
        }),
        "no ARP reply"
    );
    dev.flush();
    dev.set_steering(0, cores);
    // SYNs to slirp's closed port from local ports that other cores own: slirp resets each, and every reset arrives
    // on this core's queue for another core.
    let n = FORWARD_BUDGET + 40;
    let mut port = 49152;
    for _ in 0..n {
        (port, _) = local_port(port + 1, cores, |o| o != 0);
        let syn = tcp_syn((mac, OUR_IP, port), (GATEWAY_MAC, GATEWAY_IP, CLOSED_PORT));
        let mut f = TxFrame::new(syn.len()).expect("no transmit buffer");
        f.frame_mut().copy_from_slice(&syn);
        dev.queues().send(f).map_err(|e| e.error).expect("send");
    }
    dev.queues().flush().expect("flush");
    let before = dev.stats().rx_steered_out;
    // Let slirp answer them all (it answers within microseconds under KVM; generous for TCG).
    let settle = time::now() + Duration::from_millis(500);
    while time::now() < settle {
        core::hint::spin_loop();
    }
    assert!(dev.receive(now()).is_none(), "a reset owned by another core was handed to this core's stack");
    assert_eq!(dev.stats().rx_steered_out - before, FORWARD_BUDGET as u64, "the first pass did not stop at the budget");
    // Next passes: each forwards at most the budget, until every reset went.
    let mut passes = 1;
    let done = eventually(|| {
        dev.flush();
        let pass_start = dev.stats().rx_steered_out;
        assert!(dev.receive(now()).is_none());
        passes += 1;
        assert!(
            dev.stats().rx_steered_out - pass_start <= FORWARD_BUDGET as u64,
            "a pass forwarded more than its budget"
        );
        dev.stats().rx_steered_out - before >= n as u64
    });
    assert!(done, "{} of {n} resets forwarded", dev.stats().rx_steered_out - before);
    assert_eq!(dev.stats().rx_steered_out - before, n as u64, "more frames forwarded than resets sent");
    assert!(passes >= 2);
    assert_eq!(dev.error(), None);
}
