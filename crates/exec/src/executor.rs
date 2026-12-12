//! The task table, the ready queue and the poll loop of one executor.
//!
//! # Slots
//!
//! `TASKS` slots, each a header (generation, state, vtable, queue link) and `SLOT` bytes of storage aligned to
//! [`MAX_ALIGN`], in two arrays (headers together, so queue walks stay in a few lines). A spawned future is written
//! into a free slot's storage and never moves until it is dropped there (the executor is pinned). Free slots form a
//! LIFO list (the most recently freed slot is warm in the cache), ready ones a FIFO list, both through the headers'
//! `next` link: a slot is on at most one list (free, or queued), so one link suffices.
//!
//! # States
//!
//! `Free` (on the free list) → spawn → `Queued` → popped → `Running` → poll returns:
//! - `Ready`: the generation is bumped (every waker of the task is now stale), the future dropped in place, the slot
//!   freed (or retired at `MAX_GENERATION`);
//! - `Pending` and not woken during the poll: `Idle` (a wake queues it);
//! - `Pending` and woken during the poll (`RunningWoken`): `Queued` again, at the tail: polled once more, later.
//!
//! A wake of a `Queued` or `RunningWoken` task does nothing (never queued twice); a wake with an older generation does
//! nothing (stale waker).

use core::{
    cell::{Cell, UnsafeCell},
    future::Future,
    marker::{PhantomData, PhantomPinned},
    mem::MaybeUninit,
    pin::Pin,
    ptr,
    task::{Context, Poll, Waker},
};

use crate::{
    inbox::Inbox,
    waker::{MAX_CORES, MAX_GENERATION, ROOT_INDEX, Runtime, waker},
};

/// Largest alignment a spawned future may need (one cache line).
pub const MAX_ALIGN: usize = 64;

/// "No slot" in a `next` link or a list head.
const NONE: u16 = u16::MAX;

/// Why [`Executor::spawn`] refused a future; each variant hands it back.
#[derive(Debug, PartialEq, Eq)]
pub enum SpawnError<F> {
    /// Every slot holds a task: try again after one completed.
    Full(F),
    /// The future is larger than a slot or needs more than [`MAX_ALIGN`] alignment: it never fits (a caller bug, or
    /// box it on a cold path).
    TooBig(F),
}

impl<F> SpawnError<F> {
    /// The refused future.
    pub fn into_inner(self) -> F {
        match self {
            SpawnError::Full(f) | SpawnError::TooBig(f) => f,
        }
    }
}

/// A spawned task: its slot and generation (a later task in the same slot has a larger generation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskId {
    pub index: usize,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// On the free list (or being dropped: generation already bumped, not yet on the list).
    Free,
    /// Pending, not queued: a wake queues it.
    Idle,
    /// On the ready queue.
    Queued,
    /// Being polled.
    Running,
    /// Being polled, and woken meanwhile: queued again when the poll returns.
    RunningWoken,
    /// Its generation reached `MAX_GENERATION`: never used again.
    Retired,
}

/// Type-erased operations on the future in a slot.
struct TaskVTable {
    /// Polls the `F` at the pointer.
    poll: unsafe fn(*mut u8, &mut Context<'_>) -> Poll<()>,
    /// Drops the `F` at the pointer in place.
    drop: unsafe fn(*mut u8),
}

struct VTableOf<F>(PhantomData<F>);

impl<F: Future<Output = ()>> VTableOf<F> {
    const VTABLE: TaskVTable = TaskVTable { poll: Self::poll, drop: Self::drop };

    /// # Safety
    ///
    /// `ptr` points at a live, pinned `F` (a slot's storage, never moved while the task lives), and nothing else
    /// accesses it during the call.
    unsafe fn poll(ptr: *mut u8, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: forwarded from the caller; the slot's storage is never moved while the future lives (pinned
        // executor), so `Pin::new_unchecked` is sound.
        unsafe { Pin::new_unchecked(&mut *ptr.cast::<F>()).poll(cx) }
    }

    /// # Safety
    ///
    /// `ptr` points at a live `F` that is never used again.
    unsafe fn drop(ptr: *mut u8) {
        // SAFETY: forwarded from the caller.
        unsafe { ptr::drop_in_place(ptr.cast::<F>()) }
    }
}

struct Header {
    generation: Cell<u64>,
    state: Cell<State>,
    next: Cell<u16>,
    vtable: Cell<Option<&'static TaskVTable>>,
}

impl Header {
    const fn new(next: u16) -> Header {
        Header {
            generation: Cell::new(1),
            state: Cell::new(State::Free),
            next: Cell::new(next),
            vtable: Cell::new(None),
        }
    }
}

/// Marker: `!Send + !Sync` (a raw pointer), and `R` only as a type (a fn pointer: no drop or variance effects).
type NotSendSync<R> = (*const (), fn() -> R);

/// `SLOT` bytes for one future, aligned to `MAX_ALIGN`.
#[repr(C, align(64))]
struct Storage<const SLOT: usize>(UnsafeCell<MaybeUninit<[u8; SLOT]>>);

const _: () = assert!(align_of::<Storage<1>>() == MAX_ALIGN);

/// A fixed-capacity, allocation-free executor for one core (module and crate docs). `TASKS` slots of `SLOT` bytes;
/// `R` delivers wakes. `!Send`, `!Sync` and `!Unpin`: it stays on its core and, once a task was spawned, in place.
///
/// ```
/// struct Rt;
/// impl exec::Runtime for Rt {
///     fn current_core() -> usize { 0 }
///     fn wake_local(_: usize, _: u64) {}
///     fn wake_remote(_: usize, _: usize, _: u64) {}
/// }
/// let exec = Box::pin(exec::Executor::<Rt, 4, 64>::new(0));
/// assert!(exec.as_ref().spawn(async {}).is_ok());
/// assert_eq!(exec.as_ref().run_ready(8), 1);
/// assert_eq!(exec.live(), 0);
/// ```
///
/// ```compile_fail
/// # struct Rt;
/// # impl exec::Runtime for Rt {
/// #     fn current_core() -> usize { 0 }
/// #     fn wake_local(_: usize, _: u64) {}
/// #     fn wake_remote(_: usize, _: usize, _: u64) {}
/// # }
/// fn send<T: Send>() {}
/// send::<exec::Executor<Rt, 4, 64>>();
/// ```
///
/// ```compile_fail
/// # struct Rt;
/// # impl exec::Runtime for Rt {
/// #     fn current_core() -> usize { 0 }
/// #     fn wake_local(_: usize, _: u64) {}
/// #     fn wake_remote(_: usize, _: usize, _: u64) {}
/// # }
/// fn sync<T: Sync>() {}
/// sync::<exec::Executor<Rt, 4, 64>>();
/// ```
///
/// ```compile_fail
/// # struct Rt;
/// # impl exec::Runtime for Rt {
/// #     fn current_core() -> usize { 0 }
/// #     fn wake_local(_: usize, _: u64) {}
/// #     fn wake_remote(_: usize, _: usize, _: u64) {}
/// # }
/// fn unpin<T: Unpin>() {}
/// unpin::<exec::Executor<Rt, 4, 64>>();
/// ```
#[repr(C)]
pub struct Executor<R: Runtime, const TASKS: usize, const SLOT: usize> {
    /// First: its `summary` is written by other cores and starts on a 128-byte block of its own.
    inbox: Inbox<TASKS>,
    core: usize,
    ready_head: Cell<u16>,
    ready_tail: Cell<u16>,
    free_head: Cell<u16>,
    /// Tasks spawned and not completed.
    live: Cell<usize>,
    /// Inside `run_ready` (a nested call is refused).
    running: Cell<bool>,
    /// The `block_on` root future was woken (locally, or drained from the inbox).
    root_woken: Cell<bool>,
    headers: [Header; TASKS],
    storage: [Storage<SLOT>; TASKS],
    /// `!Unpin`: the futures are pinned inside.
    _pinned: PhantomPinned,
    /// `!Send + !Sync` (futures need not be `Send`, and the `Cell`s are owner-only), and `R` only as a type.
    _marker: PhantomData<NotSendSync<R>>,
}

impl<R: Runtime, const TASKS: usize, const SLOT: usize> Executor<R, TASKS, SLOT> {
    const CHECK: () = {
        assert!(TASKS > 0 && TASKS <= crate::inbox::MAX_TASKS, "TASKS must be in 1..=MAX_TASKS");
        assert!(TASKS < NONE as usize && TASKS <= ROOT_INDEX, "task indices must fit the waker and the links");
    };

    /// An executor for core `core` with every slot free. By value: fine for small tables; large ones are built in
    /// place with [`init_in_place`](Self::init_in_place).
    ///
    /// # Panics
    ///
    /// If `core >= MAX_CORES` (a waker could not name it).
    pub fn new(core: usize) -> Self {
        let mut place = MaybeUninit::uninit();
        Self::init_in_place(&mut place, core);
        // SAFETY: `init_in_place` initialized every field except the slot storage, which is `MaybeUninit`.
        unsafe { place.assume_init() }
    }

    /// Initializes an executor for core `core` in `place`, without building it on the stack (only the headers and
    /// the inbox are written; slot storage stays uninitialized). The caller then treats `place` as initialized and
    /// must not move it once a task was spawned (methods take `Pin<&Self>`).
    ///
    /// # Panics
    ///
    /// If `core >= MAX_CORES`.
    pub fn init_in_place(place: &mut MaybeUninit<Self>, core: usize) {
        let () = Self::CHECK;
        assert!(core < MAX_CORES, "core {core} does not fit a waker (MAX_CORES {MAX_CORES})");
        let p = place.as_mut_ptr();
        // SAFETY: `p` is valid for writes of `Self` (from `place`); each field is written once through a raw pointer
        // to it (the inbox through a `MaybeUninit` view of its own field), without creating references to
        // uninitialized data. `storage` is `MaybeUninit` and needs no init.
        unsafe {
            Inbox::init_in_place(&mut *ptr::addr_of_mut!((*p).inbox).cast::<MaybeUninit<Inbox<TASKS>>>());
            ptr::addr_of_mut!((*p).core).write(core);
            ptr::addr_of_mut!((*p).ready_head).write(Cell::new(NONE));
            ptr::addr_of_mut!((*p).ready_tail).write(Cell::new(NONE));
            ptr::addr_of_mut!((*p).free_head).write(Cell::new(0));
            ptr::addr_of_mut!((*p).live).write(Cell::new(0));
            ptr::addr_of_mut!((*p).running).write(Cell::new(false));
            ptr::addr_of_mut!((*p).root_woken).write(Cell::new(false));
            ptr::addr_of_mut!((*p)._pinned).write(PhantomPinned);
            ptr::addr_of_mut!((*p)._marker).write(PhantomData);
            let headers = ptr::addr_of_mut!((*p).headers).cast::<Header>();
            for i in 0..TASKS {
                let next = if i + 1 < TASKS { (i + 1) as u16 } else { NONE };
                headers.add(i).write(Header::new(next));
            }
        }
    }

    /// The core this executor belongs to.
    pub fn core(&self) -> usize {
        self.core
    }

    /// The inbox other cores wake tasks through (`Sync`: share it with them).
    pub fn inbox(&self) -> &Inbox<TASKS> {
        &self.inbox
    }

    /// Slots in the table.
    pub const fn capacity(&self) -> usize {
        TASKS
    }

    /// Tasks spawned and not completed yet.
    pub fn live(&self) -> usize {
        self.live.get()
    }

    /// Whether `id` is still running (spawned, not completed; its slot not reused).
    pub fn is_live(&self, id: TaskId) -> bool {
        self.headers.get(id.index).is_some_and(|h| {
            h.generation.get() == id.generation && !matches!(h.state.get(), State::Free | State::Retired)
        })
    }

    /// Whether there is work: a queued task, a pending remote wake or a root wake. After
    /// [`SleepFlag::announce`](crate::SleepFlag::announce) this is the executor's part of the re-check.
    #[inline]
    pub fn has_work(&self) -> bool {
        self.ready_head.get() != NONE || self.root_woken.get() || !self.inbox.is_empty()
    }

    /// Whether this core is inside [`run_ready`](Self::run_ready) (a task is being polled).
    pub fn is_running(&self) -> bool {
        self.running.get()
    }

    /// Spawns `future` into a free slot and queues it; returns its id, or hands it back if no slot is free or it does
    /// not fit a slot. No allocation. May be called from inside a task's poll.
    pub fn spawn<F: Future<Output = ()> + 'static>(self: Pin<&Self>, future: F) -> Result<TaskId, SpawnError<F>> {
        if size_of::<F>() > SLOT || align_of::<F>() > MAX_ALIGN {
            return Err(SpawnError::TooBig(future));
        }
        let index = self.free_head.get();
        if index == NONE {
            return Err(SpawnError::Full(future));
        }
        let i = usize::from(index);
        let header = &self.headers[i];
        self.free_head.set(header.next.get());
        // SAFETY: slot `i` was free, so its storage holds no live future and nothing references it; it is large and
        // aligned enough for `F` (checked above; the storage is `MAX_ALIGN`-aligned). It lives as long as the pinned
        // executor, and the future stays there until it is dropped in place, so it is never moved.
        unsafe { self.storage[i].0.get().cast::<F>().write(future) };
        header.vtable.set(Some(&VTableOf::<F>::VTABLE));
        self.live.set(self.live.get() + 1);
        self.enqueue(index);
        Ok(TaskId { index: i, generation: header.generation.get() })
    }

    /// Delivers a wake on the owner core (what [`Runtime::wake_local`] calls): queues task `index` if `generation` is
    /// its current one and it is idle; marks it to be polled again if it is running. `ROOT_INDEX` wakes the
    /// `block_on` root. Anything else is a no-op. No atomics.
    #[inline]
    pub fn wake_local(&self, index: usize, generation: u64) {
        if index == ROOT_INDEX {
            self.root_woken.set(true);
            return;
        }
        let Some(header) = self.headers.get(index) else { return };
        if header.generation.get() != generation {
            return;
        }
        match header.state.get() {
            State::Idle => self.enqueue(index as u16),
            State::Running => header.state.set(State::RunningWoken),
            State::Free | State::Queued | State::RunningWoken | State::Retired => {}
        }
    }

    /// Moves every remote wake from the inbox to the ready queue (in task-index order). Returns how many it took.
    #[inline]
    pub fn drain_inbox(&self) -> usize {
        self.inbox.drain(|index, generation| self.wake_local(index, generation), || self.root_woken.set(true))
    }

    /// The waker of the `block_on` root future of this executor (not a slot: [`take_root_wake`] reports its wakes).
    ///
    /// [`take_root_wake`]: Self::take_root_wake
    pub fn root_waker(&self) -> Waker {
        waker::<R>(self.core, ROOT_INDEX, 0)
    }

    /// Whether the root future was woken since the last call (checks the inbox too); clears it.
    #[inline]
    pub fn take_root_wake(&self) -> bool {
        self.drain_inbox();
        self.root_woken.replace(false)
    }

    /// Drains the inbox, then polls up to `budget` queued tasks in FIFO order (a task woken during its own poll goes
    /// to the tail, so it runs again within this call only if the budget reaches it). Returns how many polls ran.
    /// A nested call (from inside a task's poll) is refused: it returns 0 (debug builds panic).
    pub fn run_ready(self: Pin<&Self>, budget: usize) -> usize {
        if self.running.replace(true) {
            debug_assert!(false, "Executor::run_ready re-entered on core {} (from inside a task's poll)", self.core);
            return 0;
        }
        self.drain_inbox();
        let mut polled = 0;
        while polled < budget {
            let Some(index) = self.dequeue() else { break };
            self.poll_slot(usize::from(index));
            polled += 1;
        }
        self.running.set(false);
        polled
    }

    fn poll_slot(self: Pin<&Self>, i: usize) {
        let header = &self.headers[i];
        debug_assert_eq!(header.state.get(), State::Queued);
        header.state.set(State::Running);
        let Some(vtable) = header.vtable.get() else {
            // Unreachable: a queued slot always holds a future. Leave it idle rather than poll nothing.
            header.state.set(State::Idle);
            return;
        };
        let generation = header.generation.get();
        let waker = waker::<R>(self.core, i, generation);
        let mut cx = Context::from_waker(&waker);
        let future = self.storage[i].0.get().cast::<u8>();
        // SAFETY: the slot is `Running`, so it holds a live future of the type `vtable` was made for (`spawn`), pinned
        // in the executor's storage. Nothing else accesses it during the poll: `run_ready` is not reentrant, and
        // wakes, spawns and drains only touch headers (`Cell`s) and other slots' storage.
        let done = unsafe { (vtable.poll)(future, &mut cx) }.is_ready();
        if done {
            self.complete(i, vtable);
        } else if header.state.get() == State::RunningWoken {
            self.enqueue(i as u16);
        } else {
            header.state.set(State::Idle);
        }
    }

    /// Ends task `i`: makes its wakers stale, drops its future in place, frees (or retires) the slot.
    fn complete(&self, i: usize, vtable: &'static TaskVTable) {
        let header = &self.headers[i];
        let generation = header.generation.get() + 1;
        header.generation.set(generation);
        // Not on any list yet: a wake during the drop sees `Free` (and a stale generation) and does nothing, and a
        // spawn during the drop can't take this slot while its storage is still in use.
        header.state.set(State::Free);
        header.vtable.set(None);
        // SAFETY: the future in slot `i` is live (it just returned `Ready`, or the executor is being dropped) and is
        // never used again; nothing else references it.
        unsafe { (vtable.drop)(self.storage[i].0.get().cast::<u8>()) };
        self.live.set(self.live.get() - 1);
        if generation >= MAX_GENERATION {
            header.state.set(State::Retired);
        } else {
            header.next.set(self.free_head.get());
            self.free_head.set(i as u16);
        }
    }

    fn enqueue(&self, index: u16) {
        let header = &self.headers[usize::from(index)];
        header.state.set(State::Queued);
        header.next.set(NONE);
        match self.ready_tail.replace(index) {
            NONE => self.ready_head.set(index),
            tail => self.headers[usize::from(tail)].next.set(index),
        }
    }

    fn dequeue(&self) -> Option<u16> {
        let index = self.ready_head.get();
        if index == NONE {
            return None;
        }
        let next = self.headers[usize::from(index)].next.get();
        self.ready_head.set(next);
        if next == NONE {
            self.ready_tail.set(NONE);
        }
        Some(index)
    }

    /// Drops every task that has not completed (in slot order; their wakers become stale), including tasks that the
    /// dropped futures spawn, until none is left; returns how many it dropped. Through a shared reference, so a
    /// future's `Drop` may wake or spawn through the [`Runtime`] (which reaches this executor by a shared reference
    /// too). Call it before the executor is dropped if any task may still be pending. The executor stays usable.
    ///
    /// A call from inside a task's poll is refused: it returns 0 (debug builds panic).
    pub fn shutdown(self: Pin<&Self>) -> usize {
        if self.running.get() {
            debug_assert!(false, "Executor::shutdown from inside a task's poll on core {}", self.core);
            return 0;
        }
        self.drop_pending()
    }

    fn drop_pending(&self) -> usize {
        // A dropped future may spawn another one, so repeat until a pass finds none (each pass drops at least one
        // future, and a future that spawns from every `Drop` would never end anyway).
        let mut total = 0;
        loop {
            self.ready_head.set(NONE);
            self.ready_tail.set(NONE);
            let mut dropped = 0;
            for i in 0..TASKS {
                let header = &self.headers[i];
                if matches!(header.state.get(), State::Idle | State::Queued)
                    && let Some(vtable) = header.vtable.get()
                {
                    self.complete(i, vtable);
                    dropped += 1;
                }
            }
            if dropped == 0 {
                return total;
            }
            total += dropped;
        }
    }

    /// Test hook: sets slot `index`'s generation, so the retirement at `MAX_GENERATION` can be reached. Only for a
    /// free slot.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn set_generation_for_test(&self, index: usize, generation: u64) {
        let header = &self.headers[index];
        assert_eq!(header.state.get(), State::Free, "only a free slot's generation can be set");
        assert!((1..=MAX_GENERATION).contains(&generation));
        header.generation.set(generation);
    }
}

impl<R: Runtime, const TASKS: usize, const SLOT: usize> Drop for Executor<R, TASKS, SLOT> {
    /// Drops the tasks still pending, like [`shutdown`](Executor::shutdown). Call `shutdown` first if any may be
    /// pending: `drop` holds `&mut self`, so a dropped future must not reach this executor again (wake or spawn
    /// through the [`Runtime`]); that would alias the unique reference.
    fn drop(&mut self) {
        self.drop_pending();
    }
}
