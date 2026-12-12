//! In-QEMU tests of the ring mesh (xtask runs QEMU with `-smp 4`). Every test leaves every ring empty, since the mesh
//! is shared by the whole test binary. Each test first detaches the reactors from the mesh (`reactor::detach_mesh`),
//! so the APs' run loops don't take the messages these tests send and poll themselves.

use alloc::vec::Vec;

use x86_64::{PhysAddr, VirtAddr};

use super::{
    BatchError, LocalMesh, MESH, MeshRing, Message, RING_BYTES, RING_CAPACITY, SendError, alloc_rings, block_order,
    local, poll, send, send_batch,
};
use crate::{
    cpu::{
        cpu_count, get_cpu_id,
        smp::{
            barrier::SpinBarrier,
            call::{run_on, run_on_all},
        },
    },
    memory::{
        frame_allocator::get_frame_allocator,
        heap_phys_range,
        mapping::{phys_to_virt, virt_to_phys},
    },
    time::{self, Duration},
};

const MAX_TEST_CORES: usize = 64;
const DATA: u32 = 1;
const PING: u32 = 2;
const PONG: u32 = 3;
const STOP: u32 = 4;
/// Every spinning loop in these tests gives up (panics) after this, well inside `run_on`'s 5 s timeout.
const LOOP_TIMEOUT: Duration = Duration::from_secs(4);

fn cores() -> usize {
    let n = cpu_count();
    // xtask runs QEMU with -smp 4: at least one AP, so these tests are not vacuous.
    assert!(n >= 2, "no APs: the mesh tests are vacuous");
    assert!(n <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
    n
}

fn local_of(cpu: usize) -> &'static LocalMesh {
    let addr = MESH.get().expect("mesh not initialized").locals[cpu];
    // SAFETY: `init` stored every core's handle set, which lives forever; tests read only its read-only header.
    unsafe { &*(addr as *const LocalMesh) }
}

/// The ring from `src` to `dst`, found from the receiver's layout (not through a handle).
fn ring(src: usize, dst: usize) -> &'static MeshRing {
    let receiver = local_of(dst);
    let slot = receiver.slot(src).expect("no ring for this pair");
    // SAFETY: slot `slot` of the receiver's `N − 1` inbound rings, which live forever.
    unsafe { &*receiver.rings.add(slot) }
}

fn assert_mesh_empty() {
    let n = cores();
    for src in 0..n {
        for dst in (0..n).filter(|&d| d != src) {
            assert_eq!(ring(src, dst).len(), 0, "ring {src} -> {dst} is not empty");
        }
    }
}

/// Polls this core's inbound rings until they are empty; returns how many messages it dropped.
fn drain_here(_: usize) -> u64 {
    let mut total = 0;
    loop {
        let taken = poll(usize::MAX, |_, _| {});
        if taken == 0 {
            return total;
        }
        total += taken as u64;
    }
}

fn drain_everywhere() {
    run_on_all(drain_here, 0, |_, _| {}).expect("run_on_all failed");
    assert_mesh_empty();
}

/// The message of a `SendError::Full`; panics on any other error.
fn full(e: SendError) -> Message {
    match e {
        SendError::Full(msg) => msg,
        other => panic!("CPU {}: expected a full ring, got {other:?}", get_cpu_id()),
    }
}

fn payload(src: usize, dst: usize, seq: u64) -> [u64; 6] {
    let (s, d) = (src as u64, dst as u64);
    [s, d, seq, seq ^ 0xA5A5_5A5A_DEAD_BEEF, !seq, (s << 32) | d]
}

fn data(src: usize, dst: usize, seq: u64) -> Message {
    Message { kind: DATA, flags: (src as u32) << 16 | dst as u32, tag: seq, payload: payload(src, dst, seq) }
}

fn check_data(msg: &Message, src: usize, dst: usize, seq: u64) {
    assert_eq!(*msg, data(src, dst, seq), "CPU {dst}: message {seq} from CPU {src} is wrong");
}

fn pack(a: usize, b: usize, c: usize) -> usize {
    debug_assert!(a < 256 && b < 256 && c < 1 << 40);
    a | b << 8 | c << 16
}

fn unpack(arg: usize) -> (usize, usize, usize) {
    (arg & 0xFF, (arg >> 8) & 0xFF, arg >> 16)
}

/// A TSC deadline, checked cheaply in spin loops.
struct Deadline {
    start: u64,
    ticks: u64,
}

impl Deadline {
    fn new(timeout: Duration) -> Deadline {
        Deadline { start: time::tsc::read(), ticks: time::nanos_to_tsc(timeout) }
    }

    fn check(&self, what: &dyn Fn() -> alloc::string::String) {
        if time::tsc::read().wrapping_sub(self.start) > self.ticks {
            panic!("CPU {}: timed out: {}", get_cpu_id(), what());
        }
    }
}

fn ticks_to_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(time::tsc_hz().max(1))) as u64
}

// ---------------------------------------------------------------------------------------------------------------------
// Layout and topology
// ---------------------------------------------------------------------------------------------------------------------

#[test_case]
fn message_fills_exactly_one_ring_slot_line() {
    let _raw = crate::reactor::detach_mesh();
    assert_eq!(size_of::<Message>(), 64);
    assert_eq!(align_of::<Message>(), 64);
    assert_eq!(RING_CAPACITY, 256);
    assert_eq!(RING_BYTES, 256 + 64 * RING_CAPACITY);
    assert_eq!(size_of::<MeshRing>(), RING_BYTES);
    // The slots start at offset 256 of a 128-byte-aligned ring, so each message is one whole line.
    let r = ring(1, 0) as *const MeshRing as u64;
    assert_eq!(r % 128, 0);
    assert_eq!((r + 256) % 64, 0);
}

#[test_case]
fn block_order_rounds_the_inbound_rings_up_to_a_power_of_two() {
    let _raw = crate::reactor::detach_mesh();
    assert_eq!(block_order(1), 0);
    // One ring: 16640 B = 5 frames -> 8 frames.
    assert_eq!(block_order(2), 3);
    // 3 rings: 49920 B = 13 frames -> 16 (64 KiB).
    assert_eq!(block_order(4), 4);
    // 63 rings: 1048320 B, just under 1 MiB.
    assert_eq!(block_order(64), 8);
    // 125 rings fit in 2 MiB; 127 do not.
    assert_eq!(block_order(126), 9);
    assert_eq!(block_order(128), 10);
    for cpus in 2..=256 {
        let bytes = (cpus - 1) * RING_BYTES;
        let block = 4096usize << block_order(cpus);
        assert!(block >= bytes && block / 2 < bytes.max(4096), "{cpus} cores: block {block} for {bytes} bytes");
    }
}

/// Every ordered pair has exactly one ring, distinct from all others; a receiver's rings are consecutive in its one
/// block; the block comes from the frame allocator (allocated, in the physical-memory window), not from the heap.
#[test_case]
fn every_ordered_pair_has_one_ring_in_its_receivers_block() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    let frames = get_frame_allocator();
    let (heap_start, heap_end) = heap_phys_range();
    let mut all: Vec<u64> = Vec::new();
    let mut blocks: Vec<(u64, u64)> = Vec::new();
    for dst in 0..n {
        let receiver = local_of(dst);
        assert_eq!(receiver.me, dst);
        assert_eq!(receiver.cpus, n);
        assert_eq!(receiver.block_order, block_order(n));
        let start = receiver.block.as_u64();
        let size = 4096u64 << receiver.block_order;
        let end = start + size;
        assert!(start != 0 && start.is_multiple_of(size), "CPU {dst}: block {start:#x} not aligned to its size");
        assert!(end <= heap_start || start >= heap_end, "CPU {dst}: inbound block {start:#x} is inside the heap");
        assert!(!frames.is_free(receiver.block), "CPU {dst}: LLFree can hand out the inbound block");
        assert!(!frames.is_free(PhysAddr::new(end - 4096)), "CPU {dst}: LLFree can hand out the block's last frame");
        assert_eq!(receiver.rings as u64, phys_to_virt(receiver.block).as_u64(), "CPU {dst}: rings not at the block");
        for (j, src) in (0..n).filter(|&s| s != dst).enumerate() {
            let r = ring(src, dst) as *const MeshRing as u64;
            assert_eq!(r, receiver.rings as u64 + (j * RING_BYTES) as u64, "ring {src} -> {dst} out of place");
            let phys = virt_to_phys(VirtAddr::new(r)).as_u64();
            assert!(phys >= start && phys + RING_BYTES as u64 <= end, "ring {src} -> {dst} outside the block");
            assert_eq!(ring(src, dst).capacity(), RING_CAPACITY);
            all.push(r);
        }
        blocks.push((start, end));
    }
    assert_eq!(all.len(), n * (n - 1));
    all.sort_unstable();
    assert!(all.windows(2).all(|w| w[1] - w[0] >= RING_BYTES as u64), "two pairs share or overlap a ring");
    blocks.sort_unstable();
    assert!(blocks.windows(2).all(|w| w[0].1 <= w[1].0), "two receivers' blocks overlap");
}

/// On every core: GS reaches its own handle set, with N − 1 producers and N − 1 consumers inside that one allocation.
#[test_case]
fn each_core_reaches_its_own_handle_set_through_gs() {
    let _raw = crate::reactor::detach_mesh();
    fn check(_: usize) -> u64 {
        let me = get_cpu_id();
        let mine = local().expect("mesh not up");
        assert_eq!(mine as *const LocalMesh, local_of(me) as *const LocalMesh, "CPU {me}: GS has another handle set");
        assert_eq!(mine.me, me);
        let base = mine as *const LocalMesh as usize;
        let end = base + mine.handles_bytes;
        let m = mine.cpus - 1;
        for (array, size) in [
            (mine.producers as usize, m * size_of::<super::Tx>()),
            (mine.consumers as usize, m * size_of::<super::Rx>()),
            (mine.staged as usize, m * size_of::<super::Tx>()),
        ] {
            assert!(array >= base + size_of::<LocalMesh>() && array + size <= end, "CPU {me}: handles outside the set");
        }
        // Slot <-> core mapping covers every other core once.
        let mut seen = 0u64;
        for slot in 0..m {
            let cpu = mine.cpu_of(slot);
            assert_ne!(cpu, me);
            assert_eq!(mine.slot(cpu), Some(slot));
            seen |= 1 << cpu;
        }
        assert_eq!(seen.count_ones() as usize, m);
        1
    }
    let n = cores();
    let mut took_part = 0;
    run_on_all(check, 0, |_, one| took_part += one).expect("run_on_all failed");
    assert_eq!(took_part as usize, n);
}

/// Handle sets are 128-byte aligned whole blocks: no two cores' handle sets share a cache line (or a prefetch pair),
/// and none shares a line with any ring.
#[test_case]
fn handle_sets_share_no_cache_line() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    let mut ranges: Vec<(u64, u64)> = (0..n)
        .map(|cpu| {
            let l = local_of(cpu);
            let start = l as *const LocalMesh as u64;
            assert_eq!(start % 128, 0, "CPU {cpu}: handle set not 128-byte aligned");
            assert_eq!(l.handles_bytes % 128, 0, "CPU {cpu}: handle set size not a whole number of 128-byte blocks");
            // Its own heap allocation (made by that core), not a static array shared by the cores.
            let (heap_start, heap_end) = heap_phys_range();
            let phys = virt_to_phys(VirtAddr::new(start)).as_u64();
            assert!(
                phys >= heap_start && phys + l.handles_bytes as u64 <= heap_end,
                "CPU {cpu}: handle set {start:#x} is not on the heap"
            );
            (start, start + l.handles_bytes as u64)
        })
        .collect();
    for cpu in 0..n {
        let l = local_of(cpu);
        let block = (l.rings as u64, l.rings as u64 + (4096u64 << l.block_order));
        for &(start, end) in &ranges {
            assert!(end <= block.0 || start >= block.1, "a handle set overlaps CPU {cpu}'s inbound block");
        }
    }
    ranges.sort_unstable();
    assert!(ranges.windows(2).all(|w| w[0].1 <= w[1].0), "two handle sets overlap");
}

/// Each core's producer for destination `d` feeds exactly the ring (core, d): one message lands in that ring and in no
/// other, and `d` receives it with the right source.
#[test_case]
fn each_producer_feeds_exactly_its_pairs_ring() {
    let _raw = crate::reactor::detach_mesh();
    fn send_one(arg: usize) -> u64 {
        let (dst, _, seq) = unpack(arg);
        let me = get_cpu_id();
        send(dst, data(me, dst, seq as u64)).is_ok() as u64
    }
    fn receive_one(arg: usize) -> u64 {
        let (src, _, seq) = unpack(arg);
        let me = get_cpu_id();
        let mut got = Vec::new();
        poll(usize::MAX, |from, msg| got.push((from, msg)));
        assert_eq!(got.len(), 1, "CPU {me}: expected one message");
        assert_eq!(got[0].0, src, "CPU {me}: message from the wrong source");
        check_data(&got[0].1, src, me, seq as u64);
        1
    }
    let n = cores();
    drain_everywhere();
    let mut seq = 0;
    for src in 0..n {
        for dst in (0..n).filter(|&d| d != src) {
            seq += 1;
            assert_eq!(run_on(src, send_one, pack(dst, 0, seq)), Ok(1), "send {src} -> {dst}");
            for s in 0..n {
                for d in (0..n).filter(|&d| d != s) {
                    let expected = usize::from((s, d) == (src, dst));
                    assert_eq!(ring(s, d).len(), expected, "after sending {src} -> {dst}: ring {s} -> {d}");
                }
            }
            assert_eq!(run_on(dst, receive_one, pack(src, 0, seq)), Ok(1), "receive {src} -> {dst}");
        }
    }
    assert_mesh_empty();
}

// ---------------------------------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------------------------------

fn bad_destinations_fail(_: usize) -> u64 {
    let n = cpu_count();
    let me = get_cpu_id();
    let msg = data(me, me, 42);
    for dst in [me, n, n + 1, usize::MAX] {
        assert_eq!(send(dst, msg), Err(SendError::NoSuchCore(msg)), "CPU {me}: send to {dst} did not fail");
        assert_eq!(SendError::NoSuchCore(msg).into_inner(), msg);
        assert_eq!(send_batch(dst, &[msg, msg]), Err(BatchError::NoSuchCore), "CPU {me}: send_batch to {dst}");
    }
    1
}

#[test_case]
fn send_to_self_or_to_a_missing_core_fails() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    drain_everywhere();
    let mut took_part = 0;
    run_on_all(bad_destinations_fail, 0, |_, one| took_part += one).expect("run_on_all failed");
    assert_eq!(took_part as usize, n);
    assert_mesh_empty();
    // An empty batch to a valid core sends nothing.
    assert_eq!(send_batch(1, &[]), Ok(0));
    assert_eq!(poll(0, |_, _| panic!("poll(0) delivered a message")), 0);
}

// ---------------------------------------------------------------------------------------------------------------------
// Ping-pong
// ---------------------------------------------------------------------------------------------------------------------

fn reply(msg: &Message) -> Message {
    let mut out = *msg;
    out.kind = PONG;
    out.payload = msg.payload.map(|x| !x);
    out
}

/// Sends `msg` to `dst`, retrying while the ring is full.
fn send_retry(dst: usize, msg: Message, deadline: &Deadline) {
    while send(dst, msg).is_err() {
        deadline.check(&|| alloc::format!("ring to CPU {dst} stayed full"));
        core::hint::spin_loop();
    }
}

/// `rounds` round trips to `peer`; with `measure`, logs the median and p99 round-trip time. Returns 1.
fn pinger(peer: usize, rounds: usize, measure: bool) -> u64 {
    let me = get_cpu_id();
    let deadline = Deadline::new(LOOP_TIMEOUT);
    let mut samples = Vec::with_capacity(if measure { rounds } else { 0 });
    for i in 0..rounds as u64 {
        let msg = Message { kind: PING, flags: 0, tag: i, payload: payload(me, peer, i) };
        let start = time::tsc::read();
        send_retry(peer, msg, &deadline);
        let mut answer = None;
        let mut spins = 0u32;
        while answer.is_none() {
            poll(1, |src, m| answer = Some((src, m)));
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(1024) {
                deadline.check(&|| alloc::format!("no answer from CPU {peer} to ping {i}"));
            }
        }
        if measure {
            samples.push(time::tsc::read() - start);
        }
        let (src, m) = answer.expect("loop exits with an answer");
        assert_eq!(src, peer, "CPU {me}: answer from the wrong core");
        assert_eq!(m, reply(&msg), "CPU {me}: wrong answer to ping {i}");
    }
    if measure {
        samples.sort_unstable();
        let median = ticks_to_ns(samples[samples.len() / 2]);
        let p99 = ticks_to_ns(samples[samples.len() * 99 / 100]);
        let min = ticks_to_ns(samples[0]);
        info!(
            "mesh: ping-pong CPU {me} <-> CPU {peer}, {rounds} round trips: median {median} ns, p99 {p99} ns, min {min} ns"
        );
    }
    1
}

/// Answers `rounds` pings from `peer`, replying from inside the `poll` callback. Returns 1.
fn ponger(peer: usize, rounds: usize) -> u64 {
    let me = get_cpu_id();
    let deadline = Deadline::new(LOOP_TIMEOUT);
    let mut answered = 0u64;
    let mut spins = 0u32;
    while answered < rounds as u64 {
        poll(8, |src, m| {
            assert_eq!(src, peer, "CPU {me}: ping from the wrong core");
            assert_eq!(m.kind, PING);
            assert_eq!(m.tag, answered, "CPU {me}: pings out of order");
            assert_eq!(m.payload, payload(peer, me, answered));
            send(src, reply(&m)).expect("the answer ring is full with one ping in flight");
            answered += 1;
        });
        spins = spins.wrapping_add(1);
        if spins.is_multiple_of(1024) {
            deadline.check(&|| alloc::format!("only {answered} of {rounds} pings from CPU {peer}"));
        }
    }
    1
}

/// `arg` = (pinger, ponger, rounds | measure << 39). The other cores return 0.
fn ping_pong_roles(arg: usize) -> u64 {
    let (a, b, rest) = unpack(arg);
    let (rounds, measure) = (rest & ((1 << 39) - 1), rest >> 39 != 0);
    let me = get_cpu_id();
    if me == a {
        pinger(b, rounds, measure)
    } else if me == b {
        ponger(a, rounds)
    } else {
        0
    }
}

fn ping_pong(a: usize, b: usize, rounds: usize, measure: bool) {
    drain_everywhere();
    let mut took_part = 0;
    run_on_all(ping_pong_roles, pack(a, b, rounds | (measure as usize) << 39), |_, one| took_part += one)
        .expect("run_on_all failed");
    assert_eq!(took_part, 2, "both cores must take part");
    assert_mesh_empty();
}

#[test_case]
fn ping_pong_between_the_bsp_and_an_ap() {
    let _raw = crate::reactor::detach_mesh();
    cores();
    ping_pong(0, 1, 2000, false);
    ping_pong(1, 0, 2000, false);
}

#[test_case]
fn ping_pong_between_two_aps() {
    let _raw = crate::reactor::detach_mesh();
    if cores() < 3 {
        return;
    }
    ping_pong(1, 2, 2000, false);
    ping_pong(2, 1, 2000, false);
}

// ---------------------------------------------------------------------------------------------------------------------
// All-to-all
// ---------------------------------------------------------------------------------------------------------------------

static ALL_TO_ALL: SpinBarrier = SpinBarrier::new();
/// Per ordered pair; more than `RING_CAPACITY`, so the rings fill up and senders see backpressure.
const ALL_TO_ALL_K: u64 = 3000;

/// Every core sends `ALL_TO_ALL_K` numbered messages to every other core, in batches, while draining its own inbound
/// rings and checking that each source's messages arrive in order, without gaps or duplicates. Returns 1.
fn all_to_all(_: usize) -> u64 {
    let n = cpu_count();
    let me = get_cpu_id();
    let mut sent = [0u64; MAX_TEST_CORES];
    let mut received = [0u64; MAX_TEST_CORES];
    let mut batch = [Message::default(); 16];
    assert!(ALL_TO_ALL.wait(n, Duration::from_secs(2)), "CPU {me}: the other cores never arrived");
    let deadline = Deadline::new(LOOP_TIMEOUT);
    let others = || (0..n).filter(move |&c| c != me);
    loop {
        let mut sending = false;
        for dst in others() {
            let first = sent[dst];
            if first < ALL_TO_ALL_K {
                sending = true;
                let count = (ALL_TO_ALL_K - first).min(batch.len() as u64) as usize;
                for (i, slot) in batch[..count].iter_mut().enumerate() {
                    *slot = data(me, dst, first + i as u64);
                }
                sent[dst] += send_batch(dst, &batch[..count]).expect("valid destination") as u64;
            }
        }
        poll(64, |src, msg| {
            assert!(src != me && src < n, "CPU {me}: message from impossible source {src}");
            assert!(received[src] < ALL_TO_ALL_K, "CPU {me}: more than {ALL_TO_ALL_K} messages from CPU {src}");
            check_data(&msg, src, me, received[src]);
            received[src] += 1;
        });
        if !sending && others().all(|src| received[src] == ALL_TO_ALL_K) {
            break;
        }
        deadline.check(&|| alloc::format!("sent {:?}, received {:?}", &sent[..n], &received[..n]));
    }
    // Everyone has received everything; nothing more may arrive.
    assert!(ALL_TO_ALL.wait(n, Duration::from_secs(2)), "CPU {me}: the other cores never finished");
    assert_eq!(poll(usize::MAX, |_, _| {}), 0, "CPU {me}: extra messages after all-to-all");
    1
}

#[test_case]
fn all_to_all_delivers_every_message_once_and_in_order() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    drain_everywhere();
    let mut took_part = 0;
    run_on_all(all_to_all, 0, |_, one| took_part += one).expect("run_on_all failed");
    assert!(took_part >= 2, "only {took_part} core(s) took part");
    assert_eq!(took_part as usize, n);
    assert_mesh_empty();
}

// ---------------------------------------------------------------------------------------------------------------------
// Backpressure
// ---------------------------------------------------------------------------------------------------------------------

/// Sends numbered messages to `dst` (arg) until the ring is full; checks the refused message comes back unchanged.
/// Returns how many were sent.
fn fill(arg: usize) -> u64 {
    let (dst, _, _) = unpack(arg);
    let me = get_cpu_id();
    let mut seq = 0;
    loop {
        let msg = data(me, dst, seq);
        match send(dst, msg).map_err(full) {
            Ok(()) => seq += 1,
            Err(back) => {
                assert_eq!(back, msg, "CPU {me}: the refused message came back changed");
                return seq;
            }
        }
        assert!(seq <= RING_CAPACITY as u64, "CPU {me}: the ring to {dst} took more than its capacity");
    }
}

/// Takes up to `max` messages, all from `src`, numbered from `first`; returns how many.
fn take_in_order(arg: usize) -> u64 {
    let (src, max, first) = unpack(arg);
    let me = get_cpu_id();
    let mut next = first as u64;
    let max = if max == 0 { usize::MAX } else { max };
    let mut total = 0;
    loop {
        let taken = poll(max - total, |from, msg| {
            assert_eq!(from, src, "CPU {me}: message from the wrong source");
            check_data(&msg, src, me, next);
            next += 1;
        });
        total += taken;
        if taken == 0 || total == max {
            return total as u64;
        }
    }
}

#[test_case]
fn a_full_ring_hands_the_message_back_and_works_again_after_draining() {
    let _raw = crate::reactor::detach_mesh();
    cores();
    drain_everywhere();
    // AP 1 -> BSP.
    assert_eq!(run_on(1, fill, pack(0, 0, 0)), Ok(RING_CAPACITY as u64));
    assert!(ring(1, 0).is_full());
    assert_eq!(run_on(1, fill, pack(0, 0, 0)), Ok(0), "a full ring took another message");
    assert_eq!(take_in_order(pack(1, 0, 0)), RING_CAPACITY as u64);
    assert_eq!(run_on(1, fill, pack(0, 0, 0)), Ok(RING_CAPACITY as u64), "the drained ring did not take messages");
    assert_eq!(take_in_order(pack(1, 0, 0)), RING_CAPACITY as u64);
    // BSP -> AP 1, and one free slot is enough to send again.
    assert_eq!(fill(pack(1, 0, 0)), RING_CAPACITY as u64);
    assert_eq!(run_on(1, take_in_order, pack(0, 1, 0)), Ok(1));
    let next = data(0, 1, RING_CAPACITY as u64);
    assert_eq!(send(1, next), Ok(()));
    assert_eq!(send(1, next), Err(SendError::Full(next)));
    assert_eq!(SendError::Full(next).into_inner(), next);
    assert_eq!(run_on(1, take_in_order, pack(0, 0, 1)), Ok(RING_CAPACITY as u64));
    assert_mesh_empty();
}

#[test_case]
fn send_batch_sends_what_fits_and_reports_partial_counts() {
    let _raw = crate::reactor::detach_mesh();
    cores();
    drain_everywhere();
    let batch: Vec<Message> = (0..300).map(|i| data(0, 1, i)).collect();
    assert_eq!(send_batch(1, &batch), Ok(RING_CAPACITY));
    assert_eq!(send_batch(1, &batch[RING_CAPACITY..]), Ok(0), "a full ring took a batch");
    assert_eq!(run_on(1, take_in_order, pack(0, 10, 0)), Ok(10));
    assert_eq!(send_batch(1, &batch[RING_CAPACITY..]), Ok(10), "only the 10 freed slots should be filled");
    assert_eq!(run_on(1, take_in_order, pack(0, 0, 10)), Ok(RING_CAPACITY as u64));
    assert_mesh_empty();
}

// ---------------------------------------------------------------------------------------------------------------------
// Fairness
// ---------------------------------------------------------------------------------------------------------------------

fn send_single(arg: usize) -> u64 {
    let (dst, _, _) = unpack(arg);
    let me = get_cpu_id();
    send(dst, Message { kind: STOP, flags: 0, tag: 777, payload: payload(me, dst, 777) }).is_ok() as u64
}

/// CPU 1 fills its ring to the BSP; CPU 2 sends one message. With a small `max`, the BSP's `poll` serves CPU 2's
/// message within `N − 1` calls (one pass over the rings), wherever the round-robin cursor starts.
#[test_case]
fn one_flooding_source_does_not_starve_another() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    if n < 3 {
        return;
    }
    for max in [1, 2, 3, 8] {
        drain_everywhere();
        assert_eq!(run_on(1, fill, pack(0, 0, 0)), Ok(RING_CAPACITY as u64));
        assert_eq!(run_on(2, send_single, pack(0, 0, 0)), Ok(1));
        let mut found = 0;
        let mut calls = 0;
        while found == 0 {
            calls += 1;
            assert!(calls < n, "max {max}: CPU 2's message not served within one pass ({} calls)", n - 1);
            let taken = poll(max, |src, msg| {
                if src == 2 {
                    assert_eq!(msg.tag, 777);
                    found += 1;
                } else {
                    assert_eq!(src, 1, "message from an idle core");
                }
            });
            assert!(taken >= 1 && taken <= max, "max {max}: poll took {taken}");
        }
        drain_everywhere();
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// A mesh larger than the test VM
// ---------------------------------------------------------------------------------------------------------------------

/// The inbound block of a core in a 130-core mesh (129 rings, > 2 MiB, so an order-10 block): allocated, every ring
/// built in place, empty and usable; then freed.
#[test_case]
fn inbound_block_for_a_large_mesh_works() {
    let _raw = crate::reactor::detach_mesh();
    const RINGS: usize = 129;
    let (block, order, first) = alloc_rings(RINGS).expect("could not allocate a 4 MiB block");
    assert_eq!(order, 10);
    assert!(block.is_aligned(4096u64 << order));
    for j in [0, 1, RINGS / 2, RINGS - 1] {
        // SAFETY: ring `j` of the `RINGS` built by `alloc_rings`; the block is freed only below, after the handles die.
        let ring = unsafe { &*first.add(j) };
        assert!(ring.is_empty() && ring.capacity() == RING_CAPACITY);
        let (mut tx, mut rx) = ring.split().expect("fresh ring");
        let msgs: Vec<Message> = (0..RING_CAPACITY as u64).map(|i| data(j, 0, i)).collect();
        assert_eq!(tx.push_slice(&msgs), RING_CAPACITY);
        let mut out = [Message::default(); RING_CAPACITY];
        assert_eq!(rx.pop_slice(&mut out), RING_CAPACITY);
        assert_eq!(&out[..], &msgs[..]);
    }
    let end = first as u64 + (RINGS * RING_BYTES) as u64;
    assert!(end <= phys_to_virt(block).as_u64() + (4096u64 << order));
    // SAFETY: from `alloc_rings` (`allocate_order(order)`); every handle and reference above is gone.
    unsafe { get_frame_allocator().deallocate_order(block, order) };
}

// ---------------------------------------------------------------------------------------------------------------------
// Round-robin cursor and per-ring batches (on every core, every start cursor)
// ---------------------------------------------------------------------------------------------------------------------

/// The other cores in increasing order: the source order of this core's inbound slots, computed without `slot`/`cpu_of`.
fn others_of(me: usize, n: usize) -> Vec<usize> {
    (0..n).filter(|&c| c != me).collect()
}

/// Sends `count` numbered messages (from `first`) to `dst` in one batch; all must fit. Returns how many it sent.
fn send_n(arg: usize) -> u64 {
    let (dst, count, first) = unpack(arg);
    let me = get_cpu_id();
    let msgs: Vec<Message> = (0..count as u64).map(|i| data(me, dst, first as u64 + i)).collect();
    let sent = send_batch(dst, &msgs).expect("valid destination");
    assert_eq!(sent, count, "CPU {me}: batch of {count} to CPU {dst} did not fit");
    sent as u64
}

/// On the receiver: every other core has at least `2 · (N − 1)²` messages queued, numbered from 0. For every start
/// cursor, `poll(1)` must serve the sources in slot order (`others[start]`, `others[start + 1]`, ...) and leave the
/// cursor right after the ring it served; every message arrives in order per source.
fn round_robin_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let n = cpu_count();
    let m = n - 1;
    let others = others_of(me, n);
    let mine = local().expect("mesh not up");
    let mut next = [0u64; MAX_TEST_CORES];
    let mut calls = 0;
    for start in 0..m {
        mine.next.set(start);
        for i in 0..2 * m {
            let expected = others[(start + i) % m];
            let mut got = None;
            assert_eq!(poll(1, |src, msg| got = Some((src, msg))), 1, "CPU {me}: poll(1) took nothing");
            let (src, msg) = got.expect("poll returned 1");
            assert_eq!(src, expected, "CPU {me}: cursor {start}, call {i}: served the wrong source");
            check_data(&msg, src, me, next[src]);
            next[src] += 1;
            assert_eq!(mine.next.get(), (start + i + 1) % m, "CPU {me}: cursor not right after the ring served");
            calls += 1;
        }
    }
    assert_eq!(calls, 2 * m * m);
    1
}

/// Every other core floods the receiver; `poll(1)` then visits the sources strictly in turn, on every core (so the
/// slot mapping that skips the receiver itself is exercised in the middle of the range, not only on the BSP).
#[test_case]
fn poll_serves_sources_in_round_robin_order_on_every_core() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    let per_source = 2 * (n - 1) * (n - 1);
    assert!(per_source <= RING_CAPACITY);
    for receiver in 0..n {
        drain_everywhere();
        for src in (0..n).filter(|&s| s != receiver) {
            assert_eq!(run_on(src, send_n, pack(receiver, per_source, 0)), Ok(per_source as u64));
        }
        assert_eq!(run_on(receiver, round_robin_here, 0), Ok(1), "receiver CPU {receiver}");
        drain_everywhere();
    }
}

/// `arg` = (start cursor, max, messages per source). On the receiver: polls once with `max` from `start` and checks
/// the shape of what it got: one contiguous run per source, in slot order from `start`, each run as long as possible
/// (`min(queued, max − taken)`), the source's ring length unchanged during its run (one index publish per ring per
/// call), and the cursor right after the last ring it took from.
fn batches_here(arg: usize) -> u64 {
    let (start, max, k) = unpack(arg);
    let max = if max == 0 { usize::MAX } else { max };
    let me = get_cpu_id();
    let n = cpu_count();
    let m = n - 1;
    let others = others_of(me, n);
    let mine = local().expect("mesh not up");
    mine.next.set(start);
    // (source, messages taken, ring length seen at the run's first message)
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    let taken = poll(max, |src, msg| {
        let len = ring(src, me).len();
        match runs.last_mut() {
            Some((s, count, len_at_start)) if *s == src => {
                assert_eq!(len, *len_at_start, "CPU {me}: ring from CPU {src} published inside a batch");
                check_data(&msg, src, me, *count as u64);
                *count += 1;
            }
            _ => {
                assert!(runs.iter().all(|r| r.0 != src), "CPU {me}: two runs from CPU {src} in one poll");
                check_data(&msg, src, me, 0);
                runs.push((src, 1, len));
            }
        }
    });
    let mut expected = Vec::new();
    let mut left = max;
    let mut last = None;
    for i in 0..m {
        if left == 0 {
            break;
        }
        let take = k.min(left);
        expected.push((others[(start + i) % m], take));
        left -= take;
        last = Some((start + i) % m);
    }
    let got: Vec<(usize, usize)> = runs.iter().map(|&(s, c, _)| (s, c)).collect();
    assert_eq!(got, expected, "CPU {me}: start {start}, max {max}: wrong runs");
    assert_eq!(taken, expected.iter().map(|e| e.1).sum::<usize>());
    for &(src, count, len) in &runs {
        assert_eq!(len, k, "CPU {me}: ring from CPU {src} already partly consumed when its run began");
        assert_eq!(ring(src, me).len(), k - count, "CPU {me}: ring from CPU {src} not published after its run");
    }
    let last = last.expect("k > 0 and max > 0");
    assert_eq!(mine.next.get(), (last + 1) % m, "CPU {me}: start {start}, max {max}: cursor not after the last ring");
    1
}

#[test_case]
fn poll_takes_one_batch_per_ring_and_publishes_each_ring_once() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    let m = n - 1;
    const K: usize = 10;
    for receiver in 0..n {
        for start in 0..m {
            for max in [1, K - 1, K, K + 3, 2 * K, m * K, 0 /* usize::MAX */] {
                drain_everywhere();
                for src in (0..n).filter(|&s| s != receiver) {
                    assert_eq!(run_on(src, send_n, pack(receiver, K, 0)), Ok(K as u64));
                }
                assert_eq!(run_on(receiver, batches_here, pack(start, max, K)), Ok(1));
            }
        }
    }
    drain_everywhere();
}

/// `arg` = (flooder, max, single). On the receiver: for every start cursor, the single message from `single` is
/// served within two `poll(max)` calls, however full `flooder`'s ring is (two non-empty rings: the cursor passes
/// `single` at the latest right after serving `flooder` once).
fn fair_here(arg: usize) -> u64 {
    let (flooder, max, single) = unpack(arg);
    let me = get_cpu_id();
    let mine = local().expect("mesh not up");
    let start_cursor = mine.next.get();
    let mut found = 0;
    let mut calls = 0;
    while found == 0 {
        calls += 1;
        assert!(
            calls <= 2,
            "CPU {me}: max {max}, start {start_cursor}: CPU {single}'s message not served in 2 calls (CPU {flooder} floods)"
        );
        let taken = poll(max, |src, msg| {
            if src == single {
                assert_eq!(msg.tag, 777);
                found += 1;
            } else {
                assert_eq!(src, flooder, "CPU {me}: message from an idle core");
            }
        });
        assert!(taken >= 1 && taken <= max, "CPU {me}: poll({max}) took {taken}");
    }
    assert_eq!(found, 1);
    1
}

fn set_cursor_here(arg: usize) -> u64 {
    local().expect("mesh not up").next.set(arg);
    1
}

/// Every (receiver, flooder, single source) triple, every start cursor, `max` 1, 2, 3 and 8.
#[test_case]
fn a_flooding_source_starves_no_other_on_any_core() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    if n < 3 {
        return;
    }
    let mut cases = 0;
    for receiver in 0..n {
        for flooder in (0..n).filter(|&c| c != receiver) {
            for single in (0..n).filter(|&c| c != receiver && c != flooder) {
                for start in 0..n - 1 {
                    for max in [1, 2, 3, 8] {
                        drain_everywhere();
                        assert_eq!(run_on(flooder, fill, pack(receiver, 0, 0)), Ok(RING_CAPACITY as u64));
                        assert_eq!(run_on(single, send_single, pack(receiver, 0, 0)), Ok(1));
                        assert_eq!(run_on(receiver, set_cursor_here, start), Ok(1));
                        assert_eq!(run_on(receiver, fair_here, pack(flooder, max, single)), Ok(1));
                        cases += 1;
                    }
                }
            }
        }
    }
    assert_eq!(cases, n * (n - 1) * (n - 2) * (n - 1) * 4);
    drain_everywhere();
}

// ---------------------------------------------------------------------------------------------------------------------
// Replies from the poll callback to several cores
// ---------------------------------------------------------------------------------------------------------------------

const REQ: u32 = 5;
const REPLY: u32 = 6;
const FWD: u32 = 7;

fn request(origin: usize, dst: usize, seq: u64) -> Message {
    Message { kind: REQ, flags: 0, tag: seq, payload: payload(origin, dst, seq) }
}

fn reply_to(origin: usize, relay: usize, seq: u64) -> Message {
    Message { kind: REPLY, flags: 0, tag: seq, payload: payload(origin, relay, seq).map(|x| !x) }
}

/// What `relay` forwards to a third core about request `seq` from `origin`.
fn forward(origin: usize, relay: usize, seq: u64) -> Message {
    Message {
        kind: FWD,
        flags: origin as u32,
        tag: seq,
        payload: payload(origin, relay, seq).map(|x| x.rotate_left(7)),
    }
}

/// On the receiver: one `poll` takes one request from every other core and, from inside the callback, replies to the
/// requester and forwards to every core other than itself and the requester (several destinations per callback).
fn answer_and_forward_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let n = cpu_count();
    let mut served = 0u64;
    let mut sends = 0;
    let taken = poll(usize::MAX, |src, msg| {
        assert_eq!(msg, request(src, me, src as u64), "CPU {me}: wrong request from CPU {src}");
        send(src, reply_to(src, me, msg.tag)).expect("reply ring full");
        sends += 1;
        for t in (0..n).filter(|&t| t != me && t != src) {
            send(t, forward(src, me, msg.tag)).expect("forward ring full");
            sends += 1;
        }
        served |= 1 << src;
    });
    assert_eq!(taken, n - 1, "CPU {me}: expected one request from every other core");
    assert_eq!(served.count_ones() as usize, n - 1);
    assert_eq!(sends, (n - 1) * (n - 1), "CPU {me}: sends from the callback");
    1
}

/// On the other cores: exactly one reply from `relay` (to this core's request) and one forward per third core's
/// request, all with the right contents.
fn check_answers_here(arg: usize) -> u64 {
    let (relay, _, _) = unpack(arg);
    let me = get_cpu_id();
    let n = cpu_count();
    let mut replies = 0;
    let mut forwards = 0u64;
    let mut total = 0;
    loop {
        let taken = poll(usize::MAX, |src, msg| {
            assert_eq!(src, relay, "CPU {me}: message from CPU {src}, not the relay");
            match msg.kind {
                REPLY => {
                    assert_eq!(msg, reply_to(me, relay, me as u64), "CPU {me}: wrong reply");
                    replies += 1;
                }
                FWD => {
                    let origin = msg.flags as usize;
                    assert!(origin != me && origin != relay && origin < n, "CPU {me}: forward of {origin}'s request");
                    assert_eq!(msg, forward(origin, relay, origin as u64), "CPU {me}: wrong forward");
                    assert_eq!(forwards & (1 << origin), 0, "CPU {me}: two forwards of {origin}'s request");
                    forwards |= 1 << origin;
                }
                kind => panic!("CPU {me}: unexpected kind {kind}"),
            }
        });
        if taken == 0 {
            break;
        }
        total += taken;
    }
    assert_eq!(replies, 1, "CPU {me}: replies from CPU {relay}");
    assert_eq!(forwards.count_ones() as usize, n - 2, "CPU {me}: forwards from CPU {relay}");
    assert_eq!(total, n - 1);
    1
}

fn send_request(arg: usize) -> u64 {
    let (dst, _, _) = unpack(arg);
    let me = get_cpu_id();
    send(dst, request(me, dst, me as u64)).is_ok() as u64
}

#[test_case]
fn a_poll_callback_replies_and_forwards_to_several_cores() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    for relay in 0..n {
        drain_everywhere();
        for src in (0..n).filter(|&s| s != relay) {
            assert_eq!(run_on(src, send_request, pack(relay, 0, 0)), Ok(1));
        }
        assert_eq!(run_on(relay, answer_and_forward_here, 0), Ok(1), "relay CPU {relay}");
        for c in (0..n).filter(|&c| c != relay) {
            assert_eq!(run_on(c, check_answers_here, pack(relay, 0, 0)), Ok(1), "CPU {c}, relay CPU {relay}");
        }
        assert_mesh_empty();
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// All-to-all request/reply with forwarding, every ring full at the start, refused messages retried
// ---------------------------------------------------------------------------------------------------------------------

static FANOUT: SpinBarrier = SpinBarrier::new();
/// Requests per ordered pair: several times `RING_CAPACITY`, so each ring wraps and fills more than once.
const FANOUT_K: u64 = 1000;

/// Where `relay` forwards request `seq` from `origin`: a third core that varies with `seq`; none with two cores.
fn forward_target(origin: usize, relay: usize, seq: u64, n: usize) -> Option<usize> {
    if n < 3 {
        return None;
    }
    let mut t = (seq % n as u64) as usize;
    while t == origin || t == relay {
        t = (t + 1) % n;
    }
    Some(t)
}

/// Every core sends `FANOUT_K` requests to every other core. Phase 1 (before a barrier, while nobody polls): each core
/// sends until every outbound ring is full and refuses a message, which must come back unchanged and goes to the front
/// of a retry queue. Phase 2: each core retries its queues, polls, and from the `poll` callback replies to the requester
/// and forwards the request to a third core (queued when the ring is full, keeping per-ring order). Each core checks
/// that requests, replies and forwards arrive exactly once, in order per (source, kind), with exact contents. Returns
/// 1 + the number of messages refused (for the caller to check backpressure really happened).
fn fanout(_: usize) -> u64 {
    use alloc::collections::VecDeque;

    let n = cpu_count();
    let me = get_cpu_id();
    let others = || (0..n).filter(move |&c| c != me);
    let mut pending: Vec<VecDeque<Message>> = (0..n).map(|_| VecDeque::new()).collect();
    let mut req_sent = [0u64; MAX_TEST_CORES];
    let mut req_next = [0u64; MAX_TEST_CORES];
    let mut reply_next = [0u64; MAX_TEST_CORES];
    // fwd_next[relay * n + origin]: the next request seq from `origin` that `relay` forwards here.
    let next_fwd_from = |origin: usize, relay: usize, from: u64| {
        (from..FANOUT_K).find(|&s| forward_target(origin, relay, s, n) == Some(me)).unwrap_or(FANOUT_K)
    };
    let mut fwd_next: Vec<u64> = (0..n * n).map(|i| next_fwd_from(i % n, i / n, 0)).collect();
    let mut fwd_expected = 0u64;
    for relay in others() {
        for origin in others().filter(|&o| o != relay) {
            fwd_expected += (0..FANOUT_K).filter(|&s| forward_target(origin, relay, s, n) == Some(me)).count() as u64;
        }
    }
    let mut fwd_got = 0u64;
    let mut refused = 0u64;

    // Phase 1: fill every outbound ring until it refuses.
    for dst in others() {
        loop {
            assert!(req_sent[dst] < FANOUT_K, "CPU {me}: the ring to CPU {dst} never filled");
            let msg = request(me, dst, req_sent[dst]);
            req_sent[dst] += 1;
            if let Err(back) = send(dst, msg).map_err(full) {
                assert_eq!(back, msg, "CPU {me}: the refused request came back changed");
                pending[dst].push_back(back);
                refused += 1;
                break;
            }
        }
        assert_eq!(req_sent[dst], RING_CAPACITY as u64 + 1, "CPU {me}: ring to CPU {dst} refused early or late");
        assert!(ring(me, dst).is_full(), "CPU {me}: ring to CPU {dst} not full");
    }
    assert!(FANOUT.wait(n, Duration::from_secs(2)), "CPU {me}: the other cores never filled their rings");

    // Phase 2.
    let deadline = Deadline::new(LOOP_TIMEOUT);
    // Sends `msg` to `dst` behind anything already queued for `dst`; queues the handed-back message if refused.
    let out = |pending: &mut Vec<VecDeque<Message>>, refused: &mut u64, dst: usize, msg: Message| {
        if !pending[dst].is_empty() {
            pending[dst].push_back(msg);
            return;
        }
        if let Err(back) = send(dst, msg).map_err(full) {
            assert_eq!(back, msg, "the refused message came back changed");
            pending[dst].push_back(back);
            *refused += 1;
        }
    };
    loop {
        for dst in others() {
            while let Some(&front) = pending[dst].front() {
                match send(dst, front).map_err(full) {
                    Ok(()) => {
                        pending[dst].pop_front();
                    }
                    Err(back) => {
                        assert_eq!(back, front, "CPU {me}: a retried message came back changed");
                        refused += 1;
                        break;
                    }
                }
            }
            while req_sent[dst] < FANOUT_K && pending[dst].is_empty() {
                let msg = request(me, dst, req_sent[dst]);
                req_sent[dst] += 1;
                out(&mut pending, &mut refused, dst, msg);
            }
        }
        poll(32, |src, msg| {
            assert!(src != me && src < n, "CPU {me}: message from impossible source {src}");
            match msg.kind {
                REQ => {
                    assert_eq!(
                        msg,
                        request(src, me, req_next[src]),
                        "CPU {me}: request from CPU {src} wrong/out of order"
                    );
                    req_next[src] += 1;
                    out(&mut pending, &mut refused, src, reply_to(src, me, msg.tag));
                    if let Some(t) = forward_target(src, me, msg.tag, n) {
                        out(&mut pending, &mut refused, t, forward(src, me, msg.tag));
                    }
                }
                REPLY => {
                    assert_eq!(
                        msg,
                        reply_to(me, src, reply_next[src]),
                        "CPU {me}: reply from CPU {src} wrong/out of order"
                    );
                    reply_next[src] += 1;
                }
                FWD => {
                    let origin = msg.flags as usize;
                    assert!(origin < n && origin != src && origin != me, "CPU {me}: forward of CPU {origin}'s request");
                    let next = &mut fwd_next[src * n + origin];
                    assert_eq!(msg, forward(origin, src, *next), "CPU {me}: forward from CPU {src} wrong/out of order");
                    *next = next_fwd_from(origin, src, *next + 1);
                    fwd_got += 1;
                }
                kind => panic!("CPU {me}: unexpected kind {kind}"),
            }
        });
        let done = others().all(|c| {
            req_sent[c] == FANOUT_K && pending[c].is_empty() && req_next[c] == FANOUT_K && reply_next[c] == FANOUT_K
        }) && fwd_got == fwd_expected;
        if done {
            break;
        }
        deadline.check(&|| {
            alloc::format!(
                "sent {:?}, requests in {:?}, replies {:?}, forwards {fwd_got}/{fwd_expected}",
                &req_sent[..n],
                &req_next[..n],
                &reply_next[..n]
            )
        });
    }
    assert!(FANOUT.wait(n, Duration::from_secs(2)), "CPU {me}: the other cores never finished");
    assert_eq!(poll(usize::MAX, |_, _| {}), 0, "CPU {me}: extra messages after the fan-out");
    if n >= 3 {
        assert!(fwd_expected > 0, "CPU {me}: no forwards expected: the forwarding part is vacuous");
    }
    1 + refused
}

#[test_case]
fn all_to_all_requests_replies_and_forwards_survive_full_rings() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    drain_everywhere();
    let mut took_part = 0;
    let mut refused = 0;
    let start = time::tsc::read();
    run_on_all(fanout, 0, |_, r| {
        took_part += 1;
        refused += r - 1;
    })
    .expect("run_on_all failed");
    // Logged to see the margin to `LOOP_TIMEOUT` (KVM debug ~ms, TCG well under a second).
    info!("mesh: fan-out took {} us, {refused} sends refused", ticks_to_ns(time::tsc::read() - start) / 1000);
    assert_eq!(took_part, n);
    // Phase 1 alone refuses one request per ordered pair.
    assert!(refused >= (n * (n - 1)) as u64, "only {refused} refusals: backpressure was not exercised");
    assert_mesh_empty();
}

// ---------------------------------------------------------------------------------------------------------------------
// Measurements (logged, not asserted)
// ---------------------------------------------------------------------------------------------------------------------

#[test_case]
fn measure_ping_pong_latency() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    // Two APs if there are, so the BSP's test loop is not on either side.
    let (a, b) = if n >= 3 { (1, 2) } else { (0, 1) };
    ping_pong(a, b, 10_000, true);
}

const THROUGHPUT_WINDOW: Duration = Duration::from_millis(100);
const THROUGHPUT_BATCH: usize = 32;

/// Message `seq` of the throughput run to `dst`: every field derived from `seq`, so the sink checks the whole line.
fn flood_message(dst: usize, seq: u64) -> Message {
    Message {
        kind: DATA,
        flags: dst as u32,
        tag: seq,
        payload: [seq, !seq, seq.rotate_left(17), seq ^ 0x5EED, seq, !seq],
    }
}

/// Sends numbered batches to `dst` for `THROUGHPUT_WINDOW`, then a `STOP` carrying the count. Returns the elapsed TSC
/// ticks.
fn flood(dst: usize) -> u64 {
    let mut batch = [Message::default(); THROUGHPUT_BATCH];
    let window = time::nanos_to_tsc(THROUGHPUT_WINDOW);
    let deadline = Deadline::new(LOOP_TIMEOUT);
    let start = time::tsc::read();
    let mut seq = 0u64;
    while time::tsc::read() - start < window {
        for (i, slot) in batch.iter_mut().enumerate() {
            *slot = flood_message(dst, seq + i as u64);
        }
        seq += send_batch(dst, &batch).expect("valid destination") as u64;
    }
    send_retry(dst, Message { kind: STOP, flags: 0, tag: seq, payload: [0; 6] }, &deadline);
    time::tsc::read() - start
}

/// Receives from `src` until `STOP`, checking the order; returns the count.
fn sink(src: usize) -> u64 {
    let me = get_cpu_id();
    let deadline = Deadline::new(LOOP_TIMEOUT);
    let mut next = 0u64;
    let mut stopped = false;
    while !stopped {
        let taken = poll(256, |from, msg| {
            assert_eq!(from, src);
            if msg.kind == STOP {
                assert_eq!(msg.tag, next, "CPU {me}: STOP count differs from the messages received");
                stopped = true;
            } else {
                assert_eq!(msg, flood_message(me, next), "CPU {me}: message {next} wrong or out of order");
                next += 1;
            }
        });
        if taken == 0 {
            deadline.check(&|| alloc::format!("no STOP from CPU {src} after {next} messages"));
        }
    }
    next
}

static THROUGHPUT: [core::sync::atomic::AtomicU64; 2] =
    [core::sync::atomic::AtomicU64::new(0), core::sync::atomic::AtomicU64::new(0)];

fn throughput_roles(arg: usize) -> u64 {
    let (a, b, _) = unpack(arg);
    let me = get_cpu_id();
    if me == a {
        THROUGHPUT[0].store(flood(b), core::sync::atomic::Ordering::Relaxed);
        1
    } else if me == b {
        THROUGHPUT[1].store(sink(a), core::sync::atomic::Ordering::Relaxed);
        1
    } else {
        0
    }
}

#[test_case]
fn measure_one_way_throughput() {
    let _raw = crate::reactor::detach_mesh();
    let n = cores();
    let (a, b) = if n >= 3 { (1, 2) } else { (0, 1) };
    drain_everywhere();
    let mut took_part = 0;
    run_on_all(throughput_roles, pack(a, b, 0), |_, one| took_part += one).expect("run_on_all failed");
    assert_eq!(took_part, 2);
    let ticks = THROUGHPUT[0].load(core::sync::atomic::Ordering::Relaxed);
    let count = THROUGHPUT[1].load(core::sync::atomic::Ordering::Relaxed);
    let ns = ticks_to_ns(ticks).max(1);
    assert!(count > 0, "no messages got through");
    info!(
        "mesh: one-way CPU {a} -> CPU {b}, batches of {THROUGHPUT_BATCH}: {count} messages in {} us = {} msgs/s",
        ns / 1000,
        u128::from(count) * 1_000_000_000 / u128::from(ns)
    );
    assert_mesh_empty();
}

// ---------------------------------------------------------------------------------------------------------------------
// Calls from inside a poll callback
// ---------------------------------------------------------------------------------------------------------------------

static LATE_CALL_RAN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn mark_late_call(_: usize) -> u64 {
    // Runs on CPU 3: must not run while CPU 3 is inside `poll`.
    assert!(!super::polling_here(), "CPU {}: a call ran inside a poll callback", get_cpu_id());
    LATE_CALL_RAN.store(true, core::sync::atomic::Ordering::Release);
    1
}

/// On CPU 1, called by CPU 3 from inside its `poll` callback: calls back to CPU 3, which must not serve it now.
fn call_back_to_three(_: usize) -> u64 {
    let r = crate::cpu::smp::call::run_on_with_timeout(3, mark_late_call, 0, Duration::from_millis(20));
    assert_eq!(r, Err(crate::cpu::smp::call::CallError::Timeout(3)), "CPU 3 served a call while polling");
    1
}

/// On CPU 3: polls one message and, from the callback, calls CPU 1 (which calls back). Returns 1.
fn poll_and_call(_: usize) -> u64 {
    let mut inner = None;
    let taken = poll(1, |src, _| {
        assert!(super::polling_here());
        inner = Some(run_on(1, call_back_to_three, src));
        assert!(!LATE_CALL_RAN.load(core::sync::atomic::Ordering::Acquire), "the call back ran inside poll");
    });
    assert_eq!(taken, 1);
    assert_eq!(inner, Some(Ok(1)));
    assert!(!super::polling_here());
    1
}

/// A waiting core does not serve incoming calls while it is inside `poll` (such a call could `poll` again): CPU 3
/// polls, its callback calls CPU 1, CPU 1 calls back to CPU 3, and that call only runs after `poll` returned.
/// Poisons the call slot (target 3, caller 1) for the rest of the binary (its call timed out): the last test here, and
/// no later test calls CPU 3 from CPU 1.
#[test_case]
fn calls_to_a_polling_core_wait_until_poll_returns() {
    let _raw = crate::reactor::detach_mesh();
    if cores() < 4 {
        return;
    }
    drain_everywhere();
    assert_eq!(send(3, data(0, 3, 0)), Ok(()));
    assert_eq!(run_on(3, poll_and_call, 0), Ok(1));
    // CPU 3 is back in its idle loop: the late call runs now.
    let deadline = Deadline::new(Duration::from_secs(2));
    while !LATE_CALL_RAN.load(core::sync::atomic::Ordering::Acquire) {
        deadline.check(&|| alloc::string::String::from("the deferred call never ran on CPU 3"));
        core::hint::spin_loop();
    }
    assert_mesh_empty();
}
