//! Per-core DMA buffer pools (hot path): [`alloc`] and [`DmaBuf`].
//!
//! # Layout
//!
//! Each core owns one pool per [`SizeClass`]. At `init`, each core (through `run_on_all`, so LLFree's per-core
//! reservation picks its memory) allocates one zeroed metadata block from LLFree, sized from the caps
//! (`cap_chunks`), never from the heap:
//!
//! ```text
//! [Shared; COUNT]   one 128-byte block each: remote-free head (CASed by other cores), chunk table, links, states
//! CorePools         128-byte aligned: owner-only (`Local` per class, debug re-entry flag)
//! per class, each array 128-byte aligned:
//!   free  [u32; n]  owner's LIFO stack                (owner only)
//!   chunks [u64; cap] chunk bases                     (owner writes once per chunk; anyone reads in `from_raw`)
//!   links [u32; n]  remote-stack links                (written by remote freers)
//!   states [u8; n]  lifecycle, debug checks           (anyone)
//! ```
//!
//! `n = cap · per_chunk`. With the default caps that is ~127 KiB per core (one order-5 block). A block is
//! page-aligned and belongs to one core, so no core's metadata shares a cache line with another core's; within a block
//! the remote-written parts (`Shared` heads, `links`, `states`) sit on 128-byte blocks apart from the owner's
//! (`CorePools`, `free`), so a remote free does not pull the owner's hot lines away. Chunks (2 MiB frames) come from
//! LLFree on the owner core when its pool runs dry, up to the cap, zeroed once; they are never returned.
//!
//! # Hot path
//!
//! [`alloc`]: one load of a read-only flag, one GS-relative load of this core's `CorePools`, a pop from the class's
//! stack. Dropping a [`DmaBuf`] on its owner core: the same two loads and a push. On another core: the flag, the
//! global table (read-only after `init`), and one CAS on the owner's remote-free head (`dma_pool::Shared::give_back`);
//! the owner takes those back in one swap when its stack runs dry. No heap, no locks.
//!
//! **Not reentrant and not from interrupt handlers**: the owner path takes `&mut` to this core's `Local`; a handler
//! that interrupted `alloc` or a drop and allocated or dropped a buffer itself would alias it. Debug builds catch that
//! (`busy`). Debug builds also track every buffer's [`State`](dma_pool::State) and panic on a double free, a
//! `from_raw` of an id that was not lent (or was rebuilt already), and similar misuse.

use core::{
    alloc::Layout,
    cell::UnsafeCell,
    mem::offset_of,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

use dma_pool::{AllocError, BufId, Local, Shared, SizeClass};
use x86_64::{
    PhysAddr, VirtAddr,
    structures::paging::{PageSize, Size2MiB, Size4KiB},
};

use super::{DmaError, cap_chunks};
use crate::{
    cpu::{
        cpu_count, get_cpu_id,
        per_cpu::{PerCPU, get_cpu_info},
        smp::call::{MAX_CPUS, run_on_all},
    },
    memory::{
        frame_allocator::get_frame_allocator,
        mapping::{get_phys_offset, phys_to_virt_mut},
    },
};

/// Alignment of every part of a metadata block that one side writes: a 128-byte block (x86's adjacent-line
/// prefetcher pairs lines).
const META_ALIGN: usize = 128;

/// One core's pools, owner part. Reached through `PerCPU.dma` (GS), only by its own core.
#[repr(C, align(128))]
pub(crate) struct CorePools {
    /// This core's index.
    me: usize,
    /// Debug builds: a pool operation is running on this core (catches re-entry from an interrupt handler).
    #[cfg(debug_assertions)]
    busy: core::cell::Cell<bool>,
    local: [UnsafeCell<Local<'static>>; SizeClass::COUNT],
    /// The physical-memory window's offset (`virt = phys + phys_offset`), cached so `alloc`/`from_raw` need no
    /// `Once` lookup.
    phys_offset: u64,
    /// The metadata block (physical) and its LLFree order (tests and diagnostics).
    #[cfg_attr(not(test), allow(dead_code))]
    block: PhysAddr,
    #[cfg_attr(not(test), allow(dead_code))]
    block_order: usize,
}

impl CorePools {
    /// Runs `f` with this core's `Local` of `class`.
    #[inline(always)]
    fn with_local<R>(&self, class: SizeClass, f: impl FnOnce(&mut Local<'static>) -> R) -> R {
        #[cfg(debug_assertions)]
        assert!(!self.busy.replace(true), "dma: pool re-entered on CPU {} (interrupt handler?)", self.me);
        // SAFETY: `CorePools` is reached only by its own core (`local()` reads this core's GS pointer); the module's
        // rule (no interrupt handlers, no nesting; debug builds check `busy`) makes this the only reference while `f`
        // runs, and `f` (pool code and `grow_chunk`) never re-enters.
        let result = f(unsafe { &mut *self.local[class as usize].get() });
        #[cfg(debug_assertions)]
        self.busy.set(false);
        result
    }
}

/// Every core's shared parts (`[Shared; COUNT]`), by CPU index; null for cores that don't exist. Written once by
/// `init` before `READY`, read-only after. A static of whole 128-byte blocks, so it shares no line with other data and
/// stays cached on every core; a remote free reads one entry (no heap, no `Once` check).
#[repr(C, align(128))]
struct SharedTable([AtomicPtr<[Shared<'static>; SizeClass::COUNT]>; MAX_CPUS]);
static SHARED: SharedTable = SharedTable([const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS]);
const _: () = assert!(size_of::<SharedTable>().is_multiple_of(128) && MAX_CPUS <= dma_pool::MAX_CORES);

/// Set once every core has its pools; read on every operation. Alone on its 128-byte block, never written again, so
/// it stays shared in every core's cache.
#[repr(C, align(128))]
struct ReadyFlag(AtomicBool);
static READY: ReadyFlag = ReadyFlag(AtomicBool::new(false));

/// This core's pools, once every core has them.
#[inline(always)]
fn local() -> Option<&'static CorePools> {
    if !READY.0.load(Ordering::Acquire) {
        return None;
    }
    let pools: *const CorePools;
    // SAFETY: `READY` is set only after `init`, which runs after `smp::init`: every core then ran `per_cpu_init` (GS
    // points at its `PerCPU`, `repr(C)`) and stored its pools pointer at this offset (in `setup_core`, on that core).
    unsafe {
        core::arch::asm!(
            "mov {p}, qword ptr gs:[{offset}]",
            p = out(reg) pools,
            offset = const offset_of!(PerCPU, dma),
            options(nostack, preserves_flags, readonly),
        );
    }
    debug_assert!(!pools.is_null(), "dma ready but this core has no pools");
    // SAFETY: the pools live forever; shared access is fine (the mutable parts are behind `UnsafeCell`/`Cell`).
    unsafe { pools.as_ref() }
}

/// The shared part of `core`'s pool of `class`, once the pools are up.
#[inline(always)]
fn shared_of(core: usize, class: SizeClass) -> Option<&'static Shared<'static>> {
    if !READY.0.load(Ordering::Acquire) {
        return None;
    }
    // Relaxed: `READY`'s Acquire above orders this after `init`'s stores (made before its Release of `READY`).
    let shared = SHARED.0.get(core)?.load(Ordering::Relaxed);
    // SAFETY: a non-null entry points at a core's `[Shared; COUNT]`, built in `setup_core` in a block never freed.
    Some(&unsafe { shared.as_ref() }?[class as usize])
}

/// Layout of one core's metadata block: (layout, CorePools offset, per class: (free, chunks, links, states) offsets).
type Offsets = (Layout, usize, [[usize; 4]; SizeClass::COUNT]);

fn meta_layout() -> Option<Offsets> {
    let aligned = |l: Layout| l.align_to(META_ALIGN).ok();
    let mut layout = aligned(Layout::new::<[Shared<'static>; SizeClass::COUNT]>())?;
    let (l, pools) = layout.extend(Layout::new::<CorePools>()).ok()?;
    layout = l;
    let mut offsets = [[0; 4]; SizeClass::COUNT];
    for class in SizeClass::ALL {
        let n = cap_chunks(class) * class.per_chunk();
        let arrays = [
            Layout::array::<u32>(n).ok()?,
            Layout::array::<AtomicU64>(cap_chunks(class)).ok()?,
            Layout::array::<AtomicU32>(n).ok()?,
            Layout::array::<AtomicU8>(n).ok()?,
        ];
        for (slot, array) in arrays.into_iter().enumerate() {
            let (l, offset) = layout.extend(aligned(array)?).ok()?;
            layout = l;
            offsets[class as usize][slot] = offset;
        }
    }
    Some((layout.pad_to_align(), pools, offsets))
}

/// LLFree order of one core's metadata block.
fn meta_order(bytes: usize) -> usize {
    bytes.div_ceil(Size4KiB::SIZE as usize).next_power_of_two().trailing_zeros() as usize
}

/// Builds every core's pools. Call once on the BSP after `smp::init` (every AP online and serving `run_on`).
pub fn init() -> Result<(), &'static str> {
    if READY.0.load(Ordering::Acquire) {
        return Err("dma: already initialized");
    }
    let cpus = cpu_count();
    if cpus > MAX_CPUS {
        return Err("dma: more cores than the pool table (MAX_CPUS) holds");
    }
    let mut table = alloc::vec![0usize; cpus];
    let mut took_part = 0;
    // On a failure the blocks of the cores that succeeded are leaked: boot fails anyway.
    run_on_all(setup_core, 0, |cpu, shared| {
        table[cpu] = shared as usize;
        took_part += 1;
    })
    .map_err(|_| "dma: a core did not run its setup")?;
    if took_part != cpus || table.contains(&0) {
        return Err("dma: a core could not build its pools");
    }
    for (entry, addr) in SHARED.0.iter().zip(table) {
        // Each address is a core's `[Shared; COUNT]`, built in `setup_core` (which `run_on_all` ordered before this).
        entry.store(addr as *mut _, Ordering::Relaxed);
    }
    // Release: publishes the table entries (and, through `run_on_all`, every core's pools) to `READY`'s Acquire loads.
    READY.0.store(true, Ordering::Release);
    let (layout, ..) = meta_layout().ok_or("dma: metadata layout overflows")?;
    info!(
        "dma: pools of {} x {} B and {} x {} B buffers per core (caps {} and {} MiB), metadata {} KiB per core",
        cap_chunks(SizeClass::Packet) * SizeClass::Packet.per_chunk(),
        SizeClass::Packet.size(),
        cap_chunks(SizeClass::Block) * SizeClass::Block.per_chunk(),
        SizeClass::Block.size(),
        cap_chunks(SizeClass::Packet) * 2,
        cap_chunks(SizeClass::Block) * 2,
        layout.size().div_ceil(1024),
    );
    Ok(())
}

/// On each core: allocates and builds this core's metadata block and pools, publishes them in `PerCPU`. Returns the
/// address of its `[Shared; COUNT]`, or 0 on failure.
fn setup_core(_: usize) -> u64 {
    match try_setup_core() {
        Ok(shared) => shared as u64,
        Err(message) => {
            error!("{message} (CPU {})", get_cpu_id());
            0
        }
    }
}

fn try_setup_core() -> Result<*const [Shared<'static>; SizeClass::COUNT], &'static str> {
    let me = get_cpu_id();
    let (layout, pools_offset, offsets) = meta_layout().ok_or("dma: metadata layout overflows")?;
    let order = meta_order(layout.size());
    if order > llfree::TREE_ORDER {
        return Err("dma: pool metadata exceeds the largest frame-allocator block");
    }
    let block = get_frame_allocator().allocate_order(order).ok_or("dma: out of frames for pool metadata")?;
    let base = phys_to_virt_mut::<u8>(block);
    // SAFETY: the block is ours (just allocated, never freed), mapped through the physical-memory window, page aligned
    // and at least `layout.size()` bytes (`meta_order` rounds up). Zeroing makes every atomic 0, every state `Free`,
    // every chunk entry absent, which `Shared::new` requires.
    unsafe { core::ptr::write_bytes(base, 0, layout.size()) };
    let shared_ptr = base.cast::<Shared<'static>>();
    for class in SizeClass::ALL {
        let [_, chunks, links, states] = offsets[class as usize];
        let n = cap_chunks(class) * class.per_chunk();
        // SAFETY: the offsets come from `meta_layout`, so each array is inside the block, aligned for its type, and
        // disjoint from the others; the block is zeroed and lives forever, and these arrays are only ever accessed as
        // atomics from now on.
        let (links, chunks, states) = unsafe {
            (
                core::slice::from_raw_parts(base.add(links).cast::<AtomicU32>(), n),
                core::slice::from_raw_parts(base.add(chunks).cast::<AtomicU64>(), cap_chunks(class)),
                core::slice::from_raw_parts(base.add(states).cast::<AtomicU8>(), n),
            )
        };
        let shared = Shared::new(class, links, chunks, states).map_err(|_| "dma: bad pool metadata")?;
        // SAFETY: slot `class` of the `[Shared; COUNT]` at the block's start (offset 0, 128-byte aligned); written
        // once, before any other core can see it (published by `init` after `run_on_all` returns).
        unsafe { shared_ptr.add(class as usize).write(shared) };
    }
    let pools = base.wrapping_add(pools_offset).cast::<CorePools>();
    let mut locals = [const { core::mem::MaybeUninit::<UnsafeCell<Local<'static>>>::uninit() }; SizeClass::COUNT];
    for class in SizeClass::ALL {
        let n = cap_chunks(class) * class.per_chunk();
        // SAFETY: `free` is the class's owner-only array (inside the block, aligned, disjoint, zeroed: valid `u32`s);
        // only this `Local` ever touches it. The `Shared` was initialized above and lives forever.
        let (free, shared) = unsafe {
            (
                core::slice::from_raw_parts_mut(base.add(offsets[class as usize][0]).cast::<u32>(), n),
                &*shared_ptr.add(class as usize),
            )
        };
        let mut local = Local::new(shared, free).map_err(|_| "dma: bad pool metadata")?;
        // Carve the first chunk now, so the first `alloc` on the packet path does not zero 2 MiB. Taking a buffer and
        // giving it back leaves the stack as a fresh carve would (address order); buffer states are untouched.
        let first = local.alloc(grow_chunk).map_err(|_| "dma: out of 2 MiB frames for the first pool chunk")?;
        local.free(first.index);
        locals[class as usize].write(UnsafeCell::new(local));
    }
    // SAFETY: every element was written by the loop above (`SizeClass::ALL` covers every index).
    let local = locals.map(|l| unsafe { l.assume_init() });
    // SAFETY: `pools` is inside the block (`meta_layout`), aligned for `CorePools`, and not yet used.
    unsafe {
        pools.write(CorePools {
            me,
            #[cfg(debug_assertions)]
            busy: core::cell::Cell::new(false),
            local,
            phys_offset: get_phys_offset().as_u64(),
            block,
            block_order: order,
        });
    }
    // SAFETY: `run_on_all` runs this on cores after their `per_cpu_init`.
    unsafe { get_cpu_info() }.dma.set(pools);
    Ok(shared_ptr.cast_const().cast())
}

/// Takes a fresh 2 MiB chunk from LLFree (this core's reservation) and zeroes it; its physical base, or `None` if
/// LLFree has no free huge frame.
fn grow_chunk() -> Option<u64> {
    let frame = get_frame_allocator().allocate::<Size2MiB>()?;
    let phys = frame.start_address();
    // SAFETY: the frame is ours from now on (it becomes a pool chunk, never freed), mapped writable through the
    // physical-memory window, and 2 MiB long.
    unsafe { core::ptr::write_bytes(phys_to_virt_mut::<u8>(phys), 0, Size2MiB::SIZE as usize) };
    Some(phys.as_u64())
}

/// Debug builds: moves buffer `id` from `from` to `to`, or panics naming `what` went wrong.
#[cfg(debug_assertions)]
#[track_caller]
fn track(shared: &Shared<'static>, id: BufId, from: dma_pool::State, to: dma_pool::State, what: &str) {
    if let Err(actual) = shared.transition(id.index(), from, to) {
        panic!(
            "dma: {what} of buffer {} (core {}, {:?}, index {}) found it {actual:?}, expected {from:?}",
            id.to_bits(),
            id.core(),
            id.class(),
            id.index()
        );
    }
}

/// A fixed-size DMA buffer from a per-core pool: `len()` bytes, physically contiguous, aligned to its size (so a
/// buffer of up to 4 KiB never crosses a page). Owning, not `Clone`: dropping it returns it to its owner core's pool
/// (directly on that core, lock-free from any other). Its contents are whatever its last user left (new chunks start
/// zeroed).
pub struct DmaBuf {
    virt: NonNull<u8>,
    phys: PhysAddr,
    id: BufId,
}

// SAFETY: the buffer is owned exclusively by the handle; moving it to another core moves that ownership, and dropping
// it there takes the remote path. `&DmaBuf` only gives shared views.
unsafe impl Send for DmaBuf {}
// SAFETY: as above.
unsafe impl Sync for DmaBuf {}

/// Takes a buffer of `class` from this core's pool. `Exhausted` at the cap, `OutOfMemory` if the pool must grow and
/// LLFree has no 2 MiB frame, `NotReady` before `init`. Not from interrupt handlers (module docs).
#[inline]
pub fn alloc(class: SizeClass) -> Result<DmaBuf, DmaError> {
    let pools = local().ok_or(DmaError::NotReady)?;
    let buf = pools.with_local(class, |l| l.alloc(grow_chunk)).map_err(|e| match e {
        AllocError::Exhausted => DmaError::Exhausted,
        AllocError::OutOfChunks => DmaError::OutOfMemory,
    })?;
    // `init` checked `cpus <= MAX_CORES` and the caps keep indices below `MAX_BUFFERS` (const assert in `mod.rs`).
    let id = BufId::new(pools.me, class, buf.index).expect("dma: buffer id out of range");
    #[cfg(debug_assertions)]
    if let Some(shared) = shared_of(pools.me, class) {
        track(shared, id, dma_pool::State::Free, dma_pool::State::Live, "alloc");
    }
    let phys = PhysAddr::new(buf.phys);
    let virt = NonNull::new((buf.phys + pools.phys_offset) as *mut u8).expect("dma: buffer maps to null");
    Ok(DmaBuf { virt, phys, id })
}

/// Test hook: [`ensure_carved`] on this core finds no frame for more than this many buffers (0: off), as if the pool
/// had carved only those and memory ran out (a pool never shrinks, so a test cannot bring that about).
#[cfg(test)]
pub(crate) static CARVE_LIMIT: [core::sync::atomic::AtomicUsize; MAX_CPUS] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; MAX_CPUS];

/// Makes this core's pool of `class` own at least `buffers` buffers, free or in use, taking 2 MiB frames as needed: a
/// user that then stays below `buffers` minus what the others use never finds the pool empty. `Exhausted` if the cap
/// is lower, `OutOfMemory` if LLFree has no frame, `NotReady` before `init`. Not from interrupt handlers.
#[inline]
pub fn ensure_carved(class: SizeClass, buffers: usize) -> Result<(), DmaError> {
    let pools = local().ok_or(DmaError::NotReady)?;
    #[cfg(test)]
    if (1..buffers).contains(&CARVE_LIMIT[pools.me].load(Ordering::Relaxed)) {
        return Err(DmaError::OutOfMemory);
    }
    pools.with_local(class, |l| l.ensure_carved(buffers, grow_chunk)).map_err(|e| match e {
        AllocError::Exhausted => DmaError::Exhausted,
        AllocError::OutOfChunks => DmaError::OutOfMemory,
    })
}

impl DmaBuf {
    /// Physical address of the first byte. While the handle is live, give it only to a device that **reads** the
    /// buffer; for a device that writes it, lend the buffer with [`into_raw`](Self::into_raw) and program the address
    /// that returns (module docs of `dma`: a device write under a CPU borrow is a data race).
    #[inline]
    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    /// Virtual address of the first byte (in the physical-memory window).
    #[inline]
    pub fn virt(&self) -> VirtAddr {
        VirtAddr::from_ptr(self.virt.as_ptr())
    }

    /// Bytes: the class size.
    #[inline]
    #[allow(clippy::len_without_is_empty, reason = "a buffer is never empty")]
    pub fn len(&self) -> usize {
        self.id.class().size()
    }

    /// The size class.
    #[inline]
    pub fn class(&self) -> SizeClass {
        self.id.class()
    }

    /// The core whose pool the buffer belongs to.
    #[inline]
    pub fn owner(&self) -> usize {
        self.id.core()
    }

    /// The buffer's id (owner, class, index).
    #[inline]
    pub fn id(&self) -> BufId {
        self.id
    }

    /// Physical address of byte `offset`, or `None` past the end.
    #[inline]
    pub fn phys_at(&self, offset: usize) -> Option<PhysAddr> {
        (offset < self.len()).then(|| self.phys + offset as u64)
    }

    /// The buffer's bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `len()` bytes from `virt` are this buffer's (inside its chunk, mapped, initialized: chunks are
        // zeroed when carved), alive while `self` is borrowed.
        unsafe { core::slice::from_raw_parts(self.virt.as_ptr(), self.len()) }
    }

    /// The buffer's bytes, mutable.
    #[inline]
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `as_bytes`; `&mut self` makes this the only view.
        unsafe { core::slice::from_raw_parts_mut(self.virt.as_ptr(), self.len()) }
    }

    /// Lends the buffer to a device: gives up the handle and returns the physical address to program and the id the
    /// completion should carry back to [`from_raw`](Self::from_raw). Until then the buffer is neither freed nor
    /// reachable from the CPU. (Never rebuilding it leaks the buffer, which is what a device timeout needs.)
    #[inline]
    pub fn into_raw(self) -> (PhysAddr, BufId) {
        let me = core::mem::ManuallyDrop::new(self);
        #[cfg(debug_assertions)]
        if let Some(shared) = shared_of(me.id.core(), me.id.class()) {
            track(shared, me.id, dma_pool::State::Live, dma_pool::State::Lent, "into_raw");
        }
        (me.phys, me.id)
    }

    /// Rebuilds the handle of a buffer lent with [`into_raw`](Self::into_raw), on any core. Panics if the pools are
    /// not up or `id` names no carved buffer.
    ///
    /// # Safety
    ///
    /// `id` came from `into_raw`, and this is the only `from_raw` for that `into_raw` (an id is rebuilt once, then
    /// lent again only through a new `into_raw`). The device is done with the buffer. Debug builds panic on an id that
    /// is not currently lent.
    #[inline]
    pub unsafe fn from_raw(id: BufId) -> DmaBuf {
        let Some(shared) = shared_of(id.core(), id.class()) else {
            panic!("dma: from_raw of buffer {} before init or for a core that does not exist", id.to_bits());
        };
        let Some(phys) = shared.phys_of(id.index()) else {
            panic!("dma: from_raw of buffer {} that was never carved", id.to_bits());
        };
        #[cfg(debug_assertions)]
        track(shared, id, dma_pool::State::Lent, dma_pool::State::Live, "from_raw");
        // `shared_of` succeeded, so the pools are up and this core has its `CorePools` (same window offset everywhere).
        let offset = local().map_or_else(|| get_phys_offset().as_u64(), |pools| pools.phys_offset);
        let virt = NonNull::new((phys + offset) as *mut u8).expect("dma: buffer maps to null");
        DmaBuf { virt, phys: PhysAddr::new(phys), id }
    }
}

impl Drop for DmaBuf {
    #[inline]
    fn drop(&mut self) {
        let (owner, class, index) = (self.id.core(), self.id.class(), self.id.index());
        #[cfg(debug_assertions)]
        if let Some(shared) = shared_of(owner, class) {
            track(shared, self.id, dma_pool::State::Live, dma_pool::State::Free, "drop");
        }
        match local() {
            Some(pools) if pools.me == owner => pools.with_local(class, |l| l.free(index)),
            // A `DmaBuf` exists only after `init` (READY), so the owner's shared part exists.
            _ => match shared_of(owner, class) {
                Some(shared) => shared.give_back(index),
                None => panic!("dma: a buffer was dropped before the pools exist"),
            },
        }
    }
}

impl core::fmt::Debug for DmaBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DmaBuf")
            .field("phys", &self.phys)
            .field("class", &self.class())
            .field("owner", &self.owner())
            .field("index", &self.id.index())
            .finish()
    }
}

/// A snapshot of this core's pool of one class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolStats {
    /// 2 MiB chunks carved so far.
    pub chunks: usize,
    /// Most chunks (the cap).
    pub max_chunks: usize,
    /// Buffers carved so far.
    pub carved: usize,
    /// Buffers in the owner's free stack (not counting remote frees not yet taken back).
    pub free_local: usize,
    /// Whether no remote free is waiting.
    pub remote_empty: bool,
}

/// This core's pool of `class`, or `None` before `init`. Not from interrupt handlers.
pub fn stats(class: SizeClass) -> Option<PoolStats> {
    let pools = local()?;
    Some(pools.with_local(class, |l| PoolStats {
        chunks: l.chunk_count(),
        max_chunks: l.shared().max_chunks(),
        carved: l.carved(),
        free_local: l.free_count(),
        remote_empty: l.shared().remote_is_empty(),
    }))
}

/// Takes back this core's remote frees of `class` now; returns how many (tests).
#[cfg(test)]
pub(crate) fn reclaim(class: SizeClass) -> usize {
    local().map_or(0, |pools| pools.with_local(class, |l| l.reclaim()))
}

/// Test view of a core's pools: (`CorePools` address, metadata block, its order, its `[Shared; COUNT]` address).
#[cfg(test)]
pub(super) fn core_meta(cpu: usize) -> Option<(usize, PhysAddr, usize, usize)> {
    let shared = SHARED.0.get(cpu)?.load(Ordering::Acquire);
    if shared.is_null() {
        return None;
    }
    let base = shared as usize;
    let (_, pools_offset, _) = meta_layout()?;
    // SAFETY: the `CorePools` of `cpu` sits at `pools_offset` in the block that starts with its `[Shared; COUNT]`,
    // built in `setup_core` and never freed; tests only read its read-only fields.
    let pools = unsafe { &*((base + pools_offset) as *const CorePools) };
    Some((base + pools_offset, pools.block, pools.block_order, base))
}

/// The shared part of `core`'s pool of `class` (tests).
#[cfg(test)]
pub(super) fn shared_for_tests(core: usize, class: SizeClass) -> &'static Shared<'static> {
    shared_of(core, class).expect("pools up")
}

/// Size of a metadata block's used part (tests).
#[cfg(test)]
pub(super) fn meta_bytes() -> usize {
    meta_layout().map_or(0, |(layout, ..)| layout.size())
}

/// Offsets inside a metadata block (tests): (used bytes, `CorePools` offset, per class: free, chunks, links, states).
#[cfg(test)]
pub(super) fn meta_offsets() -> Option<(usize, usize, [[usize; 4]; SizeClass::COUNT])> {
    meta_layout().map(|(layout, pools, offsets)| (layout.size(), pools, offsets))
}
