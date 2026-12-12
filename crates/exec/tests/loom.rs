//! Loom model checks of the cross-core parts: the remote-wake inbox and the sleep/doorbell protocol (every interleaving
//! of the owner's announce/re-check/sleep with remote wakers: no lost wakeup, at most one doorbell per sleep, none
//! while the owner runs; stale generations), and a whole executor whose task's waker is cloned, woken and dropped on
//! another thread. The owner's "halt" is `loom::thread::park`, the doorbell `unpark` (a pending unpark makes the next
//! park return at once, like an IPI pending while interrupts are off): a lost wakeup leaves the owner parked forever,
//! which loom reports as a deadlock. Run with `RUSTFLAGS="--cfg loom" cargo test -p exec --release --tests`.

#![cfg(loom)]

use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicPtr, Ordering as StdOrdering},
    task::{Context, Poll, Waker},
};

use exec::{Executor, Inbox, Runtime, SleepFlag, publish_fence};
use loom::{
    model::Builder,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

/// Bounded to 2 preemptions per execution (unless `LOOM_MAX_PREEMPTIONS` says otherwise): the three-thread models
/// are far too large to explore unbounded, and the bugs these models look for (a lost wakeup or an extra doorbell
/// between two adjacent steps of the protocol) need at most two preemptions. Measured: bound 2 finds the same
/// failures as bound 3 for each of these mutations (removing the owner's fence in `announce`, removing the waker's
/// fence in `needs_doorbell`, ringing on every `true` load without the `swap`), and runs the two three-thread models
/// in ~0.5 s each instead of ~5 s.
fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = Builder::new();
    builder.preemption_bound.get_or_insert(2);
    builder.check(f);
}

/// Joins the waker threads once each has counted itself in `finished` (its last step, after any `unpark`). Joining
/// right away is not possible: loom's `unpark` also makes a thread runnable that is blocked in `join` (not `park`),
/// which trips loom's own `state.notified` assertion, and a waker may ring the owner's doorbell after the owner has
/// already seen all its work (the doorbell is then merely spurious, which the protocol allows).
fn join_wakers(wakers: Vec<thread::JoinHandle<()>>, finished: &AtomicUsize) {
    while finished.load(Ordering::Acquire) < wakers.len() {
        thread::yield_now();
    }
    for w in wakers {
        w.join().unwrap();
    }
}

/// The owner's loop: drains the inbox (handing each (index, generation) to `take`) until `done()`, sleeping with the
/// protocol whenever a drain finds nothing. Returns how many sleeps it announced (a waker that saw the announcement
/// may ring even if the re-check then found its work: the doorbell is then pending and the next park returns at once,
/// like an IPI that arrives while interrupts are off).
fn owner_loop<const T: usize>(
    inbox: &Inbox<T>,
    flag: &SleepFlag,
    mut take: impl FnMut(usize, u64),
    done: impl Fn() -> bool,
) -> usize {
    let mut sleeps = 0;
    loop {
        inbox.drain(&mut take, || {});
        if done() {
            return sleeps;
        }
        flag.announce();
        sleeps += 1;
        if !inbox.is_empty() {
            flag.awake();
            continue;
        }
        thread::park();
        flag.awake();
    }
}

#[test]
fn a_remote_wake_racing_with_the_owners_sleep_is_never_lost() {
    model(|| {
        let inbox = Arc::new(Inbox::<2>::new());
        let flag = Arc::new(SleepFlag::new());
        let owner = thread::current();
        let finished = Arc::new(AtomicUsize::new(0));
        let waker = {
            let (inbox, flag, finished) = (inbox.clone(), flag.clone(), finished.clone());
            thread::spawn(move || {
                inbox.wake(1, 1);
                if flag.needs_doorbell() {
                    owner.unpark();
                }
                finished.fetch_add(1, Ordering::Release);
            })
        };
        let got = std::cell::Cell::new(false);
        owner_loop(&inbox, &flag, |i, g| got.set(got.get() || (i, g) == (1, 1)), || got.get());
        join_wakers(vec![waker], &finished);
    });
}

#[test]
fn two_wakers_ring_at_most_once_per_sleep() {
    model(|| {
        let inbox = Arc::new(Inbox::<2>::new());
        let flag = Arc::new(SleepFlag::new());
        let doorbells = Arc::new(AtomicUsize::new(0));
        let owner = thread::current();
        let finished = Arc::new(AtomicUsize::new(0));
        let wakers: Vec<_> = (0..2)
            .map(|i| {
                let (inbox, flag, doorbells, owner) = (inbox.clone(), flag.clone(), doorbells.clone(), owner.clone());
                let finished = finished.clone();
                thread::spawn(move || {
                    inbox.wake(i, 1);
                    if flag.needs_doorbell() {
                        doorbells.fetch_add(1, Ordering::Relaxed);
                        owner.unpark();
                    }
                    finished.fetch_add(1, Ordering::Release);
                })
            })
            .collect();
        let seen = std::cell::Cell::new(0u8);
        let sleeps = owner_loop(&inbox, &flag, |i, _| seen.set(seen.get() | 1 << i), || seen.get() == 0b11);
        join_wakers(wakers, &finished);
        let rung = doorbells.load(Ordering::Relaxed);
        assert!(rung <= sleeps, "{rung} doorbells for {sleeps} announced sleeps");
    });
}

#[test]
fn a_running_owner_gets_no_doorbell() {
    model(|| {
        let inbox = Arc::new(Inbox::<2>::new());
        let flag = Arc::new(SleepFlag::new());
        let waker = {
            let (inbox, flag) = (inbox.clone(), flag.clone());
            thread::spawn(move || {
                inbox.wake(0, 1);
                assert!(!flag.needs_doorbell(), "doorbell for an owner that never announced a sleep");
                inbox.wake(1, 1);
                assert!(!flag.needs_doorbell(), "doorbell for an owner that never announced a sleep");
            })
        };
        // Polls without ever announcing a sleep.
        let mut seen = 0u8;
        while seen != 0b11 {
            inbox.drain(|i, _| seen |= 1 << i, || {});
            thread::yield_now();
        }
        waker.join().unwrap();
    });
}

#[test]
fn a_current_wake_racing_with_a_stale_one_is_delivered() {
    model(|| {
        // Slot 0 holds generation 2; a stale waker (generation 1) and the current one wake it at once.
        let inbox = Arc::new(Inbox::<1>::new());
        let flag = Arc::new(SleepFlag::new());
        let owner = thread::current();
        let finished = Arc::new(AtomicUsize::new(0));
        let wakers: Vec<_> = [1u64, 2]
            .into_iter()
            .map(|generation| {
                let (inbox, flag, owner, finished) = (inbox.clone(), flag.clone(), owner.clone(), finished.clone());
                thread::spawn(move || {
                    inbox.wake(0, generation);
                    if flag.needs_doorbell() {
                        owner.unpark();
                    }
                    finished.fetch_add(1, Ordering::Release);
                })
            })
            .collect();
        let current = std::cell::Cell::new(0);
        owner_loop(
            &inbox,
            &flag,
            |i, g| {
                assert_eq!(i, 0);
                if g == 2 {
                    current.set(current.get() + 1);
                }
            },
            || current.get() > 0,
        );
        join_wakers(wakers, &finished);
        // Nothing left over that would wake the slot again with the current generation.
        let mut later = 0;
        inbox.drain(|_, g| later += (g == 2) as u32, || {});
        assert_eq!(current.get() + later, 1, "the current wake was delivered more than once");
    });
}

/// The mesh path with batched doorbells: the work is published by plain `Release` stores (two rings' `tail`s, as a
/// reactor pass that sent on two rings), then one `publish_fence` and one `needs_doorbell_fenced`; the owner announces
/// and re-checks with `Acquire` loads of the `tail`s. No message is ever left unseen with the owner parked. Mutation
/// checks: without `publish_fence` (or without `announce`'s fence) loom finds the lost wakeup.
#[test]
fn messages_published_by_release_stores_with_one_batched_fence_are_never_lost() {
    model(|| {
        let tails = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let flag = Arc::new(SleepFlag::new());
        let owner = thread::current();
        let finished = Arc::new(AtomicUsize::new(0));
        let sender = {
            let (tails, flag, finished) = (tails.clone(), flag.clone(), finished.clone());
            thread::spawn(move || {
                tails[0].store(1, Ordering::Release);
                tails[1].store(1, Ordering::Release);
                publish_fence();
                if flag.needs_doorbell_fenced() {
                    owner.unpark();
                }
                finished.fetch_add(1, Ordering::Release);
            })
        };
        let all_in = || tails.iter().all(|t| t.load(Ordering::Acquire) == 1);
        loop {
            if all_in() {
                break;
            }
            flag.announce();
            if all_in() {
                flag.awake();
                break;
            }
            thread::park();
            flag.awake();
        }
        join_wakers(vec![sender], &finished);
    });
}

// ---------------------------------------------------------------------------------------------------------------------
// A whole executor

struct Rt;

loom::thread_local! {
    static IS_OWNER: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

type Exec = Executor<Rt, 2, 64>;

/// The current model execution's executor, flag and owner thread (set by the owner before it spawns the waker
/// thread, read-only afterwards; loom runs one execution at a time).
static EXEC: AtomicPtr<Exec> = AtomicPtr::new(std::ptr::null_mut());
static FLAG: AtomicPtr<SleepFlag> = AtomicPtr::new(std::ptr::null_mut());
static OWNER: std::sync::Mutex<Option<thread::Thread>> = std::sync::Mutex::new(None);

impl Runtime for Rt {
    fn current_core() -> usize {
        if IS_OWNER.with(|o| o.get()) { 0 } else { 1 }
    }

    fn wake_local(index: usize, generation: u64) {
        // SAFETY: set by the owner to its executor, alive for the whole execution.
        unsafe { &*EXEC.load(StdOrdering::Relaxed) }.wake_local(index, generation);
    }

    fn wake_remote(_: usize, index: usize, generation: u64) {
        // SAFETY: as above; the inbox is `Sync`.
        let exec = unsafe { &*EXEC.load(StdOrdering::Relaxed) };
        exec.inbox().wake(index, generation);
        // SAFETY: set by the owner, alive for the whole execution.
        if unsafe { &*FLAG.load(StdOrdering::Relaxed) }.needs_doorbell() {
            OWNER.lock().unwrap().as_ref().unwrap().unpark();
        }
    }
}

/// Pending on its first poll (after handing out its waker), ready on the next.
struct HandOff {
    slot: Arc<Mutex<Option<Waker>>>,
    polled: bool,
}

impl Future for HandOff {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.polled {
            return Poll::Ready(());
        }
        self.polled = true;
        *self.slot.lock().unwrap() = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[test]
fn a_waker_cloned_woken_and_dropped_on_another_core_completes_the_task() {
    model(|| {
        IS_OWNER.with(|o| o.set(true));
        let exec = Box::pin(Exec::new(0));
        let flag = Box::new(SleepFlag::new());
        EXEC.store((&*exec as *const Exec).cast_mut(), StdOrdering::Relaxed);
        FLAG.store((&*flag as *const SleepFlag).cast_mut(), StdOrdering::Relaxed);
        *OWNER.lock().unwrap() = Some(thread::current());
        let slot = Arc::new(Mutex::new(None));
        assert!(exec.as_ref().spawn(HandOff { slot: slot.clone(), polled: false }).is_ok());
        let finished = Arc::new(AtomicUsize::new(0));
        let done = finished.clone();
        let other = thread::spawn(move || {
            let waker = loop {
                if let Some(w) = slot.lock().unwrap().take() {
                    break w;
                }
                thread::yield_now();
            };
            let clone = waker.clone();
            drop(waker);
            clone.wake();
            done.fetch_add(1, Ordering::Release);
        });
        while exec.live() > 0 {
            if exec.as_ref().run_ready(4) > 0 {
                continue;
            }
            flag.announce();
            if exec.has_work() {
                flag.awake();
                continue;
            }
            thread::park();
            flag.awake();
        }
        join_wakers(vec![other], &finished);
        *OWNER.lock().unwrap() = None;
        exec.as_ref().shutdown();
        drop(exec);
    });
}
