//! The heap itself: per-core state, chunks, spans, the small and large paths (crate docs).

use core::{
    alloc::Layout,
    cell::UnsafeCell,
    ptr::{self, null_mut},
};

use crate::{
    CACHE_BYTES, CACHE_MAX_ORDER, CACHE_MIN_ORDER, CACHE_RUNS, CHUNK_ORDER, CHUNK_SIZE, CLASS_COUNT, CLASS_SIZES,
    HEADER_SIZE, MAX_ALIGN, MIN_ALIGN, PAGE_SIZE, RUN_UNITS, SMALL_MAX, Source, UNIT_SHIFT, UNIT_SIZE, UNITS,
    class_index, large_order, remote::Block, remote::RemoteStack, small_class,
};

/// Free-unit bitmap of an empty chunk.
const ALL_UNITS: u32 = u32::MAX;
const _: () = assert!(UNITS == 32);
/// Empty chunks a core keeps instead of giving them back (crate docs: hysteresis).
const SPARE_CHUNKS: usize = 1;
/// Orders the run cache keeps.
const CACHE_ORDERS: usize = (CACHE_MAX_ORDER - CACHE_MIN_ORDER + 1) as usize;
const _: () = assert!(CACHE_MAX_ORDER < CHUNK_ORDER && CACHE_RUNS <= u8::MAX as usize);
/// Marks a chunk header (checked in debug builds, so a block freed with a layout of another kind is caught).
const MAGIC: u32 = 0x4845_4150;

/// The part of a chunk header other cores read: written once when the chunk is set up, alone on its cache line.
#[repr(C, align(64))]
struct ChunkShared {
    owner: u32,
    magic: u32,
}

/// One span: a run of units serving one class (crate docs). Owner-only.
#[repr(C)]
struct Span {
    /// Free blocks (linked through their first 8 bytes).
    free: *mut Block,
    /// Next uncarved block.
    bump: *mut u8,
    /// End of the carvable blocks (start + capacity · size).
    end: *mut u8,
    /// The class's partial list (valid while `listed`).
    next: *mut Span,
    prev: *mut Span,
    /// Blocks handed out and not yet back (blocks on a remote stack count as handed out).
    used: u32,
    size: u32,
    class: u8,
    units: u8,
    /// On its class's partial list.
    listed: bool,
}

/// The first [`HEADER_SIZE`] bytes of a chunk.
#[repr(C)]
struct ChunkHeader {
    shared: ChunkShared,
    /// The owner's list of its chunks.
    next: *mut ChunkHeader,
    prev: *mut ChunkHeader,
    /// Bit `u` set: unit `u` is in no span.
    free_units: u32,
    /// For every unit in a span: the span's first unit (its descriptor's index in `spans`).
    unit_head: [u8; UNITS],
    /// Descriptor of the span starting at each unit (valid for span heads only).
    spans: [Span; UNITS],
}

const _: () = assert!(size_of::<ChunkHeader>() <= HEADER_SIZE && align_of::<ChunkHeader>() <= HEADER_SIZE);

/// A class's spans on one core.
#[derive(Clone, Copy)]
struct ClassState {
    /// The span allocations come from first (null before the first allocation, or after `trim`).
    current: *mut Span,
    /// First span of the partial list (spans with free blocks other than `current`).
    partial: *mut Span,
}

/// One core's owner-only state.
struct Local {
    classes: [ClassState; CLASS_COUNT],
    /// Every chunk of this core.
    chunks: *mut ChunkHeader,
    chunk_count: usize,
    /// Chunks with every unit free.
    empty_chunks: usize,
    /// The run cache (crate docs): `runs[i][..run_count[i]]` are free runs of order `CACHE_MIN_ORDER + i`, the last
    /// one freed last.
    runs: [[*mut u8; CACHE_RUNS]; CACHE_ORDERS],
    run_count: [u8; CACHE_ORDERS],
    /// Bytes in the run cache.
    run_bytes: usize,
}

/// One core's block: owner-only state, then the remote-free stacks other cores push to, on separate 128-byte blocks
/// (x86's adjacent-line prefetcher pairs 64-byte lines), so remote frees never touch the owner's lines or another
/// core's. The [`CLASS_COUNT`] remote heads of one owner share cache lines among themselves (16 per 128 bytes): two
/// cores pushing frees of neighbouring classes to the same owner contend on a line, as they would on one stack;
/// padding each head would cost `CLASS_COUNT` lines per core for a case (heavy cross-core frees of several classes to
/// one owner at once) the KV path does not have.
#[repr(C, align(128))]
pub(crate) struct CoreHeap {
    local: UnsafeCell<Local>,
    /// Inside a heap call: checked before a `&mut Local` is made, so a re-entry (an allocation from an interrupt
    /// handler) panics instead of corrupting the core's lists. One byte on the owner's line, in every build.
    busy: core::cell::Cell<bool>,
    pub(crate) remote: Remote,
}

#[repr(C, align(128))]
pub(crate) struct Remote([RemoteStack; CLASS_COUNT]);

impl CoreHeap {
    const fn new() -> CoreHeap {
        CoreHeap {
            local: UnsafeCell::new(Local {
                classes: [ClassState { current: null_mut(), partial: null_mut() }; CLASS_COUNT],
                chunks: null_mut(),
                chunk_count: 0,
                empty_chunks: 0,
                runs: [[null_mut(); CACHE_RUNS]; CACHE_ORDERS],
                run_count: [0; CACHE_ORDERS],
                run_bytes: 0,
            }),
            busy: core::cell::Cell::new(false),
            remote: Remote([const { RemoteStack::new() }; CLASS_COUNT]),
        }
    }
}

/// What one core holds (a snapshot by its owner, [`Heap::stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreStats {
    /// Chunks taken from the source and not given back.
    pub chunks: usize,
    /// Of those, chunks with no span.
    pub empty_chunks: usize,
    /// Units in spans, over all chunks.
    pub units_in_spans: usize,
    /// Runs in the run cache.
    pub cached_runs: usize,
    /// Their bytes.
    pub cached_bytes: usize,
}

/// Whether a block is small (its class) or large (its page order).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Small(usize),
    Large(u32),
}

impl Kind {
    #[inline(always)]
    fn of(size: usize, align: usize) -> Kind {
        match small_class(size, align) {
            Some(c) => Kind::Small(c),
            None => Kind::Large(large_order(size, align)),
        }
    }
}

/// The heap of `N` cores over the page source `S` (crate docs).
pub struct Heap<S: Source, const N: usize> {
    cores: [CoreHeap; N],
    source: S,
}

// SAFETY: a core's `Local` is only reached by the thread acting as that core (the contract of every `unsafe` method),
// the remote stacks are lock-free atomics, and chunk headers' shared lines are written once before any block of the
// chunk is handed out. `S` is shared by every core, so it must be `Sync`.
unsafe impl<S: Source + Sync, const N: usize> Sync for Heap<S, N> {}

/// Gives every empty chunk back (a heap dropped with blocks still live leaks their chunks; the kernel's heap is a
/// `static` and never dropped, this is for heaps that come and go, e.g. in tests).
impl<S: Source, const N: usize> Drop for Heap<S, N> {
    fn drop(&mut self) {
        for core in 0..N {
            // `&mut self`: no other thread uses the heap, and no call is in progress (a panic inside one may have
            // left the re-entry flag set).
            self.cores[core].busy.set(false);
            // SAFETY: as above, so this thread may act as every core in turn.
            unsafe { self.trim(core) };
        }
    }
}

/// A heap call on `core` while another is in progress on it: an interrupt handler allocated (or freed) on a core that
/// was inside the heap. Its lists may be mid-update, so going on would corrupt them.
#[cold]
#[inline(never)]
fn reentered(core: usize) -> ! {
    panic!("heap: re-entered on core {core} (an allocation from an interrupt handler?)")
}

/// The chunk that holds `p` (a small block or a span descriptor).
#[inline(always)]
fn chunk_of<T>(p: *mut T) -> *mut ChunkHeader {
    p.cast::<u8>().map_addr(|a| a & !(CHUNK_SIZE - 1)).cast()
}

/// Bitmask of `k` units from unit `u`.
#[inline(always)]
fn units_mask(u: usize, k: usize) -> u32 {
    (((1u64 << k) - 1) << u) as u32
}

/// The first unit of `k` consecutive free units in `free` (unit 0 only if `allow0`).
#[inline]
fn find_run(free: u32, k: usize, allow0: bool) -> Option<usize> {
    let mut m = if allow0 { free } else { free & !1 };
    for i in 1..k {
        m &= free >> i;
    }
    if m == 0 { None } else { Some(m.trailing_zeros() as usize) }
}

impl<S: Source, const N: usize> Heap<S, N> {
    /// An empty heap: no memory until the first allocation.
    pub const fn new(source: S) -> Heap<S, N> {
        assert!(S::MAX_ORDER >= CHUNK_ORDER, "the source must serve 2 MiB chunks");
        assert!(N > 0 && N <= u32::MAX as usize);
        Heap { cores: [const { CoreHeap::new() }; N], source }
    }

    /// The page source.
    pub fn source(&self) -> &S {
        &self.source
    }

    /// A block for `layout` on core `core`, or null (out of memory, a layout no order can hold, or `core >= N`).
    ///
    /// # Safety
    /// The calling thread acts as `core`: no other thread uses `core` at the same time, and this call does not re-enter
    /// the heap on `core` (e.g. from an interrupt handler).
    #[inline]
    pub unsafe fn alloc(&self, core: usize, layout: Layout) -> *mut u8 {
        let (size, align) = (layout.size(), layout.align());
        if align <= MIN_ALIGN && size <= SMALL_MAX {
            // SAFETY: forwarded from the caller.
            return unsafe { self.alloc_small(core, class_index(size)) };
        }
        // SAFETY: forwarded from the caller.
        unsafe { self.alloc_other(core, size, align) }
    }

    /// [`alloc`](Heap::alloc), with the block's `layout.size()` bytes zeroed.
    ///
    /// # Safety
    /// As [`alloc`](Heap::alloc).
    #[inline]
    pub unsafe fn alloc_zeroed(&self, core: usize, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded from the caller.
        let p = unsafe { self.alloc(core, layout) };
        if !p.is_null() {
            // SAFETY: `p` holds at least `layout.size()` writable bytes.
            unsafe { ptr::write_bytes(p, 0, layout.size()) };
        }
        p
    }

    #[cold]
    unsafe fn alloc_other(&self, core: usize, size: usize, align: usize) -> *mut u8 {
        if let Some(c) = small_class(size, align) {
            // SAFETY: forwarded from the caller.
            return unsafe { self.alloc_small(core, c) };
        }
        let order = large_order(size, align);
        if order > S::MAX_ORDER || align > MAX_ALIGN || core >= N {
            return null_mut();
        }
        if (CACHE_MIN_ORDER..=CACHE_MAX_ORDER).contains(&order) {
            // SAFETY: forwarded from the caller.
            if let Some(local) = unsafe { self.enter(core) } {
                let i = (order - CACHE_MIN_ORDER) as usize;
                let n = local.run_count[i] as usize;
                let p = if n > 0 {
                    local.run_count[i] = (n - 1) as u8;
                    local.run_bytes -= PAGE_SIZE << order;
                    local.runs[i][n - 1]
                } else {
                    null_mut()
                };
                self.leave(core);
                if !p.is_null() {
                    return p;
                }
            }
        }
        self.source.alloc_pages(order)
    }

    /// Frees large block `ptr` of page order `order` from core `core`: into `core`'s run cache if its order is cached
    /// and the cache has room, else back to the source.
    ///
    /// # Safety
    /// `ptr` is a page run of order `order` from the source, no longer used; we are `core` (any value).
    unsafe fn free_large(&self, core: usize, ptr: *mut u8, order: u32) {
        if (CACHE_MIN_ORDER..=CACHE_MAX_ORDER).contains(&order) {
            // SAFETY: forwarded from the caller.
            if let Some(local) = unsafe { self.enter(core) } {
                let i = (order - CACHE_MIN_ORDER) as usize;
                let n = local.run_count[i] as usize;
                let bytes = PAGE_SIZE << order;
                let kept = n < CACHE_RUNS && local.run_bytes + bytes <= CACHE_BYTES;
                if kept {
                    local.runs[i][n] = ptr;
                    local.run_count[i] = (n + 1) as u8;
                    local.run_bytes += bytes;
                }
                self.leave(core);
                if kept {
                    return;
                }
            }
        }
        // SAFETY: a page run of exactly this order (caller).
        unsafe { self.source.free_pages(ptr, order) };
    }

    /// Enters core `core`'s owner state (None for a core this heap does not know); panics on re-entry.
    #[allow(clippy::mut_from_ref)] // The owner-only state behind an `UnsafeCell` (the callers' contract).
    #[inline(always)]
    unsafe fn enter(&self, core: usize) -> Option<&mut Local> {
        let ch = self.cores.get(core)?;
        if ch.busy.get() {
            reentered(core);
        }
        ch.busy.set(true);
        // SAFETY: the caller acts as `core`, and `busy` was clear: no other call on `core` is in progress on this
        // thread (a re-entry panicked above), so this is the only reference to `core`'s `Local`.
        Some(unsafe { &mut *ch.local.get() })
    }

    /// Leaves core `core`'s owner state (the `&mut Local` from `enter` is no longer used).
    #[inline(always)]
    fn leave(&self, core: usize) {
        if let Some(ch) = self.cores.get(core) {
            ch.busy.set(false);
        }
    }

    #[inline(always)]
    unsafe fn alloc_small(&self, core: usize, c: usize) -> *mut u8 {
        // SAFETY: forwarded from the caller.
        let Some(local) = (unsafe { self.enter(core) }) else { return null_mut() };
        let sp = local.classes[c].current;
        // SAFETY: a non-null `current` is a live span descriptor of this core's chunk (only this core changes it).
        let p = unsafe { Self::pop(sp) };
        let p = if p.is_null() {
            // SAFETY: forwarded from the caller (we are core `core`).
            unsafe { self.alloc_slow(local, core, c) }
        } else {
            p
        };
        self.leave(core);
        p
    }

    /// A block from span `sp` (free list first, then the uncarved tail), or null if `sp` is null or full.
    ///
    /// # Safety
    /// `sp` is null or a live span of the calling core.
    #[inline(always)]
    unsafe fn pop(sp: *mut Span) -> *mut u8 {
        if sp.is_null() {
            return null_mut();
        }
        // SAFETY: the caller guarantees `sp` is live and ours; its free blocks are ours to read.
        unsafe {
            let b = (*sp).free;
            if !b.is_null() {
                (*sp).free = Block::next(b);
                (*sp).used += 1;
                return b.cast();
            }
            let p = (*sp).bump;
            if p < (*sp).end {
                (*sp).bump = p.add((*sp).size as usize);
                (*sp).used += 1;
                return p;
            }
        }
        null_mut()
    }

    /// The current span of class `c` is empty or full: take back the remote frees, else switch to a partial span, else
    /// start a new span.
    #[cold]
    unsafe fn alloc_slow(&self, local: &mut Local, core: usize, c: usize) -> *mut u8 {
        // SAFETY: we are `core` (caller), and the drained blocks are ours.
        unsafe {
            if self.drain(local, core, c) {
                let p = Self::pop(local.classes[c].current);
                if !p.is_null() {
                    return p;
                }
            }
            let cls = &mut local.classes[c];
            // The current span is full (it would have served otherwise); it stays on no list until a block comes back.
            let sp = cls.partial;
            if !sp.is_null() {
                Self::unlink(cls, sp);
                cls.current = sp;
                return Self::pop(sp);
            }
            let sp = self.new_span(local, core, c);
            if sp.is_null() {
                return null_mut();
            }
            local.classes[c].current = sp;
            Self::pop(sp)
        }
    }

    /// Takes back core `core`'s remote frees of class `c`; returns whether there were any.
    ///
    /// # Safety
    /// We are `core`.
    unsafe fn drain(&self, local: &mut Local, core: usize, c: usize) -> bool {
        let Some(ch) = self.cores.get(core) else { return false };
        let mut b = ch.remote.0[c].take();
        if b.is_null() {
            return false;
        }
        while !b.is_null() {
            // SAFETY: the swap in `take` synchronized with every push of the chain, so its links are readable, and
            // every block on it is a class-`c` block of ours (it was pushed to our stack for `c`).
            unsafe {
                let next = Block::next(b);
                self.free_local(local, b, c);
                b = next;
            }
        }
        true
    }

    /// Unlinks `sp` from its class's partial list.
    ///
    /// # Safety
    /// `sp` is a live span of ours on `cls`'s partial list.
    #[inline]
    unsafe fn unlink(cls: &mut ClassState, sp: *mut Span) {
        // SAFETY: the caller guarantees `sp` and its neighbours are live spans of ours.
        unsafe {
            let (next, prev) = ((*sp).next, (*sp).prev);
            if prev.is_null() {
                cls.partial = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*sp).listed = false;
        }
    }

    /// Frees block `b` of class `c` on its owner (us).
    ///
    /// # Safety
    /// `b` is a class-`c` block handed out from one of our chunks and no longer used.
    #[inline(always)]
    unsafe fn free_local(&self, local: &mut Local, b: *mut Block, c: usize) {
        // SAFETY: `b` is in one of our chunks (caller), so its chunk header and the descriptor of its unit's span are
        // live and ours.
        unsafe {
            let hdr = chunk_of(b);
            let unit = (b.addr() - hdr.addr()) >> UNIT_SHIFT;
            let head = (*hdr).unit_head[unit] as usize;
            let sp: *mut Span = &raw mut (*hdr).spans[head];
            debug_assert_eq!((*sp).class as usize, c, "heap: block freed with the layout of another class");
            Block::set_next(b, (*sp).free);
            (*sp).free = b;
            (*sp).used -= 1;
            let cls = &mut local.classes[c];
            if sp == cls.current {
                return;
            }
            if (*sp).used == 0 {
                if (*sp).listed {
                    Self::unlink(cls, sp);
                }
                self.release_span(local, sp);
            } else if !(*sp).listed {
                (*sp).prev = null_mut();
                (*sp).next = cls.partial;
                if !cls.partial.is_null() {
                    (*cls.partial).prev = sp;
                }
                cls.partial = sp;
                (*sp).listed = true;
            }
        }
    }

    /// Gives span `sp` (no blocks out, on no list, not current) back to its chunk; gives the chunk back to the source
    /// if it is now empty and the core already has its spare.
    ///
    /// # Safety
    /// As said, and `sp` is ours.
    #[cold]
    unsafe fn release_span(&self, local: &mut Local, sp: *mut Span) {
        // SAFETY: `sp` is a live span descriptor inside its chunk's header (caller).
        unsafe {
            let hdr = chunk_of(sp);
            let u = (sp.addr() - (&raw mut (*hdr).spans).addr()) / size_of::<Span>();
            (*hdr).free_units |= units_mask(u, (*sp).units as usize);
            if (*hdr).free_units == ALL_UNITS {
                if local.empty_chunks >= SPARE_CHUNKS {
                    self.release_chunk(local, hdr);
                } else {
                    local.empty_chunks += 1;
                }
            }
        }
    }

    /// Takes empty chunk `hdr` off our list and gives it back to the source (the caller adjusts `empty_chunks` if it
    /// counted it).
    ///
    /// # Safety
    /// `hdr` is one of our chunks with every unit free.
    unsafe fn release_chunk(&self, local: &mut Local, hdr: *mut ChunkHeader) {
        // SAFETY: `hdr` and its list neighbours are live chunks of ours; nothing in `hdr` is in use.
        unsafe {
            let (next, prev) = ((*hdr).next, (*hdr).prev);
            if prev.is_null() {
                local.chunks = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            local.chunk_count -= 1;
            self.source.free_pages(hdr.cast(), CHUNK_ORDER);
        }
    }

    /// A new span of class `c` in one of our chunks (a new chunk if none has room), or null if the source is out of
    /// pages.
    ///
    /// # Safety
    /// We are `core`.
    #[cold]
    unsafe fn new_span(&self, local: &mut Local, core: usize, c: usize) -> *mut Span {
        let k = RUN_UNITS[c];
        let allow0 = CLASS_SIZES[c] <= HEADER_SIZE;
        let mut hdr = local.chunks;
        // SAFETY: every chunk on our list is live and ours.
        unsafe {
            while !hdr.is_null() {
                if let Some(u) = find_run((*hdr).free_units, k, allow0) {
                    return Self::carve(local, hdr, u, c);
                }
                hdr = (*hdr).next;
            }
            let hdr = self.new_chunk(local, core);
            if hdr.is_null() {
                return null_mut();
            }
            match find_run(ALL_UNITS, k, allow0) {
                Some(u) => Self::carve(local, hdr, u, c),
                None => null_mut(),
            }
        }
    }

    /// A new chunk on our list (empty), or null.
    ///
    /// # Safety
    /// We are `core`.
    unsafe fn new_chunk(&self, local: &mut Local, core: usize) -> *mut ChunkHeader {
        let p = self.source.alloc_pages(CHUNK_ORDER);
        if p.is_null() {
            return null_mut();
        }
        if !p.addr().is_multiple_of(CHUNK_SIZE) {
            // A source that breaks its contract: give the pages back rather than hand out memory we don't own.
            debug_assert!(false, "heap: the source returned a misaligned chunk at {p:p}");
            // SAFETY: `p` came from `alloc_pages(CHUNK_ORDER)` and was never used.
            unsafe { self.source.free_pages(p, CHUNK_ORDER) };
            return null_mut();
        }
        let hdr: *mut ChunkHeader = p.cast();
        // SAFETY: the source gave us `CHUNK_SIZE` writable bytes, 2 MiB aligned, that nobody else uses; the header
        // fits its first page. The span descriptors and `unit_head` are written when a span is carved, before any read.
        unsafe {
            (&raw mut (*hdr).shared).write(ChunkShared { owner: core as u32, magic: MAGIC });
            (&raw mut (*hdr).prev).write(null_mut());
            (&raw mut (*hdr).next).write(local.chunks);
            (&raw mut (*hdr).free_units).write(ALL_UNITS);
            if !local.chunks.is_null() {
                (*local.chunks).prev = hdr;
            }
        }
        local.chunks = hdr;
        local.chunk_count += 1;
        local.empty_chunks += 1;
        hdr
    }

    /// Carves a span of class `c` at unit `u` of chunk `hdr` (units `u..u + RUN_UNITS[c]` free).
    ///
    /// # Safety
    /// `hdr` is ours and the units are free.
    unsafe fn carve(local: &mut Local, hdr: *mut ChunkHeader, u: usize, c: usize) -> *mut Span {
        let k = RUN_UNITS[c];
        let size = CLASS_SIZES[c];
        // SAFETY: `hdr` is a live chunk of ours (caller); the span's bytes are inside it.
        unsafe {
            if (*hdr).free_units == ALL_UNITS {
                local.empty_chunks -= 1;
            }
            (*hdr).free_units &= !units_mask(u, k);
            for i in u..u + k {
                (*hdr).unit_head[i] = u as u8;
            }
            let base: *mut u8 = hdr.cast();
            let first = (u * UNIT_SIZE).max(HEADER_SIZE);
            let capacity = ((u + k) * UNIT_SIZE - first) / size;
            let start = base.add(first);
            let sp: *mut Span = &raw mut (*hdr).spans[u];
            sp.write(Span {
                free: null_mut(),
                bump: start,
                end: start.add(capacity * size),
                next: null_mut(),
                prev: null_mut(),
                used: 0,
                size: size as u32,
                class: c as u8,
                units: k as u8,
                listed: false,
            });
            sp
        }
    }

    /// Frees `ptr`, allocated with `layout` (on any core), from core `core`.
    ///
    /// # Safety
    /// `ptr` came from this heap's [`alloc`](Heap::alloc) (or a realloc) with this `layout`, is no longer used, and the
    /// calling thread acts as `core` as in [`alloc`](Heap::alloc) (any `core` value is fine: a core this heap does not
    /// know frees every block as a remote free).
    #[inline]
    pub unsafe fn dealloc(&self, core: usize, ptr: *mut u8, layout: Layout) {
        let (size, align) = (layout.size(), layout.align());
        let c = if align <= MIN_ALIGN && size <= SMALL_MAX {
            class_index(size)
        } else {
            match small_class(size, align) {
                Some(c) => c,
                None => {
                    // SAFETY: a large block is a page run of exactly this order (same layout, same order); forwarded
                    // from the caller.
                    unsafe { self.free_large(core, ptr, large_order(size, align)) };
                    return;
                }
            }
        };
        // SAFETY: forwarded from the caller.
        unsafe { self.free_small(core, ptr.cast(), c) }
    }

    #[inline(always)]
    unsafe fn free_small(&self, core: usize, b: *mut Block, c: usize) {
        let hdr = chunk_of(b);
        // SAFETY: `b` is a live small block, so its chunk is live and its shared line was written before the block was
        // handed out to whoever passed it on to us.
        let shared = unsafe { (&raw const (*hdr).shared).read() };
        debug_assert_eq!(shared.magic, MAGIC, "heap: freeing {b:p}, which is not in a heap chunk (wrong layout?)");
        let owner = shared.owner as usize;
        if owner == core {
            // SAFETY: we are `core` (caller).
            let Some(local) = (unsafe { self.enter(core) }) else { return };
            // SAFETY: `b` is a class-`c` block of ours, no longer used.
            unsafe { self.free_local(local, b, c) };
            self.leave(core);
        } else if let Some(ch) = self.cores.get(owner) {
            // SAFETY: the caller gives the block up.
            unsafe { ch.remote.0[c].push(b) };
        }
    }

    /// Resizes `ptr` (allocated with `layout`) to `new_size` bytes with the same alignment, in place if the class (or
    /// large order) stays the same; else a new block with the contents copied, and the old one freed. Null (and `ptr`
    /// untouched) if no memory.
    ///
    /// # Safety
    /// As [`dealloc`](Heap::dealloc) for `ptr` and `layout`, and as [`alloc`](Heap::alloc) for `core`; `new_size` is
    /// non-zero and, rounded up to `layout.align()`, does not overflow `isize`.
    pub unsafe fn realloc(&self, core: usize, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let align = layout.align();
        if Kind::of(layout.size(), align) == Kind::of(new_size, align) {
            return ptr;
        }
        // SAFETY: the caller guarantees the size and alignment form a valid layout.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, align) };
        // SAFETY: forwarded from the caller.
        let q = unsafe { self.alloc(core, new_layout) };
        if !q.is_null() {
            // SAFETY: both blocks hold at least the copied bytes and are distinct live blocks; `ptr` is then freed.
            unsafe {
                ptr::copy_nonoverlapping(ptr, q, layout.size().min(new_size));
                self.dealloc(core, ptr, layout);
            }
        }
        q
    }

    /// Takes back every class's remote frees on core `core`: spans and chunks they empty go back as usual. Cheap when
    /// none are waiting (one relaxed load per class). The kernel calls it when a core goes idle.
    ///
    /// # Safety
    /// As [`alloc`](Heap::alloc).
    pub unsafe fn collect(&self, core: usize) {
        // SAFETY: forwarded from the caller.
        let Some(local) = (unsafe { self.enter(core) }) else { return };
        for c in 0..CLASS_COUNT {
            // SAFETY: we are `core`.
            unsafe { self.drain(local, core, c) };
        }
        self.leave(core);
    }

    /// [`collect`](Heap::collect), then gives back every empty current span, every empty chunk (the spare too) and
    /// every cached run: what is left holds live blocks.
    ///
    /// # Safety
    /// As [`alloc`](Heap::alloc).
    pub unsafe fn trim(&self, core: usize) {
        // SAFETY: forwarded from the caller.
        unsafe { self.collect(core) };
        // SAFETY: forwarded from the caller.
        let Some(local) = (unsafe { self.enter(core) }) else { return };
        // SAFETY: the current spans and chunks on our list are live and ours.
        unsafe {
            for c in 0..CLASS_COUNT {
                let sp = local.classes[c].current;
                if !sp.is_null() && (*sp).used == 0 {
                    local.classes[c].current = null_mut();
                    self.release_span(local, sp);
                }
            }
            let mut hdr = local.chunks;
            while !hdr.is_null() {
                let next = (*hdr).next;
                if (*hdr).free_units == ALL_UNITS {
                    self.release_chunk(local, hdr);
                }
                hdr = next;
            }
        }
        local.empty_chunks = 0;
        for i in 0..CACHE_ORDERS {
            for &run in &local.runs[i][..local.run_count[i] as usize] {
                // SAFETY: a cached run is a free page run of order `CACHE_MIN_ORDER + i` from the source.
                unsafe { self.source.free_pages(run, CACHE_MIN_ORDER + i as u32) };
            }
            local.run_count[i] = 0;
        }
        local.run_bytes = 0;
        self.leave(core);
    }

    /// What core `core` holds (zero for a core this heap does not know).
    ///
    /// # Safety
    /// As [`alloc`](Heap::alloc).
    pub unsafe fn stats(&self, core: usize) -> CoreStats {
        // SAFETY: forwarded from the caller.
        let Some(local) = (unsafe { self.enter(core) }) else { return CoreStats::default() };
        let mut units = 0;
        let mut hdr = local.chunks;
        // SAFETY: every chunk on our list is live and ours.
        unsafe {
            while !hdr.is_null() {
                units += UNITS - (*hdr).free_units.count_ones() as usize;
                hdr = (*hdr).next;
            }
        }
        let stats = CoreStats {
            chunks: local.chunk_count,
            empty_chunks: local.empty_chunks,
            units_in_spans: units,
            cached_runs: local.run_count.iter().map(|&n| n as usize).sum(),
            cached_bytes: local.run_bytes,
        };
        self.leave(core);
        stats
    }
}
