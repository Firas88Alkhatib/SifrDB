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
