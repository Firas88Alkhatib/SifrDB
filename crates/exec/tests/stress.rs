//! Multi-thread stress test of remote wakes and the sleep/doorbell protocol: an owner thread runs an executor and
//! parks (its "halt") whenever it has nothing to do; waker threads advance per-task counters and wake the tasks
//! through their wakers (the remote path: the inbox, then the doorbell, which unparks the owner). Every task must see
//! its final count, so a lost wakeup leaves the owner parked: it parks with a long timeout and fails if one expires
//! with work outstanding. Sizes shrink in debug builds and under miri (which checks the same code for data races and
//! leaks, with several scheduler seeds in `cargo xtask ci`).

#![cfg(not(loom))]

use std::{
    cell::Cell,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use exec::{Executor, Inbox, Runtime, SleepFlag};

const TASKS: usize = 16;
const WAKERS: usize = 3;
/// Wakes per waker thread.
const ROUNDS: u64 = if cfg!(miri) {
    40
} else if cfg!(debug_assertions) {
    20_000
} else {
    200_000
};
/// A park this long with work outstanding means a lost wakeup.
const LOST: Duration = Duration::from_secs(20);

struct Rt;

std::thread_local! {
    static OWNER: Cell<bool> = const { Cell::new(false) };
}
static EXEC: AtomicPtr<Executor<Rt, TASKS, 128>> = AtomicPtr::new(std::ptr::null_mut());
static INBOX: AtomicPtr<Inbox<TASKS>> = AtomicPtr::new(std::ptr::null_mut());
static FLAG: SleepFlag = SleepFlag::new();
static OWNER_THREAD: Mutex<Option<Thread>> = Mutex::new(None);
static DOORBELLS: AtomicUsize = AtomicUsize::new(0);

impl Runtime for Rt {
    fn current_core() -> usize {
        if OWNER.get() { 0 } else { 1 }
    }

    fn wake_local(index: usize, generation: u64) {
        // SAFETY: only the owner thread is core 0, and `EXEC` points at its executor while it runs.
        unsafe { &*EXEC.load(Ordering::Relaxed) }.wake_local(index, generation);
    }

    fn wake_remote(_: usize, index: usize, generation: u64) {
        // SAFETY: the inbox lives until every waker thread was joined (the owner joins them before dropping it).
        unsafe { &*INBOX.load(Ordering::Acquire) }.wake(index, generation);
        if FLAG.needs_doorbell() {
            DOORBELLS.fetch_add(1, Ordering::Relaxed);
            OWNER_THREAD.lock().unwrap().as_ref().unwrap().unpark();
        }
    }
}

/// Completes once its counter reaches `target`; registers its waker before it checks.
struct Counter {
    progress: Arc<[AtomicU64; TASKS]>,
    wakers: Arc<[Mutex<Option<Waker>>; TASKS]>,
    index: usize,
    target: u64,
    polls: Arc<AtomicU64>,
}

impl Future for Counter {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        *self.wakers[self.index].lock().unwrap() = Some(cx.waker().clone());
        if self.progress[self.index].load(Ordering::Acquire) == self.target { Poll::Ready(()) } else { Poll::Pending }
    }
}

fn target_of(round: u64, waker: usize) -> usize {
    (round as usize * 7 + waker * 5) % TASKS
}

#[test]
fn remote_wakes_with_sleeping_owner_are_never_lost() {
    OWNER.set(true);
    *OWNER_THREAD.lock().unwrap() = Some(thread::current());
    let exec = Box::pin(Executor::<Rt, TASKS, 128>::new(0));
    EXEC.store((&*exec as *const Executor<Rt, TASKS, 128>).cast_mut(), Ordering::Relaxed);
    INBOX.store((exec.inbox() as *const Inbox<TASKS>).cast_mut(), Ordering::Release);

    let progress: Arc<[AtomicU64; TASKS]> = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
    let wakers: Arc<[Mutex<Option<Waker>>; TASKS]> = Arc::new(std::array::from_fn(|_| Mutex::new(None)));
    let polls = Arc::new(AtomicU64::new(0));
    let mut targets = [0u64; TASKS];
    for w in 0..WAKERS {
        for r in 0..ROUNDS {
            targets[target_of(r, w)] += 1;
        }
    }
    for (index, &target) in targets.iter().enumerate() {
        let task = Counter { progress: progress.clone(), wakers: wakers.clone(), index, target, polls: polls.clone() };
        assert!(exec.as_ref().spawn(task).is_ok());
    }

    let mut sleeps = 0usize;
    thread::scope(|s| {
        for w in 0..WAKERS {
            let (progress, wakers) = (progress.clone(), wakers.clone());
            s.spawn(move || {
                for r in 0..ROUNDS {
                    let i = target_of(r, w);
                    progress[i].fetch_add(1, Ordering::Release);
                    let waker = wakers[i].lock().unwrap().clone();
                    if let Some(waker) = waker {
                        // A clone, woken by value, dropped: every waker operation from another thread.
                        waker.wake();
                    }
                }
            });
        }
        while exec.live() > 0 {
            if exec.as_ref().run_ready(64) > 0 {
                continue;
            }
            FLAG.announce();
            // Counted per announcement: a waker that saw it may ring although the re-check then finds its work.
            sleeps += 1;
            if exec.has_work() {
                FLAG.awake();
                continue;
            }
            let parked = Instant::now();
            thread::park_timeout(LOST);
            FLAG.awake();
            assert!(
                parked.elapsed() < LOST || exec.has_work() || exec.live() == 0,
                "lost wakeup: parked {LOST:?} with {} tasks live and nothing queued",
                exec.live()
            );
        }
    });
    let doorbells = DOORBELLS.load(Ordering::Relaxed);
    assert!(doorbells <= sleeps, "{doorbells} doorbells for {sleeps} announced sleeps (at most one each)");
    assert!(polls.load(Ordering::Relaxed) >= TASKS as u64);
    for (i, p) in progress.iter().enumerate() {
        assert_eq!(p.load(Ordering::Relaxed), targets[i]);
    }
    if !cfg!(miri) {
        println!("{sleeps} sleeps, {doorbells} doorbells, {} polls", polls.load(Ordering::Relaxed));
    }
    drop(exec);
}
