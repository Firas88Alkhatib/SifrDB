//! Unit tests: the class table, the layout rules, and the heap's single-threaded behaviour over a host page source
//! (cores are simulated by passing their ids from one thread, which the contract allows when calls do not overlap).

use std::{alloc::Layout, collections::BTreeSet, vec::Vec};

use crate::{
    CACHE_BYTES, CACHE_MAX_ORDER, CACHE_MIN_ORDER, CACHE_RUNS, CHUNK_SIZE, CLASS_COUNT, CLASS_SIZES, HEADER_SIZE, Heap,
    MAX_RUN, MAX_SMALL_ALIGN, MIN_ALIGN, PAGE_SIZE, RUN_UNITS, SMALL_MAX, Source, UNIT_SIZE, class_index, footprint,
    large_order, small_class,
};

#[path = "../tests/common/mod.rs"]
mod common;
use common::{HOST_MAX_ORDER, HostPages};

type TestHeap = Heap<HostPages, 4>;

fn new_heap() -> Box<TestHeap> {
    Box::new(Heap::new(HostPages::new()))
}

fn layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}

/// Allocates on `core`, asserting success and the layout's alignment.
fn alloc(h: &TestHeap, core: usize, l: Layout) -> *mut u8 {
    // SAFETY: one thread; calls do not overlap.
    let p = unsafe { h.alloc(core, l) };
    assert!(!p.is_null(), "allocation of {l:?} failed");
    assert!(p.addr().is_multiple_of(l.align()), "{p:p} is not aligned for {l:?}");
    p
}

fn free(h: &TestHeap, core: usize, p: *mut u8, l: Layout) {
    // SAFETY: `p` came from `h` with `l`; one thread.
    unsafe { h.dealloc(core, p, l) }
}

/// Every byte of `bytes`; under miri (where reading every byte takes minutes) the first and last 64 and every 61st
/// (indexed directly, so the skipped bytes cost nothing).
fn sampled(bytes: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let n = bytes.len();
    let (head, step) = if cfg!(miri) { (64.min(n), 61) } else { (n, 1) };
    let tail = n.saturating_sub(64).max(head);
    (0..head).chain((head..tail).step_by(step)).chain(tail..n).map(move |i| bytes[i])
}

fn trim_all(h: &TestHeap) {
    for core in 0..4 {
        // SAFETY: one thread.
        unsafe { h.trim(core) };
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Classes and layouts
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn class_table_is_the_documented_one() {
    assert_eq!(&CLASS_SIZES[..8], &[16, 32, 48, 64, 80, 96, 112, 128]);
    assert_eq!(&CLASS_SIZES[CLASS_COUNT - 8..], &[20480, 24576, 28672, 32768, 40960, 49152, 57344, 65536]);
    assert_eq!(CLASS_SIZES[CLASS_COUNT - 1], SMALL_MAX);
    assert!(CLASS_SIZES.windows(2).all(|w| w[0] < w[1]));
    assert!(CLASS_SIZES.iter().all(|&s| s % MIN_ALIGN == 0));
}

#[test]
fn class_index_picks_the_smallest_class_that_fits() {
    let step = if cfg!(miri) { 97 } else { 1 };
    for size in (1..=SMALL_MAX).step_by(step).chain([SMALL_MAX]) {
        let c = class_index(size);
        assert!(CLASS_SIZES[c] >= size, "size {size} got class {}", CLASS_SIZES[c]);
        assert!(c == 0 || CLASS_SIZES[c - 1] < size, "size {size}: class {} also fits", CLASS_SIZES[c - 1]);
    }
    // Every boundary exactly.
    for (c, &s) in CLASS_SIZES.iter().enumerate() {
        assert_eq!(class_index(s), c);
        if c + 1 < CLASS_COUNT {
            assert_eq!(class_index(s + 1), c + 1);
        }
    }
    // Zero (never passed by `GlobalAlloc`) maps to the first class.
    assert_eq!(class_index(0), 0);
}

/// The fragmentation the class spacing promises (crate docs): below 20 % above 64 bytes, below 16 bytes up to 64.
#[test]
fn internal_fragmentation_is_bounded() {
    let mut worst = 0.0f64;
    // Under miri every boundary and its neighbours only (the exhaustive loop takes minutes there).
    let sizes: Vec<usize> = if cfg!(miri) {
        CLASS_SIZES.iter().flat_map(|&s| [s - 1, s, s + 1]).filter(|&s| s <= SMALL_MAX).collect()
    } else {
        (1..=SMALL_MAX).collect()
    };
    for size in sizes {
        let class = CLASS_SIZES[class_index(size)];
        if size <= 64 {
            assert!(class - size < 16, "size {size}: {class}");
        } else {
            let waste = (class - size) as f64 / class as f64;
            assert!(waste < 0.2, "size {size}: class {class} wastes {waste}");
            worst = worst.max(waste);
        }
    }
    assert!(worst > 0.19, "the bound is tight ({worst})");
}

/// Every class's span holds at least two blocks and wastes at most 1/16 of its bytes (spans not in unit 0), within
/// `MAX_RUN` units, with the fewest units that do; spans in unit 0 (classes up to 4 KiB) lose the header page only.
#[test]
fn spans_waste_at_most_a_sixteenth() {
    for (c, (&size, &k)) in CLASS_SIZES.iter().zip(&RUN_UNITS).enumerate() {
        assert!((1..=MAX_RUN).contains(&k), "class {c}");
        let span = k * UNIT_SIZE;
        assert!((span % size) * 16 <= span, "class {size}: {k} units waste {}", span % size);
        assert!(span / size >= 2, "class {size}: {k} units hold one block");
        let fewer = (k - 1) * UNIT_SIZE;
        assert!(k == 1 || fewer / size < 2 || (fewer % size) * 16 > fewer, "class {size}: fewer units do");
        if size <= HEADER_SIZE {
            assert!((UNIT_SIZE - HEADER_SIZE) / size >= 2);
        }
    }
    assert_eq!(RUN_UNITS[class_index(32768)], 1);
    assert_eq!(RUN_UNITS[class_index(24576)], 2);
    assert_eq!(RUN_UNITS[class_index(28672)], 4);
    assert_eq!(&RUN_UNITS[CLASS_COUNT - 4..], &[2, 3, 7, 2], "40, 48, 56 and 64 KiB");
}

#[test]
fn aligned_layouts_pick_a_class_aligned_to_them() {
    let mut align = 1;
    while align <= MAX_SMALL_ALIGN {
        for size in [1, 8, 16, 17, 48, 100, 576, 3000, 4096, 5000, 20000, SMALL_MAX] {
            match small_class(size, align) {
                Some(c) => {
                    let s = CLASS_SIZES[c];
                    assert!(s >= size && s >= align.min(MIN_ALIGN), "{size}/{align}: {s}");
                    assert!(s.trailing_zeros() >= align.trailing_zeros().min(4), "{size}/{align}: {s} misaligned");
                }
                None => panic!("{size} bytes aligned to {align} have no class"),
            }
        }
        align *= 2;
    }
    assert_eq!(small_class(100, 4096), Some(class_index(4096)));
    assert_eq!(small_class(SMALL_MAX, 4096), Some(CLASS_COUNT - 1));
    assert_eq!(small_class(8, 8192), None, "above MAX_SMALL_ALIGN: large");
    assert_eq!(small_class(SMALL_MAX + 1, 1), None);
    // 48 is 16-aligned only: a 32-aligned 40-byte block takes 64.
    assert_eq!(small_class(40, 32), Some(class_index(64)));
}

#[test]
fn large_orders_and_footprints() {
    assert_eq!(large_order(SMALL_MAX + 1, 1), 5, "64 KiB + 1 takes 128 KiB");
    assert_eq!(large_order(SMALL_MAX, 8192), 4, "64 KiB aligned above MAX_SMALL_ALIGN: a 64 KiB run");
    assert_eq!(large_order(1 << 20, 8), 8);
    assert_eq!(large_order((1 << 20) + 1, 8), 9);
    assert_eq!(large_order(64 << 20, 8), 14);
    assert_eq!(large_order(8, 8192), 1, "alignment raises the order");
    assert_eq!(large_order(PAGE_SIZE, 2 << 20), 9);
    assert_eq!(large_order(usize::MAX, 1), 52, "2^52 pages: no source serves it");
    assert_eq!(footprint(1, 1), 16);
    assert_eq!(footprint(129, 8), 160);
    assert_eq!(footprint(SMALL_MAX, 8), SMALL_MAX);
    assert_eq!(footprint(SMALL_MAX + 1, 8), 128 << 10);
    assert_eq!(footprint((32 << 10) + 1, 8), 40 << 10, "33 KiB takes a 40 KiB block, not a 64 KiB run");
    assert_eq!(footprint((8 << 20) + 1, 8), 16 << 20);
    assert_eq!(footprint(usize::MAX, 1), usize::MAX);
}

// ---------------------------------------------------------------------------------------------------------------------
// Heap behaviour
// ---------------------------------------------------------------------------------------------------------------------

/// Every class boundary (size, size + 1): blocks are distinct, aligned, hold their full class size, and freeing gives
/// everything back.
#[test]
fn every_class_boundary_allocates_writes_and_frees() {
    let h = new_heap();
    let mut live: Vec<(*mut u8, Layout, u8)> = Vec::new();
    for (c, &s) in CLASS_SIZES.iter().enumerate() {
        for size in [s, s + 1] {
            let l = layout(size, 8);
            let p = alloc(&h, 0, l);
            let tag = (c as u8).wrapping_mul(7).wrapping_add(size as u8);
            // SAFETY: `p` holds `size` bytes.
            unsafe { std::ptr::write_bytes(p, tag, size) };
            live.push((p, l, tag));
        }
    }
    let mut ranges: Vec<(usize, usize)> = live.iter().map(|&(p, l, _)| (p.addr(), p.addr() + l.size())).collect();
    ranges.sort_unstable();
    assert!(ranges.windows(2).all(|w| w[0].1 <= w[1].0), "two live blocks overlap");
    for (p, l, tag) in live {
        // SAFETY: still live, `l.size()` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(p, l.size()) };
        assert!(sampled(bytes).all(|b| b == tag), "block overwritten");
        free(&h, 0, p, l);
    }
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

#[test]
fn alignments_up_to_two_mib_are_honoured() {
    let h = new_heap();
    let mut align = 1;
    while align <= CHUNK_SIZE {
        for size in [1, 64, 4000, PAGE_SIZE, 3 * PAGE_SIZE, SMALL_MAX] {
            let l = layout(size, align);
            let p = alloc(&h, 1, l);
            // SAFETY: `p` holds `size` bytes.
            unsafe { std::ptr::write_bytes(p, 0xA5, size) };
            free(&h, 1, p, l);
        }
        align *= 2;
    }
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(1, layout(8, 2 * CHUNK_SIZE)) }.is_null(), "above MAX_ALIGN");
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

#[test]
fn freed_blocks_are_reused_lifo_on_the_owner() {
    let h = new_heap();
    let l = layout(64, 8);
    let a = alloc(&h, 0, l);
    let b = alloc(&h, 0, l);
    free(&h, 0, a, l);
    free(&h, 0, b, l);
    assert_eq!(alloc(&h, 0, l), b, "last freed, first reused");
    assert_eq!(alloc(&h, 0, l), a);
    free(&h, 0, a, l);
    free(&h, 0, b, l);
}

#[test]
fn realloc_keeps_contents_and_stays_in_place_within_a_class() {
    let h = new_heap();
    let l = layout(100, 8);
    let p = alloc(&h, 0, l);
    // SAFETY: 100 bytes.
    unsafe { std::ptr::copy_nonoverlapping([7u8; 100].as_ptr(), p, 100) };
    // SAFETY: valid realloc arguments; one thread.
    let q = unsafe { h.realloc(0, p, l, 112) };
    assert_eq!(q, p, "100 and 112 bytes share a class");
    // Small → small (another class) → large → large (same order) → small.
    let mut cur = (q, layout(112, 8));
    for new_size in [3000, 100_000, 120_000, 50] {
        // SAFETY: as above.
        let r = unsafe { h.realloc(0, cur.0, cur.1, new_size) };
        assert!(!r.is_null());
        let kept = cur.1.size().min(new_size).min(100);
        // SAFETY: `r` holds at least `kept` bytes copied from the old block.
        assert!(unsafe { std::slice::from_raw_parts(r, kept) }.iter().all(|&b| b == 7), "contents lost at {new_size}");
        if new_size == 120_000 {
            assert_eq!(r, cur.0, "100 000 and 120 000 bytes are the same page order");
        }
        cur = (r, layout(new_size, 8));
    }
    free(&h, 0, cur.0, cur.1);
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

#[test]
fn alloc_zeroed_zeroes_recycled_blocks() {
    let h = new_heap();
    let l = layout(256, 8);
    let p = alloc(&h, 0, l);
    // SAFETY: 256 bytes.
    unsafe { std::ptr::write_bytes(p, 0xFF, 256) };
    free(&h, 0, p, l);
    // SAFETY: one thread.
    let q = unsafe { h.alloc_zeroed(0, l) };
    assert_eq!(q, p, "the dirty block is reused");
    // SAFETY: 256 bytes.
    assert!(unsafe { std::slice::from_raw_parts(q, 256) }.iter().all(|&b| b == 0));
    free(&h, 0, q, l);
    let big = layout(100_000, 8);
    // SAFETY: one thread.
    let r = unsafe { h.alloc_zeroed(0, big) };
    // SAFETY: 100 000 bytes.
    assert!(sampled(unsafe { std::slice::from_raw_parts(r, 100_000) }).all(|b| b == 0));
    free(&h, 0, r, big);
}

/// Blocks above 8 MiB (the old heap's limit) and up to the source's largest order work; one order more is refused.
#[test]
fn large_blocks_up_to_the_largest_order() {
    let h = new_heap();
    let sizes: &[usize] = if cfg!(miri) { &[16 << 20] } else { &[(8 << 20) + 1, 16 << 20, 64 << 20] };
    for &size in sizes {
        let l = layout(size, 8);
        let p = alloc(&h, 2, l);
        // SAFETY: `size` bytes: touch the first and last.
        unsafe {
            p.write(1);
            p.add(size - 1).write(2);
        }
        assert_eq!(h.source().pages_out(), size.div_ceil(PAGE_SIZE).next_power_of_two());
        free(&h, 3, p, l);
        assert_eq!(h.source().pages_out(), 0, "large blocks go straight back, from any core");
    }
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(0, layout((PAGE_SIZE << HOST_MAX_ORDER) + 1, 8)) }.is_null());
}

#[test]
fn unknown_core_gets_null_and_frees_remotely() {
    let h = new_heap();
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(4, layout(16, 8)) }.is_null());
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(4, layout(1 << 20, 8)) }.is_null());
    let l = layout(16, 8);
    let p = alloc(&h, 0, l);
    free(&h, usize::MAX, p, l);
    // The block waits on core 0's remote stack, then comes back.
    // SAFETY: one thread.
    unsafe { h.collect(0) };
    assert_eq!(alloc(&h, 0, l), p);
    free(&h, 0, p, l);
}

#[test]
fn out_of_pages_gives_null_and_recovers() {
    let h = new_heap();
    h.source().exhausted.store(true, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(0, layout(64, 8)) }.is_null());
    // SAFETY: one thread.
    assert!(unsafe { h.alloc(0, layout(1 << 20, 8)) }.is_null());
    h.source().exhausted.store(false, std::sync::atomic::Ordering::SeqCst);
    let p = alloc(&h, 0, layout(64, 8));
    free(&h, 0, p, layout(64, 8));
}

/// Remote frees wait on the owner's stack (they keep their span); `collect` takes them back, and so does the owner's
/// allocation of the class once its current span runs dry (no new span or chunk is taken while they wait).
#[test]
fn remote_frees_return_to_the_owner() {
    let h = new_heap();
    // 48-byte blocks (512 under miri: fewer per span to interpret; 100 still fit one span).
    let size = if cfg!(miri) { 512 } else { 48 };
    let l = layout(size, 8);
    let blocks: Vec<*mut u8> = (0..100).map(|_| alloc(&h, 0, l)).collect();
    for &p in &blocks {
        free(&h, 1, p, l);
    }
    // SAFETY: one thread.
    let before = unsafe { h.stats(0) };
    assert_eq!((before.chunks, before.units_in_spans), (1, 1), "the span stays while its blocks wait");
    // SAFETY: one thread.
    unsafe { h.collect(0) };
    // The chain was pushed last-first, so the free list holds the first pushed on top.
    assert_eq!(alloc(&h, 0, l), blocks[0]);
    free(&h, 0, blocks[0], l);

    // A full span freed remotely: refilling it takes the blocks back instead of a new span.
    let per_span = (UNIT_SIZE - HEADER_SIZE) / size;
    let mut all: Vec<*mut u8> = (0..per_span).map(|_| alloc(&h, 0, l)).collect();
    // SAFETY: one thread.
    assert_eq!(unsafe { h.stats(0) }.units_in_spans, 1, "one span holds them all");
    for &p in &all {
        free(&h, 3, p, l);
    }
    let again: BTreeSet<usize> = (0..per_span).map(|_| alloc(&h, 0, l).addr()).collect();
    // SAFETY: one thread.
    assert_eq!(unsafe { h.stats(0) }.units_in_spans, 1, "a new span was taken while blocks waited");
    assert_eq!(again, all.iter().map(|p| p.addr()).collect::<BTreeSet<_>>());
    all = again.into_iter().map(|a| blocks[0].with_addr(a)).collect();
    for &p in &all {
        free(&h, 2, p, l);
    }
    // SAFETY: one thread.
    unsafe { h.trim(0) };
    assert_eq!(h.source().pages_out(), 0);
}

/// A burst fills several chunks; freeing it gives all but the spare chunk back (and the current span's), `trim` the
/// rest.
#[test]
fn empty_chunks_go_back_with_one_spare() {
    let h = new_heap();
    // Under miri 16 KiB blocks (fewer to interpret for the same chunks).
    let size = if cfg!(miri) { 16 << 10 } else { 1024 };
    let l = layout(size, 8);
    let n = if cfg!(miri) { 3 * (CHUNK_SIZE / size) } else { 8 * (CHUNK_SIZE / size) };
    let blocks: Vec<*mut u8> = (0..n).map(|_| alloc(&h, 0, l)).collect();
    // SAFETY: one thread.
    let full = unsafe { h.stats(0) };
    assert!(full.chunks > n * size / CHUNK_SIZE, "{full:?}");
    let distinct: BTreeSet<usize> = blocks.iter().map(|p| p.addr()).collect();
    assert_eq!(distinct.len(), n);
    for &p in &blocks {
        free(&h, 0, p, l);
    }
    // SAFETY: one thread.
    let after = unsafe { h.stats(0) };
    assert!(after.chunks <= 2, "only the spare and the current span's chunk stay: {after:?}");
    assert!(h.source().chunk_frees.load(std::sync::atomic::Ordering::SeqCst) >= full.chunks - 2);
    // SAFETY: one thread.
    unsafe { h.trim(0) };
    // SAFETY: one thread.
    assert_eq!(unsafe { h.stats(0) }, Default::default());
    assert_eq!(h.source().pages_out(), 0);
}

/// One block allocated and freed in a loop keeps its span and chunk (no source call per round).
#[test]
fn alloc_free_loop_does_not_churn_chunks() {
    let h = new_heap();
    let l = layout(32, 8);
    for _ in 0..1000 {
        let p = alloc(&h, 0, l);
        free(&h, 0, p, l);
    }
    assert_eq!(h.source().chunk_allocs.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(h.source().chunk_frees.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Spans of different classes share a chunk; big classes take runs of several units, and classes above 4 KiB never
/// start in unit 0 (the header).
#[test]
fn classes_share_chunks_and_big_classes_skip_unit_zero() {
    let h = new_heap();
    let mut live = Vec::new();
    for &s in &CLASS_SIZES {
        let l = layout(s, 8);
        let p = alloc(&h, 0, l);
        let offset = p.addr() % CHUNK_SIZE;
        assert!(offset >= HEADER_SIZE, "class {s}: block inside the header");
        if s > HEADER_SIZE {
            assert!(offset >= UNIT_SIZE, "class {s} starts in unit 0");
        }
        live.push((p, l));
    }
    // SAFETY: one thread.
    let stats = unsafe { h.stats(0) };
    let units: usize = RUN_UNITS.iter().sum();
    assert_eq!(stats.units_in_spans, units);
    assert_eq!(stats.chunks, units.div_ceil(32).max(2), "{stats:?}");
    for (p, l) in live {
        free(&h, 0, p, l);
    }
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// A source that calls back into the heap on the same core: the re-entry panics (in every build, not only debug).
#[test]
#[should_panic(expected = "heap: re-entered on core 0")]
fn reentry_panics() {
    use std::sync::atomic::{AtomicPtr, Ordering};
    struct Reentrant(AtomicPtr<Heap<Reentrant, 1>>);
    // SAFETY: forwards to `HostPages` (never reached: the re-entry panics first).
    unsafe impl Source for Reentrant {
        const MAX_ORDER: u32 = 14;
        fn alloc_pages(&self, _order: u32) -> *mut u8 {
            let h = self.0.load(Ordering::SeqCst);
            // SAFETY: the heap outlives this call (dropped after the test body); this is the re-entry under test.
            unsafe { (*h).alloc(0, Layout::from_size_align(8, 8).unwrap()) }
        }
        unsafe fn free_pages(&self, _ptr: *mut u8, _order: u32) {}
    }
    let h: Box<Heap<Reentrant, 1>> = Box::new(Heap::new(Reentrant(AtomicPtr::new(std::ptr::null_mut()))));
    h.source().0.store(&*h as *const _ as *mut _, Ordering::SeqCst);
    // SAFETY: one thread.
    unsafe { h.alloc(0, Layout::from_size_align(8, 8).unwrap()) };
}

/// Layout of the per-core blocks: each core's block starts on a 128-byte boundary, and its remote stacks (written by
/// other cores) on their own 128-byte blocks.
#[test]
fn per_core_state_is_padded() {
    use crate::percore::{CoreHeap, Remote};
    assert_eq!(align_of::<CoreHeap>(), 128);
    assert!(size_of::<CoreHeap>().is_multiple_of(128));
    assert!(core::mem::offset_of!(CoreHeap, remote).is_multiple_of(128));
    assert!(core::mem::offset_of!(CoreHeap, remote) >= 128, "the owner's state has its own blocks");
    assert_eq!(size_of::<Remote>(), (CLASS_COUNT * 8).next_multiple_of(128));
    let h = new_heap();
    assert!((&raw const *h).addr().is_multiple_of(128));
    assert!(size_of::<TestHeap>() >= 4 * size_of::<CoreHeap>());
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening: span release around remote frees, hysteresis, realloc paths, alignment, footprint
// ---------------------------------------------------------------------------------------------------------------------

fn stats(h: &TestHeap, core: usize) -> crate::CoreStats {
    // SAFETY: one thread.
    unsafe { h.stats(core) }
}

fn chunk_allocs(h: &TestHeap) -> usize {
    h.source().chunk_allocs.load(std::sync::atomic::Ordering::SeqCst)
}

fn chunk_frees(h: &TestHeap) -> usize {
    h.source().chunk_frees.load(std::sync::atomic::Ordering::SeqCst)
}

/// Asserts no two of `blocks` (`(address, bytes)`) overlap.
fn assert_disjoint(blocks: &[(usize, usize)]) {
    let mut sorted = blocks.to_vec();
    sorted.sort_unstable();
    for w in sorted.windows(2) {
        assert!(w[0].0 + w[0].1 <= w[1].0, "blocks {:#x}+{} and {:#x} overlap", w[0].0, w[0].1, w[1].0);
    }
}

/// A span whose last outstanding block is on the owner's remote stack keeps its units until the owner drains it (the
/// block still counts as used); the drain then releases it and takes it off the partial list, so a span of another
/// class carved in its units never overlaps a block the stale span would hand out.
#[test]
fn a_span_with_a_remote_free_in_flight_is_released_only_by_the_drain() {
    let h = new_heap();
    // 32 KiB blocks: one unit per span, two blocks per span.
    let l = layout(32 << 10, 8);
    assert_eq!((RUN_UNITS[class_index(l.size())], UNIT_SIZE / l.size()), (1, 2));
    let a = alloc(&h, 0, l);
    let b = alloc(&h, 0, l);
    let c = alloc(&h, 0, l); // S1 (a, b) is full; S2 (c) is current.
    assert_eq!(a.addr() / UNIT_SIZE, b.addr() / UNIT_SIZE, "a and b share a span");
    assert_ne!(a.addr() / UNIT_SIZE, c.addr() / UNIT_SIZE);
    free(&h, 0, a, l); // S1 goes on the partial list (b still out).
    free(&h, 1, b, l); // b waits on core 0's stack: S1 must stay.
    assert_eq!(stats(&h, 0).units_in_spans, 2, "a span was released while a remote free to it was in flight");
    // SAFETY: one thread.
    unsafe { h.collect(0) };
    assert_eq!(stats(&h, 0).units_in_spans, 1, "the drain did not release the emptied span");
    // A 16 KiB span (one unit) now takes S1's unit; 32 KiB blocks must come from elsewhere.
    let l16 = layout(16 * 1024, 8);
    let mut live: Vec<(*mut u8, Layout)> = vec![(c, l)];
    for _ in 0..4 {
        live.push((alloc(&h, 0, l16), l16));
    }
    for _ in 0..6 {
        live.push((alloc(&h, 0, l), l));
    }
    assert_disjoint(&live.iter().map(|&(p, l)| (p.addr(), l.size())).collect::<Vec<_>>());
    for (p, l) in live {
        free(&h, 2, p, l);
    }
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// The class's current span is kept when its last block comes back (crate docs): one block allocated and freed in a
/// loop right after a span boundary neither releases nor carves a span each round.
#[test]
fn the_current_span_survives_its_last_free_at_a_span_boundary() {
    let h = new_heap();
    // 32 KiB blocks: two per one-unit span.
    let l = layout(32 << 10, 8);
    let full = [alloc(&h, 0, l), alloc(&h, 0, l)]; // S1 full.
    let mut seen = BTreeSet::new();
    for round in 0..100 {
        let p = alloc(&h, 0, l); // From S2, the current span.
        seen.insert(p.addr());
        assert_eq!(stats(&h, 0).units_in_spans, 2, "round {round}: S2 not held while its block is out");
        free(&h, 0, p, l);
        assert_eq!(stats(&h, 0).units_in_spans, 2, "round {round}: the current span was released");
    }
    assert_eq!(seen.len(), 1, "the same block comes back every round");
    assert_eq!((chunk_allocs(&h), chunk_frees(&h)), (1, 0));
    for p in full {
        free(&h, 0, p, l);
    }
    // S1 (not current) is released at once; S2 (current, empty) only by trim.
    assert_eq!(stats(&h, 0).units_in_spans, 1);
    // SAFETY: one thread.
    unsafe { h.trim(0) };
    assert_eq!(stats(&h, 0), Default::default());
    assert_eq!(h.source().pages_out(), 0);
}

/// Hysteresis at the chunk level: a burst that ends just past a chunk boundary, freed and repeated, takes its second
/// chunk once (the spare stays), not once per round; also when the frees are remote and come back through `collect`.
#[test]
fn a_burst_past_a_chunk_boundary_repeated_takes_no_new_chunks() {
    let h = new_heap();
    // 1 KiB blocks (4 KiB under miri: fewer to interpret, still a class that uses unit 0).
    let size = if cfg!(miri) { HEADER_SIZE } else { 1024 };
    let l = layout(size, 8);
    // Chunk capacity: unit 0 loses the header page.
    let per_chunk = (UNIT_SIZE - HEADER_SIZE) / size + (crate::UNITS - 1) * (UNIT_SIZE / size);
    let n = per_chunk + 10;
    let rounds = if cfg!(miri) { 3 } else { 20 };
    let mut blocks = Vec::with_capacity(n);
    for round in 0..rounds {
        blocks.extend((0..n).map(|_| alloc(&h, 0, l)));
        assert_eq!(stats(&h, 0).chunks, 2, "round {round}");
        let freer = if round % 2 == 0 { 0 } else { 1 + round % 3 };
        for p in blocks.drain(..) {
            free(&h, freer, p, l);
        }
        // SAFETY: one thread.
        unsafe { h.collect(0) };
        assert_eq!(chunk_allocs(&h), 2, "round {round}: a chunk was taken again (no hysteresis)");
        assert_eq!(chunk_frees(&h), 0, "round {round}: the spare chunk was given back");
    }
    let s = stats(&h, 0);
    assert_eq!((s.chunks, s.empty_chunks), (2, 1), "one chunk holds the current span, the other is the spare: {s:?}");
    // SAFETY: one thread.
    unsafe { h.trim(0) };
    assert_eq!(chunk_frees(&h), 2);
    assert_eq!(h.source().pages_out(), 0);
}

/// Realloc across classes and between the small and large paths with an alignment above 16 keeps the contents and
/// the alignment at every step (and frees each old block: everything is back at the end).
#[test]
fn realloc_keeps_contents_and_alignment_across_paths() {
    let h = new_heap();
    for align in [32, 4096, 8192, CHUNK_SIZE] {
        let sizes = [100, 5000, 40_000, 3000, 3 * CHUNK_SIZE / 2, 1, 70_000, 64];
        let mut l = layout(24, align);
        let mut p = alloc(&h, 0, l);
        let pattern = |i: usize| (i as u8).wrapping_mul(13) ^ (align.trailing_zeros() as u8);
        for i in 0..l.size() {
            // SAFETY: `p` holds `l.size()` bytes.
            unsafe { p.add(i).write(pattern(i)) };
        }
        let mut valid = l.size();
        for (step, &new_size) in sizes.iter().enumerate() {
            let core = step % 4;
            // SAFETY: `p` came from `h` with `l`; `new_size` is non-zero; one thread.
            let q = unsafe { h.realloc(core, p, l, new_size) };
            assert!(!q.is_null(), "align {align}: realloc to {new_size} failed");
            assert!(q.addr().is_multiple_of(align), "align {align}: {q:p} ({new_size} bytes) misaligned");
            valid = valid.min(new_size);
            for i in 0..valid {
                // SAFETY: `q` holds at least `valid` bytes.
                assert_eq!(unsafe { q.add(i).read() }, pattern(i), "align {align}: byte {i} lost at {new_size}");
            }
            // Fill the rest so a later shrink/grow is checked over more bytes.
            for i in valid..new_size.min(4096) {
                // SAFETY: `q` holds `new_size` bytes.
                unsafe { q.add(i).write(pattern(i)) };
            }
            valid = new_size.min(4096);
            (p, l) = (q, layout(new_size, align));
        }
        free(&h, 3, p, l);
    }
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// A realloc that needs a new block when the source has no pages returns null and leaves the old block untouched and
/// still owned by the caller (and the heap usable on that core: no re-entry flag left set).
#[test]
fn a_failed_realloc_keeps_the_old_block() {
    let h = new_heap();
    let l = layout(100, 8);
    let p = alloc(&h, 0, l);
    // SAFETY: 100 bytes.
    unsafe { std::ptr::write_bytes(p, 0x5A, 100) };
    h.source().exhausted.store(true, std::sync::atomic::Ordering::SeqCst);
    for new_size in [100_000, 3 << 20] {
        // SAFETY: valid realloc arguments; one thread.
        let q = unsafe { h.realloc(0, p, l, new_size) };
        assert!(q.is_null(), "a realloc to {new_size} succeeded without pages");
    }
    // A new class in the chunk the heap already holds needs no pages: that realloc works.
    // SAFETY: as above.
    let q = unsafe { h.realloc(0, p, l, 1000) };
    assert!(!q.is_null(), "a small realloc into the existing chunk failed");
    // SAFETY: 100 bytes copied.
    assert!(unsafe { std::slice::from_raw_parts(q, 100) }.iter().all(|&b| b == 0x5A), "contents lost");
    h.source().exhausted.store(false, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: as above.
    let r = unsafe { h.realloc(1, q, layout(1000, 8), 100_000) };
    assert!(!r.is_null());
    // SAFETY: 100 bytes copied.
    assert!(unsafe { std::slice::from_raw_parts(r, 100) }.iter().all(|&b| b == 0x5A), "contents lost");
    free(&h, 0, r, layout(100_000, 8));
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// Blocks of every power-of-two alignment up to 2 MiB, held at the same time: aligned, disjoint, each holding its
/// bytes; freed from other cores (remote for the small ones), everything goes back.
#[test]
fn blocks_of_every_alignment_held_at_once_are_disjoint() {
    let h = new_heap();
    // Under miri a few alignments and small sizes only (byte-wise checks of big blocks crawl there).
    let sizes: &[usize] = if cfg!(miri) { &[1, 100] } else { &[1, 24, 4000, PAGE_SIZE, 9000, SMALL_MAX] };
    let aligns: Vec<usize> = if cfg!(miri) {
        vec![1, 64, PAGE_SIZE, 2 * PAGE_SIZE, CHUNK_SIZE]
    } else {
        (0..=CHUNK_SIZE.trailing_zeros()).map(|s| 1 << s).collect()
    };
    let mut live = Vec::new();
    for align in aligns {
        for &size in sizes {
            for core in [0, 1] {
                let l = layout(size, align);
                let p = alloc(&h, core, l);
                let tag = (align.trailing_zeros() as u8) << 3 ^ size as u8 ^ core as u8;
                // SAFETY: `p` holds `size` bytes.
                unsafe { std::ptr::write_bytes(p, tag, size) };
                live.push((p, l, tag));
            }
        }
    }
    assert_disjoint(&live.iter().map(|&(p, l, _)| (p.addr(), l.size())).collect::<Vec<_>>());
    for (i, (p, l, tag)) in live.into_iter().enumerate() {
        // SAFETY: live, `l.size()` bytes.
        assert!(unsafe { std::slice::from_raw_parts(p, l.size()) }.iter().all(|&b| b == tag), "{l:?} overwritten");
        free(&h, 2 + i % 2, p, l);
    }
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
    // Above 2 MiB: null for every size, small and large.
    for size in [1, SMALL_MAX, 4 << 20] {
        // SAFETY: one thread.
        assert!(unsafe { h.alloc(0, layout(size, 2 * CHUNK_SIZE)) }.is_null(), "{size} bytes aligned to 4 MiB");
    }
    assert_eq!(h.source().pages_out(), 0, "a refused layout took pages");
}

/// `footprint` (what `crates/kv` charges) is what the heap really takes: the spacing of consecutive blocks of a new
/// span for a small layout, the pages taken from the source for a large one.
#[test]
fn footprint_is_what_the_heap_really_takes() {
    let mut cases: Vec<(usize, usize)> = Vec::new();
    for &s in &CLASS_SIZES {
        for size in [s - 1, s, s + 1] {
            cases.push((size, 8));
        }
    }
    for align in [32, 256, 4096, 8192, CHUNK_SIZE] {
        cases.extend([(1, align), (align, align), (align + 1, align), (5000, align)]);
    }
    cases.extend([(SMALL_MAX + 1, 8), (100_000, 8), ((1 << 20) + 1, 8), (3 << 20, 16)]);
    if cfg!(miri) {
        cases.retain(|&(s, _)| s <= 64 || s == SMALL_MAX + 1 || s == 3 << 20);
    }
    for (size, align) in cases {
        let h = new_heap();
        let l = layout(size, align);
        let f = footprint(size, align);
        assert!(f >= size && f.is_multiple_of(align.min(PAGE_SIZE)), "{l:?}: footprint {f}");
        let p = alloc(&h, 0, l);
        match small_class(size, align) {
            Some(_) => {
                let q = alloc(&h, 0, l);
                assert_eq!(q.addr() - p.addr(), f, "{l:?}: blocks {f} bytes apart expected");
                free(&h, 0, q, l);
                assert_eq!(h.source().pages_out(), CHUNK_SIZE / PAGE_SIZE);
            }
            None => assert_eq!(h.source().pages_out() * PAGE_SIZE, f, "{l:?}: the run is not the footprint"),
        }
        free(&h, 0, p, l);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The run cache
// ---------------------------------------------------------------------------------------------------------------------

/// A layout of exactly one page run of `order`.
fn run_layout(order: u32) -> Layout {
    layout(PAGE_SIZE << order, 8)
}

/// A freed run of a cached order comes back on the next allocation of that order (LIFO), with no source call.
#[test]
fn the_run_cache_hands_back_the_last_freed_run_first() {
    let h = new_heap();
    let l = run_layout(5); // 128 KiB.
    assert_eq!(large_order(l.size(), l.align()), 5);
    let (a, b) = (alloc(&h, 0, l), alloc(&h, 0, l));
    let out = h.source().pages_out();
    free(&h, 0, a, l);
    free(&h, 0, b, l);
    assert_eq!(h.source().pages_out(), out, "cached runs stay out of the source");
    assert_eq!((stats(&h, 0).cached_runs, stats(&h, 0).cached_bytes), (2, 2 * l.size()));
    assert_eq!(alloc(&h, 0, l), b, "LIFO: the last freed first");
    assert_eq!(alloc(&h, 0, l), a);
    assert_eq!(h.source().pages_out(), out, "served from the cache");
    assert_eq!(stats(&h, 0).cached_runs, 0);
    // Another order does not take them.
    free(&h, 0, a, l);
    let l6 = run_layout(6);
    let c = alloc(&h, 0, l6);
    assert_ne!(c, a);
    assert_eq!(stats(&h, 0).cached_runs, 1);
    free(&h, 0, b, l);
    free(&h, 0, c, l6);
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// At most `CACHE_RUNS` per order and `CACHE_BYTES` per core: the rest goes straight back to the source.
#[test]
fn the_run_cache_is_bounded_per_order_and_per_core() {
    let h = new_heap();
    let l = run_layout(5);
    let runs: Vec<*mut u8> = (0..CACHE_RUNS + 2).map(|_| alloc(&h, 0, l)).collect();
    for &p in &runs {
        free(&h, 0, p, l);
    }
    assert_eq!(stats(&h, 0).cached_runs, CACHE_RUNS);
    assert_eq!(h.source().pages_out(), CACHE_RUNS << 5, "the runs beyond CACHE_RUNS went back");
    trim_all(&h);
    // 1 MiB runs: the byte cap (2 MiB) binds before the count.
    let l = run_layout(CACHE_MAX_ORDER);
    let runs: Vec<*mut u8> = (0..CACHE_RUNS).map(|_| alloc(&h, 0, l)).collect();
    for &p in &runs {
        free(&h, 0, p, l);
    }
    let s = stats(&h, 0);
    assert_eq!((s.cached_runs, s.cached_bytes), (CACHE_BYTES / l.size(), CACHE_BYTES), "{s:?}");
    // The byte cap counts every order: with 2 MiB cached, a 64 KiB run is not kept either.
    let l4 = run_layout(CACHE_MIN_ORDER);
    let small = alloc(&h, 0, layout(SMALL_MAX, 8192));
    assert_eq!(large_order(SMALL_MAX, 8192), CACHE_MIN_ORDER);
    let before = h.source().pages_out();
    free(&h, 0, small, layout(SMALL_MAX, 8192));
    assert_eq!(h.source().pages_out(), before - (1 << CACHE_MIN_ORDER), "{l4:?} kept beyond CACHE_BYTES");
    trim_all(&h);
    assert_eq!(h.source().pages_out(), 0);
}

/// Orders outside the cache's range go back to the source at once.
#[test]
fn runs_outside_the_cached_orders_are_not_kept() {
    let h = new_heap();
    for l in [run_layout(CACHE_MAX_ORDER + 1), run_layout(12), layout(8, 32 << 10)] {
        let order = large_order(l.size(), l.align());
        assert!(!(CACHE_MIN_ORDER..=CACHE_MAX_ORDER).contains(&order), "{l:?}");
        let p = alloc(&h, 0, l);
        free(&h, 0, p, l);
        assert_eq!(h.source().pages_out(), 0, "{l:?} was kept");
        assert_eq!(stats(&h, 0).cached_runs, 0);
    }
}

/// A large block freed on another core goes to the freeing core's cache (large blocks carry no owner) and is handed
/// out there; `collect` keeps the cache, `trim` empties it.
#[test]
fn a_remote_large_free_goes_to_the_freeing_cores_cache() {
    let h = new_heap();
    let l = run_layout(7); // 512 KiB.
    let p = alloc(&h, 0, l);
    free(&h, 1, p, l);
    assert_eq!(stats(&h, 0).cached_runs, 0);
    assert_eq!(stats(&h, 1).cached_runs, 1);
    // SAFETY: one thread.
    unsafe { h.collect(1) };
    assert_eq!(stats(&h, 1).cached_runs, 1, "collect keeps the cache");
    assert_eq!(alloc(&h, 1, l), p, "core 1 reuses it");
    free(&h, 1, p, l);
    // SAFETY: one thread.
    unsafe { h.trim(1) };
    assert_eq!(stats(&h, 1), Default::default());
    assert_eq!(h.source().pages_out(), 0, "trim gave the cached run back");
}

/// A dirty run reused from the cache is zeroed by `alloc_zeroed`, every byte of the layout.
#[test]
fn alloc_zeroed_zeroes_a_dirty_cached_run() {
    let h = new_heap();
    let l = layout((200 << 10) + 3, 8); // Order 6, not a whole run.
    let p = alloc(&h, 0, l);
    // SAFETY: `p` holds `l.size()` bytes.
    unsafe { std::ptr::write_bytes(p, 0xa5, l.size()) };
    free(&h, 0, p, l);
    // SAFETY: one thread.
    let q = unsafe { h.alloc_zeroed(0, l) };
    assert_eq!(q, p, "from the cache");
    // SAFETY: `q` holds `l.size()` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(q, l.size()) };
    let step = if cfg!(miri) { 4093 } else { 1 };
    assert!(bytes.iter().step_by(step).chain([&bytes[l.size() - 1]]).all(|&b| b == 0), "a dirty byte left");
    free(&h, 0, q, l);
}

/// A core this heap does not know frees large blocks straight to the source (it has no cache).
#[test]
fn an_unknown_core_frees_large_blocks_to_the_source() {
    let h = new_heap();
    let l = run_layout(5);
    let p = alloc(&h, 0, l);
    free(&h, 99, p, l);
    assert_eq!(h.source().pages_out(), 0);
}
