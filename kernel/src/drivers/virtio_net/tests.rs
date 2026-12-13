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
    let deadline = time::now() + REPLY_TIMEOUT;
    while net.queues().tx_in_flight() > 0 {
        net.queues().reclaim_tx().expect("reclaim failed");
        assert!(time::now() < deadline, "{} transmit buffers never completed", net.queues().tx_in_flight());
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
pub(crate) fn inject_tx_used_overrun(net: &mut VirtioNet) {
    drain_tx(net);
    let q = net.queues();
    let layout = RingLayout::new(q.tx.ring.size()).unwrap();
    let used_idx = q.tx.mem.ptr_at::<u16>(layout.used_offset() + 2).unwrap();
    // SAFETY: `used.idx` of the transmit ring, an aligned u16 inside its region; the device does not write it while
    // no transmit buffer is outstanding (drained above), and the driver accesses it only atomically.
    let used_idx = unsafe { AtomicU16::from_ptr(used_idx) };
    let idx = used_idx.load(Ordering::Acquire);
    used_idx.store(idx.wrapping_add(1), Ordering::Release);
}
