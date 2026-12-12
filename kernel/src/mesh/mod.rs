//! The ring mesh (roadmap 2.2, ADR 0005): one bounded lock-free SPSC ring (`spsc_ring::Ring`) for every ordered pair of
//! cores (src, dst), src ≠ dst, so any core can send [`Message`]s to any other without locks or shared writers.
//!
//! # Memory
//!
//! Each ring is `256 + 64 · RING_CAPACITY` bytes (two 128-byte index blocks, then one 64-byte line per slot), so the
//! mesh takes `N · (N − 1) · (256 + 64 · RING_CAPACITY)` bytes for `N` cores: ≈ 195 KiB at 4 cores, ≈ 64 MiB at 64
//! cores. A receiving core's `N − 1` inbound rings are one block from the frame allocator (LLFree, power-of-two
//! orders: 64 KiB at 4 cores, exactly 1 MiB at 64 cores, 4 MiB for 128–253 cores, 8 MiB up to 256 (`MAX_CPUS`)), not
//! from the 64 MiB heap. The
//! receiver allocates its block itself (`setup_inbound`, run on it through `run_on_all`), so LLFree's per-core
//! reservation picks memory local to that core (NUMA later).
//!
//! # Handles
//!
//! Every core owns a [`LocalMesh`]: its `N − 1` [`Producer`]s (outbound, indexed by destination) and `N − 1`
//! [`Consumer`]s (inbound, indexed by source), in one 128-byte-aligned heap allocation made by that core, reached
//! through its `PerCPU` (GS), never through an array shared between cores. A handle writes its own index and cached
//! index on every operation, so it lives in memory only its core touches. Setup (`init`, cold):
//!
//! 1. On every core: allocate the handle set and the inbound block, build the rings in place
//!    (`Ring::init_in_place`), split each one, keep the `Consumer`s and *stage* the `Producer`s in the handle set.
//! 2. On every core: move the `Producer` for each destination out of that destination's staging area into its own
//!    handle set (so each handle set is written only by its owner), then publish the handle set in `PerCPU`.
//!
//! `run_on_all`'s release/acquire handshake orders step 1 on every core before step 2 on every core.
//!
//! # Hot path
//!
//! [`send`], [`send_batch`] and [`poll`] take no lock and allocate nothing: one load of a read-only flag, one
//! GS-relative load of the handle-set pointer, then the ring operation. After a successful `send` or `send_batch` (one
//! per batch) the sender calls `reactor::doorbell`: inside a reactor pass that only marks the receiver (the pass ends
//! with one fence and one load of each marked receiver's sleep flag); elsewhere it is a full fence and one load of the
//! receiver's sleep flag (alone on its 128-byte block) at once. The doorbell IPI goes only to a receiver that announced
//! a sleep, so a sleeping receiver wakes and a running one costs no IPI. They need `&mut` access to this core's
//! handles, so the rule is: **not reentrant and not from interrupt handlers** (a handler interrupting `send` and
//! sending itself would alias the producer). `send` may be called from a `poll` callback (replies): `send` borrows only
//! the producers, `poll` only the consumers.
//!
//! `poll` marks the consumers busy in every build (one owner-only `Cell`): a nested `poll` panics in debug builds and
//! returns 0 in release builds instead of aliasing them. A `poll` callback may call `run_on`/`run_on_all`, but a core
//! waiting for a call normally runs calls to itself inline (`smp::call`), and one of them could `poll`: so while this
//! core is inside `poll` its waits do **not** serve incoming calls ([`polling_here`]); they run once `poll` has
//! returned. A call chain that comes back to the polling core (A polls → `run_on(B)` → B `run_on(A)`) therefore waits
//! until B's call times out. Debug builds also catch `send` from a handler that interrupted a `send` (`sending`).

#[cfg(test)]
mod tests;

use alloc::{alloc::Layout, vec::Vec};
use core::{
    cell::Cell,
    mem::{MaybeUninit, offset_of},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use spin::Once;
use spsc_ring::{Consumer, Producer, Ring};
use x86_64::{
    PhysAddr,
    structures::paging::{PageSize, Size4KiB},
};

use crate::{
    cpu::{
        cpu_count, get_cpu_id,
        per_cpu::{PerCPU, get_cpu_info},
        smp::call::run_on_all,
    },
    memory::{frame_allocator::get_frame_allocator, mapping::phys_to_virt_mut},
};

/// Slots per ring. A power of two (the ring's index mask).
pub const RING_CAPACITY: usize = 256;

/// One cross-core message: one cache line, so a ring slot is exactly one line. The sender is not in the message: the
/// receiver knows it from the ring the message arrived on (`poll` passes it). 2.3 (reactor) and 4.5 (commands) give
/// the fields their meaning.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Message {
    /// What the message is (an opcode of the layer using the mesh).
    pub kind: u32,
    /// Per-kind flags.
    pub flags: u32,
    /// Request ID or sequence number; a reply carries its request's tag.
    pub tag: u64,
    /// Inline payload.
    pub payload: [u64; 6],
}

impl Message {
    /// A message with a zero payload and no flags.
    pub const fn new(kind: u32, tag: u64) -> Message {
        Message { kind, flags: 0, tag, payload: [0; 6] }
    }
}

const _: () = assert!(size_of::<Message>() == 64 && align_of::<Message>() == 64);

/// The ring for one ordered pair of cores.
pub type MeshRing = Ring<Message, RING_CAPACITY>;
type Tx = Producer<'static, Message, RING_CAPACITY>;
type Rx = Consumer<'static, Message, RING_CAPACITY>;

/// Bytes of one ring: the two index blocks, then the slots, one line each (2.1 put them at offset 256).
pub const RING_BYTES: usize = 2 * spsc_ring::INDEX_ALIGN + RING_CAPACITY * size_of::<Message>();
const _: () = assert!(size_of::<MeshRing>() == RING_BYTES);
// Consecutive rings in a block stay aligned, so no ring shares a 128-byte block with its neighbour's other side.
const _: () = assert!(RING_BYTES.is_multiple_of(spsc_ring::INDEX_ALIGN) && align_of::<MeshRing>() == 128);

/// Alignment of a handle set: a 128-byte block (x86's adjacent-line prefetcher pairs lines), so no other core's data
/// shares its lines.
const HANDLES_ALIGN: usize = 128;

/// One core's view of the mesh: its handles and its inbound block. Followed in the same allocation by `[Tx; N − 1]`
/// (outbound, slot `j` ↔ destination `cpu_of(j)`), `[Rx; N − 1]` (inbound, slot `j` ↔ source `cpu_of(j)`) and the
/// staging area `[Tx; N − 1]` (the producers of this core's inbound rings, until their senders take them in `init`).
/// Written only by its own core after `init` (`next` and the debug flags); the rest is read-only.
#[repr(C, align(128))]
pub struct LocalMesh {
    /// This core's index.
    me: usize,
    /// `N`, the number of cores.
    cpus: usize,
    producers: *mut Tx,
    consumers: *mut Rx,
    staged: *mut Tx,
    /// The inbound rings, slot `j` from source `cpu_of(j)` (diagnostics and tests).
    #[cfg_attr(not(test), allow(dead_code))]
    rings: *const MeshRing,
    /// The inbound block (physical) and its LLFree order; no block when `N` is 1 (diagnostics and tests).
    #[cfg_attr(not(test), allow(dead_code))]
    block: PhysAddr,
    #[cfg_attr(not(test), allow(dead_code))]
    block_order: usize,
    /// Bytes of this allocation (header and arrays; tests).
    #[cfg_attr(not(test), allow(dead_code))]
    handles_bytes: usize,
    /// The consumer slot `poll` looks at first: the one after the last ring it took messages from.
    next: Cell<usize>,
    /// Debug builds: `send`/`send_batch` is using the producers.
    #[cfg(debug_assertions)]
    sending: Cell<bool>,
    /// `poll` is using the consumers (all builds: nested `poll` is refused, and `smp::call` does not serve calls while
    /// it is set).
    polling: Cell<bool>,
}

impl LocalMesh {
    /// The handle slot for `cpu` (destination or source), or `None` for this core and for cores that do not exist.
    #[inline(always)]
    fn slot(&self, cpu: usize) -> Option<usize> {
        if cpu == self.me || cpu >= self.cpus { None } else { Some(cpu - (cpu > self.me) as usize) }
    }

    /// The core behind handle slot `slot`.
    #[inline(always)]
    fn cpu_of(&self, slot: usize) -> usize {
        slot + (slot >= self.me) as usize
    }

    /// Debug builds: marks the producers as in use, and panics if they already were (a `send` from a handler that
    /// interrupted one on this core).
    #[inline(always)]
    fn begin_send(&self) {
        #[cfg(debug_assertions)]
        assert!(
            !self.sending.replace(true),
            "mesh::send re-entered on CPU {} (nested call or interrupt handler)",
            self.me
        );
    }

    #[inline(always)]
    fn end_send(&self) {
        #[cfg(debug_assertions)]
        self.sending.set(false);
    }

    /// Marks the consumers as in use. `false` if they already were (a nested `poll`): debug builds panic, release
    /// builds refuse.
    #[inline(always)]
    fn begin_poll(&self) -> bool {
        let nested = self.polling.replace(true);
        debug_assert!(!nested, "mesh::poll re-entered on CPU {} (nested call or interrupt handler)", self.me);
        !nested
    }

    /// Runs `f` with the producer for `slot`.
    #[inline(always)]
    fn with_producer<R>(&self, slot: usize, f: impl FnOnce(&mut Tx) -> R) -> R {
        self.begin_send();
        // SAFETY: `slot < N − 1` (from `slot()`), so it is one of the initialized producers in this core's handle set.
        // Only this core uses its handle set (`local()` reads this core's own pointer); the module's rule (no
        // interrupt handlers, no nesting; debug builds check it with `sending`) makes this the only reference to the
        // producers while `f` runs. `poll` uses only the consumers, a disjoint array.
        let result = f(unsafe { &mut *self.producers.add(slot) });
        self.end_send();
        result
    }
}

/// Layout of a handle set for `cpus` cores, and the offsets of its arrays: (layout, producers, consumers, staged).
fn handles_layout(cpus: usize) -> Option<(Layout, usize, usize, usize)> {
    let m = cpus.checked_sub(1)?;
    let array = Layout::array::<Tx>(m).ok()?.align_to(64).ok()?;
    let (layout, producers) = Layout::new::<LocalMesh>().extend(array).ok()?;
    let (layout, consumers) = layout.extend(Layout::array::<Rx>(m).ok()?.align_to(64).ok()?).ok()?;
    let (layout, staged) = layout.extend(array).ok()?;
    let layout = layout.align_to(HANDLES_ALIGN).ok()?.pad_to_align();
    Some((layout, producers, consumers, staged))
}

/// LLFree order of the inbound block of one core when there are `cpus` cores (its `cpus − 1` rings, rounded up to a
/// power-of-two number of 4 KiB frames).
pub fn block_order(cpus: usize) -> usize {
    let bytes = cpus.saturating_sub(1) * RING_BYTES;
    let frames = bytes.div_ceil(Size4KiB::SIZE as usize).max(1);
    frames.next_power_of_two().trailing_zeros() as usize
}

/// Allocates (on the calling core) a block for `rings` rings and builds them in place. Returns the block, its order
/// and the first ring.
fn alloc_rings(rings: usize) -> Result<(PhysAddr, usize, *mut MeshRing), &'static str> {
    let order = block_order(rings + 1);
    if order > llfree::TREE_ORDER {
        return Err("mesh: the inbound rings of a core exceed the largest frame-allocator block");
    }
    let block = get_frame_allocator().allocate_order(order).ok_or("mesh: out of frames for the inbound rings")?;
    let first = phys_to_virt_mut::<MeshRing>(block);
    for j in 0..rings {
        // SAFETY: the block is ours (just allocated, never freed while the mesh exists), mapped through the
        // physical-memory window, page-aligned and large enough for `rings` consecutive rings (`block_order`);
        // `RING_BYTES` is a multiple of the ring's alignment, so ring `j` is aligned.
        let place = unsafe { &mut *first.add(j).cast::<MaybeUninit<MeshRing>>() };
        MeshRing::init_in_place(place);
    }
    Ok((block, order, first))
}

/// Global mesh state, read-only after `init`; only tests and diagnostics read it (the hot path uses GS).
#[cfg_attr(not(test), allow(dead_code))]
struct Mesh {
    /// Every core's handle set, by CPU index (tests and diagnostics; the hot path uses GS).
    locals: Vec<usize>,
}

static MESH: Once<Mesh> = Once::new();

/// Set once every core holds its handle set; read on every `send`/`poll`. Alone on its line, which is never written
/// again, so it stays shared in every core's cache.
#[repr(C, align(128))]
struct ReadyFlag(AtomicBool);
static READY: ReadyFlag = ReadyFlag(AtomicBool::new(false));

/// Builds the mesh. Call once on the BSP after `smp::init` (every AP online and serving `run_on`).
pub fn init() -> Result<(), &'static str> {
    if MESH.get().is_some() {
        return Err("mesh: already initialized");
    }
    let cpus = cpu_count();
    let mut locals = alloc::vec![0usize; cpus];
    let mut took_part = 0;
    // On a failure in step 1 the handle sets and blocks of the cores that succeeded are leaked: boot fails anyway, and
    // a core that timed out may still be writing its own.
    run_on_all(setup_inbound, 0, |cpu, local| {
        locals[cpu] = local as usize;
        took_part += 1;
    })
    .map_err(|_| "mesh: a core did not run its setup")?;
    if took_part != cpus {
        return Err("mesh: not every core ran its setup");
    }
    if locals.contains(&0) {
        return Err("mesh: a core could not allocate its handles or inbound rings");
    }
    let mut ready = 0;
    let step2 = run_on_all(take_outbound, locals.as_ptr() as usize, |_, ok| ready += ok);
    if step2.is_err() || ready != cpus as u64 {
        // A core that timed out may still read `locals` later: never free it.
        core::mem::forget(locals);
        return Err(if step2.is_err() {
            "mesh: a core did not take its producers"
        } else {
            "mesh: not every core took its producers"
        });
    }
    MESH.call_once(|| Mesh { locals });
    READY.0.store(true, Ordering::Release);
    let per_core = 1usize << (block_order(cpus) + 12);
    info!(
        "mesh: {} rings of {RING_CAPACITY} x {} B; inbound block {} KiB per core ({} KiB used)",
        cpus * (cpus - 1),
        size_of::<Message>(),
        if cpus > 1 { per_core / 1024 } else { 0 },
        (cpus - 1) * RING_BYTES / 1024,
    );
    Ok(())
}

/// Step 1 on each core: allocates this core's handle set and inbound rings, splits the rings, keeps the consumers and
/// stages the producers. Returns the handle set's address, or 0 if an allocation failed.
fn setup_inbound(_: usize) -> u64 {
    match try_setup_inbound() {
        Ok(local) => local as u64,
        Err(message) => {
            error!("{message} (CPU {})", get_cpu_id());
            0
        }
    }
}

fn try_setup_inbound() -> Result<*mut LocalMesh, &'static str> {
    let me = get_cpu_id();
    let cpus = cpu_count();
    let m = cpus - 1;
    let (layout, producers, consumers, staged) = handles_layout(cpus).ok_or("mesh: handle-set layout overflows")?;
    // SAFETY: `layout` has a nonzero size (it holds a `LocalMesh`).
    let base = unsafe { alloc::alloc::alloc(layout) };
    if base.is_null() {
        return Err("mesh: out of heap for the handle set");
    }
    let (block, block_order, rings) = if m == 0 { (PhysAddr::zero(), 0, ptr::null_mut()) } else { alloc_rings(m)? };
    // SAFETY: `base` is a fresh allocation of `layout`; the offsets come from the same layout, so the arrays are inside
    // it, aligned and disjoint.
    let (producers, consumers, staged) =
        unsafe { (base.add(producers).cast::<Tx>(), base.add(consumers).cast::<Rx>(), base.add(staged).cast::<Tx>()) };
    for j in 0..m {
        // SAFETY: `alloc_rings` built `m` rings at `rings`; the block is never freed, so `'static` holds.
        let ring: &'static MeshRing = unsafe { &*rings.add(j) };
        let (tx, rx) = ring.split().ok_or("mesh: a fresh ring was already split")?;
        // SAFETY: slot `j < m` of the consumer and staging arrays, written once here.
        unsafe {
            consumers.add(j).write(rx);
            staged.add(j).write(tx);
        }
    }
    let local = base.cast::<LocalMesh>();
    // SAFETY: `base` is aligned for `LocalMesh` (the layout starts with it) and the allocation is ours.
    unsafe {
        local.write(LocalMesh {
            me,
            cpus,
            producers,
            consumers,
            staged,
            rings,
            block,
            block_order,
            handles_bytes: layout.size(),
            next: Cell::new(0),
            #[cfg(debug_assertions)]
            sending: Cell::new(false),
            polling: Cell::new(false),
        });
    }
    Ok(local)
}

/// Step 2 on each core: `arg` points at the `N` handle-set addresses from step 1. Moves the producer of every outbound
/// ring out of its receiver's staging area into this core's handle set, then publishes the handle set in `PerCPU`.
/// Returns 1.
fn take_outbound(arg: usize) -> u64 {
    let me = get_cpu_id();
    let cpus = cpu_count();
    // SAFETY: `init` passes a pointer to its `Vec` of `cpus` addresses, alive until `run_on_all` returns.
    let locals = unsafe { core::slice::from_raw_parts(arg as *const usize, cpus) };
    // SAFETY: step 1 on every core happens-before this (`run_on_all` returned to the BSP, which then posted this call
    // with a release store that this core acquired). Each handle set lives forever; its header is read-only now.
    let mine = unsafe { &*(locals[me] as *const LocalMesh) };
    for dst in (0..cpus).filter(|&d| d != me) {
        // SAFETY: as above.
        let theirs = unsafe { &*(locals[dst] as *const LocalMesh) };
        let (Some(from), Some(to)) = (theirs.slot(me), mine.slot(dst)) else { return 0 };
        // SAFETY: `theirs` staged one producer per source in step 1; the one for source `me` (slot `from`) is read
        // here exactly once (only this core is `me`, and `init` runs once), so it is moved, not duplicated. Slot `to`
        // of this core's producer array is uninitialized and written once.
        unsafe { mine.producers.add(to).write(ptr::read(theirs.staged.add(from))) };
    }
    // SAFETY: `run_on_all` runs this on cores after their `per_cpu_init` (APs serving calls, the BSP after `init`'s
    // `per_cpu_init`).
    unsafe { get_cpu_info() }.mesh.set(mine);
    1
}

/// This core's handle set, once the mesh is up.
#[inline(always)]
fn local() -> Option<&'static LocalMesh> {
    if !READY.0.load(Ordering::Acquire) {
        return None;
    }
    let local: *const LocalMesh;
    // SAFETY: `READY` is set only after `mesh::init`, which runs after `smp::init`: every core then ran `per_cpu_init`
    // (GS points at its `PerCPU`, `repr(C)`) and stored its handle-set pointer at this offset (step 2, on that core).
    unsafe {
        core::arch::asm!(
            "mov {p}, qword ptr gs:[{offset}]",
            p = out(reg) local,
            offset = const offset_of!(PerCPU, mesh),
            options(nostack, preserves_flags, readonly),
        );
    }
    debug_assert!(!local.is_null(), "mesh ready but this core has no handle set");
    // SAFETY: the handle set lives forever; shared access is fine (its mutable parts are `Cell`s and the arrays behind
    // raw pointers).
    unsafe { local.as_ref() }
}

/// Why [`send`] refused a message; each variant hands the message back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The ring to the destination is full (try again after it polled).
    Full(Message),
    /// The destination is this core or does not exist.
    NoSuchCore(Message),
    /// The mesh is not set up yet (before `mesh::init`).
    NotReady(Message),
}

impl SendError {
    /// The refused message.
    pub fn into_inner(self) -> Message {
        match self {
            SendError::Full(msg) | SendError::NoSuchCore(msg) | SendError::NotReady(msg) => msg,
        }
    }
}

/// Why [`send_batch`] sent nothing because of the destination (a full ring is `Ok(0)`, not an error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchError {
    /// The destination is this core or does not exist.
    NoSuchCore,
    /// The mesh is not set up yet (before `mesh::init`).
    NotReady,
}

/// Sends `msg` to core `dst`, or hands it back in the error. Not reentrant, not from interrupt handlers (module docs).
#[inline]
pub fn send(dst: usize, msg: Message) -> Result<(), SendError> {
    let Some(mesh) = local() else { return Err(SendError::NotReady(msg)) };
    let Some(slot) = mesh.slot(dst) else { return Err(SendError::NoSuchCore(msg)) };
    mesh.with_producer(slot, |tx| tx.try_push(msg)).map_err(SendError::Full)?;
    // After the push (its Release store of `tail`): the receiver's sleep re-check sees the message, or the doorbell
    // check (now, or at the end of this reactor pass) sees the receiver's sleep flag (`exec::SleepFlag`).
    crate::reactor::doorbell(dst);
    Ok(())
}

/// Sends as many messages from the front of `msgs` to `dst` as fit, published at once; returns how many (`Ok(0)` if
/// the ring is full or `msgs` is empty).
#[inline]
pub fn send_batch(dst: usize, msgs: &[Message]) -> Result<usize, BatchError> {
    let Some(mesh) = local() else { return Err(BatchError::NotReady) };
    let Some(slot) = mesh.slot(dst) else { return Err(BatchError::NoSuchCore) };
    let sent = mesh.with_producer(slot, |tx| tx.push_slice(msgs));
    if sent > 0 {
        // One doorbell check per batch (see `send`).
        crate::reactor::doorbell(dst);
    }
    Ok(sent)
}

/// Whether a message that [`poll_limited`] with the same `limit` would take is waiting: for each inbound ring, one
/// Acquire load of its `tail` (`N − 1` lines), and `limit(source, waiting)` for the non-empty ones. A snapshot, for the
/// reactor's re-check before it sleeps (after its sleep flag's fence). `true` while this core is inside a poll (its
/// consumers are borrowed), `false` before the mesh is up.
pub(crate) fn has_pending(mut limit: impl FnMut(usize, usize) -> usize) -> bool {
    let Some(mesh) = local() else { return false };
    if mesh.polling.get() {
        return true;
    }
    (0..mesh.cpus - 1).any(|slot| {
        // SAFETY: `slot < N − 1`: one of this core's initialized consumers. Not inside `poll` (checked above), and
        // only this core uses its handle set, so no `&mut` to the consumers exists; `len` only reads.
        let waiting = unsafe { &*mesh.consumers.add(slot) }.len();
        waiting != 0 && limit(mesh.cpu_of(slot), waiting) != 0
    })
}

/// Free slots in this core's ring to `dst`, for a caller about to send up to `wanted` messages (`Producer::free`:
/// loads the receiver's index only if the cached count is below `wanted`). `None` for this core, a core that does
/// not exist, or before the mesh is up.
#[inline]
pub(crate) fn room_to(dst: usize, wanted: usize) -> Option<usize> {
    let mesh = local()?;
    let slot = mesh.slot(dst)?;
    Some(mesh.with_producer(slot, |tx| tx.free(wanted)))
}

/// Whether this core is inside [`poll`] (its callback is running). `smp::call` does not serve incoming calls while
/// this is set, so a call can never nest a `poll` (module docs). `false` before the mesh is up.
#[inline]
pub(crate) fn polling_here() -> bool {
    local().is_some_and(|mesh| mesh.polling.get())
}

/// Takes up to `max` messages from this core's inbound rings and passes each to `f(source, message)`; returns how
/// many. Round-robin: starts at the ring after the last one it took messages from, takes a batch from each non-empty
/// ring (one index publish per ring) until `max`, so a busy source cannot starve the others: every ring with messages
/// is served within `N − 1` calls. `f` may `send` (e.g. replies) but not `poll` (a nested `poll` panics in debug
/// builds and returns 0 in release builds); if `f` calls `run_on`, this core serves no calls until `poll` returns.
#[inline]
pub fn poll(max: usize, f: impl FnMut(usize, Message)) -> usize {
    poll_limited(max, |_, waiting| waiting, f)
}

/// [`poll`], taking at most `limit(source, waiting)` messages from each non-empty inbound ring (`waiting`: how many it
/// holds, at least 1, capped at what this call may still take); 0 skips the ring (it stays first in line for the next
/// call). `limit` runs before the ring's batch, so it sees the effects of `f` on the batches before it. The reactor
/// uses it to read a source only while it can reply to it.
#[inline]
pub(crate) fn poll_limited(
    max: usize,
    mut limit: impl FnMut(usize, usize) -> usize,
    mut f: impl FnMut(usize, Message),
) -> usize {
    let Some(mesh) = local() else { return 0 };
    let m = mesh.cpus - 1;
    if m == 0 || max == 0 {
        return 0;
    }
    if !mesh.begin_poll() {
        return 0;
    }
    let mut slot = mesh.next.get();
    let mut total = 0;
    for _ in 0..m {
        let src = mesh.cpu_of(slot);
        // SAFETY: `slot < m`: one of this core's initialized consumers. Same rule as `with_producer`: only this core,
        // no nesting (`polling`), so this is the only reference; `f` may `send`, which uses the disjoint producers.
        let rx = unsafe { &mut *mesh.consumers.add(slot) };
        let wanted = max - total;
        let waiting = rx.available(wanted).min(wanted);
        // `consume` of at most `waiting` loads nothing more.
        let taken = if waiting == 0 { 0 } else { rx.consume(limit(src, waiting).min(waiting), |msg| f(src, msg)) };
        slot += 1;
        if slot == m {
            slot = 0;
        }
        if taken != 0 {
            total += taken;
            mesh.next.set(slot);
            if total == max {
                break;
            }
        }
    }
    mesh.polling.set(false);
    total
}
