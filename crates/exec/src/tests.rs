//! Single-threaded unit tests, cross-thread wake tests and the proptest model checks. Run under miri too (`cargo miri
//! test -p exec`); proptest is skipped there (too slow, and it persists failures to files, which miri's isolation
//! forbids).
//!
//! [`TestRt`] is the test `Runtime`: the calling thread's core index and executor are thread-locals; every registered
//! executor's inbox and sleep flag are in a global table (a `Mutex`, held during a remote wake, so an executor can't
//! go away while another thread wakes it). A thread with no core registered is "another core" for every executor.

extern crate std;

use std::{
    boxed::Box,
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    thread,
    vec::Vec,
};

use crate::{
    Executor, Inbox, MAX_CORES, MAX_GENERATION, ROOT_INDEX, Runtime, SleepFlag, SpawnError, TaskId, TimerHeap, decode,
    waker,
};

// ---------------------------------------------------------------------------------------------------------------------
// Test runtime

pub(crate) struct TestRt;

type WakeFn = unsafe fn(*const (), usize, u64);

std::thread_local! {
    static CORE: Cell<usize> = const { Cell::new(usize::MAX) };
    static LOCAL: Cell<Option<(*const (), WakeFn)>> = const { Cell::new(None) };
}

struct Remote {
    inbox: *const (),
    wake: WakeFn,
    flag: *const SleepFlag,
    doorbells: *const AtomicUsize,
}

// SAFETY: the pointers name an executor's inbox (`Sync`), a `SleepFlag` (`Sync`) and an `AtomicUsize`, which stay alive
// while registered (the `Core` that owns them unregisters before dropping them, under the same lock).
unsafe impl Send for Remote {}

static REMOTES: Mutex<[Option<Remote>; MAX_CORES]> = Mutex::new([const { None }; MAX_CORES]);

/// # Safety
/// `p` points at a live `Executor<TestRt, T, S>` of the calling thread.
unsafe fn wake_executor<const T: usize, const S: usize>(p: *const (), index: usize, generation: u64) {
    // SAFETY: forwarded from the caller.
    unsafe { &*p.cast::<Executor<TestRt, T, S>>() }.wake_local(index, generation);
}

/// # Safety
/// `p` points at a live `Inbox<T>`.
unsafe fn wake_inbox<const T: usize>(p: *const (), index: usize, generation: u64) {
    // SAFETY: forwarded from the caller.
    unsafe { &*p.cast::<Inbox<T>>() }.wake(index, generation);
}

impl Runtime for TestRt {
    fn current_core() -> usize {
        CORE.get()
    }

    fn wake_local(index: usize, generation: u64) {
        if let Some((p, wake)) = LOCAL.get() {
            // SAFETY: `LOCAL` is set by `Core::new` on this thread to its executor and cleared before it is dropped.
            unsafe { wake(p, index, generation) };
        }
    }

    fn wake_remote(core: usize, index: usize, generation: u64) {
        let remotes = REMOTES.lock().unwrap();
        if let Some(remote) = &remotes[core] {
            // SAFETY: registered entries point at live objects while the lock is held (`Remote`'s `Send` impl).
            unsafe {
                (remote.wake)(remote.inbox, index, generation);
                if (*remote.flag).needs_doorbell() {
                    (*remote.doorbells).fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

type Exec<const T: usize, const S: usize> = Executor<TestRt, T, S>;

/// An executor registered as the calling thread's core. Its parts are raw `Box` allocations, freed in `drop`: other
/// threads reach them through `REMOTES`, and moving a `Box` would invalidate those pointers under Stacked/Tree
/// Borrows (a move retags the whole allocation, including the non-`UnsafeCell` padding).
pub(crate) struct Core<const T: usize, const S: usize> {
    id: usize,
    exec: *const Exec<T, S>,
    flag: *const SleepFlag,
    doorbells: *const AtomicUsize,
}

impl<const T: usize, const S: usize> Core<T, S> {
    pub(crate) fn new() -> Self {
        let mut remotes = REMOTES.lock().unwrap();
        let id = remotes.iter().position(Option::is_none).expect("more than MAX_CORES test executors at once");
        let exec: *const Exec<T, S> = Box::into_raw(Box::new(Exec::<T, S>::new(id)));
        let flag: *const SleepFlag = Box::into_raw(Box::new(SleepFlag::new()));
        let doorbells: *const AtomicUsize = Box::into_raw(Box::new(AtomicUsize::new(0)));
        // SAFETY: `exec` was just allocated and lives until `drop`.
        let inbox = unsafe { (*exec).inbox() } as *const Inbox<T>;
        remotes[id] = Some(Remote { inbox: inbox.cast(), wake: wake_inbox::<T>, flag, doorbells });
        CORE.set(id);
        LOCAL.set(Some((exec.cast(), wake_executor::<T, S>)));
        Core { id, exec, flag, doorbells }
    }

    pub(crate) fn exec(&self) -> Pin<&Exec<T, S>> {
        // SAFETY: allocated in `new`, freed only in `drop` and never moved: pinned.
        unsafe { Pin::new_unchecked(&*self.exec) }
    }

    pub(crate) fn flag(&self) -> &SleepFlag {
        // SAFETY: allocated in `new`, freed only in `drop`.
        unsafe { &*self.flag }
    }

    pub(crate) fn doorbells(&self) -> usize {
        // SAFETY: as in `flag`.
        unsafe { &*self.doorbells }.load(Ordering::Relaxed)
    }
}

impl<const T: usize, const S: usize> Drop for Core<T, S> {
    fn drop(&mut self) {
        REMOTES.lock().unwrap()[self.id] = None;
        // Pending tasks are dropped through a shared reference (`LOCAL` still set, so their `Drop` may wake or spawn);
        // the executor's own `Drop` then finds none. Not while unwinding from a panic inside a poll (`shutdown` would
        // refuse, and panic again).
        if !thread::panicking() {
            self.exec().shutdown();
        }
        // SAFETY: allocated with `Box::into_raw` in `new`; unregistered above, so no other thread reaches them.
        unsafe {
            drop(Box::from_raw(self.exec.cast_mut()));
            drop(Box::from_raw(self.flag.cast_mut()));
            drop(Box::from_raw(self.doorbells.cast_mut()));
        }
    }
}

/// Clears this thread's `LOCAL` after the executor is gone (a `Core` field drops after `Core::drop`).
fn forget_local() {
    LOCAL.set(None);
    CORE.set(usize::MAX);
}

// ---------------------------------------------------------------------------------------------------------------------
// Probe futures

/// What a probe does on each poll.
#[derive(Clone, Copy, Debug)]
struct Behaviour {
    /// Completes on poll number `polls` (1 = the first poll).
    polls: usize,
    /// Wakes itself (twice) during each poll that does not complete.
    self_wake: bool,
}

/// Logs each poll (its id) and keeps the latest waker; completes per its behaviour; counts its drop.
struct Probe {
    id: usize,
    behaviour: Behaviour,
    polled: usize,
    log: Rc<RefCell<Vec<usize>>>,
    drops: Rc<Cell<usize>>,
    waker: Rc<RefCell<Option<Waker>>>,
}

impl Future for Probe {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.polled += 1;
        self.log.borrow_mut().push(self.id);
        *self.waker.borrow_mut() = Some(cx.waker().clone());
        if self.polled >= self.behaviour.polls {
            return Poll::Ready(());
        }
        if self.behaviour.self_wake {
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

struct Probes {
    log: Rc<RefCell<Vec<usize>>>,
    drops: Rc<Cell<usize>>,
    wakers: Vec<Rc<RefCell<Option<Waker>>>>,
}

impl Probes {
    fn new() -> Probes {
        Probes { log: Rc::default(), drops: Rc::default(), wakers: Vec::new() }
    }

    fn probe(&mut self, polls: usize, self_wake: bool) -> Probe {
        let waker = Rc::new(RefCell::new(None));
        self.wakers.push(waker.clone());
        Probe {
            id: self.wakers.len() - 1,
            behaviour: Behaviour { polls, self_wake },
            polled: 0,
            log: self.log.clone(),
            drops: self.drops.clone(),
            waker,
        }
    }

    /// The log so far, cleared.
    fn take_log(&self) -> Vec<usize> {
        core::mem::take(&mut *self.log.borrow_mut())
    }

    fn waker(&self, id: usize) -> Waker {
        self.wakers[id].borrow().clone().expect("probe never polled")
    }
}

fn spawn_ok<const T: usize, const S: usize>(exec: Pin<&Exec<T, S>>, f: impl Future<Output = ()> + 'static) -> TaskId {
    match exec.spawn(f) {
        Ok(id) => id,
        Err(SpawnError::Full(_)) => panic!("spawn: full"),
        Err(SpawnError::TooBig(_)) => panic!("spawn: too big"),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Wakers

#[test]
fn waker_word_round_trips_every_field() {
    for &(core, index, generation) in
        &[(0, 0, 0), (MAX_CORES - 1, ROOT_INDEX, MAX_GENERATION), (3, 4095, 1), (255, 1, 1 << 39), (17, 300, 12_345)]
    {
        let w = waker::<TestRt>(core, index, generation);
        assert_eq!(decode(w.data().addr()), (core, index, generation));
        let clone = w.clone();
        assert_eq!(clone.data(), w.data());
        // `will_wake` also compares the vtable address, a promoted constant: rustc deduplicates it in practice, but no
        // address is guaranteed, and miri gives each evaluation its own (so `will_wake` is only an optimization).
        #[cfg(not(miri))]
        assert!(clone.will_wake(&w));
    }
}

#[test]
fn wakers_inboxes_and_flags_are_send_and_sync_and_padded() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Waker>();
    send_sync::<Inbox<64>>();
    send_sync::<SleepFlag>();
    // `Executor` is `!Send`, `!Sync` and `!Unpin`: compile-fail doctests on `Executor`.
    assert_eq!(align_of::<Inbox<8>>(), 128);
    assert_eq!(align_of::<SleepFlag>(), 128);
    assert_eq!(size_of::<SleepFlag>(), 128);
}

// ---------------------------------------------------------------------------------------------------------------------
// Executor: order, wakes, slots

#[test]
fn tasks_run_in_spawn_order_then_in_wake_order() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    for _ in 0..3 {
        spawn_ok(exec, p.probe(usize::MAX, false));
    }
    assert_eq!(exec.run_ready(usize::MAX), 3);
    assert_eq!(p.take_log(), [0, 1, 2]);
    assert_eq!(exec.run_ready(usize::MAX), 0, "idle tasks were polled");
    for id in [2, 0, 1] {
        p.waker(id).wake_by_ref();
    }
    assert!(exec.has_work());
    assert_eq!(exec.run_ready(usize::MAX), 3);
    assert_eq!(p.take_log(), [2, 0, 1]);
    drop(core);
    forget_local();
}

#[test]
fn the_budget_bounds_one_call_and_the_rest_stays_queued_in_order() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    for _ in 0..5 {
        spawn_ok(exec, p.probe(usize::MAX, false));
    }
    assert_eq!(exec.run_ready(2), 2);
    assert_eq!(p.take_log(), [0, 1]);
    p.waker(0).wake();
    assert_eq!(exec.run_ready(usize::MAX), 4);
    assert_eq!(p.take_log(), [2, 3, 4, 0]);
    drop(core);
    forget_local();
}

#[test]
fn a_task_woken_during_its_poll_runs_once_more_after_the_others() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    // Probe 0 wakes itself twice per poll and completes on its third poll; probe 1 waits.
    spawn_ok(exec, p.probe(3, true));
    spawn_ok(exec, p.probe(usize::MAX, false));
    // One poll each: 0 was woken during its poll, so it is queued behind 1, once.
    assert_eq!(exec.run_ready(2), 2);
    assert_eq!(p.take_log(), [0, 1]);
    assert_eq!(exec.run_ready(usize::MAX), 2, "a self-woken task was not polled exactly twice more");
    assert_eq!(p.take_log(), [0, 0]);
    assert_eq!(exec.live(), 1);
    assert_eq!(p.drops.get(), 1);
    drop(core);
    forget_local();
}

#[test]
fn a_queued_task_woken_again_is_polled_once() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    spawn_ok(exec, p.probe(usize::MAX, false));
    exec.run_ready(usize::MAX);
    p.take_log();
    for _ in 0..3 {
        p.waker(0).wake_by_ref();
    }
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(p.take_log(), [0]);
    drop(core);
    forget_local();
}

#[test]
fn a_stale_waker_does_not_wake_the_next_task_in_its_slot() {
    let core = Core::<1, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    let first = spawn_ok(exec, p.probe(2, false));
    exec.run_ready(usize::MAX);
    let stale = p.waker(0);
    stale.wake_by_ref();
    exec.run_ready(usize::MAX);
    assert!(!exec.is_live(first));
    let second = spawn_ok(exec, p.probe(usize::MAX, false));
    assert_eq!(second.index, first.index, "the only slot was not reused");
    assert_eq!(second.generation, first.generation + 1);
    exec.run_ready(usize::MAX);
    p.take_log();
    stale.wake_by_ref();
    // The same stale wake from another thread (through the inbox).
    thread::scope(|s| {
        s.spawn(|| stale.wake_by_ref());
    });
    assert!(exec.has_work(), "the remote stale wake did not reach the inbox");
    assert_eq!(exec.run_ready(usize::MAX), 0, "a stale waker woke the slot's new task");
    assert!(p.take_log().is_empty());
    // The current waker still works.
    p.waker(1).wake();
    assert_eq!(exec.run_ready(usize::MAX), 1);
    drop(core);
    forget_local();
}

#[test]
fn a_full_table_refuses_spawns_and_completed_tasks_free_their_slots() {
    let core = Core::<4, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    let ids: Vec<TaskId> = (0..4).map(|_| spawn_ok(exec, p.probe(2, false))).collect();
    assert_eq!(exec.live(), 4);
    let refused = exec.spawn(p.probe(1, false));
    let Err(SpawnError::Full(back)) = refused else { panic!("a fifth task fit in four slots") };
    assert_eq!(back.id, 4, "the refused future was not handed back");
    drop(back);
    assert_eq!(p.drops.get(), 1);
    exec.run_ready(usize::MAX);
    p.waker(1).wake();
    exec.run_ready(usize::MAX);
    assert!(!exec.is_live(ids[1]) && exec.is_live(ids[0]));
    assert_eq!(exec.live(), 3);
    let again = spawn_ok(exec, p.probe(1, false));
    assert_eq!(again.index, ids[1].index, "the freed slot was not reused");
    exec.run_ready(usize::MAX);
    assert_eq!(exec.live(), 3);
    drop(core);
    forget_local();
    assert_eq!(p.drops.get(), 6, "dropping the executor did not drop its pending tasks");
}

#[test]
fn futures_that_do_not_fit_a_slot_are_handed_back() {
    #[repr(align(128))]
    struct Overaligned(#[allow(dead_code)] u8);
    let core = Core::<4, 64>::new();
    let exec = core.exec();
    let big = [0u8; 65];
    match exec.spawn(async move {
        core::hint::black_box(big);
    }) {
        Err(SpawnError::TooBig(_)) => {}
        _ => panic!("a 65-byte future fit a 64-byte slot"),
    }
    let aligned = Overaligned(1);
    match exec.spawn(async move {
        core::hint::black_box(&aligned);
    }) {
        Err(SpawnError::TooBig(f)) => drop(f),
        _ => panic!("a 128-aligned future was accepted"),
    }
    let exact = [0u8; 63];
    spawn_ok(exec, async move {
        core::hint::black_box(exact);
    });
    assert_eq!(exec.live(), 1);
    assert_eq!(exec.run_ready(1), 1);
    assert_eq!(exec.live(), 0);
    drop(core);
    forget_local();
}

#[test]
fn spawning_from_inside_a_poll_queues_the_new_task_behind_the_current_ones() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let log: Rc<RefCell<Vec<u32>>> = Rc::default();
    let (l1, l2) = (log.clone(), log.clone());
    let exec_ptr: *const Exec<8, 256> = &*exec;
    spawn_ok(exec, async move {
        l1.borrow_mut().push(1);
        let l3 = l1.clone();
        // SAFETY: the executor outlives this task (it drops the task first) and is pinned in its `Box`.
        let exec = unsafe { Pin::new_unchecked(&*exec_ptr) };
        assert!(exec.spawn(async move { l3.borrow_mut().push(3) }).is_ok());
    });
    spawn_ok(exec, async move { l2.borrow_mut().push(2) });
    assert_eq!(exec.run_ready(usize::MAX), 3);
    assert_eq!(*log.borrow(), [1, 2, 3]);
    assert_eq!(exec.live(), 0);
    drop(core);
    forget_local();
}

#[test]
fn a_wake_from_a_completed_futures_drop_does_nothing() {
    struct WakeOnDrop(Rc<RefCell<Option<Waker>>>, bool);
    impl Future for WakeOnDrop {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            *self.0.borrow_mut() = Some(cx.waker().clone());
            if self.1 {
                Poll::Ready(())
            } else {
                self.1 = true;
                Poll::Pending
            }
        }
    }
    impl Drop for WakeOnDrop {
        fn drop(&mut self) {
            if let Some(w) = self.0.borrow().as_ref() {
                w.wake_by_ref();
            }
        }
    }
    let core = Core::<2, 256>::new();
    let exec = core.exec();
    let slot = Rc::new(RefCell::new(None));
    spawn_ok(exec, WakeOnDrop(slot.clone(), false));
    exec.run_ready(usize::MAX);
    slot.borrow().as_ref().unwrap().wake_by_ref();
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(exec.live(), 0);
    assert!(!exec.has_work(), "the wake from the drop queued a freed slot");
    drop(core);
    forget_local();
}

#[test]
fn a_slot_at_the_last_generation_is_retired() {
    let core = Core::<2, 256>::new();
    let exec = core.exec();
    exec.set_generation_for_test(0, MAX_GENERATION - 1);
    let id = spawn_ok(exec, async {});
    assert_eq!((id.index, id.generation), (0, MAX_GENERATION - 1));
    exec.run_ready(usize::MAX);
    // Slot 0 is retired; slot 1 is the only one left.
    assert_eq!(spawn_ok(exec, core::future::pending::<()>()).index, 1);
    assert!(matches!(exec.spawn(async {}), Err(SpawnError::Full(_))), "a retired slot was reused");
    drop(core);
    forget_local();
}

#[test]
fn remote_wakes_go_through_the_inbox_and_ring_only_a_sleeping_owner() {
    let core = Core::<8, 256>::new();
    let exec = core.exec();
    let mut p = Probes::new();
    for _ in 0..3 {
        spawn_ok(exec, p.probe(usize::MAX, false));
    }
    exec.run_ready(usize::MAX);
    p.take_log();
    let wakers: Vec<Waker> = (0..3).map(|i| p.waker(i)).collect();
    // Owner running: remote wakes land in the inbox, no doorbell.
    thread::scope(|s| {
        s.spawn(|| {
            wakers[2].wake_by_ref();
            wakers[0].wake_by_ref();
        });
    });
    assert_eq!(core.doorbells(), 0, "a doorbell for a running owner");
    assert!(!exec.inbox().is_empty() && exec.has_work());
    // Remote wakes are queued in task-index order.
    assert_eq!(exec.run_ready(usize::MAX), 2);
    assert_eq!(p.take_log(), [0, 2]);
    // Owner asleep: the first remote wake rings, the second doesn't (one doorbell per sleep).
    core.flag().announce();
    thread::scope(|s| {
        s.spawn(|| {
            wakers[1].wake_by_ref();
            wakers[2].wake_by_ref();
        });
    });
    assert_eq!(core.doorbells(), 1);
    assert!(!core.flag().is_sleeping(), "the doorbell did not clear the flag");
    core.flag().awake();
    assert_eq!(exec.run_ready(usize::MAX), 2);
    assert_eq!(p.take_log(), [1, 2]);
    drop(core);
    forget_local();
}

#[test]
fn the_root_waker_reports_local_and_remote_wakes() {
    let core = Core::<2, 64>::new();
    let exec = core.exec();
    let root = exec.root_waker();
    assert!(!exec.take_root_wake());
    root.wake_by_ref();
    assert!(exec.has_work());
    assert!(exec.take_root_wake());
    assert!(!exec.take_root_wake(), "a root wake was reported twice");
    thread::scope(|s| {
        s.spawn(|| root.wake_by_ref());
    });
    assert!(exec.has_work());
    assert!(exec.take_root_wake());
    assert!(!exec.has_work());
    drop(core);
    forget_local();
}

#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "re-entered"))]
fn a_nested_run_ready_is_refused() {
    let core = Core::<2, 256>::new();
    let exec = core.exec();
    let exec_ptr: *const Exec<2, 256> = &*exec;
    let nested = Rc::new(Cell::new(usize::MAX));
    let seen = nested.clone();
    spawn_ok(exec, async move {
        // SAFETY: the executor outlives the task and is pinned in its `Box`.
        seen.set(unsafe { Pin::new_unchecked(&*exec_ptr) }.run_ready(usize::MAX));
    });
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(nested.get(), 0, "the nested run_ready polled something");
    drop(core);
    forget_local();
}

/// A future of `N` bytes (alignment 1) that completes on its first poll.
struct Bytes<const N: usize>([u8; N]);

impl<const N: usize> Future for Bytes<N> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        core::hint::black_box(&self.0);
        Poll::Ready(())
    }
}

/// A future of exactly 64 bytes at `MAX_ALIGN` that completes on its first poll.
#[repr(C, align(64))]
struct Aligned64([u8; 64]);

impl Future for Aligned64 {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        core::hint::black_box(&self.0);
        Poll::Ready(())
    }
}

#[test]
fn a_future_of_exactly_slot_bytes_at_max_align_fits_and_one_byte_more_does_not() {
    const _: () = assert!(size_of::<Aligned64>() == 64 && align_of::<Aligned64>() == crate::MAX_ALIGN);
    let core = Core::<4, 64>::new();
    let exec = core.exec();
    spawn_ok(exec, Bytes([1u8; 64]));
    spawn_ok(exec, Aligned64([2u8; 64]));
    match exec.spawn(Bytes([3u8; 65])) {
        Err(SpawnError::TooBig(back)) => assert_eq!(back.0, [3u8; 65], "the refused future was not handed back"),
        _ => panic!("a 65-byte future was accepted by a 64-byte slot"),
    }
    assert_eq!(exec.live(), 2);
    assert_eq!(exec.run_ready(usize::MAX), 2);
    assert_eq!(exec.live(), 0);
    drop(core);
    forget_local();
}

/// A future whose `Drop` wakes itself through its own (now stale) waker and spawns a child into the same executor: the
/// executor's `Drop` must drop the child too (no leak), and the stale wake must do nothing.
#[test]
fn dropping_the_executor_also_drops_tasks_spawned_by_dropped_futures() {
    struct Parent {
        exec: *const Exec<4, 64>,
        drops: Rc<Cell<usize>>,
        spawned: Rc<Cell<bool>>,
        waker: Option<Waker>,
    }
    impl Future for Parent {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            self.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
    impl Drop for Parent {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
            if let Some(w) = self.waker.take() {
                w.wake();
            }
            let drops = self.drops.clone();
            // SAFETY: the executor is being dropped and drops this future from its `Drop`, so it is still alive and
            // pinned in its `Box`; `spawn` takes a shared reference, like the executor's own `Drop`.
            let exec = unsafe { Pin::new_unchecked(&*self.exec) };
            let child = poll_fn_pending(move || drops.set(drops.get() + 1));
            self.spawned.set(exec.spawn(child).is_ok());
        }
    }
    /// A pending future that runs `on_drop` when dropped.
    fn poll_fn_pending(on_drop: impl FnMut() + 'static) -> impl Future<Output = ()> + 'static {
        struct OnDrop<F: FnMut()>(F);
        impl<F: FnMut()> Drop for OnDrop<F> {
            fn drop(&mut self) {
                (self.0)()
            }
        }
        let guard = OnDrop(on_drop);
        async move {
            let _guard = guard;
            core::future::pending::<()>().await;
        }
    }
    let core = Core::<4, 64>::new();
    let exec = core.exec();
    let drops = Rc::new(Cell::new(0));
    let spawned = Rc::new(Cell::new(false));
    // A task in slot 0 that completes at once, so slot 0 is free (the head of the free list) when the parent in slot 1
    // is dropped: the child lands in a slot the executor's drop has already passed.
    assert_eq!(spawn_ok(exec, async {}).index, 0);
    let parent =
        spawn_ok(exec, Parent { exec: core.exec, drops: drops.clone(), spawned: spawned.clone(), waker: None });
    assert_eq!(parent.index, 1);
    assert_eq!(exec.run_ready(usize::MAX), 2);
    drop(core);
    forget_local();
    assert!(spawned.get(), "the child could not be spawned from the parent's drop");
    assert_eq!(drops.get(), 2, "dropping the executor leaked the task a dropped future spawned");
}

/// `shutdown` drops a pending task whose `Drop` wakes itself and spawns a child, then the child; the executor is
/// empty and usable afterwards, and its `Drop` has nothing left to drop (miri checks that no reference is aliased).
#[test]
fn shutdown_drops_pending_tasks_and_what_their_drops_spawn() {
    struct WakeAndSpawn {
        exec: *const Exec<4, 64>,
        drops: Rc<Cell<usize>>,
        waker: Option<Waker>,
    }
    impl Future for WakeAndSpawn {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            self.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
    impl Drop for WakeAndSpawn {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
            if let Some(w) = self.waker.take() {
                w.wake();
            }
            // SAFETY: `shutdown` drops this future through a shared reference to the executor, which is alive and
            // pinned in its allocation.
            let exec = unsafe { Pin::new_unchecked(&*self.exec) };
            // The child: counts its own drop.
            let count = Count(self.drops.clone());
            let _ = exec.spawn(async move {
                let _count = count;
                core::future::pending::<()>().await;
            });
        }
    }
    struct Count(Rc<Cell<usize>>);
    impl Drop for Count {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let core = Core::<4, 64>::new();
    let exec = core.exec();
    let drops = Rc::new(Cell::new(0));
    spawn_ok(exec, WakeAndSpawn { exec: core.exec, drops: drops.clone(), waker: None });
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(exec.live(), 1);
    assert_eq!(exec.shutdown(), 2, "the parent and the child it spawned from its drop");
    assert_eq!((exec.live(), drops.get()), (0, 2));
    assert!(!exec.has_work(), "the parent's wake from its drop was stale");
    // Still usable.
    spawn_ok(exec, async {});
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(exec.shutdown(), 0);
    drop(core);
    forget_local();
}

/// A remote wake that arrives while the task is being polled (so it is not `Idle` yet) is not lost: the inbox keeps it
/// and the next `run_ready` polls the task again.
#[test]
fn a_remote_wake_during_the_tasks_own_poll_is_kept_for_the_next_run() {
    let core = Core::<4, 128>::new();
    let exec = core.exec();
    let polls = Rc::new(Cell::new(0));
    let counted = polls.clone();
    spawn_ok(
        exec,
        core::future::poll_fn(move |cx| {
            counted.set(counted.get() + 1);
            if counted.get() == 1 {
                let w = cx.waker().clone();
                // Another "core" wakes the task while its poll is still running.
                thread::scope(|s| {
                    s.spawn(move || w.wake());
                });
            }
            if counted.get() == 2 { Poll::Ready(()) } else { Poll::Pending }
        }),
    );
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(polls.get(), 1);
    assert!(exec.has_work(), "the remote wake during the poll was lost");
    assert_eq!(exec.run_ready(usize::MAX), 1);
    assert_eq!(polls.get(), 2);
    assert_eq!(exec.live(), 0);
    drop(core);
    forget_local();
}

// ---------------------------------------------------------------------------------------------------------------------
// Inbox

#[test]
fn the_inbox_keeps_the_newest_generation_and_drains_in_index_order() {
    let inbox = Inbox::<200>::new();
    assert!(inbox.is_empty());
    assert_eq!(inbox.drain(|_, _| panic!("empty"), || panic!("empty")), 0);
    inbox.wake(130, 4);
    inbox.wake(130, 2);
    inbox.wake(3, 1);
    inbox.wake(199, 9);
    inbox.wake(500, 1); // Out of range: ignored.
    let mut seen = Vec::new();
    let mut root = false;
    assert_eq!(inbox.drain(|i, g| seen.push((i, g)), || root = true), 3);
    assert_eq!(seen, [(3, 1), (130, 4), (199, 9)]);
    assert!(!root && inbox.is_empty());
    inbox.wake(ROOT_INDEX, 0);
    assert!(!inbox.is_empty());
    assert_eq!(inbox.drain(|_, _| panic!("no task was woken"), || root = true), 1);
    assert!(root);
}

#[test]
fn a_full_size_inbox_reaches_every_group_and_reports_the_root_with_group_0() {
    // Built in place: `Box::new(Inbox::new())` of 33 KiB takes minutes under miri with Tree Borrows.
    let mut place = Box::<Inbox<{ crate::MAX_TASKS }>>::new_uninit();
    Inbox::init_in_place(&mut place);
    // SAFETY: `init_in_place` initialized it.
    let inbox = unsafe { place.assume_init() };
    for (index, generation) in [(4095, 7), (0, 1), (63, 2), (64, 3), (2048, 5)] {
        inbox.wake(index, generation);
    }
    inbox.wake(ROOT_INDEX, 0);
    inbox.wake(crate::MAX_TASKS, 1); // Out of range: ignored.
    let mut seen = Vec::new();
    let mut roots = 0;
    assert_eq!(inbox.drain(|i, g| seen.push((i, g)), || roots += 1), 6);
    assert_eq!(seen, [(0, 1), (63, 2), (64, 3), (2048, 5), (4095, 7)]);
    assert_eq!(roots, 1);
    assert!(inbox.is_empty());
    assert_eq!(inbox.drain(|_, _| panic!("drained twice"), || panic!("root drained twice")), 0);
}

// ---------------------------------------------------------------------------------------------------------------------
// Timers

#[test]
fn timers_expire_in_deadline_order_with_fifo_ties() {
    let mut t = TimerHeap::<u32, 8>::new();
    assert_eq!(t.next_deadline(), None);
    for (deadline, payload) in [(30, 0), (10, 1), (20, 2), (10, 3), (5, 4), (10, 5)] {
        t.insert(deadline, payload).unwrap();
    }
    assert_eq!(t.next_deadline(), Some(5));
    assert_eq!(t.pop_due(4), None);
    let mut fired = Vec::new();
    while let Some(p) = t.pop_due(20) {
        fired.push(p);
    }
    assert_eq!(fired, [4, 1, 3, 5, 2]);
    assert_eq!(t.next_deadline(), Some(30));
    assert_eq!(t.len(), 1);
}

#[test]
fn cancelled_and_fired_timer_ids_are_stale() {
    let mut t = TimerHeap::<u32, 2>::new();
    let a = t.insert(10, 1).unwrap();
    let b = t.insert(20, 2).unwrap();
    assert_eq!(t.insert(30, 3), Err(3), "a third timer fit in two entries");
    *t.payload_mut(b).unwrap() = 22;
    assert_eq!(t.deadline(b), Some(20));
    assert_eq!(t.cancel(a), Some(1));
    assert_eq!(t.cancel(a), None);
    assert_eq!(t.payload_mut(a), None);
    let c = t.insert(15, 3).unwrap();
    assert_eq!(t.cancel(a), None, "a cancelled id cancelled the entry's next timer");
    assert_eq!(t.pop_due(100), Some(3));
    assert_eq!(t.cancel(c), None, "a fired id still worked");
    assert_eq!(t.pop_due(100), Some(22));
    assert!(t.is_empty());
}

// ---------------------------------------------------------------------------------------------------------------------
// Model checks

#[cfg(not(miri))]
mod model {
    use std::collections::{BTreeMap, VecDeque};

    use proptest::prelude::*;

    use super::*;

    const TASKS: usize = 4;

    #[derive(Clone, Debug)]
    enum Op {
        Spawn {
            polls: usize,
            self_wake: bool,
        },
        /// Wake the `n % spawned`-th task ever spawned through its waker (stale once it completed).
        Wake(usize),
        /// The same through the inbox, as from another core.
        RemoteWake(usize),
        Run(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (1..4usize, any::<bool>()).prop_map(|(polls, self_wake)| Op::Spawn { polls, self_wake }),
            any::<usize>().prop_map(Op::Wake),
            any::<usize>().prop_map(Op::RemoteWake),
            (0..6usize).prop_map(Op::Run),
        ]
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum S {
        Idle,
        Queued,
        Done,
    }

    struct ModelTask {
        id: TaskId,
        polls_left: usize,
        self_wake: bool,
        state: S,
    }

    #[derive(Default)]
    struct Model {
        tasks: Vec<ModelTask>,
        queue: VecDeque<usize>,
        free: Vec<usize>,
        generation: [u64; TASKS],
        /// Current task (serial) per slot.
        owner: [Option<usize>; TASKS],
        /// Remote marks: slot → newest generation.
        inbox: BTreeMap<usize, u64>,
        log: Vec<usize>,
        drops: usize,
    }

    impl Model {
        fn new() -> Model {
            Model { free: (0..TASKS).rev().collect(), generation: [1; TASKS], ..Model::default() }
        }

        fn wake(&mut self, index: usize, generation: u64) {
            if self.generation[index] != generation {
                return;
            }
            if let Some(serial) = self.owner[index]
                && self.tasks[serial].state == S::Idle
            {
                self.tasks[serial].state = S::Queued;
                self.queue.push_back(serial);
            }
        }

        fn run(&mut self, budget: usize) -> usize {
            for (index, generation) in core::mem::take(&mut self.inbox) {
                self.wake(index, generation);
            }
            let mut polled = 0;
            while polled < budget {
                let Some(serial) = self.queue.pop_front() else { break };
                polled += 1;
                self.log.push(serial);
                let task = &mut self.tasks[serial];
                task.polls_left -= 1;
                if task.polls_left == 0 {
                    task.state = S::Done;
                    let index = task.id.index;
                    self.generation[index] += 1;
                    self.owner[index] = None;
                    self.free.push(index);
                    self.drops += 1;
                } else if task.self_wake {
                    self.queue.push_back(serial);
                } else {
                    task.state = S::Idle;
                }
            }
            polled
        }
    }

    proptest! {
        /// Spawns, local and remote wakes (current and stale) and budgeted runs against a model: the same tasks are
        /// polled in the same order, spawns pick the same slots (LIFO free list) and fail exactly when the model is
        /// full, completed futures are dropped, and dropping the executor drops the rest.
        #[test]
        fn executor_matches_the_model(ops in proptest::collection::vec(op(), 1..80)) {
            let core = Core::<TASKS, 128>::new();
            let exec = core.exec();
            let mut probes = Probes::new();
            let mut model = Model::new();
            for op in ops {
                match op {
                    Op::Spawn { polls, self_wake } => {
                        let probe = probes.probe(polls, self_wake);
                        match (exec.spawn(probe), model.free.pop()) {
                            (Ok(id), Some(index)) => {
                                prop_assert_eq!(id, TaskId { index, generation: model.generation[index] });
                                model.owner[index] = Some(model.tasks.len());
                                model.tasks.push(ModelTask { id, polls_left: polls, self_wake, state: S::Queued });
                                model.queue.push_back(model.tasks.len() - 1);
                            }
                            (Err(SpawnError::Full(f)), None) => {
                                drop(f);
                                model.drops += 1;
                                // Keep serials aligned with probe ids.
                                model.tasks.push(ModelTask {
                                    id: TaskId { index: 0, generation: 0 },
                                    polls_left: 0,
                                    self_wake: false,
                                    state: S::Done,
                                });
                            }
                            (real, model_slot) => {
                                prop_assert!(false, "spawn {:?} vs model {:?}", real.map_err(|_| ()), model_slot)
                            }
                        }
                    }
                    Op::Wake(n) if !model.tasks.is_empty() => {
                        let serial = n % model.tasks.len();
                        let id = model.tasks[serial].id;
                        if id.generation != 0 {
                            waker::<TestRt>(core.id, id.index, id.generation).wake();
                            model.wake(id.index, id.generation);
                        }
                    }
                    Op::RemoteWake(n) if !model.tasks.is_empty() => {
                        let serial = n % model.tasks.len();
                        let id = model.tasks[serial].id;
                        if id.generation != 0 {
                            exec.inbox().wake(id.index, id.generation);
                            let mark = model.inbox.entry(id.index).or_insert(0);
                            *mark = (*mark).max(id.generation);
                        }
                    }
                    Op::Wake(_) | Op::RemoteWake(_) => {}
                    Op::Run(budget) => {
                        prop_assert_eq!(exec.run_ready(budget), model.run(budget));
                        prop_assert_eq!(probes.take_log(), core::mem::take(&mut model.log));
                    }
                }
                prop_assert_eq!(exec.live(), model.tasks.iter().filter(|t| t.state != S::Done).count());
                prop_assert_eq!(probes.drops.get(), model.drops);
            }
            let live = exec.live();
            drop(core);
            forget_local();
            prop_assert_eq!(probes.drops.get(), model.drops + live);
        }

        /// Inserts, cancels (current and stale ids) and expiries against a sorted list: payloads come out in
        /// (deadline, insertion) order, `next_deadline` is the minimum, a full heap refuses, stale ids do nothing.
        #[test]
        fn timer_heap_matches_a_sorted_list(
            ops in proptest::collection::vec((0..4u8, 0..40u64, any::<usize>()), 1..200)
        ) {
            const N: usize = 8;
            let mut heap = TimerHeap::<u64, N>::new();
            // (deadline, seq, payload, id, armed)
            let mut model: Vec<(u64, u64, u64, crate::TimerId, bool)> = Vec::new();
            let mut seq = 0u64;
            for (kind, value, pick) in ops {
                let armed = model.iter().filter(|m| m.4).count();
                match kind {
                    0 | 1 => match heap.insert(value, seq) {
                        Ok(id) => {
                            prop_assert!(armed < N);
                            model.push((value, seq, seq, id, true));
                            seq += 1;
                        }
                        Err(back) => {
                            prop_assert_eq!(armed, N);
                            prop_assert_eq!(back, seq);
                        }
                    },
                    2 if !model.is_empty() => {
                        let k = pick % model.len();
                        let expected = model[k].4.then_some(model[k].2);
                        prop_assert_eq!(heap.cancel(model[k].3), expected);
                        model[k].4 = false;
                    }
                    _ => {
                        let due = model.iter_mut().filter(|m| m.4 && m.0 <= value).min_by_key(|m| (m.0, m.1));
                        let expected = due.map(|m| { m.4 = false; m.2 });
                        prop_assert_eq!(heap.pop_due(value), expected);
                    }
                }
                let next = model.iter().filter(|m| m.4).map(|m| m.0).min();
                prop_assert_eq!(heap.next_deadline(), next);
                prop_assert_eq!(heap.len(), model.iter().filter(|m| m.4).count());
            }
        }
    }
}
