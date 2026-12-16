//! Two-thread stress test: the driver on one thread, the simulated device on another, sharing one queue's block the
//! way a real device does (through the indices' Release/Acquire handover and the notification fence). The device
//! derives each completion's length from the descriptor's contents, so a descriptor read before the driver's writes
//! are visible shows up as a wrong length (and as a data race under miri, which runs this file with several scheduler
//! seeds).

mod common;

use std::{
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use common::setup;
use virtio_core::queue::Direction;

/// Buffers per run: enough to wrap the 16-bit indices in release, fewer in debug, a few hundred under miri.
const ITEMS: u32 = if cfg!(miri) {
    300
} else if cfg!(debug_assertions) {
    200_000
} else {
    2_000_000
};

const BUF: u64 = 0x10_0000;

/// Sets its flag when dropped: when a side ends, normally or by a panic (a failed assertion), so the other side's
/// waits end too. Without it a panic on one side leaves the other spinning for ever and the test hangs instead of
/// failing.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn backoff() {
    if cfg!(miri) {
        thread::yield_now();
    } else {
        spin_loop();
    }
}

#[test]
fn every_buffer_completes_once_with_the_length_its_descriptor_implies() {
    let s = setup(16);
    let (mut queue, mut device, _block) = (s.queue, s.device, s.block);
    let done = AtomicBool::new(false);
    thread::scope(|sc| {
        sc.spawn(|| {
            let mut round = 0u32;
            while !done.load(Ordering::Relaxed) {
                let mut taken = device.take_avail();
                if taken.is_empty() {
                    backoff();
                    continue;
                }
                round = round.wrapping_add(1);
                // Toggle notification suppression now and then; complete out of order.
                device.set_no_notify(round % 3 == 0);
                if round % 2 == 0 {
                    taken.reverse();
                }
                let elems: Vec<(u32, u32)> = taken
                    .iter()
                    .map(|(id, d)| {
                        let token = ((d.addr - BUF) / 0x800) as u32;
                        (u32::from(*id), token % d.len)
                    })
                    .collect();
                // Complete in up to two parts.
                let split = elems.len() / 2;
                device.complete(&elems[..split]);
                device.complete(&elems[split..]);
            }
        });

        let _done = StopOnDrop(&done);
        let mut sent = 0u32;
        let mut received = 0u32;
        let mut sum = 0u64;
        let mut notifies = 0u32;
        while received < ITEMS {
            let mut pushed = 0;
            while sent < ITEMS && pushed < 5 {
                let len = 64 + sent % 1000;
                match queue.push(BUF + u64::from(sent) * 0x800, len, Direction::DeviceWrites, sent) {
                    Ok(_) => {
                        sent += 1;
                        pushed += 1;
                    }
                    Err(_) => break,
                }
            }
            if queue.publish() {
                notifies += 1;
            }
            let mut got = false;
            while let Some(c) = queue.pop_used().expect("device bug in a correct device") {
                let posted = 64 + c.token % 1000;
                assert_eq!(c.len, c.token % posted, "token {}: descriptor seen stale", c.token);
                sum += u64::from(c.token);
                received += 1;
                got = true;
            }
            if !got {
                backoff();
            }
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(sum, u64::from(ITEMS) * u64::from(ITEMS - 1) / 2, "a token was lost or duplicated");
        assert_eq!(queue.outstanding(), 0);
        assert!(notifies > 0, "the device never wanted a notification");
    });
}

/// The notification decision is a store-buffering race (Linux `virtqueue_kick_prepare`): the driver stores
/// `avail.idx`, then loads `used.flags`; a device that finishes its work clears `NO_NOTIFY`, then re-loads `avail.idx`
/// before it goes idle (QEMU `virtio_queue_set_notification`, `smp_mb`, re-check). With a full fence on both sides at
/// least one of them sees the other's store: the driver notifies, or the device sees the new buffer. Each round runs
/// the race once from the "device busy" state (`NO_NOTIFY` set), both threads released by a barrier.
///
/// Miri's weak-memory emulation lets a load read a stale store-buffer value: with `publish`'s `SeqCst` fence removed
/// (or weakened to `AcqRel`) this fails within the first 10 rounds for every seed tried (0..6), so miri runs 40;
/// natively it is only a smoke test (x86 rarely shows the reordering at this timing).
#[test]
fn the_notification_decision_never_misses_a_device_going_idle() {
    use std::sync::{
        Barrier,
        atomic::{Ordering::SeqCst, fence},
    };
    const ROUNDS: usize = if cfg!(miri) { 40 } else { 1000 };
    let (mut notified, mut device_saw) = (0, 0);
    for round in 0..ROUNDS {
        let s = setup(4);
        let (mut queue, device, _block) = (s.queue, s.device, s.block);
        device.set_no_notify(true);
        queue.push(BUF, 64, Direction::DeviceReads, 0).unwrap();
        let start = Barrier::new(2);
        let (notify, seen) = thread::scope(|sc| {
            let dev = sc.spawn(|| {
                let device = device;
                start.wait();
                device.set_no_notify(false);
                fence(SeqCst);
                device.avail_idx()
            });
            start.wait();
            let notify = queue.publish();
            (notify, dev.join().unwrap())
        });
        assert_eq!(queue.unpublished(), 0);
        assert!(notify || seen == 1, "round {round}: no notification and the device went idle without the buffer");
        notified += usize::from(notify);
        device_saw += usize::from(seen == 1);
    }
    // Both sides' views occur (measured under miri: ~90% notified, ~13% seen by the device, some both); logged only.
    println!("notify race: {notified} notified, {device_saw} seen by the device in {ROUNDS} rounds");
}

/// The interrupt decision before a driver sleeps is the same store-buffering race the other way round (Linux
/// `virtqueue_enable_cb_prepare` + `virtqueue_poll`; QEMU `virtio_should_notify`): the driver clears `NO_INTERRUPT`,
/// fences, then checks `used.idx` (`has_used`); the device publishes a completion, fences, then loads `avail.flags`
/// and interrupts if the flag is clear. At least one side must see the other's store, or the driver sleeps with a
/// completion waiting and no interrupt coming (a lost wake-up). Each round starts with interrupts suppressed and one
/// buffer outstanding, both threads released by a barrier.
#[test]
fn the_interrupt_decision_never_misses_a_completion() {
    use std::sync::{
        Barrier,
        atomic::{Ordering::SeqCst, fence},
    };
    use virtio_core::queue::AVAIL_F_NO_INTERRUPT;
    const ROUNDS: usize = if cfg!(miri) { 40 } else { 1000 };
    let (mut interrupted, mut driver_saw) = (0, 0);
    for round in 0..ROUNDS {
        let s = setup(4);
        let (mut queue, mut device, _block) = (s.queue, s.device, s.block);
        queue.push(BUF, 64, Direction::DeviceWrites, 0).unwrap();
        queue.publish();
        let id = device.take_avail()[0].0;
        let start = Barrier::new(2);
        let (saw, interrupt) = thread::scope(|sc| {
            let dev = sc.spawn(|| {
                let mut device = device;
                start.wait();
                device.complete(&[(u32::from(id), 1)]);
                fence(SeqCst);
                device.avail_flags() & AVAIL_F_NO_INTERRUPT == 0
            });
            start.wait();
            queue.enable_interrupts();
            let saw = queue.has_used();
            (saw, dev.join().unwrap())
        });
        assert!(saw || interrupt, "round {round}: the driver would sleep on a completion and no interrupt comes");
        interrupted += usize::from(interrupt);
        driver_saw += usize::from(saw);
    }
    println!("interrupt race: {interrupted} interrupted, {driver_saw} seen by the driver in {ROUNDS} rounds");
}

/// The same race with both sides on long-lived threads that meet at a spin barrier every round and then wait a
/// random few spins each, so their store and load land within nanoseconds of each other (thread start-up in the test
/// above spreads them by microseconds; this one catches a missing fence on x86 in a fraction of a second, where that
/// one needs miri). Hardening (test-engineer, roadmap 4.3c).
#[test]
fn the_interrupt_decision_never_misses_a_completion_on_aligned_threads() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst, fence};
    use virtio_core::queue::AVAIL_F_NO_INTERRUPT;
    const ROUNDS: u64 = if cfg!(miri) { 30 } else { 300_000 };
    let s = setup(4);
    let (mut queue, mut device, _block) = (s.queue, s.device, s.block);
    // Round handshake: the driver posts a buffer (`POSTED`), the device takes it (`TAKEN`), both arrive (`ARRIVED`,
    // two per round), race, and the device reports what it saw (`RESULT`: round << 1 | interrupt).
    let (posted, taken, arrived, result) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    // Set by the driver when a round fails, so the device thread stops instead of waiting forever.
    let stop = AtomicBool::new(false);
    let spin_until = |a: &AtomicU64, v: u64| {
        while a.load(SeqCst) < v {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            backoff();
        }
        true
    };
    let (mut interrupted, mut driver_saw) = (0u64, 0u64);
    let mut failed = None;
    thread::scope(|sc| {
        sc.spawn(|| {
            let _stop = StopOnDrop(&stop);
            let mut seed = 0x9E37_79B9_7F4A_7C15u64;
            for round in 1..=ROUNDS {
                if !spin_until(&posted, round) {
                    return;
                }
                let id = device.take_avail()[0].0;
                taken.store(round, SeqCst);
                arrived.fetch_add(1, SeqCst);
                if !spin_until(&arrived, 2 * round) {
                    return;
                }
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                for _ in 0..seed % 8 {
                    spin_loop();
                }
                device.complete(&[(u32::from(id), 1)]);
                fence(SeqCst);
                let interrupt = device.avail_flags() & AVAIL_F_NO_INTERRUPT == 0;
                result.store(round << 1 | u64::from(interrupt), SeqCst);
            }
        });
        let _stop = StopOnDrop(&stop);
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        for round in 1..=ROUNDS {
            queue.disable_interrupts();
            queue.push(BUF, 64, Direction::DeviceWrites, round as u32).unwrap();
            queue.publish();
            posted.store(round, SeqCst);
            // `false`: the device side ended early (it panicked); its panic fails the test when the scope joins.
            if !spin_until(&taken, round) {
                break;
            }
            arrived.fetch_add(1, SeqCst);
            if !spin_until(&arrived, 2 * round) {
                break;
            }
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            for _ in 0..seed % 8 {
                spin_loop();
            }
            queue.enable_interrupts();
            let saw = queue.has_used();
            if !spin_until(&result, round << 1) {
                break;
            }
            let interrupt = result.load(SeqCst) & 1 != 0;
            if !(saw || interrupt) {
                failed = Some(round);
                stop.store(true, Ordering::Relaxed);
                break;
            }
            interrupted += u64::from(interrupt);
            driver_saw += u64::from(saw);
            assert_eq!(
                queue.pop_used().unwrap().map(|c| c.token),
                Some(round as u32),
                "round {round}: completion lost"
            );
        }
    });
    assert_eq!(failed, None, "the driver would sleep on a completion and no interrupt comes (round)");
    if !cfg!(miri) {
        assert!(interrupted > 0 && driver_saw > 0, "one side never won: the threads did not race");
    }
    println!("aligned interrupt race: {interrupted} interrupted, {driver_saw} seen by the driver in {ROUNDS} rounds");
}
