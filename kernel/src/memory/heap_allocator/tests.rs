use alloc::{alloc::Layout, boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use heap::{CHUNK_SIZE, PAGE_SIZE};

use crate::{
    cpu::{cpu_count, get_cpu_id, smp::barrier::SpinBarrier, smp::call::run_on_all},
    memory::frame_allocator::get_frame_allocator,
    time::Duration,
};

#[test_case]
fn box_holds_its_value() {
    let a = Box::new(41u64);
    let b = Box::new(1u64);
    assert_ne!(&*a as *const u64, &*b as *const u64);
    assert_eq!(*a + *b, 42);
}

#[test_case]
fn vec_grows_past_several_pages() {
    // 8 pages of u64s, pushed one by one so the buffer is reallocated several times.
    let n = 8 * PAGE_SIZE / size_of::<u64>();
    let mut v = Vec::new();
    let mut moves = 0;
    let mut buffer = v.as_ptr();
    for i in 0..n as u64 {
        v.push(i);
        if v.as_ptr() != buffer {
            moves += 1;
            buffer = v.as_ptr();
        }
    }
    assert_eq!(v.len(), n);
    // The first push allocates; any further move is a reallocation that had to copy the elements.
    assert!(moves > 1, "the buffer was never reallocated");
    assert!(v.iter().enumerate().all(|(i, &x)| x == i as u64), "elements were lost while growing");
}

#[test_case]
fn many_small_allocations_are_freed_and_reused() {
    const N: usize = 2048;
    let mut previous: Vec<usize> = Vec::with_capacity(N);
    for round in 0..3u64 {
        let boxes: Vec<Box<u64>> = (0..N as u64).map(|i| Box::new(i ^ round)).collect();
        // Every allocation is distinct and still holds its own value.
        assert!(boxes.iter().enumerate().all(|(i, b)| **b == i as u64 ^ round));
        let mut addrs: Vec<usize> = boxes.iter().map(|b| &**b as *const u64 as usize).collect();
        addrs.sort_unstable();
        addrs.dedup();
        assert_eq!(addrs.len(), N, "two live boxes share an address");
        // The previous round's boxes were freed, so the allocator hands (some of) their memory out again.
        if round > 0 {
            assert!(addrs.iter().any(|a| previous.binary_search(a).is_ok()), "freed memory was never reused");
        }
        previous.clear();
        previous.extend_from_slice(&addrs);
        // `boxes` and `addrs` are freed here.
    }
}

#[test_case]
fn large_allocation_of_one_mib() {
    const SIZE: usize = 1 << 20;
    let mut v = alloc::vec![0u8; SIZE];
    for (i, b) in v.iter_mut().enumerate() {
        *b = i as u8;
    }
    assert!(v.iter().enumerate().all(|(i, &b)| b == i as u8));
    // Freed and allocated again.
    drop(v);
    let v = alloc::vec![0xA5u8; SIZE];
    assert!(v.iter().all(|&b| b == 0xA5));
}

/// All cores allocate at once; every allocation must be private to its core.
static ROUND_BARRIER: SpinBarrier = SpinBarrier::new();

/// One core's part: rounds of mixed-size allocations (small classes and, above 64 KiB, page runs, including a burst
/// of 8 KiB buffers) filled with a per-core pattern. A barrier before each allocation phase makes
/// the cores hit the allocator at the same moment; a barrier after it has every core hold its memory while it is
/// checked: memory handed to two cores at once would carry the other core's pattern (or corrupt the allocator).
/// Returns 1 (participation).
fn churn_heap(_: usize) -> u64 {
    const ROUNDS: u64 = 4;
    const BOXES: usize = 256;
    const VEC_SIZES: [usize; 8] = [1, 24, 100, 700, 2048, 3000, 9000, 70_000];
    const BURST: usize = 128;
    const BURST_SIZE: usize = 8 * 1024;
    let cores = cpu_count();
    let cpu = get_cpu_id() as u64;
    let timeout = Duration::from_secs(4);
    for round in 0..ROUNDS {
        let tag = (cpu << 56) | (round << 48);
        let byte = |i: usize| (cpu as u8) ^ (round as u8) ^ (i as u8).wrapping_mul(31);
        assert!(ROUND_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
        let burst: Vec<Vec<u8>> = (0..BURST).map(|i| alloc::vec![byte(i); BURST_SIZE]).collect();
        let boxes: Vec<Box<[u64; 3]>> = (0..BOXES as u64).map(|i| Box::new([tag | i, !(tag | i), i])).collect();
        let vecs: Vec<Vec<u8>> = VEC_SIZES.iter().enumerate().map(|(i, &len)| alloc::vec![byte(i); len]).collect();
        assert!(ROUND_BARRIER.wait(cores, timeout), "CPU {cpu}: the other cores never arrived");
        for (i, b) in boxes.iter().enumerate() {
            let i = i as u64;
            assert_eq!(**b, [tag | i, !(tag | i), i], "CPU {cpu}: box {i} of round {round} was overwritten");
        }
        for (i, v) in vecs.iter().chain(&burst).enumerate() {
            let i = if i < VEC_SIZES.len() { i } else { i - VEC_SIZES.len() };
            assert!(v.iter().all(|&b| b == byte(i)), "CPU {cpu}: buffer {i} of round {round} was overwritten");
        }
        // Freed here, while other cores may already wait for the next round.
    }
    1
}

#[test_case]
fn heap_works_concurrently_on_every_core() {
    let mut cores = 0;
    run_on_all(churn_heap, 0, |_, took_part| cores += took_part).expect("run_on_all failed");
    assert!(cores >= 2, "only {cores} core(s) took part");
    assert_eq!(cores as usize, cpu_count());
}

// ---------------------------------------------------------------------------------------------------------------------
// Per-core heap (roadmap 7.1b)
// ---------------------------------------------------------------------------------------------------------------------

/// Runs `f` on every core (the boot CPU too); returns how many took part.
fn on_every_core(f: fn(usize) -> u64, arg: usize) -> u64 {
    let mut cores = 0;
    run_on_all(f, arg, |_, one| cores += one).expect("run_on_all failed");
    cores
}

fn trim_here(_: usize) -> u64 {
    super::trim();
    1
}

fn collect_here(_: usize) -> u64 {
    super::collect();
    1
}

/// Every core trims its heap: what is left holds live blocks only.
fn trim_every_core() {
    assert_eq!(on_every_core(trim_here, 0) as usize, cpu_count());
}

/// Blocks above the old heap's 8 MiB limit, up to LLFree's largest order (64 MiB), are page runs of their own: they
/// hold their bytes and go back to LLFree when freed.
#[test_case]
fn blocks_above_eight_mib_up_to_sixty_four() {
    let frames = get_frame_allocator();
    trim_every_core();
    for size in [(8 << 20) + 1, 16 << 20, 64 << 20] {
        let before = frames.free_frames();
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(size).unwrap_or_else(|_| panic!("no block of {size} bytes"));
        v.resize(size, 0);
        for (i, b) in v.iter_mut().enumerate().step_by(4093) {
            *b = (i / 4093) as u8;
        }
        assert!(v.iter().enumerate().step_by(4093).all(|(i, &b)| b == (i / 4093) as u8), "{size} bytes lost data");
        let taken = before - frames.free_frames();
        assert!(taken >= size.div_ceil(PAGE_SIZE), "{size} bytes took only {taken} frames");
        drop(v);
        let back = frames.free_frames();
        assert!(back + 512 >= before, "{size} bytes: only {} of {taken} frames came back", taken + back - before);
    }
    // One order more than LLFree has is refused, not a panic.
    let mut v: Vec<u8> = Vec::new();
    assert!(v.try_reserve_exact((64 << 20) + 1).is_err(), "a block above 64 MiB was handed out");
}

const XFER: usize = 192;
const XFER_ROUNDS: usize = 16;
const XFER_ROUNDS_PER_CALL: usize = 2;
const XFER_SIZES: [usize; 8] = [8, 40, 200, 1000, 3000, 9000, 30_000, 100_000];
/// Blocks each core publishes for the next core to check and free.
static XFER_SLOTS: [[AtomicUsize; XFER]; MAX_TEST_CORES] =
    [const { [const { AtomicUsize::new(0) }; XFER] }; MAX_TEST_CORES];
static XFER_BARRIER: SpinBarrier = SpinBarrier::new();

fn xfer_byte(cpu: usize, round: usize, i: usize) -> u8 {
    (cpu as u8).wrapping_mul(61) ^ (round as u8).wrapping_mul(13) ^ (i as u8)
}

/// One core's part: rounds in which every core (at the same moment) allocates blocks of mixed sizes filled with its
/// pattern and publishes them, then (after a barrier) checks and frees the previous core's blocks, i.e. frees on a
/// core that does not own them, racing that owner's own allocations and drains. Returns the blocks it freed.
///
/// `first` is the first round's index: the test runs `XFER_ROUNDS_PER_CALL` rounds per `run_on_all`, so each call
/// stays well inside its 5 s timeout under TCG too (16 rounds in one call took longer there).
fn exchange_blocks(first: usize) -> u64 {
    let cores = cpu_count();
    let me = get_cpu_id();
    let prev = (me + cores - 1) % cores;
    let timeout = Duration::from_secs(10);
    let mut freed = 0;
    for round in first..first + XFER_ROUNDS_PER_CALL {
        assert!(XFER_BARRIER.wait(cores, timeout), "CPU {me}: the other cores never arrived");
        for (i, slot) in XFER_SLOTS[me].iter().enumerate() {
            let size = XFER_SIZES[i % XFER_SIZES.len()];
            let mut v: Vec<u8> = Vec::new();
            v.try_reserve_exact(size).expect("out of memory");
            v.resize(size, xfer_byte(me, round, i));
            slot.store(Box::into_raw(v.into_boxed_slice()) as *mut u8 as usize, Ordering::Release);
        }
        assert!(XFER_BARRIER.wait(cores, timeout), "CPU {me}: the other cores never arrived");
        for (i, slot) in XFER_SLOTS[prev].iter().enumerate() {
            let size = XFER_SIZES[i % XFER_SIZES.len()];
            let p = slot.swap(0, Ordering::Acquire) as *mut u8;
            assert!(!p.is_null(), "CPU {me}: block {i} of CPU {prev} missing");
            // SAFETY: CPU `prev` leaked a boxed slice of `size` bytes here and gave it up by publishing it.
            let b: Box<[u8]> = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(p, size)) };
            let want = xfer_byte(prev, round, i);
            assert!(b.iter().all(|&x| x == want), "CPU {me}: block {i} of CPU {prev} (round {round}) was overwritten");
            drop(b);
            freed += 1;
        }
    }
    freed
}

/// Every core allocates while it frees blocks the other cores allocated (remote frees into their heaps), at the same
/// moment; every block keeps its contents, and afterwards everything goes back.
#[test_case]
fn cross_core_frees_on_every_core_at_once() {
    let cores = cpu_count();
    assert!(cores <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
    assert!(cores >= 2, "needs two cores");
    let mut freed = 0;
    let mut took_part = 0;
    for first in (0..XFER_ROUNDS).step_by(XFER_ROUNDS_PER_CALL) {
        run_on_all(exchange_blocks, first, |_, n| {
            freed += n;
            took_part += 1;
        })
        .expect("run_on_all failed");
    }
    assert_eq!(took_part, cores * XFER_ROUNDS / XFER_ROUNDS_PER_CALL);
    assert_eq!(freed as usize, cores * XFER_ROUNDS * XFER);
}

const BURST_BLOCKS: usize = 16 * 1024;
/// Blocks of the burst each core hands to the next one to free.
static BURST_HANDOFF: [AtomicUsize; MAX_TEST_CORES] = [const { AtomicUsize::new(0) }; MAX_TEST_CORES];
/// The half each core hands back to the owner (phase 1). Separate from `BURST_HANDOFF`: in phase 1 a core publishes
/// while the next core may not yet have taken this core's phase-0 blocks, and one slot would overwrite them.
static BURST_BACK: [AtomicUsize; MAX_TEST_CORES] = [const { AtomicUsize::new(0) }; MAX_TEST_CORES];
static BURST_BARRIER: SpinBarrier = SpinBarrier::new();

/// One core's part of the burst: `BURST_BLOCKS` blocks of 1000 bytes (~16 MiB) and 32 of 100 000 bytes; half of each
/// freed here, half handed to the next core and freed there. Phase `arg`: 0 allocates and publishes, 1 frees.
fn burst(phase: usize) -> u64 {
    let cores = cpu_count();
    let me = get_cpu_id();
    if phase == 0 {
        assert!(BURST_BARRIER.wait(cores, Duration::from_secs(10)), "CPU {me}: the other cores never arrived");
        let mine: Vec<Box<[u8]>> = (0..BURST_BLOCKS)
            .map(|i| alloc::vec![i as u8; if i % 512 == 0 { 100_000 } else { 1000 }].into_boxed_slice())
            .collect();
        BURST_HANDOFF[me].store(Box::into_raw(Box::new(mine)) as usize, Ordering::Release);
        return 1;
    }
    let from = (me + cores - 1) % cores;
    let theirs = BURST_HANDOFF[from].swap(0, Ordering::Acquire) as *mut Vec<Box<[u8]>>;
    assert!(!theirs.is_null(), "CPU {me}: CPU {from} published nothing");
    // SAFETY: CPU `from` leaked this vector of its blocks and gave it up by publishing it.
    let mut theirs = unsafe { Box::from_raw(theirs) };
    // Every other block is freed here (remote frees); the rest go back to their owner below.
    let back: Vec<Box<[u8]>> = theirs.drain(..).enumerate().filter_map(|(i, b)| (i % 2 == 0).then_some(b)).collect();
    drop(theirs);
    BURST_BACK[me].store(Box::into_raw(Box::new(back)) as usize, Ordering::Release);
    1
}

/// The owner frees the half it got back from the next core.
fn burst_return(_: usize) -> u64 {
    let cores = cpu_count();
    let me = get_cpu_id();
    let from = (me + 1) % cores;
    let back = BURST_BACK[from].swap(0, Ordering::Acquire) as *mut Vec<Box<[u8]>>;
    assert!(!back.is_null(), "CPU {me}: CPU {from} returned nothing");
    // SAFETY: as in `burst`: leaked and published by CPU `from`.
    drop(unsafe { Box::from_raw(back) });
    1
}

/// Memory goes back to LLFree after a burst: every core allocates ~16 MiB at once, half is freed by other cores; after
/// the remote frees are collected, LLFree has all but a few chunks per core back (the spares and current spans), and
/// after a trim all but a little.
#[test_case]
fn memory_returns_to_llfree_after_a_burst() {
    let frames = get_frame_allocator();
    let cores = cpu_count();
    assert!(cores <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
    let chunk_frames = CHUNK_SIZE / PAGE_SIZE;
    trim_every_core();
    let before = frames.free_frames();
    assert_eq!(on_every_core(burst, 0) as usize, cores);
    let during = frames.free_frames();
    let taken = before - during;
    assert!(taken >= cores * BURST_BLOCKS * 1000 / PAGE_SIZE, "the burst took only {taken} frames");
    assert_eq!(on_every_core(burst, 1) as usize, cores);
    assert_eq!(on_every_core(burst_return, 0) as usize, cores);
    assert_eq!(on_every_core(collect_here, 0) as usize, cores);
    let collected = frames.free_frames();
    trim_every_core();
    let trimmed = frames.free_frames();
    let here = super::stats();
    assert_eq!(here.empty_chunks, 0, "a trimmed core kept an empty chunk: {here:?}");
    info!(
        "heap: burst took {} MiB on {cores} cores; held after collect {} KiB, after trim {} KiB",
        (taken * PAGE_SIZE) >> 20,
        (before.saturating_sub(collected) * PAGE_SIZE) >> 10,
        (before.saturating_sub(trimmed) * PAGE_SIZE) >> 10
    );
    assert!(
        collected + cores * 3 * chunk_frames >= before,
        "after collect the heaps still hold {} frames",
        before - collected
    );
    assert!(
        trimmed + cores * chunk_frames / 2 >= before,
        "after trim the heaps still hold {} frames",
        before - trimmed
    );
}

/// A remote free lands on the owner's stack and the owner's next sleep collects it (the reactor calls `collect`): an
/// AP's chunks filled by it, freed from here, go back to LLFree without that AP allocating again.
///
/// The fill runs until the AP took `NEW` chunks of its own, not for a fixed byte count, and that count is the AP's own
/// (not LLFree's free frames, which any core may move): a trimmed heap still holds chunks pinned by long-lived blocks
/// (per-core cells allocated once and never freed, e.g. `kv::lsm`'s engine cell, allocated while that core's heap was
/// full of store data), and their free units serve the first megabytes of a fill without a new frame. A fixed 4 MiB
/// fill (one pinned chunk nearly empty: it fits in that chunk and about one new one) took only 512 frames once, and the
/// collection check would then hold without any collection. The vector of pointers is this core's, so the AP's frees
/// are blocks only.
#[test_case]
fn an_idle_core_collects_remote_frees() {
    /// New chunks the fill takes: the collection check lets the AP keep two (its spare and its current span's).
    const NEW: usize = 4;
    /// 32 MiB of 2 KiB blocks at most (a fill that never takes `NEW` chunks fails instead of looping).
    const MAX_BLOCKS: usize = 16 * 1024;
    fn fill(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's vector, untouched by it until `run_on` returned.
        let v = unsafe { &mut *(arg as *mut Vec<Box<[u8; 2048]>>) };
        let start = super::stats();
        while super::stats().chunks < start.chunks + NEW {
            assert!(v.len() < MAX_BLOCKS, "{} blocks took fewer than {NEW} chunks: {start:?}", v.len());
            v.push(Box::new([7u8; 2048]));
        }
        info!(
            "heap test: the fill took {} blocks for {NEW} new chunks; the trimmed AP held {} chunks, {} units in spans",
            v.len(),
            start.chunks,
            start.units_in_spans
        );
        start.chunks as u64
    }
    fn chunks_here(_: usize) -> u64 {
        super::stats().chunks as u64
    }
    let frames = get_frame_allocator();
    let ap = 1 % cpu_count();
    assert_ne!(ap, 0, "needs an AP");
    let chunk_frames = CHUNK_SIZE / PAGE_SIZE;
    let mut v: Vec<Box<[u8; 2048]>> = Vec::with_capacity(MAX_BLOCKS);
    trim_every_core();
    let before = frames.free_frames();
    let start = crate::run_on(ap, fill, &mut v as *mut Vec<Box<[u8; 2048]>> as usize).expect("run_on") as usize;
    let filled = crate::run_on(ap, chunks_here, 0).expect("run_on") as usize;
    assert_eq!(filled, start + NEW, "the AP's heap changed after the fill");
    info!("heap test: LLFree gave the fill {} frames", before.saturating_sub(frames.free_frames()));
    drop(v);
    // The AP collects when it goes to sleep, not while it sleeps: frees that land after it fell asleep wait for its
    // next wakeup (a long drop outlasts its idle spin). Each look at its chunk count (a call that allocates nothing)
    // wakes it once after the last free; then it sleeps (nothing to do) and collects: its chunks but the spare (and the
    // current span's) go back. Between two looks the AP gets longer than its idle period with nothing to do: looks
    // one after the other keep it awake, and it would go to sleep (and collect) only by luck, when a stall of its
    // vCPU looked like an idle period.
    let deadline = crate::time::now() + Duration::from_secs(5);
    let mut held = crate::run_on(ap, chunks_here, 0).expect("run_on") as usize;
    while held > start + 2 || frames.free_frames() + 2 * chunk_frames < before {
        assert!(
            crate::time::now() < deadline,
            "the AP never collected: it holds {held} chunks ({start} before the fill), LLFree lacks {} frames",
            before.saturating_sub(frames.free_frames())
        );
        crate::time::busy_wait(3 * crate::reactor::IDLE_SPIN);
        held = crate::run_on(ap, chunks_here, 0).expect("run_on") as usize;
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening: out of pages, accounting, alignment, cross-core realloc
// ---------------------------------------------------------------------------------------------------------------------

/// This core's heap refuses new page runs (the test switch, as when LLFree is out of frames): a large block and a
/// realloc onto the large path get null (the old block intact), small blocks are served from the chunks the core holds
/// until they run out, then null too, and no chunk is taken. Once pages are back everything works again, and freeing
/// it all leaves the heap and the accounting where they were.
#[test_case]
fn refused_pages_give_null_and_the_heap_recovers() {
    use alloc::alloc::{alloc, dealloc, realloc};
    let me = get_cpu_id();
    // 20 000 bytes: class 20 480, three blocks per one-unit span, a class nothing else here uses.
    let small = Layout::from_size_align(20_000, 8).expect("layout");
    let large = Layout::from_size_align(100_000, 8).expect("layout");
    let keep_l = Layout::from_size_align(100, 8).expect("layout");
    let mut held: Vec<*mut u8> = Vec::with_capacity(16 * 1024);
    // SAFETY: non-zero size.
    let keep = core::hint::black_box(unsafe { alloc(keep_l) });
    assert!(!keep.is_null());
    // SAFETY: 100 bytes.
    unsafe { core::ptr::write_bytes(keep, 0xC3, 100) };
    super::trim();
    let chunks_before = super::stats().chunks;
    let live_before = super::live_bytes(me);
    let refusal = super::live::refuse_pages();
    // SAFETY: non-zero size.
    assert!(core::hint::black_box(unsafe { alloc(large) }).is_null(), "a large block was handed out without pages");
    // SAFETY: `keep` came from the global allocator with `keep_l`; the new size is non-zero.
    assert!(
        core::hint::black_box(unsafe { realloc(keep, keep_l, 100_000) }).is_null(),
        "a realloc to the large path got pages"
    );
    loop {
        // SAFETY: non-zero size.
        let p = core::hint::black_box(unsafe { alloc(small) });
        if p.is_null() {
            break;
        }
        // SAFETY: `p` holds 20 000 bytes; touch both ends.
        unsafe {
            p.write(0x11);
            p.add(19_999).write(0x22);
        }
        assert!(held.len() < held.capacity(), "small blocks kept coming without new chunks");
        held.push(p);
    }
    let served = held.len();
    // SAFETY: non-zero size.
    assert!(core::hint::black_box(unsafe { alloc(small) }).is_null(), "a second try got a block the first could not");
    assert_eq!(super::stats().chunks, chunks_before, "a chunk was taken while pages were refused");
    drop(refusal);
    // SAFETY: 100 bytes, untouched by the failed realloc.
    assert!(
        unsafe { core::slice::from_raw_parts(keep, 100) }.iter().all(|&b| b == 0xC3),
        "the failed realloc lost data"
    );
    // SAFETY: non-zero size.
    let p = core::hint::black_box(unsafe { alloc(small) });
    assert!(!p.is_null(), "no small block after pages came back");
    // SAFETY: `p` holds 20 000 bytes.
    unsafe {
        p.write(0x11);
        p.add(19_999).write(0x22);
    }
    held.push(p);
    // SAFETY: as above.
    let q = core::hint::black_box(unsafe { realloc(keep, keep_l, 100_000) });
    assert!(!q.is_null(), "no large block after pages came back");
    // SAFETY: the first 100 bytes were copied.
    assert!(unsafe { core::slice::from_raw_parts(q, 100) }.iter().all(|&b| b == 0xC3), "realloc lost data");
    for &p in &held {
        // SAFETY: allocated above with `small`; both ends written.
        unsafe {
            assert_eq!((p.read(), p.add(19_999).read()), (0x11, 0x22), "a block served under refusal was overwritten");
            dealloc(p, small);
        }
    }
    let held_bytes = held.len() * small.size();
    let held_buffer = held.capacity() * size_of::<*mut u8>();
    drop(held);
    // SAFETY: from `realloc` with the new size.
    unsafe { dealloc(q, Layout::from_size_align(100_000, 8).expect("layout")) };
    super::trim();
    assert_eq!(super::stats().chunks, chunks_before, "chunks were left behind");
    // `keep` (100 bytes) and `held`'s buffer were counted before the window and freed in it (`keep` as a 100 000-byte
    // block, which its realloc counted).
    let want = live_before.wrapping_sub(100 + held_buffer as u64);
    assert_eq!(super::live_bytes(me), want, "live bytes do not balance");
    info!("heap: {served} small blocks served from held chunks while pages were refused ({held_bytes} B)");
}

/// The test-build accounting: every `alloc`, `alloc_zeroed` and `realloc` counts once (a failed one too), live bytes
/// follow sizes exactly (a failed realloc changes nothing), and a mixed workload (vectors growing through classes and
/// onto the large path, boxes, aligned blocks) leaves this core's live bytes where they were.
#[test_case]
fn accounting_balances_after_a_mixed_workload() {
    use alloc::alloc::{alloc, alloc_zeroed, dealloc, realloc};
    let me = get_cpu_id();
    let (live0, allocs0) = (super::live_bytes(me), super::allocations(me));
    let l100 = Layout::from_size_align(100, 8).expect("layout");
    let l64 = Layout::from_size_align(64, 64).expect("layout");
    // `black_box`: optimized builds would otherwise drop allocations whose blocks are never used.
    use core::hint::black_box;
    // SAFETY: non-zero sizes; each block is freed below with the layout it has then.
    unsafe {
        let p = black_box(alloc(l100));
        let p = black_box(realloc(p, l100, 5000));
        let z = black_box(alloc_zeroed(l64));
        assert!(!p.is_null() && !z.is_null());
        assert_eq!(super::allocations(me) - allocs0, 3);
        assert_eq!(super::live_bytes(me).wrapping_sub(live0), 5064);
        {
            let _refusal = super::live::refuse_pages();
            assert!(black_box(realloc(p, Layout::from_size_align(5000, 8).expect("layout"), 1 << 20)).is_null());
        }
        assert_eq!(super::allocations(me) - allocs0, 4, "a failed realloc is still counted as an attempt");
        assert_eq!(super::live_bytes(me).wrapping_sub(live0), 5064, "a failed realloc changed live bytes");
        dealloc(p, Layout::from_size_align(5000, 8).expect("layout"));
        dealloc(z, l64);
    }
    assert_eq!(super::live_bytes(me), live0);
    let mut rounds = 0;
    for round in 0..8usize {
        let mut v: Vec<u64> = Vec::new();
        for i in 0..(20_000 + round * 1000) {
            v.push(i as u64);
        }
        let boxes: Vec<Box<[u8]>> =
            (0..64).map(|i| alloc::vec![i as u8; 1 + i * 97 % 40_000].into_boxed_slice()).collect();
        let mut s = alloc::string::String::new();
        for i in 0..500 {
            s.push_str(if i % 2 == 0 { "heap" } else { "accounting" });
        }
        v.truncate(10);
        v.shrink_to_fit();
        assert_eq!(v.iter().sum::<u64>(), 45);
        assert!(boxes.iter().enumerate().all(|(i, b)| b.iter().all(|&x| x == i as u8)));
        drop((v, boxes, s));
        rounds += 1;
    }
    assert_eq!(rounds, 8);
    assert!(super::allocations(me) - allocs0 > 8 * 64, "the workload allocated almost nothing");
    assert_eq!(super::live_bytes(me), live0, "this core's live bytes do not balance after the workload");
}

/// Every power-of-two alignment up to 2 MiB through the global allocator, held at once (the 2 MiB-aligned large blocks
/// rely on LLFree's physical alignment and the window's 2 MiB alignment): aligned, disjoint, each keeps its bytes. An
/// alignment of 4 MiB gets null.
#[test_case]
fn every_alignment_up_to_two_mib_through_the_global_allocator() {
    use alloc::alloc::{alloc, dealloc};
    let mut held: Vec<(*mut u8, Layout, u8)> = Vec::with_capacity(64);
    for shift in 0..=CHUNK_SIZE.trailing_zeros() {
        let align = 1usize << shift;
        for size in [1, 3000, 40_000] {
            let l = Layout::from_size_align(size, align).expect("layout");
            // SAFETY: non-zero size.
            let p = core::hint::black_box(unsafe { alloc(l) });
            assert!(!p.is_null(), "{l:?} failed");
            assert!(p.addr().is_multiple_of(align), "{p:p} not aligned for {l:?}");
            let tag = (shift as u8) ^ (size as u8);
            // SAFETY: `p` holds `size` bytes.
            unsafe { core::ptr::write_bytes(p, tag, size) };
            held.push((p, l, tag));
        }
    }
    let mut ranges: Vec<(usize, usize)> = held.iter().map(|&(p, l, _)| (p.addr(), p.addr() + l.size())).collect();
    ranges.sort_unstable();
    assert!(ranges.windows(2).all(|w| w[0].1 <= w[1].0), "two live blocks overlap");
    for (p, l, tag) in held {
        // SAFETY: live, `l.size()` bytes; allocated with `l`.
        unsafe {
            assert!(core::slice::from_raw_parts(p, l.size()).iter().all(|&b| b == tag), "{l:?} was overwritten");
            dealloc(p, l);
        }
    }
    for size in [1, 4 << 20] {
        let l = Layout::from_size_align(size, 2 * CHUNK_SIZE).expect("layout");
        // SAFETY: non-zero size.
        assert!(core::hint::black_box(unsafe { alloc(l) }).is_null(), "{l:?} was served");
    }
}

/// An 8 MiB block aligned to 2 MiB is one LLFree run of exactly 8 MiB starting at the block: 2 MiB aligned in virtual
/// and physical memory, all its bytes usable.
#[test_case]
fn eight_mib_aligned_to_two_mib_is_one_run_at_that_alignment() {
    use alloc::alloc::{alloc, dealloc};
    let l = Layout::from_size_align(8 << 20, CHUNK_SIZE).expect("layout");
    // SAFETY: non-zero size.
    let p = core::hint::black_box(unsafe { alloc(l) });
    assert!(!p.is_null(), "{l:?} failed");
    let phys = crate::memory::mapping::virt_to_phys(x86_64::VirtAddr::from_ptr(p)).as_u64();
    assert!(p.addr().is_multiple_of(CHUNK_SIZE) && phys.is_multiple_of(CHUNK_SIZE as u64), "{p:p} (phys {phys:#x})");
    assert!(super::live::contains(phys, 8 << 20), "not one run of 8 MiB at the block");
    assert!(!super::live::contains(phys, (8 << 20) + 1), "the run is larger than 8 MiB");
    // SAFETY: `p` holds 8 MiB.
    unsafe {
        p.write(0x5A);
        p.add((8 << 20) - 1).write(0xA5);
        assert_eq!((p.read(), p.add((8 << 20) - 1).read()), (0x5A, 0xA5));
        dealloc(p, l);
    }
}

/// Realloc between the 32 KiB and 64 KiB classes (a copy: other classes), onto the large path and back to 1 KiB keeps
/// the contents at every step.
#[test_case]
fn realloc_32k_to_64k_to_large_to_1k_keeps_contents() {
    let byte = |i: usize| (i.wrapping_mul(131) >> 3) as u8;
    let mut v: Vec<u8> = Vec::with_capacity(32 << 10);
    v.extend((0..32 << 10).map(byte));
    for (size, kept) in [(64 << 10, 32 << 10), (200_000, 64 << 10), (1024, 1024)] {
        if size > v.len() {
            v.reserve_exact(size - v.len());
            assert!(v.iter().enumerate().all(|(i, &b)| b == byte(i)), "contents lost growing to {size}");
            v.extend((v.len()..size).map(byte));
        } else {
            v.truncate(size);
            v.shrink_to_fit();
            assert_eq!(v.capacity(), size);
        }
        assert!(v[..kept].iter().enumerate().all(|(i, &b)| b == byte(i)), "contents lost at {size}");
    }
}

/// `alloc_zeroed` on a large block that was used dirty and freed reads zeros: a run of a cached order (reused from this
/// core's run cache) and one that goes back to LLFree.
#[test_case]
fn alloc_zeroed_on_a_reused_dirty_large_block_reads_zeros() {
    use alloc::alloc::{alloc, alloc_zeroed, dealloc};
    super::trim();
    for size in [200_000, (4 << 20) + 100] {
        let l = Layout::from_size_align(size, 8).expect("layout");
        // SAFETY: non-zero size.
        let p = core::hint::black_box(unsafe { alloc(l) });
        assert!(!p.is_null());
        // SAFETY: `p` holds `size` bytes; freed with `l`.
        unsafe {
            core::ptr::write_bytes(p, 0xA5, size);
            dealloc(p, l);
        }
        let cached = super::stats().cached_runs;
        // SAFETY: non-zero size.
        let q = core::hint::black_box(unsafe { alloc_zeroed(l) });
        assert!(!q.is_null());
        if size < 1 << 20 {
            assert_eq!((cached, q), (1, p), "{size} bytes: not reused from the run cache");
        }
        // SAFETY: `q` holds `size` bytes; freed with `l`.
        unsafe {
            assert!(core::slice::from_raw_parts(q, size).iter().all(|&b| b == 0), "{size} bytes: a dirty byte left");
            dealloc(q, l);
        }
    }
    super::trim();
}

/// A block allocated on an AP and reallocated on the boot CPU: in place while the class stays (no owner state is
/// touched), copied onto the large path and back to a small class otherwise (each old block freed remotely or
/// locally); the final block, the boot CPU's, is freed on the AP. The bytes survive every step.
#[test_case]
fn realloc_on_another_core_than_the_owner_keeps_contents() {
    fn make(_: usize) -> u64 {
        let v: Vec<u8> = (0..3000).map(|i| (i % 251) as u8).collect();
        Box::into_raw(v.into_boxed_slice()) as *mut u8 as u64
    }
    fn free_500(p: usize) -> u64 {
        // SAFETY: the boot CPU leaked a 500-byte boxed slice and handed it over.
        let b: Box<[u8]> = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(p as *mut u8, 500)) };
        let ok = b.iter().enumerate().all(|(i, &x)| x == (i % 251) as u8);
        drop(b);
        super::collect();
        u64::from(ok)
    }
    let ap = 1 % cpu_count();
    assert_ne!(ap, 0, "needs an AP");
    let p = crate::run_on(ap, make, 0).expect("run_on") as *mut u8;
    // SAFETY: the AP leaked a 3000-byte boxed slice (capacity 3000) and handed it over.
    let mut v = unsafe { Vec::from_raw_parts(p, 3000, 3000) };
    let check = |v: &[u8], n: usize| v[..n].iter().enumerate().all(|(i, &x)| x == (i % 251) as u8);
    v.reserve_exact(72); // 3072: same class as 3000.
    assert_eq!(v.as_ptr(), p as *const u8, "a realloc within the class moved the block");
    v.reserve_exact(100_000); // Large path: a new run, the AP's block freed remotely.
    assert_ne!(v.as_ptr(), p as *const u8);
    assert!(check(&v, 3000), "contents lost growing onto the large path");
    v.truncate(500);
    v.shrink_to_fit(); // Back to a small class, on this core.
    assert!(check(&v, 500), "contents lost shrinking to a small class");
    let b = v.into_boxed_slice();
    let p = Box::into_raw(b) as *mut u8 as usize;
    assert_eq!(crate::run_on(ap, free_500, p).expect("run_on"), 1, "the AP saw other bytes");
    super::collect();
}

// ---------------------------------------------------------------------------------------------------------------------
// Measurements (logged, not asserted)
// ---------------------------------------------------------------------------------------------------------------------

/// Sizes the measurements cover: small classes, 40 000 (the 40 KiB class), the largest small class, runs the run
/// cache keeps (128 KiB, 1 MiB) and one it does not (4 MiB).
const MEASURE_SIZES: [usize; 12] = [16, 64, 256, 1024, 4096, 16384, 32768, 40_000, 65536, 128 << 10, 1 << 20, 4 << 20];
/// Blocks per batch in the batch pattern and in the cross-core pattern.
const BATCH: usize = 256;

fn ticks_to_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(crate::time::tsc_hz().max(1))) as u64
}

/// Blocks per batch for `size`: at most `BATCH`, at most 8 MiB per core (the old 64 MiB heap held all cores' batches).
fn batch_len(size: usize) -> usize {
    ((8 << 20) / size).clamp(1, BATCH)
}

fn rounds_for(size: usize) -> usize {
    if size >= 65536 { 2_000 } else { 20_000 }
}

/// Tenths of a nanosecond per operation for `ticks` over `ops` operations.
fn tenths_per_op(ticks: u64, ops: usize) -> u64 {
    ticks_to_ns(ticks) * 10 / ops.max(1) as u64
}

/// Alloc+free pairs (the block is freed at once, so the same block comes back) of `size`: tenths of ns per pair.
fn measure_pairs(size: usize) -> u64 {
    let layout = Layout::from_size_align(size, 8).expect("layout");
    let rounds = rounds_for(size);
    let t0 = crate::time::tsc::read();
    for _ in 0..rounds {
        // SAFETY: `layout` has a non-zero size; the block is freed with the same layout.
        unsafe {
            let p = alloc::alloc::alloc(layout);
            assert!(!p.is_null(), "allocation of {size} bytes failed");
            core::hint::black_box(p);
            alloc::alloc::dealloc(p, layout);
        }
    }
    tenths_per_op(crate::time::tsc::read() - t0, rounds)
}

/// Batches of `BATCH` allocations of `size`, then `BATCH` frees: tenths of ns per alloc+free.
fn measure_batches(size: usize) -> u64 {
    let layout = Layout::from_size_align(size, 8).expect("layout");
    let len = batch_len(size);
    let batches = (rounds_for(size) / len).max(4);
    let mut held = [core::ptr::null_mut::<u8>(); BATCH];
    let held = &mut held[..len];
    let t0 = crate::time::tsc::read();
    for _ in 0..batches {
        for slot in held.iter_mut() {
            // SAFETY: non-zero size.
            let p = unsafe { alloc::alloc::alloc(layout) };
            assert!(!p.is_null(), "allocation of {size} bytes failed");
            *slot = p;
        }
        for &p in held.iter() {
            // SAFETY: allocated above with `layout`.
            unsafe { alloc::alloc::dealloc(p, layout) };
        }
    }
    tenths_per_op(crate::time::tsc::read() - t0, batches * len)
}

/// Trims every core (so the test table holds only runs with live blocks), then switches the test bookkeeping off
/// until the returned guard drops, which trims every core again first: the measurements time the production path.
struct Measuring(Option<super::live::Unrecorded>);

impl Measuring {
    fn start() -> Measuring {
        run_on_all(trim_here, 0, |_, _| {}).expect("run_on_all failed");
        Measuring(Some(super::live::Unrecorded::new()))
    }
}

impl Drop for Measuring {
    fn drop(&mut self) {
        run_on_all(trim_here, 0, |_, _| {}).expect("run_on_all failed");
        self.0 = None;
    }
}

fn log_tenths(what: &str, size: usize, tenths: u64) {
    info!("heap: {what} {size} B: {}.{} ns", tenths / 10, tenths % 10);
}

#[test_case]
fn measure_alloc_and_free_on_one_core() {
    let _measuring = Measuring::start();
    for size in MEASURE_SIZES {
        // Warm: the class has its memory.
        measure_pairs(size);
        log_tenths("one core, alloc+free pair,", size, measure_pairs(size));
        log_tenths("one core, alloc+free in batches (up to 256, 8 MiB),", size, measure_batches(size));
    }
}

static MEASURE_BARRIER: SpinBarrier = SpinBarrier::new();

/// Packs a size index and a pattern into `run_on_all`'s argument.
fn measure_all(arg: usize) -> u64 {
    let (size, batches) = (MEASURE_SIZES[arg >> 1], arg & 1 == 1);
    let cores = cpu_count();
    let measure = if batches { measure_batches } else { measure_pairs };
    measure(size);
    assert!(MEASURE_BARRIER.wait(cores, Duration::from_secs(10)), "the other cores never arrived");
    measure(size)
}

#[test_case]
fn measure_alloc_and_free_on_every_core_at_once() {
    let _measuring = Measuring::start();
    for (i, &size) in MEASURE_SIZES.iter().enumerate() {
        for batches in [false, true] {
            let (mut worst, mut sum, mut n) = (0, 0, 0);
            run_on_all(measure_all, (i << 1) | batches as usize, |_, t| {
                worst = worst.max(t);
                sum += t;
                n += 1;
            })
            .expect("run_on_all failed");
            let what = if batches { "batches (up to 256, 8 MiB)" } else { "pair" };
            let mean = sum / n.max(1);
            info!(
                "heap: {n} cores at once, alloc+free {what}, {size} B: mean {}.{} ns, worst core {}.{} ns",
                mean / 10,
                mean % 10,
                worst / 10,
                worst % 10
            );
        }
    }
}

/// Blocks each core allocated for the cross-core pattern (addresses), indexed by core.
static HANDOFF: [[AtomicUsize; BATCH]; MAX_TEST_CORES] =
    [const { [const { AtomicUsize::new(0) }; BATCH] }; MAX_TEST_CORES];
const MAX_TEST_CORES: usize = 64;

/// Rounds of: every core allocates `BATCH` blocks of `MEASURE_SIZES[arg]` and publishes them; after a barrier every
/// core frees the blocks of the next core. Returns tenths of ns per alloc+free (the core's own allocs and its frees
/// of the neighbour's blocks), barrier waits excluded.
fn cross_core(arg: usize) -> u64 {
    const ROUNDS: usize = 40;
    let size = MEASURE_SIZES[arg];
    let layout = Layout::from_size_align(size, 8).expect("layout");
    let cores = cpu_count();
    let me = get_cpu_id();
    let next = (me + 1) % cores;
    let mut ticks = 0;
    for _ in 0..ROUNDS {
        assert!(MEASURE_BARRIER.wait(cores, Duration::from_secs(10)), "the other cores never arrived");
        let t0 = crate::time::tsc::read();
        for slot in HANDOFF[me].iter().take(batch_len(size)) {
            // SAFETY: non-zero size.
            let p = unsafe { alloc::alloc::alloc(layout) };
            assert!(!p.is_null(), "allocation of {size} bytes failed");
            slot.store(p as usize, Ordering::Release);
        }
        ticks += crate::time::tsc::read() - t0;
        assert!(MEASURE_BARRIER.wait(cores, Duration::from_secs(10)), "the other cores never arrived");
        let t0 = crate::time::tsc::read();
        for slot in HANDOFF[next].iter().take(batch_len(size)) {
            let p = slot.swap(0, Ordering::Acquire) as *mut u8;
            // SAFETY: the neighbour allocated it with `layout` and gave it up by publishing it.
            unsafe { alloc::alloc::dealloc(p, layout) };
        }
        ticks += crate::time::tsc::read() - t0;
    }
    tenths_per_op(ticks, ROUNDS * batch_len(size))
}

#[test_case]
fn measure_cross_core_frees() {
    assert!(cpu_count() <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
    let _measuring = Measuring::start();
    for (i, &size) in MEASURE_SIZES.iter().enumerate() {
        let (mut worst, mut sum, mut n) = (0, 0, 0);
        run_on_all(cross_core, i, |_, t| {
            worst = worst.max(t);
            sum += t;
            n += 1;
        })
        .expect("run_on_all failed");
        let mean = sum / n.max(1);
        info!(
            "heap: {n} cores, alloc here + free on the next core, {size} B: mean {}.{} ns, worst core {}.{} ns",
            mean / 10,
            mean % 10,
            worst / 10,
            worst % 10
        );
    }
}
