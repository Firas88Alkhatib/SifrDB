//! In-QEMU tests of DMA memory (xtask runs QEMU with `-smp 4`). The pools are shared by the whole test binary and
//! never shrink, so every test returns every buffer it took; counts are relative to a test's own start where another
//! test may have grown a pool.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use dma_pool::crosses_page;
use x86_64::{
    PhysAddr, VirtAddr,
    structures::paging::{PageSize, Size2MiB, Size4KiB},
};

use super::{
    BLOCK_CAP_CHUNKS, DmaBuf, DmaError, DmaRegion, PACKET_CAP_CHUNKS, RegionAlign, SizeClass, alloc, cap_chunks,
    pool::{core_meta, meta_bytes, reclaim},
    region::region_order,
    stats,
};
use crate::{
    cpu::{
        cpu_count, get_cpu_id,
        smp::{barrier::SpinBarrier, call::run_on_all},
    },
    memory::{
        frame_allocator::get_frame_allocator,
        heap_allocations, heap_live,
        mapping::{phys_to_virt, virt_to_phys},
        vmm::{page_memory_type, translate_page},
    },
    time::{self, Duration},
};

const MAX_TEST_CORES: usize = 64;
/// PAT memory type of write-back pages.
const WRITE_BACK: u8 = 6;
const BARRIER_TIMEOUT: Duration = Duration::from_secs(4);

fn cores() -> usize {
    let n = cpu_count();
    assert!(n >= 2, "no APs: the cross-core DMA tests are vacuous");
    assert!(n <= MAX_TEST_CORES, "raise MAX_TEST_CORES");
    n
}

fn ticks_to_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(time::tsc_hz().max(1))) as u64
}

/// The physical address `virt` translates to in the live page tables (not through `virt_to_phys`'s arithmetic).
fn walk(virt: VirtAddr) -> PhysAddr {
    translate_page(virt).unwrap_or_else(|| panic!("{virt:?} is not mapped")).0
}

fn outside_heap(start: u64, len: u64) {
    assert!(!heap_live::overlaps(start, len), "{start:#x}+{len:#x} is inside the heap");
}

/// Checks that `[virt, virt + len)` maps page by page onto `[phys, phys + len)` (contiguous), write-back, and that
/// the window arithmetic agrees.
fn assert_contiguous(virt: VirtAddr, phys: PhysAddr, len: u64) {
    assert_eq!(virt_to_phys(virt), phys);
    assert_eq!(phys_to_virt(phys), virt);
    let mut offset = 0;
    while offset < len {
        assert_eq!(walk(virt + offset), phys + offset, "byte {offset:#x} is not where the start says");
        assert_eq!(page_memory_type(virt + offset), Some(WRITE_BACK), "byte {offset:#x} is not write-back");
        offset += Size4KiB::SIZE;
    }
    assert_eq!(walk(virt + (len - 1)), phys + (len - 1), "the last byte is not contiguous with the first");
}

// ---------------------------------------------------------------------------------------------------------------------
// DmaRegion
// ---------------------------------------------------------------------------------------------------------------------

#[test_case]
fn region_order_rounds_to_powers_of_two_and_alignment() {
    let page = Size4KiB::SIZE as usize;
    assert_eq!(region_order(0, RegionAlign::Page), None);
    assert_eq!(region_order(1, RegionAlign::Page), Some(0));
    assert_eq!(region_order(page, RegionAlign::Page), Some(0));
    assert_eq!(region_order(page + 1, RegionAlign::Page), Some(1));
    assert_eq!(region_order(3 * page, RegionAlign::Page), Some(2));
    assert_eq!(region_order(1 << 21, RegionAlign::Page), Some(9));
    assert_eq!(region_order(1, RegionAlign::Huge), Some(9));
    assert_eq!(region_order((1 << 21) + 1, RegionAlign::Huge), Some(10));
    assert_eq!(region_order(usize::MAX, RegionAlign::Page), Some(52));
}

#[test_case]
fn regions_are_rounded_aligned_and_contiguous() {
    let page = Size4KiB::SIZE as usize;
    for (len, align, rounded) in [
        (1, RegionAlign::Page, page),
        (page, RegionAlign::Page, page),
        (page + 1, RegionAlign::Page, 2 * page),
        (12 * 1024, RegionAlign::Page, 12 * 1024),
        (64 * 1024 + 1, RegionAlign::Page, 68 * 1024),
        (1, RegionAlign::Huge, page),
        (3 << 20, RegionAlign::Huge, 3 << 20),
    ] {
        let region = DmaRegion::new(len, align).expect("out of memory");
        assert_eq!(region.len(), rounded, "len {len}");
        assert!(region.phys().is_aligned(align.bytes() as u64), "{region:?} not aligned to {align:?}");
        assert!(region.virt().is_aligned(align.bytes() as u64));
        assert_contiguous(region.virt(), region.phys(), region.len() as u64);
        assert_eq!(region.phys_at(0), Some(region.phys()));
        assert_eq!(region.phys_at(rounded - 1), Some(region.phys() + (rounded - 1) as u64));
        assert_eq!(region.phys_at(rounded), None);
        outside_heap(region.phys().as_u64(), rounded as u64);
    }
}

/// Allocates regions of `len` bytes (holding the misses) until one starts at `phys`, at most `tries` times; drops the
/// misses. `None` if LLFree never handed `phys` back.
fn region_at(phys: PhysAddr, len: usize, align: RegionAlign, tries: usize) -> Option<DmaRegion> {
    let mut misses: Vec<DmaRegion> = Vec::with_capacity(tries);
    for _ in 0..tries {
        let region = DmaRegion::new(len, align).expect("out of memory");
        if region.phys() == phys {
            return Some(region);
        }
        misses.push(region);
    }
    None
}

#[test_case]
fn a_region_is_zeroed_even_on_recycled_frames() {
    for (len, align) in [(16 * 1024, RegionAlign::Page), (Size2MiB::SIZE as usize, RegionAlign::Huge)] {
        // Dirty a block (every byte, so a partial zeroing shows too), free it, and allocate the same order until the
        // same frames come back: the test only counts when the new region really sits on the dirtied frames.
        let mut first = DmaRegion::new(len, align).expect("out of memory");
        first.as_bytes_mut().fill(0xA5);
        let dirty = first.phys();
        drop(first);
        let second = region_at(dirty, len, align, 64)
            .unwrap_or_else(|| panic!("LLFree never handed the dirtied {len}-byte block back (64 tries)"));
        let bytes = second.as_bytes();
        let stale = bytes.iter().position(|&b| b != 0);
        assert_eq!(stale, None, "a recycled {len}-byte region is not zeroed");
        assert_eq!(bytes.len(), len);
    }
}

/// Every 4 KiB frame of a region's block is allocated while it lives and free after its drop (not just the first and
/// last): the block's whole order goes back, so LLFree's free count returns to where it was.
#[test_case]
fn region_drop_frees_every_frame_of_its_block() {
    let frames = get_frame_allocator();
    for (len, align, block_frames) in [(12 * 1024, RegionAlign::Page, 4u64), (1, RegionAlign::Huge, 512)] {
        let region = DmaRegion::new(len, align).expect("out of memory");
        let base = region.phys();
        for i in 0..block_frames {
            assert!(!frames.is_free(base + i * Size4KiB::SIZE), "frame {i} of a live {len}-byte region is free");
        }
        drop(region);
        for i in 0..block_frames {
            assert!(frames.is_free(base + i * Size4KiB::SIZE), "frame {i} of a dropped {len}-byte region is not free");
        }
    }
}

/// A huge-aligned region is 2 MiB aligned even right after small allocations moved LLFree's cursor off a 2 MiB
/// boundary (the alignment is not a coincidence of a fresh tree).
#[test_case]
fn huge_alignment_holds_after_small_allocations() {
    let small: Vec<DmaRegion> =
        (0..3).map(|_| DmaRegion::new(4096, RegionAlign::Page).expect("out of memory")).collect();
    assert!(small.iter().any(|r| !r.phys().is_aligned(Size2MiB::SIZE)), "every small region is 2 MiB aligned?");
    for len in [1, 4096, 2 << 20, (2 << 20) + 1] {
        let huge = DmaRegion::new(len, RegionAlign::Huge).expect("out of memory");
        assert!(huge.phys().is_aligned(Size2MiB::SIZE), "{huge:?}");
        assert!(huge.virt().is_aligned(Size2MiB::SIZE), "{huge:?}");
    }
}

/// `DmaPod` is implemented only for plain data: integers and arrays of them. Checked with the autoref probe (an
/// inherent const that exists only when the bound holds shadows the trait's `false`), so adding an impl for a type
/// with invalid bit patterns, padding, pointers or interior mutability fails here.
#[test_case]
fn dma_pod_is_only_plain_data() {
    use core::{cell::Cell, marker::PhantomData};

    struct Probe<T: ?Sized>(PhantomData<T>);
    trait NotPod {
        const POD: bool = false;
    }
    impl<T: ?Sized> NotPod for Probe<T> {}
    impl<T: super::DmaPod> Probe<T> {
        const POD: bool = true;
    }
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Padded {
        a: u8,
        b: u32,
    }

    // Const-evaluated: a wrong impl set fails the build of the test binary.
    const {
        assert!(Probe::<u8>::POD && Probe::<u16>::POD && Probe::<u32>::POD && Probe::<u64>::POD && Probe::<u128>::POD);
        assert!(Probe::<i8>::POD && Probe::<i64>::POD && Probe::<[u32; 4]>::POD && Probe::<[[u8; 2]; 3]>::POD);
        assert!(!Probe::<bool>::POD, "bool has invalid bit patterns");
        assert!(!Probe::<char>::POD, "char has invalid bit patterns");
        assert!(!Probe::<[bool; 2]>::POD);
        assert!(!Probe::<&'static u8>::POD, "references are not device data");
        assert!(!Probe::<*const u8>::POD, "pointers are not device data");
        assert!(!Probe::<Cell<u32>>::POD, "interior mutability");
        assert!(!Probe::<AtomicU32>::POD, "interior mutability");
        assert!(!Probe::<(u8, u32)>::POD, "tuples have padding");
        assert!(!Probe::<Padded>::POD, "padding bytes are uninitialized");
        assert!(!Probe::<Option<u32>>::POD);
    }
}

#[test_case]
fn region_frames_come_from_llfree_and_go_back() {
    let frames = get_frame_allocator();
    let region = DmaRegion::new(32 * 1024, RegionAlign::Page).expect("out of memory");
    let (first, last) = (region.phys(), region.phys() + (region.len() as u64 - Size4KiB::SIZE));
    assert!(!frames.is_free(first) && !frames.is_free(last), "LLFree can hand out a live region's frames");
    drop(region);
    assert!(frames.is_free(first) && frames.is_free(last), "dropping a region did not free its frames");
    let huge = DmaRegion::new(1, RegionAlign::Huge).expect("out of memory");
    let phys = huge.phys();
    assert!(!frames.is_free(phys));
    drop(huge);
    assert!(frames.is_free(phys));
}

#[test_case]
fn region_views_check_bounds_and_alignment() {
    let mut region = DmaRegion::new(8192, RegionAlign::Page).expect("out of memory");
    {
        let words = region.view_mut::<u32>(4096, 1024).expect("the second page as u32s");
        words.iter_mut().enumerate().for_each(|(i, w)| *w = i as u32);
    }
    assert_eq!(region.view::<u32>(4096 + 4 * 7, 1).expect("in bounds")[0], 7);
    assert_eq!(region.as_bytes()[4096 + 4], 1);
    assert!(region.view::<u32>(8192 - 4, 1).is_some());
    assert!(region.view::<u32>(8192 - 4, 2).is_none(), "past the end");
    assert!(region.view::<u32>(2, 1).is_none(), "misaligned");
    assert!(region.view::<u64>(usize::MAX - 3, 1).is_none(), "offset overflow");
    assert!(region.view::<u8>(0, usize::MAX).is_none(), "count overflow");
    assert!(region.view_mut::<[u64; 8]>(64, 127).is_some());
    let ptr = region.ptr_at::<u64>(4096 + 8).expect("in bounds");
    // SAFETY: in bounds and aligned (`ptr_at`), the region is alive and not borrowed.
    let value = unsafe { ptr.read_volatile() };
    assert_eq!(value, 2 | (3 << 32));
    assert!(region.ptr_at::<u64>(8192).is_none());
}

#[test_case]
fn region_errors_are_distinct() {
    assert_eq!(DmaRegion::new(0, RegionAlign::Page).err(), Some(DmaError::ZeroLength));
    assert_eq!(DmaRegion::new(1 << 40, RegionAlign::Page).err(), Some(DmaError::TooLarge));
    assert_eq!(DmaRegion::new(usize::MAX, RegionAlign::Huge).err(), Some(DmaError::TooLarge));
    // The largest block (64 MiB) is allowed by size; one byte more is not.
    let largest = 1usize << (llfree::TREE_ORDER + 12);
    assert_eq!(DmaRegion::new(largest + 1, RegionAlign::Page).err(), Some(DmaError::TooLarge));
}

#[test_case]
fn a_leaked_region_stays_allocated() {
    let region = DmaRegion::new(4096, RegionAlign::Page).expect("out of memory");
    let (phys, len) = region.leak();
    assert_eq!(len, 4096);
    assert!(!get_frame_allocator().is_free(phys), "a leaked region was freed");
}

// ---------------------------------------------------------------------------------------------------------------------
// Pools: layout, carving, exhaustion, reuse
// ---------------------------------------------------------------------------------------------------------------------

/// Checks one live buffer: class rules, contiguity through the page tables, inside one chunk, from LLFree, not the
/// heap, round trip.
fn check_buffer(buf: &DmaBuf) {
    let (phys, len) = (buf.phys().as_u64(), buf.len() as u64);
    assert_eq!(len as usize, buf.class().size());
    assert!(phys.is_multiple_of(len), "{buf:?} not aligned to its size");
    if len <= Size4KiB::SIZE {
        assert!(!crosses_page(phys as usize, len as usize), "{buf:?} crosses a page");
    }
    assert_eq!(phys / Size2MiB::SIZE, (phys + len - 1) / Size2MiB::SIZE, "{buf:?} crosses its chunk");
    assert_contiguous(buf.virt(), buf.phys(), len);
    assert!(!get_frame_allocator().is_free(buf.phys()), "LLFree can hand out a live buffer's frame");
    outside_heap(phys, len);
    assert_eq!(buf.phys_at(len as usize - 1), Some(buf.phys() + (len - 1)));
    assert_eq!(buf.phys_at(len as usize), None);
}

#[test_case]
fn buffers_follow_the_class_rules_and_never_overlap() {
    let me = get_cpu_id();
    for class in SizeClass::ALL {
        // A chunk and a bit: spans two chunks.
        let count = class.per_chunk() + 3;
        let bufs: Vec<DmaBuf> = (0..count).map(|_| alloc(class).expect("pool exhausted")).collect();
        let mut starts: Vec<u64> = Vec::with_capacity(count);
        for (i, buf) in bufs.iter().enumerate() {
            assert_eq!((buf.class(), buf.owner()), (class, me));
            // Every 64th buffer gets the full page-table walk (it is slow in debug builds); all get the cheap checks.
            if i % 64 == 0 || i == count - 1 {
                check_buffer(buf);
            } else {
                assert!(buf.phys().as_u64().is_multiple_of(class.size() as u64));
                assert_eq!(virt_to_phys(buf.virt()), buf.phys());
            }
            starts.push(buf.phys().as_u64());
        }
        starts.sort_unstable();
        for pair in starts.windows(2) {
            assert!(pair[0] + class.size() as u64 <= pair[1], "{class:?} buffers overlap at {:#x}", pair[1]);
        }
        let chunks: Vec<u64> = starts.iter().map(|s| s / Size2MiB::SIZE).collect();
        assert!(chunks.first() != chunks.last(), "{count} {class:?} buffers fit one chunk?");
    }
}

#[test_case]
fn buffer_bytes_are_the_buffer_and_survive_until_freed() {
    let mut buf = alloc(SizeClass::Packet).expect("pool exhausted");
    buf.as_bytes_mut().iter_mut().enumerate().for_each(|(i, b)| *b = i as u8 ^ 0x5A);
    // Read back through the physical address, not the handle.
    let through_phys = phys_to_virt(buf.phys()).as_ptr::<u8>();
    for i in [0usize, 1, 1000, buf.len() - 1] {
        // SAFETY: byte `i < len` of the live buffer, mapped through the window.
        assert_eq!(unsafe { through_phys.add(i).read_volatile() }, i as u8 ^ 0x5A);
    }
}

#[test_case]
fn freed_buffers_are_reused_lifo() {
    for class in SizeClass::ALL {
        let a = alloc(class).expect("pool exhausted");
        let b = alloc(class).expect("pool exhausted");
        let (pa, pb) = (a.phys(), b.phys());
        drop(a);
        drop(b);
        // Last freed, first reused: `b` is the warmest in this core's cache.
        let again_b = alloc(class).expect("pool exhausted");
        let again_a = alloc(class).expect("pool exhausted");
        assert_eq!((again_b.phys(), again_a.phys()), (pb, pa), "{class:?} reuse is not LIFO");
    }
}

/// One core's part of the exhaustion test: takes every buffer of `class` up to the cap, checks the refusal and that
/// no heap allocation happened, gives them all back. Returns the buffers it got.
fn exhaust(class_index: usize) -> u64 {
    let class = SizeClass::from_index(class_index).expect("class");
    let me = get_cpu_id();
    let cap = cap_chunks(class) * class.per_chunk();
    let mut held: Vec<DmaBuf> = Vec::with_capacity(cap + 1);
    let before = heap_allocations(me);
    let result = loop {
        match alloc(class) {
            Ok(buf) => {
                if held.len() == cap {
                    panic!("CPU {me}: {class:?} pool handed out more than its cap ({cap})");
                }
                held.push(buf);
            }
            Err(e) => break e,
        }
    };
    let allocations = heap_allocations(me) - before;
    let got = held.len();
    let stats_full = stats(class).expect("pools up");
    drop(held);
    assert_eq!(allocations, 0, "CPU {me}: the pool allocated from the heap");
    assert_eq!(result, DmaError::Exhausted, "CPU {me}: {class:?}");
    assert_eq!(got, cap, "CPU {me}: {class:?} refused before the cap");
    assert_eq!(
        (stats_full.chunks, stats_full.max_chunks, stats_full.free_local),
        (cap_chunks(class), cap_chunks(class), 0)
    );
    let after = stats(class).expect("pools up");
    assert_eq!(after.free_local, cap, "CPU {me}: not every buffer came back");
    // Usable again after the refusal.
    drop(alloc(class).expect("pool unusable after exhaustion"));
    got as u64
}

#[test_case]
fn pools_refuse_at_the_cap_without_heap_allocation_and_recover() {
    assert_eq!((PACKET_CAP_CHUNKS, BLOCK_CAP_CHUNKS), (cap_chunks(SizeClass::Packet), cap_chunks(SizeClass::Block)));
    // On the BSP and on an AP (whose pool is separate).
    for class in SizeClass::ALL {
        exhaust(class as usize);
        let got = crate::run_on(1, exhaust, class as usize).expect("run_on failed");
        assert_eq!(got as usize, cap_chunks(class) * class.per_chunk());
    }
}

/// One core's part: allocates from its own pool; returns 1 if the buffer is its own (and not the heap's).
fn alloc_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let buf = alloc(SizeClass::Block).expect("pool exhausted");
    check_buffer(&buf);
    u64::from(buf.owner() == me)
}

#[test_case]
fn every_core_allocates_from_its_own_pool() {
    let mut own = 0;
    run_on_all(alloc_here, 0, |_, one| own += one).expect("run_on_all failed");
    assert_eq!(own as usize, cores());
}

#[test_case]
fn pool_metadata_is_per_core_and_shares_no_cache_line() {
    let n = cores();
    let frames = get_frame_allocator();
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for cpu in 0..n {
        let (pools, block, order, shared) = core_meta(cpu).expect("pools up");
        let block_len = 1u64 << (order + 12);
        assert!(meta_bytes() as u64 <= block_len);
        assert!(block.is_aligned(Size4KiB::SIZE));
        assert_eq!(VirtAddr::new(shared as u64), phys_to_virt(block), "CPU {cpu}: block does not start with Shared");
        assert!(pools.is_multiple_of(128) && shared.is_multiple_of(128));
        // The owner's `CorePools` is on a different 128-byte block from the remote-written heads.
        assert!(pools >= shared + 2 * 128, "CPU {cpu}: CorePools shares a block with a Shared head");
        assert!(!frames.is_free(block), "CPU {cpu}: LLFree can hand out pool metadata");
        outside_heap(block.as_u64(), block_len);
        ranges.push((block.as_u64(), block.as_u64() + block_len));
    }
    for (i, a) in ranges.iter().enumerate() {
        for b in &ranges[i + 1..] {
            // Page-aligned and disjoint: no 128-byte block (let alone a line) is shared between cores.
            assert!(a.1 <= b.0 || b.1 <= a.0, "pool metadata of two cores overlaps: {a:x?} {b:x?}");
        }
    }
}

/// Inside one core's block, nothing the owner writes on its hot path (`CorePools` with the `Local`s, the `free`
/// stacks) shares a 128-byte block (the adjacent-line prefetcher's pair) with what other cores write (the `Shared`
/// heads they CAS, the `links` and `states` they store), and no two arrays overlap.
#[test_case]
fn owner_and_remote_metadata_never_share_a_128_byte_block() {
    use core::mem::size_of;

    use super::{CorePools, pool::meta_offsets};

    let (used, pools, offsets) = meta_offsets().expect("layout");
    let mut owner: Vec<(usize, usize, &str)> = alloc::vec![(pools, pools + size_of::<CorePools>(), "CorePools")];
    let mut remote: Vec<(usize, usize, &str)> = Vec::new();
    for class in SizeClass::ALL {
        let shared_size = size_of::<dma_pool::Shared<'static>>();
        remote.push((class as usize * shared_size, (class as usize + 1) * shared_size, "Shared"));
        let n = cap_chunks(class) * class.per_chunk();
        let [free, chunks, links, states] = offsets[class as usize];
        owner.push((free, free + 4 * n, "free"));
        // Written by the owner once per chunk, read by any core in `from_raw`: kept off both hot sides' lines.
        owner.push((chunks, chunks + 8 * cap_chunks(class), "chunks"));
        remote.push((links, links + 4 * n, "links"));
        remote.push((states, states + n, "states"));
    }
    let all: Vec<_> = owner.iter().chain(remote.iter()).copied().collect();
    for &(start, end, what) in &all {
        assert!(start < end && end <= used, "{what} [{start:#x}, {end:#x}) outside the used {used:#x} bytes");
    }
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert!(a.1 <= b.0 || b.1 <= a.0, "{} and {} overlap", a.2, b.2);
        }
    }
    let blocks = |(start, end, _): (usize, usize, &str)| start / 128..=(end - 1) / 128;
    for &o in &owner {
        for &r in &remote {
            let (ob, rb) = (blocks(o), blocks(r));
            assert!(
                ob.end() < rb.start() || rb.end() < ob.start(),
                "owner-written {} and remote-written {} share a 128-byte block",
                o.2,
                r.2
            );
        }
    }
    // And the two classes' remote heads are on different blocks too (cores freeing to the owner's packets do not
    // contend with those freeing its blocks).
    assert!(size_of::<dma_pool::Shared<'static>>() >= 128);
}

#[test_case]
fn a_second_init_is_refused_and_leaves_the_pools_alone() {
    let before = stats(SizeClass::Packet).expect("pools up");
    let (pools_before, ..) = core_meta(0).expect("pools up");
    assert!(super::init().is_err(), "dma::init ran twice");
    assert_eq!(stats(SizeClass::Packet), Some(before));
    assert_eq!(core_meta(0).expect("pools up").0, pools_before);
    drop(alloc(SizeClass::Packet).expect("pools unusable after a second init"));
}

/// Result codes of `oom_probe`.
const PROBE_RAN: u64 = 1;
const PROBE_AT_CAP: u64 = 2;

/// On one core: if its pool of `class_index` is below the cap, takes every buffer it has carved (so the next `alloc`
/// must grow), takes every 2 MiB frame LLFree has, and checks that `alloc` says `OutOfMemory` (not `Exhausted`), adds
/// no chunk, and that a 2 MiB region fails the same way; then gives the frames back and checks the pool grows again.
/// Gives everything back. `PROBE_AT_CAP` if the pool was already at its cap (nothing to grow).
fn oom_probe(class_index: usize) -> u64 {
    let class = SizeClass::from_index(class_index).expect("class");
    let me = get_cpu_id();
    reclaim(class);
    let per_chunk = Size2MiB::SIZE as usize / class.size();
    let mut held: Vec<DmaBuf> = Vec::new();
    // 4 GiB of guest memory is at most 2048 huge frames.
    let frames = get_frame_allocator();
    let mut huge: Vec<x86_64::structures::paging::PhysFrame<Size2MiB>> = Vec::with_capacity(4096);
    let (start, refused) = loop {
        let start = stats(class).expect("pools up");
        if start.chunks == start.max_chunks {
            for frame in huge.drain(..) {
                // SAFETY: every frame came from `allocate::<Size2MiB>` below and was never used.
                unsafe { frames.deallocate(frame) };
            }
            return PROBE_AT_CAP;
        }
        // Every buffer the pool's chunks hold comes out: the free ones, and the rest of a chunk not carved to its end
        // (a test that runs early finds one), so the next `alloc` must grow.
        held.reserve(start.free_local + per_chunk + 1);
        loop {
            let s = stats(class).expect("pools up");
            if s.free_local == 0 && s.carved == s.chunks * per_chunk {
                break;
            }
            assert!(held.len() < held.capacity(), "CPU {me}: more {class:?} buffers than its chunks hold");
            held.push(alloc(class).expect("a carved buffer"));
        }
        let empty = stats(class).expect("pools up");
        assert_eq!(empty.chunks, start.chunks, "CPU {me}: taking carved buffers grew the pool");
        // LLFree may refuse once while it still has frames (another tree or this core's reservation is tried on the
        // next call; a test that runs early sees it): empty means several refusals in a row.
        let mut refusals = 0;
        while refusals < 8 {
            match frames.allocate::<Size2MiB>() {
                Some(frame) => {
                    assert!(huge.len() < huge.capacity(), "CPU {me}: more 2 MiB frames than the guest has");
                    huge.push(frame);
                    refusals = 0;
                }
                None => refusals += 1,
            }
        }
        // LLFree also refuses while frames are free that this core cannot reach (measured: 183 of them). They can come
        // within reach at any moment, when another core frees or allocates: then the pool grows, rightly, and the
        // probe starts over with the new chunk (at the latest at the cap).
        match alloc(class) {
            Ok(buf) => held.push(buf),
            Err(e) => break (start, e),
        }
    };
    let region = DmaRegion::new(Size2MiB::SIZE as usize, RegionAlign::Huge).err();
    let after = stats(class).expect("pools up");
    // Recovery: with the frames back, the next alloc grows. (Not with a single frame back: measured, LLFree does not
    // hand out a lone freed huge frame in an otherwise full tree again at once, so `alloc` stays `OutOfMemory`.)
    for frame in huge.drain(..) {
        // SAFETY: every frame came from `allocate::<Size2MiB>` above and was never used.
        unsafe { frames.deallocate(frame) };
    }
    let grown = alloc(class);
    let grown_stats = stats(class).expect("pools up");
    assert_eq!(refused, DmaError::OutOfMemory, "CPU {me}: {class:?} below the cap without frames");
    assert_eq!(region, Some(DmaError::OutOfMemory), "CPU {me}: a 2 MiB region without frames");
    assert_eq!(after.chunks, start.chunks, "CPU {me}: a failed grow added a chunk");
    let grown = grown.unwrap_or_else(|e| panic!("CPU {me}: no recovery after a frame came back: {e:?}"));
    assert_eq!(grown_stats.chunks, start.chunks + 1);
    drop(grown);
    drop(held);
    PROBE_RAN
}

/// `OutOfMemory` (LLFree has no 2 MiB frame for a chunk) is reported apart from `Exhausted`, without a test hook:
/// on an AP whose pool is below its cap, every huge frame is taken first. At least one probe must run.
#[test_case]
fn pools_report_out_of_memory_apart_from_exhaustion_and_recover() {
    let n = cores();
    let mut ran = 0;
    for cpu in (1..n).rev() {
        for class in SizeClass::ALL {
            match crate::run_on(cpu, oom_probe, class as usize).expect("run_on failed") {
                PROBE_RAN => ran += 1,
                PROBE_AT_CAP => {}
                other => panic!("oom_probe returned {other}"),
            }
        }
        if ran > 0 {
            break;
        }
    }
    assert!(ran > 0, "every AP pool is at its cap: the OutOfMemory path was never reached");
}

// ---------------------------------------------------------------------------------------------------------------------
// into_raw / from_raw
// ---------------------------------------------------------------------------------------------------------------------

#[test_case]
fn a_lent_buffer_comes_back_with_its_contents() {
    let me = get_cpu_id();
    let mut buf = alloc(SizeClass::Block).expect("pool exhausted");
    buf.as_bytes_mut()[..8].copy_from_slice(&0xD1A5_0000_C0FF_EE00u64.to_le_bytes());
    let (virt, phys) = (buf.virt(), buf.phys());
    let (lent_phys, id) = buf.into_raw();
    assert_eq!(lent_phys, phys);
    assert_eq!((id.core(), id.class()), (me, SizeClass::Block));
    // Lent: neither free locally nor waiting remotely.
    #[cfg(debug_assertions)]
    {
        let shared = super::pool::shared_for_tests(me, SizeClass::Block);
        assert_eq!(shared.state(id.index()), Some(dma_pool::State::Lent));
    }
    // SAFETY: `id` came from `into_raw` just above and is rebuilt once.
    let back = unsafe { DmaBuf::from_raw(id) };
    assert_eq!((back.virt(), back.phys(), back.id()), (virt, phys, id));
    assert_eq!(back.as_bytes()[..8], 0xD1A5_0000_C0FF_EE00u64.to_le_bytes());
    drop(back);
    // Freed on its owner: the next allocation reuses it (LIFO).
    assert_eq!(alloc(SizeClass::Block).expect("pool exhausted").phys(), phys);
}

// ---------------------------------------------------------------------------------------------------------------------
// Remote frees
// ---------------------------------------------------------------------------------------------------------------------

/// Buffers each core lends to each other core in the remote-free test.
const PER_PAIR: usize = 600;
/// `RAW[owner][freer][k]`: the ids an owner lent to a freer.
static RAW: [[[AtomicU32; PER_PAIR]; MAX_REMOTE_CORES]; MAX_REMOTE_CORES] =
    [const { [const { [const { AtomicU32::new(0) }; PER_PAIR] }; MAX_REMOTE_CORES] }; MAX_REMOTE_CORES];
/// Cores the remote-free test supports (the static table above is `MAX_REMOTE_CORES² · PER_PAIR` ids).
const MAX_REMOTE_CORES: usize = 8;
static REMOTE_BARRIER: SpinBarrier = SpinBarrier::new();
/// Per core: TSC ticks its remote frees took, and how many it made.
static REMOTE_TICKS: [AtomicU64; MAX_REMOTE_CORES] = [const { AtomicU64::new(0) }; MAX_REMOTE_CORES];
/// Per core: ticks of the reclaim of everything the others freed.
static RECLAIM_TICKS: [AtomicU64; MAX_REMOTE_CORES] = [const { AtomicU64::new(0) }; MAX_REMOTE_CORES];

/// One core's part. Phase 1: lend `PER_PAIR` packet buffers to every other core. Phase 2 (all cores at once): rebuild
/// and drop every buffer lent to this core (the remote path, colliding with the other freers on each owner's head).
/// Phase 3: take back what the others freed and check the count is exact. Returns 1.
fn remote_free_roles(_: usize) -> u64 {
    let n = cpu_count();
    let me = get_cpu_id();
    let class = SizeClass::Packet;
    // Nothing of ours is waiting remotely before we start.
    reclaim(class);
    let start = stats(class).expect("pools up");
    for freer in (0..n).filter(|&f| f != me) {
        for (k, slot) in RAW[me][freer].iter().enumerate() {
            let mut buf = alloc(class).expect("pool exhausted");
            buf.as_bytes_mut()[..4].copy_from_slice(&tag(me, freer, k).to_le_bytes());
            let (_, id) = buf.into_raw();
            slot.store(id.to_bits(), Ordering::Relaxed);
        }
    }
    let lent = PER_PAIR * (n - 1);
    let mid = stats(class).expect("pools up");
    assert!(REMOTE_BARRIER.wait(n, BARRIER_TIMEOUT), "CPU {me}: the other cores never arrived");
    // The barrier's Release/Acquire publishes the ids.
    let t0 = time::tsc::read();
    for owner in (0..n).filter(|&o| o != me) {
        for (k, slot) in RAW[owner][me].iter().enumerate() {
            let id = dma_pool::BufId::from_bits(slot.load(Ordering::Relaxed)).expect("valid id");
            assert_eq!(id.core(), owner);
            // SAFETY: the owner lent this id to this core only, and it is rebuilt once, here.
            let mut buf = unsafe { DmaBuf::from_raw(id) };
            let expected = tag(owner, me, k);
            assert_eq!(buf.as_bytes()[..4], expected.to_le_bytes(), "CPU {me}: from_raw rebuilt the wrong buffer");
            buf.as_bytes_mut()[..4].copy_from_slice(&(expected | FREED_MARK).to_le_bytes());
            drop(buf);
        }
    }
    REMOTE_TICKS[me].store(time::tsc::read() - t0, Ordering::Relaxed);
    assert!(REMOTE_BARRIER.wait(n, BARRIER_TIMEOUT), "CPU {me}: the other cores never arrived");
    let t1 = time::tsc::read();
    let back = reclaim(class);
    RECLAIM_TICKS[me].store(time::tsc::read() - t1, Ordering::Relaxed);
    let end = stats(class).expect("pools up");
    assert_eq!(back, lent, "CPU {me}: {lent} lent, {back} came back");
    assert!(end.remote_empty);
    // Everything carved is free again: none lost, none twice (a duplicate would overflow the stack and panic).
    assert_eq!(end.free_local, end.carved, "CPU {me}: carved {}, free {}", end.carved, end.free_local);
    assert_eq!(start.free_local + (end.carved - start.carved), end.free_local);
    assert_eq!(mid.free_local + lent, end.free_local);
    // The reclaimed buffers are on top of the LIFO stack: the next `lent` allocations are exactly them, each with its
    // freer's tag, each (freer, k) once.
    let mut seen = alloc::vec![false; MAX_REMOTE_CORES * PER_PAIR];
    let again: Vec<DmaBuf> = (0..lent).map(|_| alloc(class).expect("pool exhausted")).collect();
    for buf in &again {
        let mark = u32::from_le_bytes(buf.as_bytes()[..4].try_into().expect("4 bytes"));
        let raw = mark & !FREED_MARK;
        let (owner, freer, k) = ((raw >> 24) as usize, (raw >> 16 & 0x7F) as usize, (raw & 0x7FFF) as usize);
        assert_eq!(mark & FREED_MARK, FREED_MARK, "CPU {me}: {buf:?} came back without its freer's tag");
        assert!(owner == me && freer != me && freer < n && k < PER_PAIR, "CPU {me}: bad tag {mark:#x}");
        assert!(!core::mem::replace(&mut seen[freer * PER_PAIR + k], true), "CPU {me}: {mark:#x} came back twice");
    }
    assert_eq!(seen.iter().filter(|&&s| s).count(), lent);
    drop(again);
    assert_eq!(stats(class).expect("pools up").free_local, end.free_local);
    1
}

#[test_case]
fn remote_frees_from_every_core_return_exactly_to_the_owner() {
    let n = cores();
    assert!(n <= MAX_REMOTE_CORES, "raise MAX_REMOTE_CORES");
    let mut took_part = 0;
    run_on_all(remote_free_roles, 0, |_, one| took_part += one).expect("run_on_all failed");
    assert_eq!(took_part as usize, n);
    let frees = (PER_PAIR * (n - 1)) as u64;
    for cpu in 0..n {
        info!(
            "dma: CPU {cpu}: remote free {} ns/buffer ({} frees to {} owners at once), owner reclaim {} ns/buffer",
            ticks_to_ns(REMOTE_TICKS[cpu].load(Ordering::Relaxed)) / frees,
            frees,
            n - 1,
            ticks_to_ns(RECLAIM_TICKS[cpu].load(Ordering::Relaxed)) / frees,
        );
    }
}

/// Handles moved to another core (`DmaBuf: Send`), not lent ids.
static MOVED: spin::Mutex<Vec<DmaBuf>> = spin::Mutex::new(Vec::new());

fn drop_moved(_: usize) -> u64 {
    let bufs = core::mem::take(&mut *MOVED.lock());
    let count = bufs.len() as u64;
    for buf in &bufs {
        assert_ne!(buf.owner(), get_cpu_id(), "the moved buffers should be foreign here");
    }
    drop(bufs);
    count
}

/// A `DmaBuf` handle sent to another core and dropped there goes back to its owner (the remote path), which hands the
/// same buffers out again after taking them back.
#[test_case]
fn a_handle_dropped_on_another_core_comes_back_to_its_owner() {
    let n = cores();
    for class in SizeClass::ALL {
        reclaim(class);
        let mut bufs: Vec<DmaBuf> = (0..8).map(|_| alloc(class).expect("pool exhausted")).collect();
        let mut phys: Vec<u64> = bufs.iter().map(|b| b.phys().as_u64()).collect();
        let before = stats(class).expect("pools up");
        MOVED.lock().append(&mut bufs);
        assert_eq!(crate::run_on(n - 1, drop_moved, 0).expect("run_on failed"), 8);
        let after = stats(class).expect("pools up");
        assert!(!after.remote_empty, "{class:?}: a foreign drop did not reach the owner's remote stack");
        assert_eq!(after.free_local, before.free_local, "{class:?}: a foreign drop went to the owner's local stack");
        assert_eq!(reclaim(class), 8);
        // The reclaimed buffers are on top of the LIFO stack: the next 8 are exactly them.
        let held: Vec<DmaBuf> = (0..8).map(|_| alloc(class).expect("pool exhausted")).collect();
        let mut again: Vec<u64> = held.iter().map(|b| b.phys().as_u64()).collect();
        again.sort_unstable();
        phys.sort_unstable();
        assert_eq!(again, phys, "{class:?}: the owner did not reuse the buffers dropped remotely");
    }
}

/// Buffers per freer per round in the owner-allocates-through-reclaim test.
const PER_FREER: usize = 400;
const RECLAIM_ROUNDS: usize = 4;
/// The owner core of that test (an AP: its normal `alloc`, not the test-only `reclaim`, must take frees back).
const RECLAIM_OWNER: usize = 1;
static OWNER_RAW: [[AtomicU32; PER_FREER]; MAX_REMOTE_CORES] =
    [const { [const { AtomicU32::new(0) }; PER_FREER] }; MAX_REMOTE_CORES];
static OWNER_BARRIER: SpinBarrier = SpinBarrier::new();
/// Remote frees done in the current round (all freers).
static FREES_DONE: AtomicU32 = AtomicU32::new(0);
/// Per round: how many remote frees were done when the owner got its first buffer back (`u32::MAX` if never).
static FIRST_BACK_AT: [AtomicU32; RECLAIM_ROUNDS] = [const { AtomicU32::new(u32::MAX) }; RECLAIM_ROUNDS];
/// Per round: `Exhausted` answers the owner got while waiting.
static EXHAUSTED_SPINS: [AtomicU64; RECLAIM_ROUNDS] = [const { AtomicU64::new(0) }; RECLAIM_ROUNDS];

fn tag(owner: usize, freer: usize, k: usize) -> u32 {
    ((owner as u32) << 24) | ((freer as u32) << 16) | k as u32
}

/// The tag a freer writes over the owner's before dropping.
const FREED_MARK: u32 = 0x8000_8000;

/// Every core: the owner fills its `Block` pool to the cap, lends `PER_FREER` tagged buffers to each other core and
/// then allocates in a loop (`Exhausted` until frees arrive: its `alloc` slow path reclaims) while the freers rebuild,
/// check, re-tag and drop theirs at the same moment; the owner must get exactly the lent buffers back, each once, each
/// with its freer's tag, with the pool still at its cap.
fn owner_reclaim_roles(round: usize) -> u64 {
    let n = cpu_count();
    let me = get_cpu_id();
    let class = SizeClass::Block;
    let lent = PER_FREER * (n - 1);
    let mut held: Vec<DmaBuf> = Vec::new();
    if me == RECLAIM_OWNER {
        reclaim(class);
        let cap = cap_chunks(class) * class.per_chunk();
        held.reserve(cap + lent);
        while let Ok(buf) = alloc(class) {
            held.push(buf);
        }
        let full = stats(class).expect("pools up");
        assert_eq!((full.chunks, full.free_local, full.remote_empty), (full.max_chunks, 0, true));
        for freer in (0..n).filter(|&f| f != me) {
            for (k, slot) in OWNER_RAW[freer].iter().enumerate() {
                let mut buf = held.pop().expect("at least `lent` buffers at the cap");
                buf.as_bytes_mut()[..4].copy_from_slice(&tag(me, freer, k).to_le_bytes());
                let (_, id) = buf.into_raw();
                slot.store(id.to_bits(), Ordering::Relaxed);
            }
        }
        FREES_DONE.store(0, Ordering::Relaxed);
    }
    assert!(OWNER_BARRIER.wait(n, BARRIER_TIMEOUT), "CPU {me}: the other cores never arrived");
    if me == RECLAIM_OWNER {
        let mut seen = alloc::vec![false; MAX_REMOTE_CORES * PER_FREER];
        let mut got = 0;
        let mut spins = 0u64;
        let deadline = time::tsc::read() + time::nanos_to_tsc(BARRIER_TIMEOUT);
        while got < lent {
            match alloc(class) {
                Ok(buf) => {
                    if got == 0 {
                        FIRST_BACK_AT[round].store(FREES_DONE.load(Ordering::Relaxed), Ordering::Relaxed);
                    }
                    let mark = u32::from_le_bytes(buf.as_bytes()[..4].try_into().expect("4 bytes"));
                    let raw = mark & !FREED_MARK;
                    let (owner, freer, k) =
                        ((raw >> 24) as usize, (raw >> 16 & 0x7F) as usize, (raw & 0x7FFF) as usize);
                    assert_eq!(
                        mark & FREED_MARK,
                        FREED_MARK,
                        "CPU {me}: buffer {:?} back without its freer's tag",
                        buf
                    );
                    assert!(owner == me && freer != me && freer < n && k < PER_FREER, "bad tag {mark:#x}");
                    assert!(!core::mem::replace(&mut seen[freer * PER_FREER + k], true), "{mark:#x} came back twice");
                    held.push(buf);
                    got += 1;
                }
                Err(DmaError::Exhausted) => {
                    spins += 1;
                    assert!(time::tsc::read() < deadline, "CPU {me}: only {got} of {lent} buffers came back");
                    core::hint::spin_loop();
                }
                Err(e) => panic!("CPU {me}: {e:?} at the cap"),
            }
        }
        EXHAUSTED_SPINS[round].store(spins, Ordering::Relaxed);
        let end = stats(class).expect("pools up");
        assert_eq!((end.chunks, end.free_local), (end.max_chunks, 0), "CPU {me}: grew or kept extra buffers");
        assert!(matches!(alloc(class), Err(DmaError::Exhausted)), "CPU {me}: a buffer came back twice");
    } else {
        for (k, slot) in OWNER_RAW[me].iter().enumerate() {
            let id = dma_pool::BufId::from_bits(slot.load(Ordering::Relaxed)).expect("valid id");
            // SAFETY: the owner lent this id to this core only, and it is rebuilt once, here.
            let mut buf = unsafe { DmaBuf::from_raw(id) };
            let expected = tag(RECLAIM_OWNER, me, k);
            assert_eq!(buf.as_bytes()[..4], expected.to_le_bytes(), "CPU {me}: from_raw rebuilt the wrong buffer");
            buf.as_bytes_mut()[..4].copy_from_slice(&(expected | FREED_MARK).to_le_bytes());
            drop(buf);
            FREES_DONE.fetch_add(1, Ordering::Relaxed);
        }
    }
    assert!(OWNER_BARRIER.wait(n, BARRIER_TIMEOUT), "CPU {me}: the other cores never arrived");
    drop(held);
    if me == RECLAIM_OWNER {
        let back = stats(class).expect("pools up");
        assert_eq!(back.free_local, back.carved, "CPU {me}: not every buffer is free again");
    }
    1
}

#[test_case]
fn the_owner_allocates_remote_frees_back_at_the_cap_while_they_happen() {
    let n = cores();
    assert!(n <= MAX_REMOTE_CORES, "raise MAX_REMOTE_CORES");
    for round in 0..RECLAIM_ROUNDS {
        let mut took_part = 0;
        run_on_all(owner_reclaim_roles, round, |_, one| took_part += one).expect("run_on_all failed");
        assert_eq!(took_part as usize, n);
    }
    let lent = (PER_FREER * (n - 1)) as u32;
    let first: Vec<u32> = FIRST_BACK_AT.iter().map(|a| a.load(Ordering::Relaxed)).collect();
    let spins: Vec<u64> = EXHAUSTED_SPINS.iter().map(|a| a.load(Ordering::Relaxed)).collect();
    info!(
        "dma: owner reclaim at the cap: frees done at the first return {first:?} of {lent}, Exhausted spins {spins:?}"
    );
    // Not vacuous: in some round the owner got buffers back while the freers were still freeing (its alloc reclaimed
    // more than once, racing the pushes).
    assert!(first.iter().any(|&f| f < lent), "the owner never reclaimed while frees were in flight");
}

// ---------------------------------------------------------------------------------------------------------------------
// Measurements
// ---------------------------------------------------------------------------------------------------------------------

#[test_case]
fn measure_local_alloc_and_free() {
    const ROUNDS: u64 = 100_000;
    let me = get_cpu_id();
    for class in SizeClass::ALL {
        // Warm: the pool has its first chunk.
        drop(alloc(class).expect("pool exhausted"));
        let before = heap_allocations(me);
        let t0 = time::tsc::read();
        for _ in 0..ROUNDS {
            let buf = alloc(class).expect("pool exhausted");
            core::hint::black_box(&buf);
            drop(buf);
        }
        let ns = ticks_to_ns(time::tsc::read() - t0);
        assert_eq!(heap_allocations(me), before, "the hot path allocated");
        let tenths = ns * 10 / ROUNDS;
        info!("dma: local alloc+free of a {class:?} buffer: {}.{} ns ({ROUNDS} rounds)", tenths / 10, tenths % 10);
    }
    // A batch: 256 out, 256 back, so the stack moves.
    let mut held: Vec<DmaBuf> = Vec::with_capacity(256);
    let t0 = time::tsc::read();
    for _ in 0..ROUNDS / 256 {
        for _ in 0..256 {
            held.push(alloc(SizeClass::Packet).expect("pool exhausted"));
        }
        held.clear();
    }
    let ns = ticks_to_ns(time::tsc::read() - t0);
    let tenths = ns * 10 / (ROUNDS / 256 * 256);
    info!("dma: batched alloc+free (256 at a time): {}.{} ns per buffer", tenths / 10, tenths % 10);
}
