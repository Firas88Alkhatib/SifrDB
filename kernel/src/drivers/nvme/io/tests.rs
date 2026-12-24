//! In-QEMU tests of the per-core I/O queues against QEMU's NVMe controller (xtask: 1 GiB namespace of 512-byte
//! blocks, `snapshot=on`, MDTS 7, 64 queue pairs). Every test starts storage (`storage::start` on a fresh `init`) and
//! stops it before it ends; the boot's storage was stopped by the test entry point (`snapshot_after_boot`).

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::Cell,
    future::{Future, poll_fn},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    task::Poll,
};

use nvme_core::{cmd::nvm, cqe::Status};

use super::{DEPTH, Disk, IO_ENTRIES, IoStats, LIVE_INSTANCE, disk, stats, with_queue_for_test};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    dma::{self, DmaBuf, SizeClass},
    drivers::{
        block::{BlockDevice, IoError, pages_for},
        nvme::{init, storage},
    },
    reactor::{self, DeviceSlot, block_on, halts, is_sleeping, sleep_calloffs, spawn, spawn_on},
    run_on,
    time::{self, Duration},
};

/// Generous for TCG.
const WAIT: Duration = Duration::from_secs(60);

fn start() -> storage::Started {
    let c = init().unwrap_or_else(|e| panic!("nvme init: {e:?}"));
    storage::start(c).unwrap_or_else(|e| panic!("storage::start: {e:?}"))
}

fn stop() {
    storage::stop().unwrap_or_else(|e| panic!("storage::stop: {e:?}"));
}

fn spin_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = time::now() + timeout;
    while !done() {
        if time::now() > deadline {
            return done();
        }
        core::hint::spin_loop();
    }
    true
}

fn my_disk() -> Disk {
    disk().unwrap_or_else(|| panic!("CPU {} has no I/O queue", get_cpu_id()))
}

/// `n` fresh 4 KiB buffers of this core's pool, filled with `fill`.
fn pages(n: usize, fill: u8) -> Box<[Option<DmaBuf>]> {
    (0..n)
        .map(|_| {
            let mut b = dma::alloc(SizeClass::Block).expect("a block buffer");
            b.as_bytes_mut().fill(fill);
            Some(b)
        })
        .collect()
}

/// The pattern word `w` of a transfer at namespace-relative block `lba` written by `core` in `round`.
fn word(core: usize, round: u64, lba: u64, w: u64) -> u64 {
    ((core as u64) << 56 ^ round << 40 ^ (lba * 64 + w)).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1
}

/// Fills `bytes` bytes of `pages` with the pattern (words counted from block `lba`, 64 words per 512 bytes).
fn fill(pages: &mut [Option<DmaBuf>], bytes: usize, core: usize, round: u64, lba: u64) {
    let mut w = 0u64;
    for page in pages.iter_mut() {
        let b = page.as_mut().expect("page").as_bytes_mut();
        for chunk in b.as_chunks_mut::<8>().0 {
            if (w as usize) * 8 >= bytes {
                return;
            }
            *chunk = word(core, round, lba, w).to_le_bytes();
            w += 1;
        }
    }
}

/// The first word of `pages` (the first `bytes` bytes) that differs from the pattern, if any.
fn mismatch(pages: &[Option<DmaBuf>], bytes: usize, core: usize, round: u64, lba: u64) -> Option<u64> {
    let mut w = 0u64;
    for page in pages {
        let b = page.as_ref()?.as_bytes();
        for chunk in b.as_chunks::<8>().0 {
            if (w as usize) * 8 >= bytes {
                return None;
            }
            if u64::from_le_bytes(*chunk) != word(core, round, lba, w) {
                return Some(w);
            }
            w += 1;
        }
    }
    None
}

/// Completes on its second poll (one more pass of the loop).
fn yield_now() -> impl Future<Output = ()> {
    let mut yielded = false;
    poll_fn(move |cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
}

/// Block buffers of this core's pool in use (carved minus free, after taking back remote frees).
fn blocks_in_use() -> usize {
    dma::reclaim(SizeClass::Block);
    let s = dma::stats(SizeClass::Block).expect("dma pools");
    s.carved - s.free_local
}

fn queue_stats(cpu: usize) -> IoStats {
    fn get(_: usize) -> u64 {
        let s = stats().unwrap_or_default();
        // Packed for `run_on`: submitted (32 bits), full (16), max in flight (16).
        s.submitted.min(u32::MAX.into()) << 32 | s.full.min(0xFFFF) << 16 | s.max_in_flight.min(0xFFFF)
    }
    if cpu == get_cpu_id() {
        return stats().unwrap_or_default();
    }
    let v = run_on(cpu, get, 0).expect("stats");
    IoStats { submitted: v >> 32, full: v >> 16 & 0xFFFF, max_in_flight: v & 0xFFFF, ..IoStats::default() }
}

// ---------------------------------------------------------------------------------------------------------------------
// Every core at once

/// Transfer sizes in 512-byte blocks: one block, 8 KiB over two pages (PRP2), 12 KiB (a PRP list), MDTS (512 KiB:
/// a full list of 127 entries) and more than MDTS (split into three commands).
const SIZES: [u64; 5] = [1, 16, 24, 1024, 2 * 1024 + 8];
const ROUNDS: u64 = 12;

/// Per core: 0 running, 1 passed, else a failure code (`fail_code`).
static RESULT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static ARRIVED: AtomicUsize = AtomicUsize::new(0);
static ARRIVED_AGAIN: AtomicUsize = AtomicUsize::new(0);
static TRANSFERS: AtomicU64 = AtomicU64::new(0);

/// A failure: what (1 write, 2 read, 3 mismatch, 4 final mismatch, 5 no queue), the round, the size index and a detail.
fn fail_code(what: u64, round: u64, size: usize, detail: u64) -> u64 {
    what << 56 | round << 48 | (size as u64) << 40 | detail & 0xFF_FFFF_FFFF
}

/// Waits (yielding) until `counter` reaches `n`.
async fn barrier(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(1, Ordering::AcqRel);
    while counter.load(Ordering::Acquire) < n {
        yield_now().await;
    }
}

/// Where size `i` goes in round `round` of a range of `blocks` blocks: spread over the range, the last round at its
/// end.
fn lba_of(blocks: u64, round: u64, i: usize, size: u64) -> u64 {
    if round == ROUNDS - 1 {
        // Disjoint per size, packed at the end of the range (final verification).
        let below: u64 = SIZES[i + 1..].iter().sum();
        return blocks - below - size;
    }
    (round * 7919 + i as u64 * 104_729) * 17 % (blocks - 2 * 4096)
}

async fn rounds(cores: usize) {
    let me = get_cpu_id();
    let result = &RESULT[me];
    let Some(d) = disk() else {
        result.store(fail_code(5, 0, 0, 0), Ordering::Release);
        return;
    };
    barrier(&ARRIVED, cores).await;
    for round in 0..ROUNDS {
        for (i, &size) in SIZES.iter().enumerate() {
            let lba = lba_of(d.blocks(), round, i, size);
            let n = pages_for(d.block_size(), size);
            let bytes = (size * u64::from(d.block_size())) as usize;
            let mut out = pages(n, 0);
            fill(&mut out, bytes, me, round, lba);
            if let Err(e) = d.write(lba, size, &mut out).await {
                crate::s_println!("nvme test: CPU {me} write round {round} size {size}: {e:?}");
                result.store(fail_code(1, round, i, 0), Ordering::Release);
                return;
            }
            let mut back = pages(n, 0xEE);
            if let Err(e) = d.read(lba, size, &mut back).await {
                crate::s_println!("nvme test: CPU {me} read round {round} size {size}: {e:?}");
                result.store(fail_code(2, round, i, 0), Ordering::Release);
                return;
            }
            if let Some(w) = mismatch(&back, bytes, me, round, lba) {
                result.store(fail_code(3, round, i, w), Ordering::Release);
                return;
            }
            TRANSFERS.fetch_add(2, Ordering::Relaxed);
        }
    }
    if d.flush().await.is_err() {
        result.store(fail_code(1, ROUNDS, 0, 1), Ordering::Release);
        return;
    }
    // Every core finished writing: what this core wrote last is still there (no other core's write landed in its
    // range).
    barrier(&ARRIVED_AGAIN, cores).await;
    for (i, &size) in SIZES.iter().enumerate() {
        let lba = lba_of(d.blocks(), ROUNDS - 1, i, size);
        let bytes = (size * u64::from(d.block_size())) as usize;
        let mut back = pages(pages_for(d.block_size(), size), 0xEE);
        let ok = d.read(lba, size, &mut back).await.is_ok();
        if !ok || mismatch(&back, bytes, me, ROUNDS - 1, lba).is_some() {
            result.store(fail_code(4, ROUNDS - 1, i, 0), Ordering::Release);
            return;
        }
    }
    result.store(1, Ordering::Release);
}

/// Every core writes distinct patterns to its own range and reads them back, all at the same time (a barrier before
/// the first transfer), over every transfer shape: one block, two pages, a PRP list, MDTS, and more than MDTS (split);
/// at the end each core re-reads what it wrote last, after every core finished writing.
#[test_case]
fn nvme_every_core_writes_and_reads_back_its_range_at_once() {
    let started = start();
    let cores = cpu_count();
    assert!(cores >= 2, "QEMU runs -smp 4: the test must cross cores");
    assert_eq!(started.queues as usize, cores);
    assert_eq!(started.range_blocks, (1 << 30) / 512 / cores as u64 / 2048 * 2048);
    for r in &RESULT[..cores] {
        r.store(0, Ordering::Relaxed);
    }
    ARRIVED.store(0, Ordering::Relaxed);
    ARRIVED_AGAIN.store(0, Ordering::Relaxed);
    TRANSFERS.store(0, Ordering::Relaxed);
    let before: Vec<IoStats> = (0..cores).map(queue_stats).collect();
    for cpu in 1..cores {
        spawn_on(cpu, rounds, cores).unwrap_or_else(|e| panic!("spawn on CPU {cpu}: {e:?}"));
    }
    let start = time::now();
    block_on(async {
        rounds(cores).await;
        // Keep serving this core while the others finish.
        while RESULT[..cores].iter().any(|r| r.load(Ordering::Acquire) == 0) && time::now() < start + WAIT {
            yield_now().await;
        }
    });
    let took = time::now() - start;
    for (cpu, r) in RESULT[..cores].iter().enumerate() {
        let r = r.load(Ordering::Acquire);
        assert_eq!(r, 1, "CPU {cpu}: failure {:#x} (what, round, size index, detail)", r);
    }
    let transfers = TRANSFERS.load(Ordering::Relaxed);
    assert_eq!(transfers, cores as u64 * ROUNDS * SIZES.len() as u64 * 2);
    for (cpu, before) in before.iter().enumerate() {
        let s = queue_stats(cpu);
        // Each transfer above MDTS is three commands; plus the flush and the final reads.
        let per_round: u64 = SIZES.iter().map(|&s| 2 * s.div_ceil(1024)).sum();
        let expected = ROUNDS * per_round + 1 + SIZES.iter().map(|&s| s.div_ceil(1024)).sum::<u64>();
        assert_eq!(s.submitted - before.submitted, expected, "CPU {cpu}: commands submitted");
    }
    crate::s_println!("nvme: {transfers} transfers on {cores} cores at once in {} ms", took.as_millis());
    // Placement, computed independently of the driver's range mapping: the BSP reads every core's last round at the
    // namespace LBA `core × range + relative` (the test hook skips the range check) and finds that core's stamp.
    let range = started.range_blocks;
    let d = my_disk();
    block_on(async {
        for cpu in 0..cores {
            for (i, &size) in SIZES.iter().enumerate() {
                let rel = lba_of(range, ROUNDS - 1, i, size);
                let bytes = (size * 512) as usize;
                let mut back = pages(pages_for(512, size), 0xEE);
                let abs = cpu as u64 * range + rel;
                assert_eq!(d.raw(nvm::READ, abs, size, &mut back).await, Ok(()), "CPU {cpu} size {size}");
                let w = mismatch(&back, bytes, cpu, ROUNDS - 1, rel);
                assert_eq!(w, None, "CPU {cpu}'s data is not at namespace LBA {abs} (size {size}): word {w:?}");
            }
        }
    });
    stop();
}

// ---------------------------------------------------------------------------------------------------------------------
// Refusals and errors

/// A transfer outside the core's range, a block count of 0, or pages that do not fit the transfer are refused at the
/// first poll, before anything is submitted, and the pages are left as they were.
#[test_case]
fn nvme_io_outside_the_range_or_with_bad_pages_is_refused_before_submission() {
    start();
    let d = my_disk();
    let size = d.blocks();
    let before = stats().expect("stats").submitted;
    block_on(async {
        let mut p = pages(1, 0x11);
        let cases = [(size, 1), (size - 1, 2), (0, 0), (u64::MAX, 1)];
        for (lba, blocks) in cases {
            let got = d.read(lba, blocks, &mut p[..pages_for(512, blocks)]).await;
            assert_eq!(got, Err(IoError::OutOfRange { lba, blocks, size }), "lba {lba} blocks {blocks}");
            let got = d.write(lba, blocks, &mut p[..pages_for(512, blocks)]).await;
            assert!(matches!(got, Err(IoError::OutOfRange { .. })), "write lba {lba}: {got:?}");
        }
        assert!(p[0].is_some(), "a refused request took its page");
        // The last block of the range is fine.
        assert_eq!(d.write(size - 1, 1, &mut p).await, Ok(()));
        // Too few, too many, a missing page, a page of the wrong class.
        let mut two = pages(2, 0);
        assert_eq!(d.read(0, 16, &mut two[..1]).await, Err(IoError::Buffers));
        assert_eq!(d.read(0, 8, &mut two).await, Err(IoError::Buffers));
        let taken = two[1].take();
        assert_eq!(d.read(0, 16, &mut two).await, Err(IoError::Buffers));
        two[1] = taken;
        let mut packet = [Some(dma::alloc(SizeClass::Packet).expect("packet buffer"))];
        assert_eq!(d.read(0, 1, &mut packet).await, Err(IoError::Buffers));
        assert!(two.iter().all(Option::is_some) && packet[0].is_some());
    });
    assert_eq!(stats().expect("stats").submitted, before + 1, "only the valid write was submitted");
    stop();
}

/// A read or write past the namespace (through the test hook that skips the range check) completes with LBA Out of
/// Range (DNR) instead of hanging; its pages come back and the queue keeps working.
#[test_case]
fn nvme_lba_beyond_the_namespace_is_an_error_status() {
    start();
    let d = my_disk();
    let nsze = (1 << 30) / 512;
    block_on(async {
        let mut p = pages(1, 0x22);
        for (op, lba, blocks) in [(nvm::READ, nsze, 1), (nvm::WRITE, nsze - 1, 2), (nvm::READ, u64::MAX, 1)] {
            let mut pp = pages(pages_for(512, blocks), 0);
            let got = d.raw(op, lba, blocks, &mut pp).await;
            assert_eq!(got, Err(IoError::Status { opcode: op, status: Status::LBA_OUT_OF_RANGE_DNR }), "lba {lba}");
            assert!(pp.iter().all(Option::is_some), "the pages of a failed command came back");
        }
        fill(&mut p, 512, 0, 99, 0);
        assert_eq!(d.write(0, 1, &mut p).await, Ok(()));
        let mut back = pages(1, 0);
        assert_eq!(d.read(0, 1, &mut back).await, Ok(()));
        assert_eq!(mismatch(&back, 512, 0, 99, 0), None);
    });
    let s = stats().expect("stats");
    assert!(s.errors >= 3, "{s:?}");
    stop();
}

/// Flush completes, alone and after writes.
#[test_case]
fn nvme_flush_completes() {
    start();
    let d = my_disk();
    block_on(async {
        assert_eq!(d.flush().await, Ok(()));
        let mut p = pages(2, 0x33);
        assert_eq!(d.write(100, 16, &mut p).await, Ok(()));
        assert_eq!(d.flush().await, Ok(()));
    });
    stop();
}

// ---------------------------------------------------------------------------------------------------------------------
// Backpressure

/// Tasks of the backpressure test still running, and their failures.
static LEFT: AtomicUsize = AtomicUsize::new(0);
static BAD: AtomicUsize = AtomicUsize::new(0);

/// Three times as many requests as the queue holds, all started in the same pass: the queue fills (submissions are
/// refused and retried), every request completes exactly once with the right data, none is lost.
#[test_case]
fn nvme_more_requests_than_the_queue_depth_all_complete() {
    start();
    let tasks = 3 * DEPTH;
    LEFT.store(tasks, Ordering::Relaxed);
    BAD.store(0, Ordering::Relaxed);
    let before = stats().expect("stats");
    for t in 0..tasks {
        let spawned = spawn(async move {
            let d = my_disk();
            let lba = 8 * t as u64;
            let mut p: [Option<DmaBuf>; 1] = [Some(dma::alloc(SizeClass::Block).expect("block"))];
            fill(&mut p, 512, 0, 7, lba);
            let ok = d.write(lba, 1, &mut p).await.is_ok();
            if let Some(b) = p[0].as_mut() {
                b.as_bytes_mut().fill(0);
            }
            let ok = ok && d.read(lba, 1, &mut p).await.is_ok() && mismatch(&p, 512, 0, 7, lba).is_none();
            if !ok {
                BAD.fetch_add(1, Ordering::Relaxed);
            }
            LEFT.fetch_sub(1, Ordering::AcqRel);
        });
        assert!(spawned.is_ok(), "spawn {t}");
    }
    let start = time::now();
    block_on(poll_fn(|cx| {
        if LEFT.load(Ordering::Acquire) == 0 || time::now() > start + WAIT {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }));
    assert_eq!(LEFT.load(Ordering::Acquire), 0, "requests lost");
    assert_eq!(BAD.load(Ordering::Relaxed), 0, "requests failed");
    let s = stats().expect("stats");
    assert_eq!(s.submitted - before.submitted, 2 * tasks as u64);
    assert!(s.full > before.full, "the queue never filled: {s:?}");
    // Parked tasks retry only when woken for room: about one refusal per task, not one per task per pass.
    assert!(
        s.full - before.full <= 2 * tasks as u64,
        "{} refusals for {tasks} tasks: busy retries",
        s.full - before.full
    );
    assert_eq!(s.max_in_flight, u64::from(IO_ENTRIES) - 1, "{s:?}");
    stop();
}

// ---------------------------------------------------------------------------------------------------------------------
// Teardown

/// Storage starts and stops again and again, with I/O on every core in between: every queue's rings and pages go back
/// (block buffers in use on each core as before), the instance is no longer live, and each start gets fresh queues.
#[test_case]
fn nvme_teardown_and_restart_leave_nothing_behind() {
    fn io_once(_: usize) -> u64 {
        let before = blocks_in_use();
        let ok = block_on(async {
            let Some(d) = disk() else { return false };
            let mut p = pages(3, 0x44);
            d.write(0, 24, &mut p).await.is_ok() && d.read(0, 24, &mut p).await.is_ok()
        });
        u64::from(ok) | (before as u64) << 1
    }
    fn in_use(_: usize) -> u64 {
        blocks_in_use() as u64
    }
    let cores = cpu_count();
    let before: Vec<u64> = (0..cores).map(|c| run_on(c, in_use, 0).expect("in use")).collect();
    let mut rings = Vec::new();
    for round in 0..3 {
        start();
        let phys = with_queue_for_test(|q| q.ring_phys()).flatten().expect("rings");
        assert!(!rings.contains(&phys), "round {round}: rings reused while the old ones should be free or leaked");
        rings.push(phys);
        for cpu in 0..cores {
            assert_eq!(run_on(cpu, io_once, 0).map(|v| v & 1), Ok(1), "round {round} CPU {cpu}");
        }
        let live = LIVE_INSTANCE.load(Ordering::Relaxed);
        assert_ne!(live, 0);
        stop();
        assert_eq!(LIVE_INSTANCE.load(Ordering::Relaxed), 0, "instance {live} still live after stop");
        assert!(disk().is_none() && !reactor::polls_device(DeviceSlot::Storage), "queue left installed");
        let frames = crate::memory::frame_allocator::get_frame_allocator();
        assert!(frames.is_free(x86_64::PhysAddr::new(phys.0)), "round {round}: rings not freed");
        rings.clear();
    }
    for (cpu, &before) in before.iter().enumerate() {
        assert_eq!(run_on(cpu, in_use, 0), Ok(before), "CPU {cpu}: block buffers leaked");
    }
}

static HELD_DONE: AtomicBool = AtomicBool::new(false);
static HELD_RESULT: AtomicU64 = AtomicU64::new(0);

/// Stopping storage while a command is in flight (held: the controller never saw it) does not hang: the waiting future
/// resolves to `NoQueue`, and its page goes back to the pool once the controller's reset is confirmed.
#[test_case]
fn nvme_stop_with_a_command_in_flight_resolves_it_and_frees_its_page() {
    if cpu_count() < 2 {
        return;
    }
    let cpu = 1;
    fn in_use(_: usize) -> u64 {
        blocks_in_use() as u64
    }
    let before = run_on(cpu, in_use, 0).expect("in use");
    start();
    HELD_DONE.store(false, Ordering::Relaxed);
    assert_eq!(run_on(cpu, |_| u64::from(with_queue_for_test(|q| q.set_hold_doorbell(true)).is_some()), 0), Ok(1));
    spawn_on(
        cpu,
        |_| async {
            let d = my_disk();
            let mut p = pages(1, 0x55);
            let r = d.write(5, 1, &mut p).await;
            HELD_RESULT.store(if r == Err(IoError::NoQueue) && p[0].is_none() { 1 } else { 2 }, Ordering::Relaxed);
            HELD_DONE.store(true, Ordering::Release);
        },
        0,
    )
    .expect("spawn");
    assert!(spin_until(WAIT, || queue_stats(cpu).submitted >= 1), "the write was never submitted");
    assert!(!HELD_DONE.load(Ordering::Acquire), "a held command completed");
    stop();
    assert!(spin_until(WAIT, || HELD_DONE.load(Ordering::Acquire)), "the waiting future hangs after stop");
    assert_eq!(HELD_RESULT.load(Ordering::Relaxed), 1, "not NoQueue, or the page came back");
    assert_eq!(run_on(cpu, in_use, 0), Ok(before), "the held command's page was not freed after the reset");
}

// ---------------------------------------------------------------------------------------------------------------------
// Sleep (ADR 0009)

static SLEEP_DONE: AtomicU64 = AtomicU64::new(0);

/// A core with a command in flight never sleeps (the queue's `arm` answers `Busy`), even far past its idle spin; once the
/// command completes it sleeps again, and an I/O started on the sleeping core wakes it and completes.
#[test_case]
fn nvme_a_core_never_sleeps_with_io_in_flight_and_wakes_for_new_io() {
    if cpu_count() < 2 {
        return;
    }
    let cpu = 1;
    start();
    SLEEP_DONE.store(0, Ordering::Relaxed);
    assert!(spin_until(WAIT, || is_sleeping(cpu)), "CPU {cpu} never went idle");
    assert_eq!(run_on(cpu, |_| u64::from(with_queue_for_test(|q| q.set_hold_doorbell(true)).is_some()), 0), Ok(1));
    async fn one_write(_: usize) {
        let d = my_disk();
        let mut p = pages(1, 0x66);
        if d.write(9, 1, &mut p).await.is_ok() {
            SLEEP_DONE.fetch_add(1, Ordering::Release);
        }
    }
    spawn_on(cpu, one_write, 0).expect("spawn");
    assert!(spin_until(WAIT, || in_flight_on(cpu) == 1), "the write never went in flight");
    let (halts_before, busy_before) = (halts(cpu), sleep_calloffs(cpu).busy);
    // Twenty idle spins: a core that may sleep would have. (`is_sleeping` is no measure: the announce comes before
    // the re-check that calls the sleep off.)
    let end = time::now() + reactor::IDLE_SPIN * 20;
    while time::now() < end {
        core::hint::spin_loop();
    }
    assert_eq!(halts(cpu), halts_before, "CPU {cpu} halted with a command in flight");
    // In flight, the queue's `arm` answers `Busy`.
    assert!(sleep_calloffs(cpu).busy > busy_before, "the core never tried to sleep (the test proves nothing)");
    assert_eq!(SLEEP_DONE.load(Ordering::Acquire), 0);
    // Release the doorbell: the command completes, then the core sleeps again.
    assert_eq!(run_on(cpu, |_| u64::from(with_queue_for_test(|q| q.set_hold_doorbell(false)).is_some()), 0), Ok(1));
    assert!(spin_until(WAIT, || SLEEP_DONE.load(Ordering::Acquire) == 1), "the released command never completed");
    // Idle again: the core goes back to `hlt` (`halts` counts a sleep when it ends).
    assert!(spin_until(WAIT, || is_sleeping(cpu)), "CPU {cpu} never slept again");
    let (halts_idle, work_idle) = (halts(cpu), sleep_calloffs(cpu).work);
    // An I/O started on the sleeping core: the spawn wakes it, the command completes.
    spawn_on(cpu, one_write, 0).expect("spawn");
    assert!(spin_until(WAIT, || SLEEP_DONE.load(Ordering::Acquire) == 2), "I/O on a sleeping core never completed");
    // Halted, or the spawn raced the announce and the re-check called the sleep off.
    assert!(
        halts(cpu) > halts_idle || sleep_calloffs(cpu).work > work_idle,
        "CPU {cpu} was not asleep before the I/O (the test proves nothing)"
    );
    stop();
}

fn in_flight_on(cpu: usize) -> u64 {
    run_on(cpu, |_| with_queue_for_test(|q| q.in_flight() as u64).unwrap_or(u64::MAX), 0).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------------------------------------------------
// Measurement

/// 4 KiB latency at queue depth 1 and IOPS at depth 16, on the boot CPU (logged, not asserted: KVM vs TCG differ by
/// 10-50x). Separates the driver from the device: the depth-16 run reports how often the queue was full.
#[test_case]
fn nvme_latency_and_iops() {
    start();
    let d = my_disk();
    const N: u32 = 2000;
    for (op, name) in [(nvm::WRITE, "write"), (nvm::READ, "read")] {
        let mut p = pages(1, 0x77);
        let t0 = time::now();
        block_on(async {
            for i in 0..N {
                let lba = u64::from(i % 4096) * 8;
                let r = if op == nvm::WRITE { d.write(lba, 8, &mut p).await } else { d.read(lba, 8, &mut p).await };
                r.expect("QD1 I/O");
            }
        });
        let per = (time::now() - t0).as_nanos() / u128::from(N);
        crate::s_println!("nvme: 4 KiB {name} QD1: {} us per I/O", per as f64 / 1000.0);
    }
    for (op, name) in [(nvm::WRITE, "write"), (nvm::READ, "read")] {
        const QD: usize = 16;
        let left = Cell::new(QD);
        let before = stats().expect("stats");
        let t0 = time::now();
        block_on(async {
            let mut workers: Vec<_> = (0..QD)
                .map(|w| {
                    let left = &left;
                    Some(Box::pin(async move {
                        let mut p = pages(1, 0x78);
                        for i in 0..N / QD as u32 {
                            let lba = (u64::from(i) * QD as u64 + w as u64) % 4096 * 8;
                            let r = if op == nvm::WRITE {
                                d.write(lba, 8, &mut p).await
                            } else {
                                d.read(lba, 8, &mut p).await
                            };
                            r.expect("QD16 I/O");
                        }
                        left.set(left.get() - 1);
                    }))
                })
                .collect();
            poll_fn(|cx| {
                for slot in workers.iter_mut() {
                    if let Some(w) = slot.as_mut()
                        && w.as_mut().poll(cx).is_ready()
                    {
                        *slot = None;
                    }
                }
                if left.get() == 0 { Poll::Ready(()) } else { Poll::Pending }
            })
            .await;
        });
        let took = time::now() - t0;
        let ios = u128::from(N / QD as u32 * QD as u32);
        let s = stats().expect("stats");
        crate::s_println!(
            "nvme: 4 KiB {name} QD{QD}: {} IOPS on one core, {} us per I/O, {} doorbells for {} commands",
            ios * 1_000_000_000 / took.as_nanos().max(1),
            took.as_nanos() / ios / 1000,
            s.doorbells - before.doorbells,
            s.submitted - before.submitted
        );
        assert!(s.max_in_flight >= QD as u64, "depth {QD} never reached: {s:?}");
    }
    stop();
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): failures on an I/O queue, abandoned futures, a failed install, ordering on one core

/// Drives this core's queue by hand (outside `block_on` nobody else polls the BSP's queue): one device-poll pass.
fn drive_queue() {
    let mut wakers = super::Wakers::new();
    with_queue_for_test(|q| q.poll(&mut wakers)).expect("a queue");
    wakers.wake_all();
}

/// Polls `fut` once with a waker that does nothing.
fn poll_once<F: Future>(fut: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    fut.poll(&mut cx)
}

/// A command the controller never sees (the doorbell is held) times out: with the queue's timeout cut to 20 ms (the
/// real one is 10 s), the health check breaks the queue well before `IO_TIMEOUT`, the waiting future resolves to
/// `Broken` with its page still lent (the device might still write it), later I/O on that queue is refused as
/// `Broken` without taking its pages, another core's queue keeps working, and `stop` (a confirmed reset) gives the
/// lent page back.
#[test_case]
fn nvme_io_timeout_breaks_only_that_queue_and_stop_frees_its_page() {
    start();
    let base = blocks_in_use();
    let d = my_disk();
    with_queue_for_test(|q| {
        q.set_hold_doorbell(true);
        q.timeout_ticks = time::nanos_to_tsc(Duration::from_millis(20));
    })
    .expect("queue");
    let mut p = pages(1, 0x5A);
    let t0 = time::now();
    // Bounded by its own deadline: a queue that never breaks fails the test instead of hanging it.
    let got = block_on(reactor::timeout(super::IO_TIMEOUT / 2, d.write(3, 1, &mut p)));
    let took = time::now() - t0;
    let got = got.unwrap_or_else(|_| panic!("the cut timeout never broke the queue (waited {took:?})"));
    assert_eq!(got, Err(IoError::Broken));
    assert!(took >= Duration::from_millis(20), "broken before the cut timeout ({took:?}): not the timeout path");
    assert!(p[0].is_none(), "the page of a timed-out command came back while the device may still write it");
    assert_eq!(with_queue_for_test(|q| (q.is_broken(), q.in_flight())), Some((true, 1)));
    let mut q = pages(2, 0x5B);
    assert_eq!(block_on(d.write(0, 16, &mut q)), Err(IoError::Broken));
    assert!(q.iter().all(Option::is_some), "a broken queue took the pages of a refused request");
    drop(q);
    assert_eq!(blocks_in_use(), base + 1, "only the timed-out command's page is out");
    if cpu_count() >= 2 {
        fn other(_: usize) -> u64 {
            let mut p = pages(1, 0x5C);
            u64::from(block_on(my_disk().write(7, 1, &mut p)) == Ok(()))
        }
        assert_eq!(run_on(1, other, 0), Ok(1), "CPU 1's queue broke with CPU 0's");
    }
    stop();
    assert_eq!(blocks_in_use(), base, "the confirmed reset did not give the timed-out command's page back");
}

/// A real CSTS.CFS on an I/O queue: with bus mastering off, QEMU cannot fetch the submission entry and raises CFS
/// (`nvme_process_sq`). The queue's periodic CSTS check sees it long before `IO_TIMEOUT`, the future resolves to
/// `Broken` with its pages lent (three pages and a PRP list page), `stop` still resets the controller and gives
/// everything back, and the next start works.
#[test_case]
fn nvme_cfs_on_an_io_queue_breaks_it_quickly_and_the_reset_frees_its_pages() {
    start();
    let base = blocks_in_use();
    let d = my_disk();
    let device =
        crate::pci::devices().iter().find(|d| d.class() == super::super::NVME_CLASS).expect("an NVMe controller");
    device.disable_bus_master();
    let mut p = pages(3, 0x6A);
    let t0 = time::now();
    let got = block_on(d.write(0, 24, &mut p));
    let took = time::now() - t0;
    assert_eq!(got, Err(IoError::Broken));
    assert!(took < super::IO_TIMEOUT / 2, "CFS was only noticed at the timeout ({took:?})");
    assert!(p.iter().all(Option::is_none), "pages came back from a command the device may still run");
    let csts = with_queue_for_test(|q| nvme_core::ctrl::read_csts(&q.regs)).expect("queue");
    assert!(csts.fatal() && !csts.is_all_ones(), "not a CFS: {csts:?}");
    assert_eq!(blocks_in_use(), base + 4, "the three data pages and the list page stay lent");
    // The controller is fatal: deleting the queues and the shutdown fail, but the reset is confirmed.
    let stopped = storage::stop();
    crate::s_println!("nvme: stop after CFS: {stopped:?}");
    assert_eq!(storage::installed(), None);
    assert_eq!(LIVE_INSTANCE.load(Ordering::Relaxed), 0);
    assert_eq!(blocks_in_use(), base, "the confirmed reset did not give the lent pages back");
    start();
    let mut p = pages(1, 0x6B);
    assert_eq!(block_on(my_disk().write(0, 1, &mut p)), Ok(()), "the controller did not recover");
    stop();
}

/// A future dropped while its command is in flight (its pages lent, a PRP list too): the queue frees the pages when
/// the completion arrives, and the identifier is free again. Also when the completion was already seen but not
/// collected (dropped in `Done`).
#[test_case]
fn nvme_dropping_an_io_future_frees_its_pages_once_the_device_is_done() {
    start();
    let d = my_disk();
    for done_first in [false, true] {
        let base = blocks_in_use();
        let mut p = pages(3, 0x7A);
        {
            let mut fut = core::pin::pin!(d.write(40, 24, &mut p));
            assert!(poll_once(fut.as_mut()).is_pending());
            let cid = fut.waiting.expect("submitted").cid;
            assert_eq!(blocks_in_use(), base + 4, "three data pages and a list page");
            if done_first {
                assert!(spin_until(WAIT, || {
                    drive_queue();
                    with_queue_for_test(|q| q.tracker.state(cid)) == Some(Some(super::CidState::Done))
                }));
            }
            // Dropped here.
        }
        assert!(p.iter().all(Option::is_none), "the dropped future's pages were handed back to the slice");
        assert!(spin_until(WAIT, || {
            drive_queue();
            with_queue_for_test(|q| q.tracker.taken()) == Some(0)
        }));
        assert_eq!(blocks_in_use(), base, "done first {done_first}: the abandoned command's pages leaked");
    }
    // The queue is fine afterwards.
    let mut p = pages(1, 0x7B);
    assert_eq!(block_on(d.write(40, 1, &mut p)), Ok(()));
    stop();
}

/// Holds CPU 1's storage slot so its queue's install fails.
struct Squatter;

impl reactor::DevicePoll for Squatter {
    fn poll(&mut self) -> bool {
        false
    }
}

/// A core whose install fails (its storage slot is taken) gets no queue: `start` still succeeds with the other cores,
/// deletes the refused pair and keeps its memory for the reset; the other cores' I/O works; `stop` and a full restart
/// work and nothing leaks.
#[test_case]
fn nvme_a_core_whose_install_fails_gets_no_queue_and_the_others_work() {
    let cores = cpu_count();
    assert!(cores >= 2, "QEMU runs -smp 4");
    let victim = 1;
    fn squat(_: usize) -> u64 {
        u64::from(reactor::set_device_poll(DeviceSlot::Storage, Box::new(Squatter)).is_ok())
    }
    fn unsquat(_: usize) -> u64 {
        u64::from(reactor::take_device_poll(DeviceSlot::Storage).is_ok())
    }
    fn in_use(_: usize) -> u64 {
        blocks_in_use() as u64
    }
    fn io_ok(_: usize) -> u64 {
        let Some(d) = disk() else { return 2 };
        let mut p = pages(3, 0x8A);
        fill(&mut p, 24 * 512, get_cpu_id(), 5, 0);
        let ok = block_on(async {
            d.write(0, 24, &mut p).await.is_ok() && {
                let mut back = pages(3, 0);
                d.read(0, 24, &mut back).await.is_ok() && mismatch(&back, 24 * 512, get_cpu_id(), 5, 0).is_none()
            }
        });
        u64::from(ok)
    }
    let before: Vec<u64> = (0..cores).map(|c| run_on(c, in_use, 0).expect("in use")).collect();
    assert_eq!(run_on(victim, squat, 0), Ok(1));
    let started = start();
    let all = (1u64 << cores) - 1;
    assert_eq!(started.queues as usize, cores - 1);
    assert_eq!(storage::installed(), Some(all & !(1 << victim)));
    assert_eq!(run_on(victim, io_ok, 0), Ok(2), "CPU {victim} has a disk though its install failed");
    for cpu in (0..cores).filter(|&c| c != victim) {
        assert_eq!(run_on(cpu, io_ok, 0), Ok(1), "CPU {cpu}");
    }
    stop();
    assert_eq!(run_on(victim, unsquat, 0), Ok(1), "the squatter was displaced");
    // A full start again: queue pair 2 is created anew (the refused one was deleted).
    let started = start();
    assert_eq!(started.queues as usize, cores);
    assert_eq!(run_on(victim, io_ok, 0), Ok(1));
    stop();
    for (cpu, &b) in before.iter().enumerate() {
        assert_eq!(run_on(cpu, in_use, 0), Ok(b), "CPU {cpu}: block buffers leaked");
    }
}

/// Block `lba` stamped by `round`: word 0 is `round << 32 | lba`, the other 63 the pattern of (core 0, round, lba).
fn stamp(buf: &mut [u8], round: u64, lba: u64) {
    for (w, chunk) in buf.as_chunks_mut::<8>().0.iter_mut().take(64).enumerate() {
        let v = if w == 0 { round << 32 | lba } else { word(0, round, lba, w as u64) };
        *chunk = v.to_le_bytes();
    }
}

/// The round of a stamped block, if it is whole (every word of one round, for `lba`).
fn stamped_round(buf: &[u8], lba: u64) -> Option<u64> {
    let words = buf.as_chunks::<8>().0;
    let head = u64::from_le_bytes(words[0]);
    let (round, at) = (head >> 32, head & 0xFFFF_FFFF);
    if at != lba {
        return None;
    }
    words[1..64]
        .iter()
        .enumerate()
        .all(|(w, c)| u64::from_le_bytes(*c) == word(0, round, lba, w as u64 + 1))
        .then_some(round)
}

const HOT: u64 = 700;
const HOT_ROUNDS: u64 = 200;
const READERS: usize = 6;
/// The writer's latest round submitted and completed; readers' failures and reads.
static HOT_SUBMITTED: AtomicU64 = AtomicU64::new(0);
static HOT_COMPLETED: AtomicU64 = AtomicU64::new(0);
static HOT_BAD: AtomicU64 = AtomicU64::new(0);
static HOT_READS: AtomicU64 = AtomicU64::new(0);
static HOT_SEEN_NEWER: AtomicU64 = AtomicU64::new(0);
static HOT_LEFT: AtomicUsize = AtomicUsize::new(0);
static SPREAD_BAD: AtomicU64 = AtomicU64::new(0);

/// One core, many tasks on one queue at once: a writer rewrites block `HOT` round after round while readers read it
/// continuously. Every read returns a whole block (a 512-byte write is atomic) of a round no older than the last write
/// that completed before the read was submitted and no newer than the last write submitted before it completed
/// (completions are not reordered against the data). Alongside, tasks with transfers of every shape (one page, two,
/// a list) write and read back their own blocks, so command identifiers and their page tables are reused under load
/// and a page given to the wrong command shows up as another task's stamp.
#[test_case]
fn nvme_one_core_interleaved_reads_and_writes_see_completed_writes() {
    start();
    HOT_SUBMITTED.store(0, Ordering::Relaxed);
    HOT_COMPLETED.store(0, Ordering::Relaxed);
    HOT_BAD.store(0, Ordering::Relaxed);
    HOT_READS.store(0, Ordering::Relaxed);
    HOT_SEEN_NEWER.store(0, Ordering::Relaxed);
    SPREAD_BAD.store(0, Ordering::Relaxed);
    const SPREAD: usize = 12;
    HOT_LEFT.store(1 + READERS + SPREAD, Ordering::Relaxed);
    let before = stats().expect("stats");
    // Round 0 on disk first.
    block_on(async {
        let mut p = pages(1, 0);
        stamp(p[0].as_mut().unwrap().as_bytes_mut(), 0, HOT);
        my_disk().write(HOT, 1, &mut p).await.expect("round 0");
    });
    let spawned = spawn(async {
        let d = my_disk();
        let mut p = pages(1, 0);
        for round in 1..=HOT_ROUNDS {
            stamp(p[0].as_mut().unwrap().as_bytes_mut(), round, HOT);
            HOT_SUBMITTED.store(round, Ordering::Relaxed);
            if d.write(HOT, 1, &mut p).await.is_err() {
                HOT_BAD.fetch_add(1 << 32, Ordering::Relaxed);
            }
            HOT_COMPLETED.store(round, Ordering::Relaxed);
            yield_now().await;
        }
        HOT_LEFT.fetch_sub(1, Ordering::Relaxed);
    });
    assert!(spawned.is_ok(), "spawn writer");
    for _ in 0..READERS {
        let spawned = spawn(async {
            let d = my_disk();
            let mut p = pages(1, 0);
            while HOT_COMPLETED.load(Ordering::Relaxed) < HOT_ROUNDS {
                p[0].as_mut().unwrap().as_bytes_mut().fill(0xEE);
                let lo = HOT_COMPLETED.load(Ordering::Relaxed);
                let ok = d.read(HOT, 1, &mut p).await.is_ok();
                let hi = HOT_SUBMITTED.load(Ordering::Relaxed);
                match stamped_round(p[0].as_ref().unwrap().as_bytes(), HOT) {
                    Some(r) if ok && lo <= r && r <= hi => {
                        if r > lo {
                            HOT_SEEN_NEWER.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    other => {
                        // The head words and how many of the 64 words match the head's round tell a torn read
                        // (two rounds mixed) from a foreign page (another task's stamp) or an unwritten one.
                        let b = p[0].as_ref().unwrap().as_bytes();
                        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
                        let head = w(0);
                        let (round, at) = (head >> 32, head & 0xFFFF_FFFF);
                        let same = (1..64).filter(|&i| w(i) == word(0, round, HOT, i as u64)).count();
                        crate::s_println!(
                            "nvme test: read {other:?} outside rounds {lo}..={hi} (ok {ok}); head round {round} lba \
                             {at}, {same} of 63 words of that round, word 1 {:#x}, word 63 {:#x}",
                            w(1),
                            w(63)
                        );
                        HOT_BAD.fetch_add(1, Ordering::Relaxed);
                    }
                }
                HOT_READS.fetch_add(1, Ordering::Relaxed);
            }
            HOT_LEFT.fetch_sub(1, Ordering::Relaxed);
        });
        assert!(spawned.is_ok(), "spawn reader");
    }
    for t in 0..SPREAD {
        let spawned = spawn(async move {
            let d = my_disk();
            // 1 block, 8 (one page), 16 (two pages), 24 and 40 (lists), each task its own blocks.
            let blocks = [1u64, 8, 16, 24, 40][t % 5];
            let lba = 2048 + t as u64 * 64;
            let n = pages_for(512, blocks);
            let bytes = (blocks * 512) as usize;
            for round in 0..30u64 {
                let mut out = pages(n, 0);
                fill(&mut out, bytes, t + 1, round, lba);
                let mut back = pages(n, 0xEE);
                let ok = d.write(lba, blocks, &mut out).await.is_ok()
                    && d.read(lba, blocks, &mut back).await.is_ok()
                    && mismatch(&back, bytes, t + 1, round, lba).is_none();
                if !ok {
                    SPREAD_BAD.fetch_add(1, Ordering::Relaxed);
                }
            }
            HOT_LEFT.fetch_sub(1, Ordering::Relaxed);
        });
        assert!(spawned.is_ok(), "spawn spread");
    }
    let t0 = time::now();
    block_on(poll_fn(|cx| {
        if HOT_LEFT.load(Ordering::Relaxed) == 0 || time::now() > t0 + WAIT {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }));
    let s = stats().expect("stats");
    let (bad, reads, newer) =
        (HOT_BAD.load(Ordering::Relaxed), HOT_READS.load(Ordering::Relaxed), HOT_SEEN_NEWER.load(Ordering::Relaxed));
    crate::s_println!(
        "nvme: {reads} reads of a block under {HOT_ROUNDS} rewrites ({newer} saw a write still in flight), {} commands, \
         at most {} in flight",
        s.submitted - before.submitted,
        s.max_in_flight
    );
    assert_eq!(HOT_LEFT.load(Ordering::Relaxed), 0, "tasks did not finish");
    assert_eq!(bad, 0, "reads outside the allowed rounds (or failed writes, high half)");
    assert_eq!(SPREAD_BAD.load(Ordering::Relaxed), 0, "a transfer read back another command's data");
    assert!(reads >= HOT_ROUNDS, "the readers barely ran: {reads} reads");
    assert!(s.max_in_flight >= (READERS + 2) as u64, "the tasks never overlapped: {s:?}");
    assert!(s.submitted - before.submitted > u64::from(IO_ENTRIES) * 4, "the rings never wrapped a few times");
    stop();
}

// ---------------------------------------------------------------------------------------------------------------------
// Fix round: room waiters, a dead instance, an unconfirmed reset, a refused detach

/// A waker that counts its wakes.
struct CountWake(AtomicU64);

impl alloc::task::Wake for CountWake {
    fn wake(self: alloc::sync::Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn wake_by_ref(self: &alloc::sync::Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A request that finds every command identifier taken parks its task (once, however often it is polled) instead of
/// waking itself: it is not woken while the queue stays full (commands unseen, then completed but not collected), it
/// is woken once an identifier is collected, and its retry then submits. `full` counts each refused poll, no more.
#[test_case]
fn nvme_a_task_on_a_full_queue_waits_for_room_instead_of_spinning() {
    start();
    let d = my_disk();
    let base = blocks_in_use();
    let limit = with_queue_for_test(|q| {
        q.set_hold_doorbell(true);
        q.tracker.limit()
    })
    .expect("queue");
    let mut bufs: Vec<Box<[Option<DmaBuf>]>> = (0..=limit).map(|_| pages(1, 0x9A)).collect();
    let mut futs: Vec<_> = bufs.iter_mut().enumerate().map(|(i, p)| Box::pin(d.write(i as u64, 1, p))).collect();
    let (last, filling) = futs.split_last_mut().expect("futures");
    for f in filling.iter_mut() {
        assert!(poll_once(f.as_mut()).is_pending());
    }
    let counter = alloc::sync::Arc::new(CountWake(AtomicU64::new(0)));
    let waker = core::task::Waker::from(counter.clone());
    let mut cx = core::task::Context::from_waker(&waker);
    let woken = || counter.0.load(Ordering::Relaxed);
    let full0 = stats().expect("stats").full;
    assert!(last.as_mut().poll(&mut cx).is_pending());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    assert_eq!(stats().expect("stats").full, full0 + 2, "one refusal per poll");
    assert_eq!(with_queue_for_test(|q| q.room.len), Some(1), "the same task parked twice");
    for _ in 0..1000 {
        drive_queue();
    }
    assert_eq!(woken(), 0, "woken while the queue stayed full (commands unseen)");
    with_queue_for_test(|q| q.set_hold_doorbell(false)).expect("queue");
    assert!(spin_until(WAIT, || {
        drive_queue();
        with_queue_for_test(|q| q.in_flight()) == Some(0)
    }));
    drive_queue();
    assert_eq!(woken(), 0, "woken while every identifier waits to be collected");
    assert_eq!(poll_once(filling[0].as_mut()), Poll::Ready(Ok(())));
    drive_queue();
    assert_eq!(woken(), 1, "not woken (once) when an identifier was collected");
    assert!(last.as_mut().poll(&mut cx).is_pending(), "the retry did not submit");
    assert!(last.waiting.is_some(), "the retry did not submit");
    assert_eq!(stats().expect("stats").full, full0 + 2, "the retry was refused again");
    assert!(spin_until(WAIT, || {
        drive_queue();
        with_queue_for_test(|q| q.in_flight()) == Some(0)
    }));
    for f in futs.iter_mut().skip(1) {
        assert_eq!(poll_once(f.as_mut()), Poll::Ready(Ok(())));
    }
    drop(futs);
    drop(bufs);
    assert_eq!(blocks_in_use(), base);
    stop();
}

/// A queue whose instance is no longer the live one (`LIVE_INSTANCE` changed under it, as after a teardown that left
/// it on its core) breaks at its next publish without writing the tail doorbell: the request resolves to `Broken`,
/// its page stays lent (written to the ring, though unseen), and the confirmed reset at `stop` frees it.
#[test_case]
fn nvme_a_queue_of_a_dead_instance_breaks_without_ringing_its_doorbell() {
    start();
    let base = blocks_in_use();
    let d = my_disk();
    let live = LIVE_INSTANCE.load(Ordering::SeqCst);
    let rung = stats().expect("stats").doorbells;
    LIVE_INSTANCE.store(live.wrapping_add(1000), Ordering::SeqCst);
    let mut p = pages(1, 0xAA);
    let got = block_on(reactor::timeout(WAIT, d.write(2, 1, &mut p)));
    LIVE_INSTANCE.store(live, Ordering::SeqCst);
    assert!(matches!(got, Ok(Err(IoError::Broken))), "{got:?}");
    assert_eq!(stats().expect("stats").doorbells, rung, "the tail doorbell of a dead instance was written");
    assert!(p[0].is_none(), "the page came back though the entry is in the ring");
    assert_eq!(with_queue_for_test(|q| (q.is_broken(), q.in_flight())), Some((true, 1)));
    assert_eq!(blocks_in_use(), base + 1);
    stop();
    assert_eq!(blocks_in_use(), base, "the confirmed reset did not free the page");
}

/// A reset that cannot be confirmed (`FAIL_NEXT_RESET`) at `stop`: the retired I/O queues' rings stay allocated
/// (leaked, never freed, so never handed out twice), `stop` reports the failure, and a new start gets fresh rings and
/// works; its own stop frees only its own memory. (No command in flight: a leaked data page would stay out of the
/// pool for good and shrink the DMA pool tests' cap.)
#[test_case]
fn nvme_an_unconfirmed_reset_leaks_the_io_queues_and_the_next_start_works() {
    use crate::drivers::nvme::{NvmeError, tests::FAIL_NEXT_RESET};
    start();
    let base = blocks_in_use();
    let (sq, cq) = with_queue_for_test(|q| q.ring_phys()).flatten().expect("rings");
    let mut p = pages(1, 0xAB);
    assert_eq!(block_on(my_disk().write(4, 1, &mut p)), Ok(()));
    drop(p);
    FAIL_NEXT_RESET.store(true, Ordering::SeqCst);
    let got = storage::stop();
    assert!(!FAIL_NEXT_RESET.load(Ordering::SeqCst), "the teardown did not consume the hook");
    assert!(matches!(got, Err(NvmeError::Init(nvme_core::InitError::DisableTimeout(_)))), "{got:?}");
    assert_eq!(storage::installed(), None);
    assert_eq!(LIVE_INSTANCE.load(Ordering::SeqCst), 0);
    let frames = crate::memory::frame_allocator::get_frame_allocator();
    let leaked = |phys: u64| !frames.is_free(x86_64::PhysAddr::new(phys));
    assert!(leaked(sq) && leaked(cq), "the rings were freed without a confirmed reset");
    start();
    let fresh = with_queue_for_test(|q| q.ring_phys()).flatten().expect("rings");
    assert!(fresh.0 != sq && fresh.1 != cq, "the leaked rings were handed out again");
    let mut p = pages(1, 0xAC);
    assert_eq!(block_on(my_disk().write(4, 1, &mut p)), Ok(()), "the next start does not work");
    drop(p);
    stop();
    assert!(leaked(sq) && leaked(cq), "the leaked rings were freed later");
    assert!(!leaked(fresh.0), "the new start's rings were not freed");
    assert_eq!(blocks_in_use(), base, "block buffers leaked");
}

/// `detach_here`'s answer from inside the device poll: 1 refused (`InPoll`), 2 another error, 3 no queue, 4 taken.
static DETACH_IN_POLL: AtomicU64 = AtomicU64::new(0);

/// A net-slot device that tries to take its core's I/O queue off from inside its poll, once.
struct DetachInPoll;

impl reactor::DevicePoll for DetachInPoll {
    fn poll(&mut self) -> bool {
        if DETACH_IN_POLL.load(Ordering::Relaxed) == 0 {
            let code = match super::detach_here() {
                Err(reactor::DevicePollError::InPoll) => 1,
                Err(_) => 2,
                Ok(None) => 3,
                Ok(Some(cell)) => {
                    // A failed test: keep the queue's memory away from everything.
                    let _ = Box::leak(cell);
                    4
                }
            };
            DETACH_IN_POLL.store(code, Ordering::Release);
        }
        false
    }
}

/// Taking a queue off from inside a device poll (where the reactor cannot remove the storage poll) is refused and
/// leaves the queue installed and working, not half removed (slot emptied, poll left behind).
#[test_case]
fn nvme_a_detach_from_inside_a_device_poll_keeps_the_queue_installed() {
    assert!(cpu_count() >= 2, "QEMU runs -smp 4");
    let cpu = 1;
    start();
    DETACH_IN_POLL.store(0, Ordering::SeqCst);
    fn install(_: usize) -> u64 {
        u64::from(reactor::set_device_poll(DeviceSlot::Net, Box::new(DetachInPoll)).is_ok())
    }
    fn remove(_: usize) -> u64 {
        u64::from(reactor::take_device_poll(DeviceSlot::Net).is_ok())
    }
    fn installed_and_working(_: usize) -> u64 {
        if disk().is_none() || !reactor::polls_device(DeviceSlot::Storage) {
            return 0;
        }
        let mut p = pages(1, 0xAD);
        u64::from(block_on(my_disk().write(6, 1, &mut p)) == Ok(()))
    }
    assert_eq!(run_on(cpu, install, 0), Ok(1), "CPU {cpu}'s net slot is taken");
    let ran = spin_until(WAIT, || DETACH_IN_POLL.load(Ordering::Acquire) != 0);
    assert_eq!(run_on(cpu, remove, 0), Ok(1));
    assert!(ran, "the device was never polled");
    assert_eq!(DETACH_IN_POLL.load(Ordering::Acquire), 1, "not refused as InPoll");
    assert_eq!(run_on(cpu, installed_and_working, 0), Ok(1), "the queue was half removed");
    stop();
}
