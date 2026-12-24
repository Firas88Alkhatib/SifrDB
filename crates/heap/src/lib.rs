//! The hardware-independent core of SifrDB's kernel heap (roadmap 7.1b, ADR 0005): one heap per core, no locks.
//!
//! The kernel wraps a [`Heap`] in its `GlobalAlloc`, with the frame allocator as the page [`Source`]; host tests use
//! `std`'s allocator. Every core has its own state ([`Heap`] holds one 128-byte-aligned block per core); a core
//! allocates and frees its own blocks without any atomic read-modify-write, and frees another core's blocks through
//! that core's lock-free remote-free stacks ([`remote`]).
//!
//! # Size classes (small blocks, up to [`SMALL_MAX`])
//!
//! [`CLASS_COUNT`] classes from 16 B to 64 KiB: 16, 32, 48, 64, then four per doubling (80, 96, 112, 128, 160, …, 56
//! KiB, 64 KiB), i.e. 25 % steps (so a 33 KiB value takes 40 KiB, not a 64 KiB page run). Internal fragmentation is
//! below 20 % for every size above 64 bytes (worst case `2^k + 1` → `1.25 · 2^k`, e.g. 129 → 160) and below 16 bytes up
//! to 64: half of what powers of two and halves give (up to 33 %), with about as many classes as jemalloc and mimalloc
//! use for the same range. Every class is a multiple of 16, so every block is 16-byte aligned ([`MIN_ALIGN`]).
//!
//! # Chunks, spans and runs
//!
//! Small blocks come from 2 MiB **chunks** ([`CHUNK_SIZE`], one 2 MiB-aligned page run from the source), each owned by
//! one core for its whole life. A chunk is cut into 32 **units** of 64 KiB; a **span** is a run of 1 to 8 consecutive
//! units serving one class (the run length is the fewest units that hold at least two blocks and waste at most 1/16 of
//! their bytes, e.g. two units for 24 KiB blocks, seven for 56 KiB). The chunk's first 4 KiB is its header: the owner
//! core id on its own cache line (the only part another core reads), then the owner-only metadata: a free-unit bitmap,
//! the run head of every unit, and the 32 span descriptors. Unit 0 holds the header, so only classes of at most 4 KiB
//! start a span there (it starts at 4 KiB, which keeps their alignment). A block's chunk is its address rounded down to
//! 2 MiB, its unit the next 5 bits: freeing a block needs no search.
//!
//! A span hands out blocks from its free list, then from its uncarved tail (a bump pointer, so a new span is not
//! written ahead of use). Per class a core keeps a **current** span and a list of **partial** spans (with free
//! blocks); full spans are on no list until a block comes back. Allocation fast path: pop the current span's free list
//! or bump its tail (two branches, no atomics). Free fast path (owner): push on the span's free list.
//!
//! # Returning memory
//!
//! A span whose last block comes back goes back to its chunk at once, except the class's current span (so one block
//! allocated and freed in a loop does not take and release a span each time). A chunk whose spans are all free goes
//! back to the source, except one per core (the spare: hysteresis against a burst that ends just past a chunk
//! boundary). [`Heap::collect`] takes back the remote frees of every class (the kernel calls it when a core goes idle,
//! so memory freed by other cores is not stuck on a core that stopped allocating that class); [`Heap::trim`] also
//! releases empty current spans and the spare chunk.
//!
//! # Remote frees
//!
//! A free on a core that is not the chunk's owner pushes the block on the owner's stack for that class (one CAS; the
//! owner id is read from the chunk header's first line, written once when the chunk was set up). The owner takes the
//! whole stack back with one swap when its current span of that class runs dry, or in [`Heap::collect`]. Until then
//! the block still counts as used in its span, so its span and chunk stay allocated.
//!
//! # Large blocks
//!
//! Anything above [`SMALL_MAX`], or aligned to more than [`MAX_SMALL_ALIGN`], is a run of `2^order` pages from the
//! source ([`large_order`]: the smallest power of two of pages that holds the size, at least the alignment).
//! Alignments above [`MAX_ALIGN`] (2 MiB) are refused. The largest order is the source's ([`Source::MAX_ORDER`]; the
//! kernel's LLFree serves up to order 14, 64 MiB).
//!
//! Runs of orders [`CACHE_MIN_ORDER`]..=[`CACHE_MAX_ORDER`] (64 KiB to 1 MiB: large values, request buffers) are kept
//! in a per-core cache when freed, LIFO, up to [`CACHE_RUNS`] per order and [`CACHE_BYTES`] per core, and handed out
//! again before the source is asked: no shared state is touched for them. A run goes to the cache of the core that
//! frees it, whoever allocated it: a page run carries no per-core metadata (any core may hand it out), so this needs
//! no owner lookup and no remote stack, and in the key-value flow a request buffer handed to the owner core is freed
//! there, where the values of that size are allocated next. Other orders go straight back to the source. The cache
//! survives [`Heap::collect`] (an idle core keeps at most [`CACHE_BYTES`], like its spare chunk); [`Heap::trim`]
//! empties it.
//!
//! # The caller's contract
//!
//! `GlobalAlloc` passes the layout to every call, so the class (or large order) of a block is computed from its layout
//! and never stored. The caller passes the id of the core it runs on; at most one thread acts as a given core at a
//! time, and a core never re-enters the heap (no allocation from an interrupt handler that may interrupt the heap on
//! the same core): every call checks a per-core flag (one byte) and panics on re-entry instead of corrupting the
//! core's state.

#![cfg_attr(not(any(test, loom)), no_std)]

pub mod remote;
pub mod sync;

#[cfg(not(loom))]
mod percore;
#[cfg(not(loom))]
pub use percore::{CoreStats, Heap};

// The unit tests share the host page source of the integration tests (`tests/common`), which names the crate `heap`.
#[cfg(all(test, not(loom)))]
extern crate self as heap;

/// Bytes of a page: the unit of large blocks.
pub const PAGE_SIZE: usize = 4096;
/// log2 of [`CHUNK_SIZE`].
pub const CHUNK_SHIFT: u32 = 21;
/// Bytes of a chunk (one 2 MiB-aligned run of pages from the source).
pub const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
/// The source order of a chunk (`CHUNK_SIZE / PAGE_SIZE == 1 << CHUNK_ORDER`).
pub const CHUNK_ORDER: u32 = CHUNK_SHIFT - PAGE_SIZE.trailing_zeros();
/// log2 of [`UNIT_SIZE`].
pub const UNIT_SHIFT: u32 = 16;
/// Bytes of a unit: chunks are carved into spans of whole units.
pub const UNIT_SIZE: usize = 1 << UNIT_SHIFT;
/// Units per chunk.
pub const UNITS: usize = CHUNK_SIZE / UNIT_SIZE;
/// Bytes at the start of a chunk taken by its header (spans in unit 0 start after it).
pub const HEADER_SIZE: usize = PAGE_SIZE;
/// Most units in one span.
pub const MAX_RUN: usize = 8;
/// Largest small block (the largest class).
pub const SMALL_MAX: usize = 64 * 1024;
/// Alignment of every block.
pub const MIN_ALIGN: usize = 16;
/// Largest alignment the small classes serve; a larger one makes a block large.
pub const MAX_SMALL_ALIGN: usize = PAGE_SIZE;
/// Largest alignment the heap serves (a source aligns runs to at most a chunk, [`Source`]); a larger one gets null.
pub const MAX_ALIGN: usize = CHUNK_SIZE;
/// Number of size classes.
pub const CLASS_COUNT: usize = 44;
/// Smallest page order the per-core run cache keeps (crate docs: 64 KiB).
pub const CACHE_MIN_ORDER: u32 = 4;
/// Largest page order the per-core run cache keeps (1 MiB).
pub const CACHE_MAX_ORDER: u32 = 8;
/// Runs the cache keeps per order.
pub const CACHE_RUNS: usize = 4;
/// Bytes the cache keeps per core, over all orders.
pub const CACHE_BYTES: usize = 2 << 20;

const _: () = assert!(UNITS == 32 && HEADER_SIZE < UNIT_SIZE && CHUNK_SIZE == PAGE_SIZE << CHUNK_ORDER);

/// Bytes of class `i`'s blocks (module docs).
const fn class_size_of(i: usize) -> usize {
    if i < 4 {
        16 * (i + 1)
    } else {
        let base = 64 << ((i - 4) / 4);
        base + ((i - 4) % 4 + 1) * (base / 4)
    }
}

/// Bytes of each class's blocks, in increasing order.
pub const CLASS_SIZES: [usize; CLASS_COUNT] = {
    let mut t = [0; CLASS_COUNT];
    let mut i = 0;
    while i < CLASS_COUNT {
        t[i] = class_size_of(i);
        i += 1;
    }
    t
};

/// Units in one span of class `i`: the fewest (up to [`MAX_RUN`]) that hold at least two blocks and whose bytes the
/// class's blocks fill but for at most 1/16, or [`MAX_RUN`] (a unit test checks no class needs the fallback).
const fn run_units_of(i: usize) -> usize {
    let size = CLASS_SIZES[i];
    let mut k = 1;
    while k <= MAX_RUN {
        let span = k * UNIT_SIZE;
        if span / size >= 2 && (span % size) * 16 <= span {
            return k;
        }
        k += 1;
    }
    MAX_RUN
}

/// Units per span, per class.
pub const RUN_UNITS: [usize; CLASS_COUNT] = {
    let mut t = [0; CLASS_COUNT];
    let mut i = 0;
    while i < CLASS_COUNT {
        t[i] = run_units_of(i);
        i += 1;
    }
    t
};

const _: () = {
    let mut i = 0;
    while i < CLASS_COUNT {
        assert!(CLASS_SIZES[i].is_multiple_of(MIN_ALIGN) && (i == 0 || CLASS_SIZES[i - 1] < CLASS_SIZES[i]));
        // A span holds at least two blocks, so a full span is not also an empty one.
        assert!(RUN_UNITS[i] * UNIT_SIZE / CLASS_SIZES[i] >= 2);
        i += 1;
    }
    assert!(CLASS_SIZES[CLASS_COUNT - 1] == SMALL_MAX);
};

/// The smallest class that holds `size` bytes (`size <= SMALL_MAX`; 0 maps to the first class). Branch-light: one
/// compare and a leading-zero count.
#[inline(always)]
pub const fn class_index(size: usize) -> usize {
    if size <= 64 {
        size.saturating_sub(1) >> 4
    } else {
        let s = size - 1;
        let b = (usize::BITS - 1 - s.leading_zeros()) as usize;
        (b - 6) * 4 + 4 + ((s >> (b - 2)) & 3)
    }
}

/// The class of a block of `size` bytes aligned to `align` (a power of two), or `None` if it is large: the smallest
/// class that holds `max(size, align)` whose blocks are aligned to `align` (a class's blocks are aligned to its lowest
/// set bit, at most [`MAX_SMALL_ALIGN`] is served).
#[inline(always)]
pub const fn small_class(size: usize, align: usize) -> Option<usize> {
    if align <= MIN_ALIGN {
        return if size <= SMALL_MAX { Some(class_index(size)) } else { None };
    }
    aligned_class(size, align)
}

#[cold]
const fn aligned_class(size: usize, align: usize) -> Option<usize> {
    if align > MAX_SMALL_ALIGN {
        return None;
    }
    let s = if size > align { size } else { align };
    if s > SMALL_MAX {
        return None;
    }
    let mut i = class_index(s);
    while i < CLASS_COUNT {
        if CLASS_SIZES[i].trailing_zeros() >= align.trailing_zeros() {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The page order of a large block of `size` bytes aligned to `align`: the smallest power of two of pages that holds
/// `size`, at least `align / PAGE_SIZE` pages. `u32::MAX` if no order could hold it.
#[inline]
pub const fn large_order(size: usize, align: usize) -> u32 {
    let pages = size.div_ceil(PAGE_SIZE);
    let order = match pages.checked_next_power_of_two() {
        Some(p) => p.trailing_zeros(),
        None => return u32::MAX,
    };
    let align_order = if align > PAGE_SIZE { (align / PAGE_SIZE).trailing_zeros() } else { 0 };
    if order > align_order { order } else { align_order }
}

/// Bytes a block of `size` bytes aligned to `align` really takes: its class's size, or its large block's
/// (`PAGE_SIZE << order`, saturating). What memory accounting should charge (`crates/kv`).
#[inline]
pub const fn footprint(size: usize, align: usize) -> usize {
    match small_class(size, align) {
        Some(c) => CLASS_SIZES[c],
        None => {
            let order = large_order(size, align);
            if order >= usize::BITS - PAGE_SIZE.trailing_zeros() { usize::MAX } else { PAGE_SIZE << order }
        }
    }
}

/// Where the heap takes its pages from: the kernel's frame allocator, or `std`'s allocator on the host.
///
/// # Safety
/// [`alloc_pages`](Source::alloc_pages) returns null or the start of `PAGE_SIZE << order` bytes, aligned to that size
/// or to [`CHUNK_SIZE`], whichever is smaller (the kernel's frame allocator aligns its frames physically to their
/// size, and its physical-memory window virtually to 2 MiB only), readable and writable, that nothing else uses until
/// they are given to [`free_pages`](Source::free_pages); both are safe to call from any thread (core) at once.
pub unsafe trait Source {
    /// Largest order [`alloc_pages`](Source::alloc_pages) serves (at least [`CHUNK_ORDER`]).
    const MAX_ORDER: u32;

    /// `PAGE_SIZE << order` bytes aligned to their size, or null if there are none.
    fn alloc_pages(&self, order: u32) -> *mut u8;

    /// Gives back what [`alloc_pages`](Source::alloc_pages)`(order)` returned.
    ///
    /// # Safety
    /// `ptr` came from `alloc_pages(order)` of this source and is no longer used.
    unsafe fn free_pages(&self, ptr: *mut u8, order: u32);
}

#[cfg(all(test, not(loom)))]
mod tests;
