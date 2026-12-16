//! In-QEMU tests of the virtio-net driver against QEMU's `virtio-net-pci,disable-legacy=on` on user networking (slirp:
//! the guest is 10.0.2.15, the gateway 10.0.2.2 answers ARP from 52:55:0a:00:02:02). Every test brings the device up
//! with `init` and drops it (reset, every buffer back to the pool) before it ends, so tests share no driver state.
//! Frames the tests do not expect (IPv6 router advertisements and the like) are skipped, never asserted on.

use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicU16, Ordering};

use virtio_core::{feature, net::net_feature, status};

use super::{MacDisplay, NetError, QUEUE_SIZE, QueuePair, RxFrame, TxFrame, VirtioNet, init, map_structure, transport};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    dma::{self, SizeClass},
    run_on,
    time::{self, Duration},
};
use pci_crate::virtio_cfg;
use virtio_core::net::{MAX_FRAME, MIN_FRAME, NET_HDR_LEN};
use virtio_core::queue::{RingLayout, UsedError};

// Compile-time: the hot-path handles move between cores (`Send`); `QueuePair` has one owner at a time (not `Sync`).
const fn assert_send<T: Send>() {}
const _: () = {
    assert_send::<QueuePair>();
    assert_send::<VirtioNet>();
    assert_send::<RxFrame>();
    assert_send::<TxFrame>();
};
/// Resolves only if exactly one impl applies: a `Sync` type gets a second one and the call below is ambiguous (the
/// `static_assertions::assert_not_impl_any!` trick, without the crate).
trait AmbiguousIfSync<A> {
    fn check() {}
}
impl<T: ?Sized> AmbiguousIfSync<()> for T {}
#[allow(dead_code, reason = "only names the second impl")]
struct IsSync;
impl<T: ?Sized + Sync> AmbiguousIfSync<IsSync> for T {}
const _: fn() = || <QueuePair as AmbiguousIfSync<_>>::check();

const OUR_IP: [u8; 4] = [10, 0, 2, 15];
const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
const BROADCAST: [u8; 6] = [0xff; 6];
/// Bytes of an ARP request or reply over Ethernet (before padding).
const ARP_LEN: usize = 42;
/// An ethertype slirp ignores (IEEE local experimental): frames nobody answers.
const ETHERTYPE_JUNK: [u8; 2] = [0x88, 0xB5];
/// Generous for TCG (slirp answers in well under a millisecond under KVM).
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

fn up() -> VirtioNet {
    init().unwrap_or_else(|e| panic!("virtio-net init failed: {e:?}"))
}

/// Writes an ARP request "who has `target`? tell 10.0.2.15" from `mac` to broadcast.
fn arp_request(frame: &mut [u8], mac: [u8; 6], target: [u8; 4]) {
    frame[..6].copy_from_slice(&BROADCAST);
    frame[6..12].copy_from_slice(&mac);
    frame[12..14].copy_from_slice(&[0x08, 0x06]);
    frame[14..22].copy_from_slice(&[0, 1, 0x08, 0x00, 6, 4, 0, 1]); // Ethernet, IPv4, 6, 4, request
    frame[22..28].copy_from_slice(&mac);
    frame[28..32].copy_from_slice(&OUR_IP);
    frame[32..38].fill(0);
    frame[38..42].copy_from_slice(&target);
}

fn send_arp_request(net: &mut VirtioNet) {
    let mac = net.mac();
    let mut tx = TxFrame::new(ARP_LEN).expect("no transmit buffer");
    arp_request(tx.frame_mut(), mac, GATEWAY_IP);
    net.queues().send(tx).map_err(|e| e.error).expect("send failed");
}

/// Fields of an ARP packet: (eth dst, eth src, op, sha, spa, tha, tpa), or `None` if `f` is not ARP over Ethernet/IPv4.
type Arp = ([u8; 6], [u8; 6], u16, [u8; 6], [u8; 4], [u8; 6], [u8; 4]);

fn parse_arp(f: &[u8]) -> Option<Arp> {
    if f.len() < ARP_LEN || f[12..14] != [0x08, 0x06] || f[14..20] != [0, 1, 0x08, 0x00, 6, 4] {
        return None;
    }
    let a = |r: core::ops::Range<usize>| -> [u8; 6] { f[r].try_into().unwrap_or([0; 6]) };
    let ip = |r: core::ops::Range<usize>| -> [u8; 4] { f[r].try_into().unwrap_or([0; 4]) };
    Some((a(0..6), a(6..12), u16::from_be_bytes([f[20], f[21]]), a(22..28), ip(28..32), a(32..38), ip(38..42)))
}

/// Whether `f` is the gateway's ARP reply to us, checking every field.
fn is_gateway_reply(f: &[u8], mac: [u8; 6]) -> bool {
    parse_arp(f) == Some((mac, GATEWAY_MAC, 2, GATEWAY_MAC, GATEWAY_IP, mac, OUR_IP))
}

/// Receives until `want` gateway replies arrived or the timeout passed; returns (replies, other frames). Every frame
/// is dropped (returned to the pool) after it is checked.
fn wait_for_replies(net: &mut VirtioNet, want: usize) -> (usize, usize) {
    let mac = net.mac();
    let deadline = time::now() + REPLY_TIMEOUT;
    let (mut replies, mut other) = (0, 0);
    while replies < want && time::now() < deadline {
        match net.queues().receive().expect("receive failed") {
            Some(frame) if is_gateway_reply(frame.frame(), mac) => replies += 1,
            Some(_) => other += 1,
            None => core::hint::spin_loop(),
        }
    }
    (replies, other)
}

/// This core's packet buffers in use (carved, minus free), after taking back remote frees (another test may have
/// dropped one of this core's buffers elsewhere).
fn packets_in_use() -> usize {
    dma::reclaim(SizeClass::Packet);
    let s = dma::stats(SizeClass::Packet).expect("dma pools up");
    assert!(s.remote_empty, "remote frees pending: counts would be off");
    s.carved - s.free_local
}

#[test_case]
fn arp_request_for_the_gateway_gets_the_correct_reply() {
    let mut net = up();
    let mac = net.mac();
    send_arp_request(&mut net);
    net.queues().flush().expect("flush failed");
    let deadline = time::now() + REPLY_TIMEOUT;
    let mut skipped = 0;
    let reply = loop {
        assert!(time::now() < deadline, "no ARP reply from 10.0.2.2 ({skipped} other frames)");
        match net.queues().receive().expect("receive failed") {
            Some(f) if parse_arp(f.frame()).is_some_and(|a| a.2 == 2) => break f,
            Some(_) => skipped += 1,
            None => core::hint::spin_loop(),
        }
    };
    let (dst, src, op, sha, spa, tha, tpa) = parse_arp(reply.frame()).unwrap();
    assert_eq!(op, 2, "not a reply");
    assert_eq!((dst, src), (mac, GATEWAY_MAC), "Ethernet addresses");
    assert_eq!((sha, spa), (GATEWAY_MAC, GATEWAY_IP), "sender");
    assert_eq!((tha, tpa), (mac, OUR_IP), "target");
    assert!(reply.len() >= ARP_LEN && reply.len() <= MAX_FRAME);
    let stats = net.queues().stats();
    assert_eq!(stats.tx_frames, 1);
    assert!(stats.rx_frames >= 1 && stats.rx_dropped == 0);
    crate::s_println!("virtio-net: ARP reply from {} after skipping {skipped} frames", MacDisplay(sha));
}

#[test_case]
fn mac_is_nonzero_unicast_and_matches_the_device_configuration() {
    let net = up();
    let mac = net.mac();
    assert_ne!(mac, [0; 6]);
    assert_eq!(mac[0] & 1, 0, "multicast MAC {}", MacDisplay(mac));
    // Read again, straight from the device-specific configuration structure.
    let (bar, cap) = map_structure(net.pci(), virtio_cfg::DEVICE, 6).expect("device config");
    let again: [u8; 6] = core::array::from_fn(|i| bar.read_u8(u64::from(cap.offset) + i as u64));
    assert_eq!(again, mac);
    drop(net);
    assert_eq!(up().mac(), mac, "MAC changed across a reset");
}

#[test_case]
fn features_are_exactly_version_1_mac_and_status_and_the_device_is_running() {
    let net = up();
    assert_eq!(net.features(), feature::VERSION_1 | net_feature::MAC | net_feature::STATUS);
    let running = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK;
    assert_eq!(net.device_status(), running);
    assert!(!net.needs_reset());
    assert_eq!(net.link_up(), Some(Ok(true)), "link down");
}

/// Asking for a pair per core on the test VM's NIC (QEMU's default `mq=off`: `CTRL_VQ` offered, `MQ` not) gives one
/// pair and the single-queue feature set: the control queue alone is not taken, and no control command is sent.
#[test_case]
fn several_pairs_wanted_without_mq_offered_gives_one_pair_and_the_same_features() {
    let net = super::init_multi(cpu_count() as u16).expect("init_multi");
    assert_eq!(net.features(), feature::VERSION_1 | net_feature::MAC | net_feature::STATUS);
    assert_eq!(net.features() & (net_feature::CTRL_VQ | net_feature::MQ), 0);
    assert_eq!((net.pairs(), net.max_pairs(), net.mq_status()), (1, 1, super::MqStatus::NotUsed));
    let running = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK;
    assert_eq!(net.device_status(), running);
}

/// A pair taken out comes back only once and only to its slot; pairs past the active ones do not exist; the device's
/// pair 0 accessor works again once the pair is back, and a device dropped with every pair back frees its buffers.
#[test_case]
fn pairs_are_taken_once_and_given_back_once() {
    let base = packets_in_use();
    let mut net = up();
    assert_eq!(net.pairs_out(), 0);
    assert!(net.take_pair(1).is_none(), "a pair past the active ones");
    let pair = net.take_pair(0).expect("pair 0");
    assert_eq!(pair.index(), 0);
    assert_eq!(pair.rx_posted(), usize::from(QUEUE_SIZE), "pair 0's receive buffers were not posted at init");
    assert!(net.take_pair(0).is_none(), "pair 0 taken twice");
    assert_eq!(net.pairs_out(), 1);
    assert!(net.return_pair(pair).is_ok());
    assert_eq!(net.pairs_out(), 0);
    let again = net.take_pair(0).expect("pair 0 again");
    net.return_pair(again).map_err(|_| ()).expect("returned twice");
    assert_eq!(net.queues().index(), 0);
    drop(net);
    assert_eq!(packets_in_use(), base, "a device with every pair back did not free its receive buffers");
}

/// A frame given up with `into_raw` comes back whole with `from_raw`; a length that does not fit its buffer is refused
/// and the buffer freed; `copy_of` refuses frames above the MTU.
#[test_case]
fn received_frames_travel_as_raw_ids_and_copies_respect_the_mtu() {
    let base = packets_in_use();
    let frame = RxFrame::copy_of(&[7; 100]).expect("copy_of");
    assert_eq!((frame.len(), frame.frame()), (100, &[7u8; 100][..]));
    let (id, len) = frame.into_raw();
    assert_eq!(packets_in_use(), base + 1);
    // SAFETY: given up just above; rebuilt once.
    let back = unsafe { RxFrame::from_raw(id, len) }.expect("a valid length");
    assert_eq!(back.frame(), &[7u8; 100][..]);
    let (id, _) = back.into_raw();
    // SAFETY: as above; the length is one past what the buffer holds after the header.
    assert!(unsafe { RxFrame::from_raw(id, 2048 - NET_HDR_LEN + 1) }.is_none());
    assert_eq!(packets_in_use(), base, "a refused rebuild kept its buffer");
    assert!(matches!(RxFrame::copy_of(&[0; MAX_FRAME + 1]), Err(NetError::FrameTooLong(n)) if n == MAX_FRAME + 1));
    assert_eq!(RxFrame::copy_of(&[1; MAX_FRAME]).map(|f| f.len()), Ok(MAX_FRAME));
    assert_eq!(packets_in_use(), base);
}

#[test_case]
fn queues_have_the_requested_size_and_the_receive_ring_starts_full() {
    let mut net = up();
    let q = net.queues();
    assert_eq!(q.sizes(), (QUEUE_SIZE, QUEUE_SIZE), "QEMU's maximum is 256");
    assert_eq!(q.rx_posted(), usize::from(QUEUE_SIZE));
    assert_eq!(q.tx_in_flight(), 0);
}

#[test_case]
fn a_second_instance_is_refused_until_the_first_is_dropped() {
    let net = up();
    assert!(matches!(init(), Err(NetError::AlreadyClaimed)));
    assert!(matches!(init(), Err(NetError::AlreadyClaimed)), "a refused init released the claim");
    drop(net);
    let again = up();
    assert!(matches!(init(), Err(NetError::AlreadyClaimed)));
    drop(again);
}

#[test_case]
fn drop_resets_the_device_and_returns_every_buffer() {
    let before = packets_in_use();
    let mut net = up();
    // Some traffic, so buffers are in flight in both directions.
    for _ in 0..4 {
        send_arp_request(&mut net);
    }
    net.queues().flush().unwrap();
    assert!(packets_in_use() >= before + usize::from(QUEUE_SIZE), "receive buffers not taken from this core");
    let pci = net.pci();
    drop(net);
    let (bar, cap) = map_structure(pci, virtio_cfg::COMMON, transport::common::LEN).unwrap();
    assert_eq!(bar.read_u8(u64::from(cap.offset) + u64::from(transport::common::DEVICE_STATUS)), 0, "not reset");
    assert_eq!(packets_in_use(), before, "buffers leaked or freed twice");
    assert_eq!(pci.command() & pci_crate::command::BUS_MASTER, 0, "bus mastering left on after the reset");
    // And the device comes back, with bus mastering on again.
    let mut net = up();
    assert_ne!(pci.command() & pci_crate::command::BUS_MASTER, 0, "bus mastering off while the device runs");
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "no reply after a re-init");
}

/// Runts are padded with zeros to 60 bytes: the buffer's tail is cleared even if it held old data, and the descriptor
/// covers header + 60 bytes. slirp then answers the padded request.
#[test_case]
fn runt_frames_are_padded_with_zeros_to_60_bytes() {
    let mut net = up();
    let mac = net.mac();
    // Dirty a buffer, free it: the pool is LIFO, so the next allocation on this core reuses it.
    let mut dirty = dma::alloc(SizeClass::Packet).unwrap();
    dirty.as_bytes_mut().fill(0xAA);
    let phys = dirty.phys();
    drop(dirty);
    let mut tx = TxFrame::new(ARP_LEN).unwrap();
    assert_eq!(tx.buf.phys(), phys, "the pool did not reuse the dirtied buffer");
    arp_request(tx.frame_mut(), mac, GATEWAY_IP);
    let virt = tx.buf.virt().as_ptr::<u8>();
    net.queues().send(tx).map_err(|e| e.error).unwrap();
    // The device only reads transmit buffers, so the CPU may read it too (raw, volatile: the handle is lent).
    // SAFETY: the buffer is lent to the device, which only reads it; 72 bytes are inside its 2 KiB.
    let bytes: [u8; NET_HDR_LEN + MIN_FRAME] = core::array::from_fn(|i| unsafe { virt.add(i).read_volatile() });
    assert!(bytes[..NET_HDR_LEN].iter().all(|&b| b == 0), "header not zeroed: {:?}", &bytes[..NET_HDR_LEN]);
    assert!(bytes[NET_HDR_LEN + ARP_LEN..].iter().all(|&b| b == 0), "padding not zeroed");
    // The descriptor for this buffer covers the padding.
    let q = net.queues();
    let size = usize::from(q.tx.ring.size());
    let desc = (0..size)
        .map(|i| {
            let p = q.tx.mem.ptr_at::<u64>(16 * i).unwrap();
            // SAFETY: descriptor `i` of the transmit table (inside its region); the device only reads descriptors.
            unsafe { (p.read_volatile(), p.cast::<u32>().add(2).read_volatile()) }
        })
        .find(|d| d.0 == phys.as_u64())
        .expect("no descriptor for the frame");
    assert_eq!(desc.1 as usize, NET_HDR_LEN + MIN_FRAME);
    q.flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "slirp did not answer the padded request");
}

#[test_case]
fn oversized_frames_are_refused_at_build_time() {
    assert!(matches!(TxFrame::new(MAX_FRAME + 1), Err(NetError::FrameTooLong(1515))));
    let tx = TxFrame::new(MAX_FRAME).expect("a full-size frame");
    assert_eq!(tx.frame().len(), MAX_FRAME);
}

/// Junk frames (an ethertype slirp ignores) to broadcast: transmit-only traffic.
fn junk(net: &mut VirtioNet, len: usize, seq: u32) -> TxFrame {
    let mut tx = TxFrame::new(len).expect("no transmit buffer");
    let f = tx.frame_mut();
    f[..6].copy_from_slice(&BROADCAST);
    f[6..12].copy_from_slice(&net.mac());
    f[12..14].copy_from_slice(&ETHERTYPE_JUNK);
    f[14..18].copy_from_slice(&seq.to_be_bytes());
    tx
}

/// With nothing published, the ring fills after `size` sends and the next one is `TxFull` with its frame back; a
/// flush lets the device complete them, after which the frame goes out.
#[test_case]
fn a_full_transmit_ring_reports_tx_full_and_recovers_after_flush() {
    let mut net = up();
    let size = usize::from(net.queues().sizes().1);
    for i in 0..size {
        let f = junk(&mut net, 60, i as u32);
        net.queues().send(f).map_err(|e| e.error).expect("send below the queue size failed");
    }
    let f = junk(&mut net, 60, 9999);
    let err = net.queues().send(f).expect_err("send into a full ring succeeded");
    assert_eq!(err.error, NetError::TxFull);
    assert_eq!(err.frame.frame()[14..18], 9999u32.to_be_bytes(), "a different frame came back");
    net.queues().flush().unwrap();
    let deadline = time::now() + REPLY_TIMEOUT;
    let mut frame = err.frame;
    loop {
        match net.queues().send(frame) {
            Ok(()) => break,
            Err(e) => {
                assert_eq!(e.error, NetError::TxFull);
                assert!(time::now() < deadline, "the device never completed the transmit ring");
                frame = e.frame;
            }
        }
    }
    net.queues().flush().unwrap();
    assert_eq!(net.queues().stats().tx_frames, size as u64 + 1);
}

/// More frames than the queue size in both directions: three times the ring in batches of 32 ARP requests, each
/// batch answered before the next. Both rings wrap; the receive ring is refilled to full the whole time.
#[test_case]
fn traffic_beyond_the_queue_size_wraps_both_rings_and_keeps_the_receive_ring_full() {
    let mut net = up();
    let size = usize::from(QUEUE_SIZE);
    const BATCH: usize = 32;
    let rounds = 3 * size / BATCH;
    let mut replies = 0;
    let mut other = 0;
    for round in 0..rounds {
        for _ in 0..BATCH {
            send_arp_request(&mut net);
        }
        net.queues().flush().unwrap();
        let (r, o) = wait_for_replies(&mut net, BATCH);
        assert_eq!(r, BATCH, "round {round}: {r} of {BATCH} replies");
        replies += r;
        other += o;
    }
    let q = net.queues();
    let stats = q.stats();
    assert_eq!(stats.tx_frames, (rounds * BATCH) as u64);
    assert!(stats.rx_frames as usize >= replies && replies == 3 * size);
    let (avail, used) = q.rx.ring.indices();
    assert!(usize::from(used) > size && usize::from(avail) > 2 * size, "the receive ring did not wrap");
    assert!(q.tx_in_flight() < size);
    // The completions so far were taken; the next empty poll refills to full.
    while q.receive().unwrap().is_some() {}
    assert_eq!(q.rx_posted(), size, "receive ring not kept full");
    assert_eq!(stats.rx_dropped + stats.rx_alloc_failures, 0);
    crate::s_println!(
        "virtio-net: {replies} replies ({other} other frames), {} rx / {} tx notifies, {} tx reclaimed",
        stats.rx_notifies,
        stats.tx_notifies,
        stats.tx_reclaimed
    );
}

fn drop_frame_here(frame: usize) -> u64 {
    // SAFETY: `frame` is the `Box<RxFrame>` leaked by the test on the BSP, passed only to this call.
    drop(unsafe { Box::from_raw(frame as *mut RxFrame) });
    get_cpu_id() as u64
}

/// A received frame dropped on another core goes back to the pool of the core whose buffer it is (the remote-free
/// stack), and the driver keeps working.
#[test_case]
fn a_frame_dropped_on_another_core_returns_to_its_owners_pool() {
    assert!(cpu_count() >= 2, "no AP to drop the frame on");
    let mut net = up();
    let mac = net.mac();
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    let deadline = time::now() + REPLY_TIMEOUT;
    let frame = loop {
        assert!(time::now() < deadline, "no ARP reply");
        match net.queues().receive().unwrap() {
            Some(f) if is_gateway_reply(f.frame(), mac) => break f,
            _ => core::hint::spin_loop(),
        }
    };
    let me = get_cpu_id();
    assert_eq!(frame.buf().owner(), me, "receive buffers come from the polling core's pool");
    assert!(dma::stats(SizeClass::Packet).unwrap().remote_empty);
    let other = (me + 1) % cpu_count();
    let ran_on = run_on(other, drop_frame_here, Box::into_raw(Box::new(frame)) as usize).expect("run_on failed");
    assert_eq!(ran_on, other as u64);
    assert!(!dma::stats(SizeClass::Packet).unwrap().remote_empty, "the buffer did not reach the remote-free stack");
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1);
}

/// Logs (does not assert) the cost per frame of transmit and of receive polls (empty and with frames waiting).
/// Meaningful in release builds under KVM. Transmit is split: "driver" times only `TxFrame::new`, `send` and `flush`
/// for a batch into an empty ring (the wait for the device to drain the previous batch is excluded), "device-bound"
/// is the wall time per frame including that wait (QEMU's transmit rate).
#[test_case]
fn measure_transmit_and_receive_cost() {
    let mut net = up();
    const BATCH: usize = 32;
    const FRAMES: usize = 4096;
    let (mut driver_ns, mut tx_full) = (0u128, 0u64);
    let wall = time::now();
    for i in 0..FRAMES / BATCH {
        let deadline = time::now() + REPLY_TIMEOUT;
        while net.queues().tx_in_flight() > 0 {
            net.queues().reclaim_tx().unwrap();
            assert!(time::now() < deadline, "the device never completed a transmit batch");
            core::hint::spin_loop();
        }
        let start = time::now();
        for j in 0..BATCH {
            let mut f = Some(junk(&mut net, 60, (i * BATCH + j) as u32));
            while let Some(frame) = f.take() {
                if let Err(e) = net.queues().send(frame) {
                    assert_eq!(e.error, NetError::TxFull);
                    tx_full += 1;
                    net.queues().flush().unwrap();
                    f = Some(e.frame);
                }
            }
        }
        net.queues().flush().unwrap();
        driver_ns += (time::now() - start).as_nanos();
    }
    let device_ns = (time::now() - wall).as_nanos() / FRAMES as u128;
    let tx_ns = driver_ns / FRAMES as u128;
    assert_eq!(tx_full, 0, "a batch of {BATCH} into an empty ring of {QUEUE_SIZE} was refused");
    let tx_notifies = net.queues().stats().tx_notifies;

    const POLLS: u128 = 10_000;
    let start = time::now();
    let mut got = 0;
    for _ in 0..POLLS {
        if net.queues().receive().unwrap().is_some() {
            got += 1;
        }
    }
    let empty_ns = (time::now() - start).as_nanos() / POLLS;

    let (mut rx_ns, mut rx_frames) = (0u128, 0u128);
    for _ in 0..8 {
        for _ in 0..BATCH {
            send_arp_request(&mut net);
        }
        net.queues().flush().unwrap();
        // Let the replies land in the ring first (measurement only, nothing is asserted on the wait).
        time::busy_wait(Duration::from_millis(2));
        let start = time::now();
        let n = net.queues().receive_batch(64, drop).unwrap();
        rx_ns += (time::now() - start).as_nanos();
        rx_frames += n as u128;
    }
    crate::s_println!(
        "virtio-net cost: tx driver {tx_ns} ns/frame, device-bound {device_ns} ns/frame ({FRAMES} frames, batches of \
         {BATCH}, {tx_notifies} notifies, {tx_full} TxFull); empty receive poll {empty_ns} ns ({got} frames seen); \
         receive {} ns/frame ({rx_frames} frames in batches)",
        rx_ns.checked_div(rx_frames).unwrap_or(0)
    );
}

/// Polls `reclaim_tx` until every transmit buffer is back (deadline).
fn drain_tx(net: &mut VirtioNet) {
    drain_pair_tx(net.queues());
}

fn drain_pair_tx(q: &mut QueuePair) {
    let deadline = time::now() + REPLY_TIMEOUT;
    while q.tx_in_flight() > 0 {
        q.reclaim_tx().expect("reclaim failed");
        assert!(time::now() < deadline, "{} transmit buffers never completed", q.tx_in_flight());
        core::hint::spin_loop();
    }
}

/// Transmit buffers come back to the pool once the device completed them: counted, and the pool's in-use count
/// returns to "receive ring only".
#[test_case]
fn completed_transmit_buffers_return_to_the_pool() {
    let before = packets_in_use();
    let mut net = up();
    const N: usize = 100;
    for i in 0..N {
        let f = junk(&mut net, 200, i as u32);
        net.queues().send(f).map_err(|e| e.error).unwrap();
        if i % 25 == 24 {
            net.queues().flush().unwrap();
        }
    }
    net.queues().flush().unwrap();
    drain_tx(&mut net);
    let stats = net.queues().stats();
    assert_eq!((stats.tx_frames, stats.tx_reclaimed), (N as u64, N as u64));
    assert!(stats.tx_notifies >= 1 && stats.tx_notifies <= 4, "{} notifies for 4 flushes", stats.tx_notifies);
    assert_eq!(packets_in_use(), before + net.queues().rx_posted(), "transmit buffers leaked");
    drop(net);
    assert_eq!(packets_in_use(), before);
}

/// With this core's packet pool exhausted, the receive ring cannot be refilled: the failures are counted, the ring
/// stays partly posted (and the driver keeps working), and it is full again once buffers come back.
#[test_case]
fn receive_refill_survives_an_exhausted_pool_and_recovers() {
    let before = packets_in_use();
    let mut net = up();
    let size = usize::from(QUEUE_SIZE);
    const N: usize = 8;
    let mut requests: Vec<TxFrame> = (0..N)
        .map(|_| {
            let mut tx = TxFrame::new(ARP_LEN).unwrap();
            arp_request(tx.frame_mut(), net.mac(), GATEWAY_IP);
            tx
        })
        .collect();
    // Take every remaining packet buffer of this core.
    let mut hoard = Vec::new();
    let stop = loop {
        match dma::alloc(SizeClass::Packet) {
            Ok(buf) => hoard.push(buf),
            Err(e) => break e,
        }
    };
    assert!(matches!(stop, dma::DmaError::Exhausted | dma::DmaError::OutOfMemory), "{stop:?}");
    assert!(!hoard.is_empty());
    for tx in requests.drain(..) {
        net.queues().send(tx).map_err(|e| e.error).unwrap();
    }
    net.queues().flush().unwrap();
    // Keep every received frame: none of their buffers goes back to the pool.
    let mac = net.mac();
    let mut kept = Vec::new();
    let mut replies = 0;
    let deadline = time::now() + REPLY_TIMEOUT;
    while replies < N {
        assert!(time::now() < deadline, "{replies} of {N} replies with the pool exhausted");
        match net.queues().receive().expect("receive failed with the pool exhausted") {
            Some(f) => {
                replies += usize::from(is_gateway_reply(f.frame(), mac));
                kept.push(f);
            }
            None => core::hint::spin_loop(),
        }
    }
    // The transmitted requests' buffers came back on completion (and may have refilled the ring): take them too.
    drain_tx(&mut net);
    while let Ok(buf) = dma::alloc(SizeClass::Packet) {
        hoard.push(buf);
    }
    let q = net.queues();
    assert_eq!(q.refill_rx(), Ok(0), "a refill found a buffer in an exhausted pool");
    // One shortage counts once, however many polls run into it.
    let failures = q.stats().rx_alloc_failures;
    assert!(failures >= 1, "the shortage was not counted");
    assert_eq!(q.refill_rx(), Ok(0));
    assert_eq!(q.receive().map(|f| f.is_none()), Ok(true));
    assert_eq!(q.stats().rx_alloc_failures, failures, "a shortage counted once per poll");
    let posted = q.rx_posted();
    assert!(posted < size && posted + kept.len() >= size, "{posted} posted with {} frames held", kept.len());
    // Buffers come back: the next refill fills the ring.
    let freed = kept.len();
    drop(kept);
    drop(hoard);
    drain_tx(&mut net);
    let posted = net.queues().refill_rx().unwrap();
    assert!(posted >= freed, "refill posted {posted}, {freed} were missing");
    assert_eq!(net.queues().rx_posted(), size, "receive ring not full again");
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "no reply after recovering");
    drop(net);
    assert_eq!(packets_in_use(), before, "buffers leaked");
}

/// A device that breaks the used-ring protocol makes the queue pair return `Device` once and `Broken` for every
/// operation afterwards; dropping it resets the device and returns every buffer, and a new `init` works. The fault is
/// injected into the transmit ring while it is idle (nothing published is outstanding, so the device does not touch
/// it): `used.idx` is advanced past what was published.
#[test_case]
fn a_used_ring_protocol_violation_breaks_the_pair_until_reinit() {
    let before = packets_in_use();
    let mut net = up();
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    drain_tx(&mut net);
    let q = net.queues();
    let layout = RingLayout::new(q.tx.ring.size()).unwrap();
    let used_idx = q.tx.mem.ptr_at::<u16>(layout.used_offset() + 2).unwrap();
    // SAFETY: `used.idx` of the transmit ring, an aligned u16 inside its region; the device does not write it while
    // no transmit buffer is outstanding (checked above), and the driver accesses it only atomically.
    let used_idx = unsafe { AtomicU16::from_ptr(used_idx) };
    let idx = used_idx.load(Ordering::Acquire);
    assert_eq!(idx, q.tx.ring.indices().1, "the device's used.idx differs from what the driver consumed");
    used_idx.store(idx.wrapping_add(1), Ordering::Release);
    let err = q.reclaim_tx().unwrap_err();
    assert!(matches!(err, NetError::Device(UsedError::IndexOverrun { .. })), "{err:?}");
    assert!(q.is_broken());
    // A broken pair cannot interrupt: its core keeps polling (and sees `Broken`).
    assert!(!x86_64::instructions::interrupts::without_interrupts(|| q.arm_rx_interrupt()), "a broken pair armed");
    assert!(!q.rx_interrupt_armed() && q.rx_interrupt().is_none_or(|e| e.is_masked()), "a broken pair's queue armed");
    assert_eq!(q.reclaim_tx(), Err(NetError::Broken));
    assert_eq!(q.flush(), Err(NetError::Broken));
    assert!(matches!(q.receive(), Err(NetError::Broken)));
    assert_eq!(q.receive_batch(8, drop), Err(NetError::Broken));
    assert_eq!(q.refill_rx(), Err(NetError::Broken));
    let tx = TxFrame::new(ARP_LEN).unwrap();
    let e = q.send(tx).expect_err("send on a broken pair");
    assert_eq!(e.error, NetError::Broken);
    drop(e);
    drop(net);
    assert_eq!(packets_in_use(), before, "a broken pair leaked buffers on drop");
    let mut net = up();
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "no reply after re-init");
}

/// A received frame may outlive the device: it owns its buffer, which goes back to the pool when it is dropped.
#[test_case]
fn a_received_frame_outlives_the_device() {
    let before = packets_in_use();
    let mut net = up();
    let mac = net.mac();
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    let deadline = time::now() + REPLY_TIMEOUT;
    let frame = loop {
        assert!(time::now() < deadline, "no ARP reply");
        match net.queues().receive().unwrap() {
            Some(f) if is_gateway_reply(f.frame(), mac) => break f,
            _ => core::hint::spin_loop(),
        }
    };
    drop(net);
    assert_eq!(packets_in_use(), before + 1, "the held frame's buffer");
    assert!(is_gateway_reply(frame.frame(), mac), "the frame changed after the reset");
    drop(frame);
    assert_eq!(packets_in_use(), before);
}

/// Completions the device has put in the receive ring that the driver has not taken yet (read from `used.idx`).
fn rx_waiting(net: &mut VirtioNet) -> u16 {
    let q = net.queues();
    let layout = RingLayout::new(q.rx.ring.size()).unwrap();
    let p = q.rx.mem.ptr_at::<u16>(layout.used_offset() + 2).unwrap();
    // SAFETY: `used.idx` of the receive ring, an aligned u16 inside its region, written by the device and accessed
    // only atomically (as the queue does).
    let used = unsafe { AtomicU16::from_ptr(p) }.load(Ordering::Acquire);
    used.wrapping_sub(q.rx.ring.indices().1)
}

/// One received frame, then an empty poll: the empty poll refills the single free descriptor (the ring is full again
/// although far less than a quarter of it was used).
#[test_case]
fn an_empty_poll_refills_even_a_single_free_descriptor() {
    let mut net = up();
    let size = usize::from(QUEUE_SIZE);
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    let deadline = time::now() + REPLY_TIMEOUT;
    let mut held = Vec::new();
    while held.is_empty() {
        assert!(time::now() < deadline, "no frame received");
        if let Some(f) = net.queues().receive().unwrap() {
            held.push(f);
        }
    }
    // Take whatever else is waiting, then the poll that finds nothing.
    while let Some(f) = net.queues().receive().unwrap() {
        held.push(f);
    }
    assert!(held.len() < size / 4, "{} frames: the quarter rule alone would refill", held.len());
    assert_eq!(net.queues().rx_posted(), size, "the empty poll did not refill");
}

/// A burst of frames that are all waiting when polling starts (no empty poll in between): the receive ring is
/// refilled every quarter, so it never has more than a quarter free after a `receive`.
#[test_case]
fn a_burst_refills_the_receive_ring_every_quarter() {
    let mut net = up();
    let size = usize::from(QUEUE_SIZE);
    const N: usize = 100;
    for _ in 0..N {
        send_arp_request(&mut net);
    }
    net.queues().flush().unwrap();
    let deadline = time::now() + REPLY_TIMEOUT;
    while usize::from(rx_waiting(&mut net)) < N {
        net.queues().reclaim_tx().unwrap();
        assert!(time::now() < deadline, "only {} of {N} frames arrived", rx_waiting(&mut net));
        core::hint::spin_loop();
    }
    let mut held = Vec::new();
    let mut min_posted = size;
    for _ in 0..N {
        let f = net.queues().receive().unwrap().expect("a waiting frame was not returned");
        held.push(f);
        min_posted = min_posted.min(net.queues().rx_posted());
    }
    assert!(min_posted > size - size / 4, "the ring fell to {min_posted} of {size} posted during the burst");
    assert!(net.queues().stats().rx_notifies >= 1);
}

/// `tx_free` counts the room `send` has, taking completed buffers back when the ring looks full (what a smoltcp
/// `TxToken` checks before it builds a frame).
#[test_case]
fn tx_free_reports_room_after_taking_back_completions() {
    let mut net = up();
    let size = usize::from(net.queues().sizes().1);
    assert_eq!(net.queues().tx_free(), Ok(size));
    for i in 0..size {
        let f = junk(&mut net, 60, i as u32);
        net.queues().send(f).map_err(|e| e.error).unwrap();
    }
    assert_eq!(net.queues().tx_free(), Ok(0), "unpublished frames cannot complete");
    // Publish without reclaiming (`flush` would reclaim itself).
    if net.queues().tx.ring.publish() {
        net.queues().tx.kick();
    }
    // With the ring full, `tx_free` itself takes the completions back.
    let deadline = time::now() + REPLY_TIMEOUT;
    let first = loop {
        let free = net.queues().tx_free().unwrap();
        if free > 0 {
            break free;
        }
        assert!(time::now() < deadline, "no transmit descriptor came back");
        core::hint::spin_loop();
    };
    assert_eq!(net.queues().stats().tx_reclaimed, first as u64, "room reported without a reclaim");
    // A ring with room is not reclaimed again (no read of the device's line): the rest come back through reclaim.
    while net.queues().tx_in_flight() > 0 {
        assert!(time::now() < deadline, "transmit descriptors did not all come back");
        net.queues().reclaim_tx().unwrap();
    }
    assert_eq!(net.queues().tx_free(), Ok(size));
    assert_eq!(net.queues().tx_in_flight(), 0);
}

/// Test hook for other modules' tests (re-exported by `mod.rs` under `cfg(test)`, e.g. for `net`'s fault tests): waits
/// until the transmit ring is idle, then breaks its protocol as a faulty device would (`used.idx` one past what was
/// published, as in `a_used_ring_protocol_violation_breaks_the_pair_until_reinit`). The next transmit-side operation
/// that takes back completions (`reclaim_tx`, `flush`, a `tx_free` with no free descriptor) fails with
/// `Device(IndexOverrun)`; nothing is reported before that.
pub(crate) fn inject_tx_used_overrun(q: &mut QueuePair) {
    drain_pair_tx(q);
    let layout = RingLayout::new(q.tx.ring.size()).unwrap();
    let used_idx = q.tx.mem.ptr_at::<u16>(layout.used_offset() + 2).unwrap();
    // SAFETY: `used.idx` of the transmit ring, an aligned u16 inside its region; the device does not write it while
    // no transmit buffer is outstanding (drained above), and the driver accesses it only atomically.
    let used_idx = unsafe { AtomicU16::from_ptr(used_idx) };
    let idx = used_idx.load(Ordering::Acquire);
    used_idx.store(idx.wrapping_add(1), Ordering::Release);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 4.3b)

/// A device dropped while a core still holds a pair (module docs): the device is reset and bus mastering cleared, but
/// the pair's lent buffers are **not** freed (no memory the device was given is freed while the pair lives); the stale
/// pair keeps working on the reset device (receives nothing, its send is never completed, no fault); the claim is
/// released, and the next device refuses the stale pair (another instance).
///
/// Permanent state: the stale pair's two ring regions leak (a few pages of the frame allocator); its packet buffers are
/// given back by the test once the device is reset (`release_stale_pair_buffers`), so the pools are whole again (the
/// DMA exhaustion test counts them absolutely).
#[test_case]
fn a_device_dropped_with_a_pair_out_resets_and_leaves_the_pair_s_memory_alone() {
    let base = packets_in_use();
    let mut net = up();
    let pci = net.pci();
    let mut pair = net.take_pair(0).expect("pair 0");
    let stale_instance = pair.instance;
    assert_eq!(net.pairs_out(), 1);
    drop(net);
    let (bar, cap) = map_structure(pci, virtio_cfg::COMMON, transport::common::LEN).unwrap();
    assert_eq!(bar.read_u8(u64::from(cap.offset) + u64::from(transport::common::DEVICE_STATUS)), 0, "not reset");
    assert_eq!(pci.command() & pci_crate::command::BUS_MASTER, 0, "bus mastering left on");
    assert_eq!(
        packets_in_use(),
        base + usize::from(QUEUE_SIZE),
        "buffers lent by a pair still out were freed (or more taken)"
    );
    // Frames that arrived before the reset may still be taken; after it nothing more comes and nothing faults.
    while let Some(frame) = pair.receive().expect("a stale pair faulted") {
        drop(frame);
    }
    let settle = time::now() + Duration::from_millis(50);
    while time::now() < settle {
        assert!(pair.receive().expect("a stale pair faulted").is_none(), "a reset device delivered a frame");
    }
    let mut tx = TxFrame::new(ARP_LEN).expect("no transmit buffer");
    arp_request(tx.frame_mut(), [0x52, 0x54, 0, 0x12, 0x34, 0x56], GATEWAY_IP);
    pair.send(tx).map_err(|e| e.error).expect("send on a stale pair");
    pair.flush().expect("flush on a stale pair");
    let settle = time::now() + Duration::from_millis(50);
    while time::now() < settle {
        assert_eq!(pair.reclaim_tx(), Ok(0), "a reset device completed a send");
    }
    assert_eq!(pair.tx_in_flight(), 1);
    assert_eq!(packets_in_use(), base + usize::from(QUEUE_SIZE) + 1);
    // The claim is free again; the new instance refuses the stale pair and works.
    let mut net = up();
    assert_ne!(net.instance, stale_instance);
    // Refused even into an empty slot (pair 0 of the new instance out): the instance check, not a full slot.
    let own = net.take_pair(0).expect("pair 0 of the new device");
    let mut pair = net.return_pair(pair).expect_err("a pair of a dropped device was taken back");
    assert_eq!(net.pairs_out(), 1);
    net.return_pair(own).map_err(|_| ()).expect("the new device's own pair 0 refused");
    assert_eq!(net.pairs_out(), 0);
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "no reply from the new device");
    drop(net);
    assert_eq!(packets_in_use(), base + usize::from(QUEUE_SIZE) + 1, "the stale pair's buffers came back on their own");
    // SAFETY: the pair's device was reset (dropped above), and its rings were never given to the new instance.
    unsafe { release_stale_pair_buffers(&mut pair) };
    assert_eq!(packets_in_use(), base);
}

/// Test helper: gives every buffer `pair` still has lent (receive and transmit) back to its pool, leaving the pair with
/// nothing outstanding (its rings stay leaked when it is dropped). For tests that leave a pair stale on purpose.
///
/// # Safety
///
/// The pair's device was reset (its `VirtioNet` dropped) and no device was given this pair's rings since.
pub(crate) unsafe fn release_stale_pair_buffers(pair: &mut QueuePair) {
    for ring in [&mut pair.rx.ring, &mut pair.tx.ring] {
        ring.drain_outstanding(|token| {
            // SAFETY: an outstanding token is a `BufId` the driver lent with `into_raw` and has not rebuilt; the device
            // was reset (the caller's contract), so nothing accesses the buffer any more.
            drop(unsafe { crate::dma::DmaBuf::from_raw(super::token_to_id(token)) });
        });
    }
}

/// `take_pair` refuses indices at and past the active pairs (the device has one on slirp), up to `u16::MAX`.
#[test_case]
fn take_pair_refuses_every_index_past_the_active_pairs() {
    let mut net = up();
    assert_eq!(net.pairs(), 1);
    for index in [1, 2, super::MAX_PAIRS - 1, super::MAX_PAIRS, u16::MAX] {
        assert!(net.take_pair(index).is_none(), "pair {index}");
    }
    assert_eq!(net.pairs_out(), 0);
}

// ---------------------------------------------------------------------------------------------------------------------
// Receive interrupts while idle (roadmap 4.3c, ADR 0009)

/// The vector the device holds for queue `index` (selects it; driver-side register, harmless while running).
fn queue_vector(net: &VirtioNet, index: u16) -> u16 {
    use transport::CommonCfg;
    net.common.write_u16(transport::common::QUEUE_SELECT, index);
    net.common.read_u16(transport::common::QUEUE_MSIX_VECTOR)
}

/// This core's device interrupts so far.
fn device_irqs() -> u64 {
    // SAFETY: tests run after `per_cpu_init`.
    unsafe { crate::cpu::per_cpu::get_cpu_info() }.device_irqs.load(Ordering::Relaxed)
}

/// Init enables MSI-X with receive queue 0 on table entry 0 (masked until armed), and no vector for the transmit
/// queue or configuration changes; arming aims the entry at this core (`DEVICE_VECTOR`, physical, fixed, edge) and
/// clears `NO_INTERRUPT`; disarming sets it again; dropping the device masks the entry and disables MSI-X.
#[test_case]
fn msix_gives_the_receive_queue_a_vector_masked_until_armed_and_drop_disables_it() {
    use transport::CommonCfg;
    let mut net = up();
    let table = net.msix().expect("QEMU's virtio-net has an MSI-X table");
    assert!(table.is_enabled(), "MSI-X not enabled");
    assert!(table.len() >= 2, "a table of {} entries", table.len());
    assert_eq!(queue_vector(&net, 0), 0, "receiveq1's vector");
    assert_eq!(queue_vector(&net, 1), transport::NO_VECTOR, "transmitq1 has a vector");
    assert_eq!(net.common.read_u16(transport::common::CONFIG_MSIX_VECTOR), transport::NO_VECTOR);
    let entry = net.queues().rx_interrupt().expect("pair 0 has no receive interrupt");
    assert_eq!(entry.index(), 0);
    assert!(entry.is_masked(), "unmasked before any core armed it");
    assert!(!net.queues().rx_interrupt_armed());

    let apic = crate::cpu::apic_id_of(get_cpu_id()).expect("an APIC ID");
    let armed = x86_64::instructions::interrupts::without_interrupts(|| {
        let armed = net.queues().arm_rx_interrupt();
        net.queues().disarm_rx_interrupt();
        armed
    });
    assert!(armed, "arm refused");
    assert!(!entry.is_masked(), "armed but masked");
    let (address, data) = entry.message();
    assert_eq!(address, 0xFEE0_0000 | apic << 12, "not aimed at this core (APIC {apic})");
    assert_eq!(data, u32::from(crate::cpu::idt::DEVICE_VECTOR), "not a fixed edge DEVICE_VECTOR");
    assert!(!net.queues().rx_interrupt_armed(), "disarm left NO_INTERRUPT clear");
    drop(net);
    assert!(!table.is_enabled(), "MSI-X left on after drop");
    let unmasked =
        |t: &crate::pci::MsixTable| (0..t.len()).filter(|&i| t.entry(i).is_none_or(|e| !e.is_masked())).count();
    assert_eq!(unmasked(&table), 0, "entries left unmasked after drop");
    // A new instance enables it again with every entry masked (none left from the last instance's arm).
    let net = up();
    assert!(table.is_enabled(), "MSI-X off after the next init");
    assert_eq!(net.msix().map(|t| unmasked(&t)), Some(0), "entries unmasked after the next init");
}

/// With no receive buffer posted (the pool ran dry while every frame was held) nothing could arrive to wake the core:
/// `arm_rx_interrupt` refuses, the entry stays masked and the queue keeps `NO_INTERRUPT`, so the core keeps polling
/// (and refills once buffers come back).
#[test_case]
fn a_pair_with_no_receive_buffer_posted_does_not_arm() {
    let before = packets_in_use();
    let mut net = up();
    let mac = net.mac();
    let mut hoard = Vec::new();
    let hoard_all = |hoard: &mut Vec<_>| {
        while let Ok(buf) = dma::alloc(SizeClass::Packet) {
            hoard.push(buf);
        }
    };
    hoard_all(&mut hoard);
    let mut kept = Vec::new();
    let deadline = time::now() + REPLY_TIMEOUT * 4;
    // Each round: 16 requests (their buffers from the hoard), their buffers hoarded again once sent, every reply kept.
    while net.queues().rx_posted() > 0 {
        assert!(time::now() < deadline, "{} receive buffers still posted", net.queues().rx_posted());
        hoard.truncate(hoard.len().saturating_sub(16));
        while let Ok(mut tx) = TxFrame::new(ARP_LEN) {
            arp_request(tx.frame_mut(), mac, GATEWAY_IP);
            net.queues().send(tx).map_err(|e| e.error).expect("send failed");
        }
        net.queues().flush().expect("flush failed");
        drain_tx(&mut net);
        hoard_all(&mut hoard);
        let quiet = time::now() + Duration::from_millis(5);
        while time::now() < quiet {
            if let Some(f) = net.queues().receive().expect("receive failed") {
                kept.push(f);
            }
        }
    }
    let q = net.queues();
    let armed = x86_64::instructions::interrupts::without_interrupts(|| q.arm_rx_interrupt());
    let state = (q.rx_interrupt_armed(), q.rx_interrupt().map(|e| e.is_masked()));
    drop(kept);
    drop(hoard);
    drop(net);
    assert_eq!(packets_in_use(), before, "buffers lost");
    assert!(!armed, "armed with no receive buffer posted");
    assert_eq!(state, (false, Some(true)), "(NO_INTERRUPT cleared, entry masked) after a refused arm");
}

/// Armed, a received frame raises `DEVICE_VECTOR` on this core; disarmed (the polled default), traffic raises none.
#[test_case]
fn an_armed_receive_queue_interrupts_this_core_and_a_disarmed_one_does_not() {
    let mut net = up();
    // Disarmed: a request and its reply, polled, and no interrupt.
    let before = device_irqs();
    send_arp_request(&mut net);
    net.queues().flush().unwrap();
    assert_eq!(wait_for_replies(&mut net, 1).0, 1, "no reply");
    // Every frame taken (a late one would only add a reply, not an interrupt).
    while net.queues().receive().unwrap().is_some() {}
    assert_eq!(device_irqs(), before, "an interrupt while the queue suppressed them");

    // Armed with interrupts off (as the reactor does), the reply arrives; `rx_pending` sees it or the interrupt comes.
    let mut seen_pending = false;
    x86_64::instructions::interrupts::without_interrupts(|| {
        assert!(net.queues().arm_rx_interrupt(), "arm refused");
        send_arp_request(&mut net);
        net.queues().flush().unwrap();
        let deadline = time::now() + REPLY_TIMEOUT;
        while !net.queues().rx_pending() && time::now() < deadline {
            core::hint::spin_loop();
        }
        seen_pending = net.queues().rx_pending();
    });
    // Interrupts on again: the pending MSI is delivered now.
    assert!(seen_pending, "no reply in the used ring");
    let deadline = time::now() + REPLY_TIMEOUT;
    while device_irqs() == before && time::now() < deadline {
        core::hint::spin_loop();
    }
    net.queues().disarm_rx_interrupt();
    assert!(device_irqs() > before, "an armed queue received a frame and raised no interrupt");
    assert!(wait_for_replies(&mut net, 1).0 == 1, "the reply was not delivered");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 4.3c): re-aiming when a pair moves, IDs MSI cannot name, a pair left out when its
// device is dropped.

/// `device_irqs` of the core `run_on` runs this on.
fn device_irqs_here(_: usize) -> u64 {
    device_irqs()
}

/// A pair taken to a core (`run_on`'s argument) and what one interrupt round there saw.
struct IrqRound {
    pair: QueuePair,
    mac: [u8; 6],
    /// Send an ARP request after arming (a live device answers it).
    send: bool,
    /// How long to wait for this core's device interrupt.
    wait: Duration,
    armed: bool,
    /// The entry's (address low, data) and mask bit right after the arm.
    message: (u32, u32),
    masked: bool,
    /// Device interrupts this core took during the wait.
    irqs: u64,
}

impl IrqRound {
    fn new(pair: QueuePair, mac: [u8; 6]) -> Box<IrqRound> {
        Box::new(IrqRound {
            pair,
            mac,
            send: true,
            wait: Duration::from_secs(2),
            armed: false,
            message: (0, 0),
            masked: true,
            irqs: 0,
        })
    }

    fn arg(&mut self) -> usize {
        self as *mut IrqRound as usize
    }
}

/// On the calling core: drains the pair, arms its receive interrupt with interrupts off (as the reactor does), sends
/// an ARP request to the gateway (if asked), then with interrupts on waits for this core's device interrupt; disarms,
/// takes every frame and every transmit completion.
fn irq_round_here(arg: usize) -> u64 {
    // SAFETY: `arg` is `IrqRound::arg` of a box the caller owns and does not touch until this returns (it waits in
    // `run_on`, or this is its own core).
    let round = unsafe { &mut *(arg as *mut IrqRound) };
    while round.pair.receive().expect("receive").is_some() {}
    let before = device_irqs();
    x86_64::instructions::interrupts::without_interrupts(|| {
        round.armed = round.pair.arm_rx_interrupt();
        if let Some(entry) = round.pair.rx_interrupt() {
            round.message = entry.message();
            round.masked = entry.is_masked();
        }
    });
    if round.send {
        let mut tx = TxFrame::new(ARP_LEN).expect("no transmit buffer");
        arp_request(tx.frame_mut(), round.mac, GATEWAY_IP);
        round.pair.send(tx).map_err(|e| e.error).expect("send");
        round.pair.flush().expect("flush");
    }
    let deadline = time::now() + round.wait;
    while device_irqs() == before && time::now() < deadline {
        core::hint::spin_loop();
    }
    round.irqs = device_irqs() - before;
    round.pair.disarm_rx_interrupt();
    if round.send {
        let settle = time::now() + REPLY_TIMEOUT;
        while round.pair.tx_in_flight() != 0 && time::now() < settle {
            round.pair.reclaim_tx().expect("reclaim");
        }
        while round.pair.receive().expect("receive").is_some() {}
    }
    0
}

fn msi_address(cpu: usize) -> u32 {
    0xFEE0_0000 | crate::cpu::apic_id_of(cpu).expect("an APIC ID") << 12
}

/// Checks a round that ran on `cpu` and should have been interrupted there.
fn assert_interrupted_on(round: &IrqRound, cpu: usize) {
    assert!(round.armed, "arm refused on CPU {cpu}");
    assert!(!round.masked, "armed on CPU {cpu} but the entry is masked");
    assert_eq!(round.message.0, msi_address(cpu), "the entry is not aimed at CPU {cpu}");
    assert_eq!(round.message.1, u32::from(crate::cpu::idt::DEVICE_VECTOR));
    assert!(round.irqs > 0, "no device interrupt reached CPU {cpu}");
}

/// A pair armed on the BSP, then moved to CPU 1 and armed there, then back: each arm aims the MSI-X entry at the core
/// that arms it, and the reply's interrupt reaches that core and not the previous one.
#[test_case]
fn a_pair_that_moves_to_another_core_re_aims_its_interrupt_there_and_back() {
    assert!(cpu_count() >= 2, "no APs");
    let mut net = up();
    let mac = net.mac();
    let mut round = IrqRound::new(net.take_pair(0).expect("pair 0"), mac);
    irq_round_here(round.arg());
    assert_interrupted_on(&round, 0);

    let bsp = device_irqs();
    run_on(1, irq_round_here, round.arg()).expect("call failed");
    time::busy_wait(Duration::from_millis(1));
    assert_interrupted_on(&round, 1);
    assert_eq!(device_irqs(), bsp, "the pair moved to CPU 1 still interrupted the BSP");

    let ap = run_on(1, device_irqs_here, 0).expect("call failed");
    irq_round_here(round.arg());
    assert_interrupted_on(&round, 0);
    assert_eq!(run_on(1, device_irqs_here, 0).expect("call failed"), ap, "the pair moved back still interrupted CPU 1");
    net.return_pair(round.pair).map_err(|_| ()).expect("pair 0 refused");
}

/// An entry refuses an APIC ID MSI cannot name without interrupt remapping (0xFF is broadcast, x2APIC IDs past 8 bits)
/// and a reserved vector, and writes nothing then (the pair stays polled); `entry` refuses indices past the table.
#[test_case]
fn an_msix_entry_refuses_ids_msi_cannot_name_and_reserved_vectors_without_writing() {
    let mut net = up();
    let table = net.msix().expect("an MSI-X table");
    let entry = net.queues().rx_interrupt().expect("pair 0 has no receive interrupt");
    let me = get_cpu_id();
    // A valid target first, so a refused one that wrote anything shows.
    assert!(entry.target(crate::cpu::apic_id_of(me).expect("an APIC ID"), crate::cpu::idt::DEVICE_VECTOR));
    let before = (entry.message(), entry.is_masked());
    assert_eq!(before, ((msi_address(me), u32::from(crate::cpu::idt::DEVICE_VECTOR)), false));
    for apic in [0xFF, 0x100, 0x1FF, u32::MAX] {
        assert!(!entry.target(apic, crate::cpu::idt::DEVICE_VECTOR), "APIC ID {apic:#x} accepted");
        assert_eq!((entry.message(), entry.is_masked()), before, "a refused APIC ID {apic:#x} changed the entry");
    }
    assert!(!entry.target(0, 0x0F), "a reserved vector accepted");
    assert_eq!((entry.message(), entry.is_masked()), before, "a refused vector changed the entry");
    entry.mask();
    assert!(entry.is_masked());
    assert!(table.entry(table.len()).is_none() && table.entry(u16::MAX).is_none(), "an entry past the table");
    assert!(!net.queues().rx_interrupt_armed(), "touching the entry armed the queue");
}

/// A pair still out when its device is dropped: the drop disables MSI-X and masks the entry; the stale pair armed on
/// another core then raises no interrupt anywhere (the device is reset, MSI-X off). The next instance masks and
/// enables the table again, and a stale pair armed on yet another core must not re-aim the new device's entry (its
/// owner's interrupt would go to the stale pair's core: a lost wake-up for the owner).
///
/// Permanent state: the stale pair's rings leak (as in the 4.3b test above); its buffers go back to the pools.
#[test_case]
fn a_pair_left_out_when_its_device_is_dropped_raises_no_interrupt_and_leaves_the_next_device_alone() {
    if cpu_count() < 3 {
        return;
    }
    let base = packets_in_use();
    let mut net = up();
    let mac = net.mac();
    let table = net.msix().expect("an MSI-X table");
    let mut stale = IrqRound::new(net.take_pair(0).expect("pair 0"), mac);
    irq_round_here(stale.arg());
    assert_interrupted_on(&stale, 0);
    drop(net);
    assert!(!table.is_enabled(), "MSI-X left on after the drop");
    assert!(table.entry(0).is_some_and(|e| e.is_masked()), "the entry left unmasked after the drop");

    // Armed on CPU 1 (re-aimed there) on the reset device: no interrupt anywhere.
    stale.send = false;
    stale.wait = Duration::from_millis(50);
    let bsp = device_irqs();
    run_on(1, irq_round_here, stale.arg()).expect("call failed");
    assert_eq!(stale.irqs, 0, "a stale pair's arm raised an interrupt on CPU 1");
    assert_eq!(device_irqs(), bsp, "a stale pair's arm raised an interrupt on the BSP");
    assert!(!table.is_enabled(), "a stale pair's arm enabled MSI-X");

    // The next instance: the table on again, the entry masked (whatever the stale pair wrote).
    let mut net = up();
    assert!(table.is_enabled() && table.entry(0).is_some_and(|e| e.is_masked()), "the next init left the entry");
    let mut own = IrqRound::new(net.take_pair(0).expect("pair 0 of the new device"), mac);
    irq_round_here(own.arg());
    let first = (own.armed, own.masked, own.message, own.irqs);
    // The stale pair armed on CPU 2, then the new owner sleeps again on the BSP.
    run_on(2, irq_round_here, stale.arg()).expect("call failed");
    let after_stale = table.entry(0).map(|e| e.message());
    irq_round_here(own.arg());
    let second = (own.message, own.irqs);
    // Clean up before the checks (the pools stay whole for later tests even if one fails).
    net.return_pair(own.pair).map_err(|_| ()).expect("the new device's pair 0 refused");
    drop(net);
    // SAFETY: the stale pair's device was reset (dropped above), and its rings were never given to the new instance.
    unsafe { release_stale_pair_buffers(&mut stale.pair) };
    drop(stale);
    assert_eq!(packets_in_use(), base, "buffers lost");
    assert!(
        first.0 && !first.1 && first.2.0 == msi_address(0) && first.3 > 0,
        "the new device's first round: {first:?}"
    );
    assert!(
        second.1 > 0,
        "the new device's owner (BSP) lost its interrupt after a stale pair armed on CPU 2 (entry then \
         {after_stale:x?}, round {second:x?})"
    );
    assert_eq!(
        after_stale.map(|m| m.0),
        Some(msi_address(0)),
        "a stale pair armed on CPU 2 re-aimed the new device's entry (now {after_stale:x?})"
    );
}
