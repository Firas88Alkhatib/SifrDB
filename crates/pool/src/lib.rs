//! The hardware-independent core of SifrDB's per-core DMA buffer pools (roadmap 3.2, ADR 0005): size classes, carving
//! 2 MiB chunks into buffers, the owner core's free list and the lock-free return path for buffers freed on another
//! core. No allocation, no locks, no `unsafe`: the kernel hands in the chunks (from the frame allocator) and the
//! metadata arrays (allocated once at init, sized from the caps), and maps physical to virtual addresses itself.
//!
//! # Size classes and carving
//!
//! A [`SizeClass`] is a power of two that divides [`CHUNK_SIZE`] (2 MiB, one huge frame). A chunk holds
//! `CHUNK_SIZE / size` buffers, buffer `slot` at offset `slot · size`, so each buffer is aligned to its size: a buffer
//! of at most [`PAGE_SIZE`] never crosses a 4 KiB boundary (one PRP entry, one virtio descriptor without page
//! splitting), and a larger one starts on a page boundary. Its physical range is contiguous because the chunk is.
//!
//! Buffer `index` of a pool lives in chunk `index / per_chunk`, slot `index % per_chunk`; a [`BufId`] packs the owner
//! core, the class and that index into a `u32` (what a device descriptor or a completion carries back).
//!
//! # Owner and remote frees
//!
//! Each (core, class) pool has two parts:
//!
//! - [`Local`] (owner core only, `&mut`): a LIFO stack of free indices (the most recently freed buffer is handed out
//!   first: its lines are likely still in this core's cache and its page in the TLB), the chunk count and the cap.
//!   [`Local::alloc`] pops; when the stack is empty it first takes back everything freed remotely
//!   ([`Local::reclaim`]), then grows by one chunk (the caller's `grow` callback, up to the cap), then fails with
//!   [`AllocError::Exhausted`]. No atomics on this path except one relaxed load of the remote stack's head when the
//!   local stack is empty.
//! - [`Shared`] (any core, `&self`): a lock-free multi-producer stack of indices freed on other cores, linked through
//!   a per-buffer `links` array, plus the chunk table (so any core can rebuild a buffer's address from its id) and a
//!   per-buffer lifecycle state ([`State`], for the kernel's debug checks).
//!
//! # Remote stack: memory ordering and ABA
//!
//! A remote free of `i` stores the current head into `links[i]` (Relaxed), then CASes the head from that value to `i`
//! (Release). The owner never pops single entries: it takes the whole stack with one `swap(EMPTY, Acquire)` and walks
//! the chain. Every push is a read-modify-write of `head`, so all earlier pushes are in the release sequence the swap
//! reads from: the swap synchronizes with every push it takes, and the walk sees every link written before them.
//! The ABA immunity comes from having a **single consumer**: the owner is the only core that removes entries, so no
//! pop can race another pop (a Treiber stack's ABA needs a pop that reads `head.next`, loses the CPU while another
//! pop and push recycle `head`, then CASes). A push only depends on `head` still holding the value it linked to, and
//! the chain behind that value is valid whoever put it there, so pushes are ABA-free whatever happens between their
//! load and CAS. A pop-one reclaim by the owner would be ABA-free too (nobody else pops); taking the whole stack in
//! one swap is the cheaper choice (one RMW per batch instead of one CAS per buffer). No tag bits are needed.
//!
//! Layout: `head` sits alone on its own 128-byte block inside [`Shared`]; the slice headers every remote freer reads
//! (`links`, `chunks`, `states`) are on the next block, never written after init, so they stay cached on every core
//! while the head line moves between freers.
//!
//! Cost: one CAS on the owner's head line per remote free (contended only between cores freeing to the same owner at
//! the same moment), one store into the owner's `links` array; the owner pays one swap and one load per returned
//! buffer when it reclaims, in a batch, only when its own stack ran dry. Memory: 4 bytes of `links` per buffer.

#![cfg_attr(not(any(test, loom)), no_std)]

pub mod sync;

use sync::{AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Bytes of a small page: the boundary a buffer of a class up to this size never crosses.
pub const PAGE_SIZE: usize = 4096;
/// log2 of [`CHUNK_SIZE`].
pub const CHUNK_SHIFT: u32 = 21;
/// Bytes of a chunk: one 2 MiB huge frame, carved into buffers of one class.
pub const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;

/// A buffer size class.
///
/// - [`Packet`](SizeClass::Packet), 2 KiB: an Ethernet frame of up to 1514 bytes (MTU 1500) plus the 12-byte
///   `virtio_net_hdr` fits with room for a VLAN tag; the next power of two down (1 KiB) does not. Two per page, never
///   across a page boundary.
/// - [`Block`](SizeClass::Block), 4 KiB: one NVMe logical block or memory page (one PRP entry, page aligned), a PRP
///   list page (512 entries), a WAL/LSM I/O block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SizeClass {
    /// 2 KiB packet buffers.
    Packet = 0,
    /// 4 KiB block buffers.
    Block = 1,
}

impl SizeClass {
    /// Number of classes; `class as usize` is below it.
    pub const COUNT: usize = 2;
    /// Every class, by index.
    pub const ALL: [SizeClass; SizeClass::COUNT] = [SizeClass::Packet, SizeClass::Block];

    /// log2 of the buffer size.
    #[inline(always)]
    pub const fn shift(self) -> u32 {
        match self {
            SizeClass::Packet => 11,
            SizeClass::Block => 12,
        }
    }

    /// Bytes of one buffer.
    #[inline(always)]
    pub const fn size(self) -> usize {
        1 << self.shift()
    }

    /// Buffers per 2 MiB chunk.
    #[inline(always)]
    pub const fn per_chunk(self) -> usize {
        CHUNK_SIZE >> self.shift()
    }

    /// The class with index `index` (`class as u8`).
    #[inline(always)]
    pub const fn from_index(index: usize) -> Option<SizeClass> {
        match index {
            0 => Some(SizeClass::Packet),
            1 => Some(SizeClass::Block),
            _ => None,
        }
    }

    /// The smallest class whose buffers hold `len` bytes.
    pub const fn for_len(len: usize) -> Option<SizeClass> {
        let mut i = 0;
        while i < SizeClass::COUNT {
            if SizeClass::ALL[i].size() >= len {
                return Some(SizeClass::ALL[i]);
            }
            i += 1;
        }
        None
    }

    /// Byte offset of buffer `slot` in its chunk.
    #[inline(always)]
    pub const fn slot_offset(self, slot: usize) -> usize {
        slot << self.shift()
    }
}

// Every class is a power of two (by construction: `1 << shift`), at least a cache line, divides a chunk, and is either
// at most a page (so natural alignment keeps it inside one page) or a whole number of pages (page aligned). Classes
// are in increasing size order (`for_len`).
const _: () = {
    let mut i = 0;
    while i < SizeClass::COUNT {
        let class = SizeClass::ALL[i];
        assert!(class as usize == i);
        assert!(class.size() >= 64 && class.shift() <= CHUNK_SHIFT);
        assert!(class.size() <= PAGE_SIZE || class.size().is_multiple_of(PAGE_SIZE));
        assert!(i == 0 || SizeClass::ALL[i - 1].size() < class.size());
        i += 1;
    }
};

/// Whether the byte range `[offset, offset + len)` crosses a [`PAGE_SIZE`] boundary (`len > 0`).
pub const fn crosses_page(offset: usize, len: usize) -> bool {
    offset / PAGE_SIZE != (offset + len - 1) / PAGE_SIZE
}

/// Bits of a [`BufId`] for the buffer index (4 Mi buffers per pool: 8 GiB of packets, 16 GiB of blocks).
pub const INDEX_BITS: u32 = 22;
/// Bits of a [`BufId`] for the class.
pub const CLASS_BITS: u32 = 2;
/// Bits of a [`BufId`] for the owner core.
pub const CORE_BITS: u32 = 8;
/// Most buffers one pool can hold.
pub const MAX_BUFFERS: usize = 1 << INDEX_BITS;
/// Most cores ([`BufId`] has [`CORE_BITS`] for the owner).
pub const MAX_CORES: usize = 1 << CORE_BITS;
const _: () = assert!(INDEX_BITS + CLASS_BITS + CORE_BITS == 32 && SizeClass::COUNT <= 1 << CLASS_BITS);

/// A buffer's identity: owner core (8 bits), class (2 bits) and index in that pool (22 bits), in a `u32`. What a
/// device descriptor's cookie or a completion carries, to rebuild the owning handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufId(u32);

impl BufId {
    /// The id of buffer `index` of class `class` owned by `core`, or `None` if `core` or `index` is out of range.
    #[inline]
    pub const fn new(core: usize, class: SizeClass, index: u32) -> Option<BufId> {
        if core >= MAX_CORES || index as usize >= MAX_BUFFERS {
            return None;
        }
        Some(BufId(((core as u32) << (INDEX_BITS + CLASS_BITS)) | ((class as u32) << INDEX_BITS) | index))
    }

    /// The id from its bits, or `None` if they name no class.
    #[inline]
    pub const fn from_bits(bits: u32) -> Option<BufId> {
        match SizeClass::from_index(((bits >> INDEX_BITS) & ((1 << CLASS_BITS) - 1)) as usize) {
            Some(_) => Some(BufId(bits)),
            None => None,
        }
    }

    /// The packed bits.
    #[inline(always)]
    pub const fn to_bits(self) -> u32 {
        self.0
    }

    /// The owner core.
    #[inline(always)]
    pub const fn core(self) -> usize {
        (self.0 >> (INDEX_BITS + CLASS_BITS)) as usize
    }

    /// The size class.
    #[inline(always)]
    pub const fn class(self) -> SizeClass {
        match SizeClass::from_index(((self.0 >> INDEX_BITS) & ((1 << CLASS_BITS) - 1)) as usize) {
            Some(class) => class,
            // `new` and `from_bits` only build ids with a valid class.
            None => SizeClass::Packet,
        }
    }

    /// The index in the owner's pool of that class.
    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0 & ((1 << INDEX_BITS) - 1)
    }
}

/// A buffer's lifecycle, tracked per buffer in [`Shared`] (the kernel checks the transitions in debug builds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    /// In a free list (local or remote), or never handed out. Zeroed metadata reads as `Free`.
    Free = 0,
    /// Owned by a handle.
    Live = 1,
    /// Lent to a device (no handle; the id is in flight).
    Lent = 2,
}

impl State {
    const fn from_u8(v: u8) -> Option<State> {
        match v {
            0 => Some(State::Free),
            1 => Some(State::Live),
            2 => Some(State::Lent),
            _ => None,
        }
    }
}

/// Why [`Local::alloc`] returned no buffer. Both are "retry later", for different reasons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    /// Every buffer up to the cap is in use (live, lent, or freed on another core and not yet returned).
    Exhausted,
    /// The pool is below its cap but `grow` found no free chunk (the frame allocator is out of 2 MiB frames).
    OutOfChunks,
}

/// Why a pool part could not be built: the metadata arrays do not fit the class and cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// No chunks (a cap of 0), or more buffers than a [`BufId`] can index.
    BadCap,
    /// `links`, `states` or `free` is not `chunks.len() · per_chunk` long.
    BadLength,
}

/// Head value of an empty remote stack (never a buffer index: indices are below [`MAX_BUFFERS`]).
const EMPTY: u32 = u32::MAX;
const _: () = assert!(MAX_BUFFERS < EMPTY as usize);

/// Marks a chunk-table entry as present (chunk bases are 2 MiB aligned, so bit 0 is free); zeroed metadata reads as
/// "no chunk".
const PRESENT: u64 = 1;

/// The shared part of one (core, class) pool: the remote-free stack, the chunk table and the lifecycle states. `Sync`;
/// any core may [`give_back`](Shared::give_back), [`phys_of`](Shared::phys_of) and [`transition`](Shared::transition).
/// Starts on its own 128-byte block (x86's adjacent-line prefetcher pairs lines), so remote freers' CASes on `head`
/// never touch the owner's [`Local`] or another pool's head.
#[repr(C, align(128))]
pub struct Shared<'a> {
    /// Top of the remote-free stack: a buffer index, or `EMPTY`. Alone on its 128-byte block (the only field remote
    /// freers write); the read-only fields below start on the next one.
    head: Head,
    class: SizeClass,
    /// Per buffer: the next index down the remote stack (valid while the buffer is on it).
    links: &'a [AtomicU32],
    /// Per chunk: `base | PRESENT` once added, 0 before. Written once by the owner (Release), read by anyone.
    chunks: &'a [AtomicU64],
    /// Per buffer: its [`State`].
    states: &'a [AtomicU8],
}

/// The remote-free head on its own 128-byte block.
#[repr(C, align(128))]
struct Head(AtomicU32);

impl core::ops::Deref for Head {
    type Target = AtomicU32;
    #[inline(always)]
    fn deref(&self) -> &AtomicU32 {
        &self.0
    }
}

#[cfg(not(loom))]
const _: () = assert!(size_of::<Head>() == 128);

impl<'a> Shared<'a> {
    /// The shared part of a pool of class `class` with room for `chunks.len()` chunks. `links` and `states` must have
    /// one entry per buffer (`chunks.len() · class.per_chunk()`); all three must read as zero (no chunks, every buffer
    /// `Free`; `links` need no initial value).
    pub fn new(
        class: SizeClass,
        links: &'a [AtomicU32],
        chunks: &'a [AtomicU64],
        states: &'a [AtomicU8],
    ) -> Result<Shared<'a>, InitError> {
        let buffers = chunks.len().checked_mul(class.per_chunk()).ok_or(InitError::BadCap)?;
        if chunks.is_empty() || buffers > MAX_BUFFERS {
            return Err(InitError::BadCap);
        }
        if links.len() != buffers || states.len() != buffers {
            return Err(InitError::BadLength);
        }
        Ok(Shared { head: Head(AtomicU32::new(EMPTY)), class, links, chunks, states })
    }

    /// The class.
    #[inline(always)]
    pub fn class(&self) -> SizeClass {
        self.class
    }

    /// Buffers the pool can hold at its cap.
    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.links.len()
    }

    /// Most chunks the pool can hold.
    #[inline(always)]
    pub fn max_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Returns buffer `index` from another core (lock-free; see the crate docs). The caller owns the buffer and gives
    /// it up. Panics if `index` is outside the pool (a caller bug).
    #[inline]
    pub fn give_back(&self, index: u32) {
        let link = &self.links[index as usize];
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            link.store(head, Ordering::Relaxed);
            // Release: publishes the link (and the caller's last use of the buffer) to the owner's Acquire swap.
            match self.head.compare_exchange_weak(head, index, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(current) => head = current,
            }
        }
    }

    /// Whether no remote free is waiting (one relaxed load; a snapshot).
    #[inline]
    pub fn remote_is_empty(&self) -> bool {
        self.head.load(Ordering::Relaxed) == EMPTY
    }

    /// Physical address of buffer `index`, or `None` if its chunk was never added (or `index` is outside the pool).
    ///
    /// The chunk entry is stored with Release when the chunk is carved and loaded here with Acquire. An id that comes
    /// back through a device completion (DMA write, then a polled read) carries no formal happens-before edge from
    /// the owner's store; that is fine in practice because the entry was published long before the buffer was ever
    /// handed out (it is written once, before the chunk's first buffer), and x86 stores become visible in order
    /// (TSO), so any core that sees the id sees the entry.
    #[inline]
    pub fn phys_of(&self, index: u32) -> Option<u64> {
        let chunk = (index as usize) >> (CHUNK_SHIFT - self.class.shift());
        let entry = self.chunks.get(chunk)?.load(Ordering::Acquire);
        if entry & PRESENT == 0 || index as usize >= self.links.len() {
            return None;
        }
        let slot = index as usize & (self.class.per_chunk() - 1);
        Some((entry & !PRESENT) + self.class.slot_offset(slot) as u64)
    }

    /// Moves buffer `index` from state `from` to `to` atomically. On failure returns the state it was in (or `None`
    /// if `index` is outside the pool or the state byte is corrupt).
    #[inline]
    pub fn transition(&self, index: u32, from: State, to: State) -> Result<(), Option<State>> {
        let state = self.states.get(index as usize).ok_or(None)?;
        state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(State::from_u8)
    }

    /// Buffer `index`'s current state (a snapshot), or `None` if it is outside the pool.
    pub fn state(&self, index: u32) -> Option<State> {
        State::from_u8(self.states.get(index as usize)?.load(Ordering::Acquire))
    }
}

/// A buffer handed out by [`Local::alloc`]: its index in the pool and its physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buf {
    /// Index in the pool (the [`BufId`] index).
    pub index: u32,
    /// Physical address of the first byte.
    pub phys: u64,
}

/// The owner core's part of one (core, class) pool. Not `Sync` in spirit: only the owner calls it (`&mut self`).
pub struct Local<'a> {
    shared: &'a Shared<'a>,
    /// Free indices; `free[..len]` is the stack, top at `len − 1`.
    free: &'a mut [u32],
    len: usize,
    /// Chunks added so far (`bases[..chunks]` are present).
    chunks: usize,
    /// Copies of `shared`'s class and chunk table: the owner's hot path reads only its own fields, never the line
    /// remote freers CAS (`Shared::head`).
    class: SizeClass,
    bases: &'a [AtomicU64],
}

impl<'a> Local<'a> {
    /// The owner part of the pool whose shared part is `shared`. `free` must have one slot per buffer
    /// (`shared.capacity()`); its contents do not matter.
    pub fn new(shared: &'a Shared<'a>, free: &'a mut [u32]) -> Result<Local<'a>, InitError> {
        if free.len() != shared.capacity() {
            return Err(InitError::BadLength);
        }
        Ok(Local { shared, free, len: 0, chunks: 0, class: shared.class, bases: shared.chunks })
    }

    /// The shared part.
    #[inline(always)]
    pub fn shared(&self) -> &'a Shared<'a> {
        self.shared
    }

    /// Buffers in the local free stack.
    #[inline(always)]
    pub fn free_count(&self) -> usize {
        self.len
    }

    /// Chunks carved so far.
    #[inline(always)]
    pub fn chunk_count(&self) -> usize {
        self.chunks
    }

    /// Buffers carved so far (`chunk_count · per_chunk`).
    #[inline(always)]
    pub fn carved(&self) -> usize {
        self.chunks * self.class.per_chunk()
    }

    /// Takes a buffer: from the local stack; if it is empty, after taking back the remote frees; if there were none,
    /// from a new chunk (`grow()` returns a 2 MiB-aligned physical base, or `None` if no frame is left; called only
    /// below the cap). The caller tracks the buffer's [`State`] if it wants to.
    #[inline]
    pub fn alloc(&mut self, grow: impl FnOnce() -> Option<u64>) -> Result<Buf, AllocError> {
        if let Some(buf) = self.pop() {
            return Ok(buf);
        }
        self.alloc_slow(grow)
    }

    #[cold]
    fn alloc_slow(&mut self, grow: impl FnOnce() -> Option<u64>) -> Result<Buf, AllocError> {
        if self.reclaim() == 0 {
            if self.chunks == self.bases.len() {
                return Err(AllocError::Exhausted);
            }
            let base = grow().ok_or(AllocError::OutOfChunks)?;
            self.add_chunk(base);
        }
        self.pop().ok_or(AllocError::Exhausted)
    }

    /// Carves chunks (`grow` as for [`alloc`](Self::alloc)) until the pool has carved at least `buffers` buffers, free
    /// or in use. An error keeps the chunks added so far: `Exhausted` if the cap is lower.
    pub fn ensure_carved(&mut self, buffers: usize, mut grow: impl FnMut() -> Option<u64>) -> Result<(), AllocError> {
        while self.carved() < buffers {
            if self.chunks == self.bases.len() {
                return Err(AllocError::Exhausted);
            }
            let base = grow().ok_or(AllocError::OutOfChunks)?;
            self.add_chunk(base);
        }
        Ok(())
    }

    #[inline(always)]
    fn pop(&mut self) -> Option<Buf> {
        let top = self.len.checked_sub(1)?;
        let index = *self.free.get(top)?;
        self.len = top;
        Some(Buf { index, phys: self.phys(index) })
    }

    /// Physical address of a carved buffer (owner path).
    #[inline(always)]
    fn phys(&self, index: u32) -> u64 {
        let shift = self.class.shift();
        // Relaxed: the owner wrote every entry it reads (`add_chunk`).
        let entry = self.bases.get((index as usize) >> (CHUNK_SHIFT - shift)).map_or(0, |e| e.load(Ordering::Relaxed));
        (entry & !PRESENT) + ((index as usize & (self.class.per_chunk() - 1)) << shift) as u64
    }

    /// Adds the chunk at `base` (2 MiB aligned) and pushes its buffers, so they are handed out in address order.
    /// Panics if the pool is at its cap or `base` is misaligned (`alloc` checks the cap; `grow` must align).
    fn add_chunk(&mut self, base: u64) {
        assert!(base.is_multiple_of(CHUNK_SIZE as u64), "dma-pool: chunk base {base:#x} is not 2 MiB aligned");
        let chunk = self.chunks;
        let entry = self.bases.get(chunk).expect("dma-pool: chunk added past the cap");
        // Release: a core that later reads this entry (`phys_of`, via an id it got through some synchronizing
        // channel) sees the base.
        entry.store(base | PRESENT, Ordering::Release);
        self.chunks += 1;
        let per_chunk = self.class.per_chunk();
        let first = chunk * per_chunk;
        // Highest index pushed first: the stack then pops them in ascending address order.
        for index in (first..first + per_chunk).rev() {
            self.push(index as u32);
        }
    }

    /// Returns buffer `index` on the owner core (the caller owns it and gives it up). Panics if the stack is full,
    /// which only a double free can cause.
    #[inline]
    pub fn free(&mut self, index: u32) {
        debug_assert!((index as usize) < self.carved(), "dma-pool: freeing buffer {index} that was never carved");
        self.push(index);
    }

    #[inline(always)]
    fn push(&mut self, index: u32) {
        let Some(slot) = self.free.get_mut(self.len) else {
            panic!("dma-pool: free stack overflow (buffer {index} freed twice?)");
        };
        *slot = index;
        self.len += 1;
    }

    /// Takes every buffer freed remotely so far onto the local stack; returns how many. One relaxed load when there
    /// are none.
    pub fn reclaim(&mut self) -> usize {
        if self.shared.remote_is_empty() {
            return 0;
        }
        // Acquire: synchronizes with every push in the taken chain (crate docs).
        let mut index = self.shared.head.swap(EMPTY, Ordering::Acquire);
        let mut taken = 0;
        while index != EMPTY {
            let next = self.shared.links[index as usize].load(Ordering::Relaxed);
            self.push(index);
            taken += 1;
            index = next;
        }
        taken
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
