//! Loom model checks of the flush group: clients on their own threads flush as the kernel does (join; lead: submit,
//! complete; or wait: poll with a waker until a `Wake`), against a fake device that snapshots, at each submission, what
//! every client had written before it joined. Every interleaving must release each client only by a flush whose
//! snapshot holds its write (no early release) with that flush's result (an error reaches each of its waiters), and
//! never leave a client waiting for good (a lost wake or a lost leader leaves its thread spinning on its wake flag,
//! which loom reports once the other threads are done). Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p flushgroup --release --tests` (the `loom` stage of `cargo xtask ci`).

#![cfg(loom)]

use std::{
    future::{Future, poll_fn},
    pin::pin,
    task::{Context, Poll, Wake as StdWake, Waker},
};

use flushgroup::{FlushGroup, Join, Next, Wake};
use loom::{
    model::Builder,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

const CLIENTS: usize = 3;
/// Sequences a model can reach.
const SEQS: usize = 8;

struct World {
    g: FlushGroup<CLIENTS>,
    /// Writes each client completed (8 bits per client, a count), relaxed: only the group orders them.
    written: AtomicU64,
    /// `written` as the leader saw it when it submitted each sequence (`u64::MAX`: not submitted).
    snaps: [AtomicU64; SEQS],
    /// The sequence that fails, and the one whose leader leaves (0: none).
    fail: u64,
    leave: u64,
}

impl World {
    fn new(fail: u64, leave: u64) -> Arc<World> {
        Arc::new(World {
            g: FlushGroup::new(),
            written: AtomicU64::new(0),
            snaps: core::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            fail,
            leave,
        })
    }

    /// Client `me` completes its `round`-th write (from 1) and flushes; the flush that released it and its result.
    fn flush(&self, me: usize, round: u64) -> (u64, Result<(), u16>) {
        self.written.fetch_add(1 << (8 * me), Ordering::Relaxed);
        let mut j = self.g.join(me);
        loop {
            match j {
                Join::Lead(s) => match self.lead(me, s) {
                    Some(r) => return (s, self.checked(me, round, s, r)),
                    None => j = self.g.join(me),
                },
                Join::Wait(t) => match block_on(poll_fn(|cx| self.g.poll(me, t, cx.waker()))) {
                    Wake::Flushed(r) => return (t, self.checked(me, round, t, r)),
                    Wake::Lead => match self.lead(me, t) {
                        Some(r) => return (t, self.checked(me, round, t, r)),
                        None => j = self.g.join(me),
                    },
                    Wake::Retry => j = self.g.join(me),
                },
            }
        }
    }

    /// Leads `s` (and any flush handed back with `Next::Me`); `None` if the leader left (`Dev::Leave`).
    fn lead(&self, me: usize, mut s: u64) -> Option<Result<(), u16>> {
        let mut first = None;
        loop {
            let prev = self.snaps[s as usize].swap(self.written.load(Ordering::Relaxed), Ordering::Relaxed);
            assert_eq!(prev, u64::MAX, "flush {s} submitted twice");
            let c = if s == self.leave {
                self.g.abandon(me, s, CLIENTS)
            } else {
                let r = if s == self.fail { Err(7) } else { Ok(()) };
                first.get_or_insert(r);
                self.g.complete(me, s, r, CLIENTS)
            };
            match c.next {
                Next::Me(n) => s = n,
                Next::Idle | Next::Handed { .. } => return first,
            }
        }
    }

    /// Checks a release: flush `s` was submitted after this client's `round`-th write, with result `r`.
    fn checked(&self, me: usize, round: u64, s: u64, r: Result<(), u16>) -> Result<(), u16> {
        let snap = self.snaps[s as usize].load(Ordering::Relaxed);
        assert_ne!(snap, u64::MAX, "client {me} released by flush {s}, never submitted");
        assert!(
            (snap >> (8 * me)) & 0xff >= round,
            "client {me} round {round}: flush {s} was submitted before its write"
        );
        assert_ne!(s, self.leave, "client {me} released by the abandoned flush {s}");
        assert_eq!(r, if s == self.fail { Err(7) } else { Ok(()) }, "client {me}: result of flush {s}");
        r
    }
}

/// A waker that sets a flag (loom's `park` keeps a stray unpark that later confuses a `join`, so no parking here).
struct Flag(AtomicBool);

impl StdWake for Flag {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Polls `f` on this thread, spinning (yielding to loom) until its waker was woken.
fn block_on<F: Future>(f: F) -> F::Output {
    let flag = std::sync::Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(f);
    loop {
        // Cleared before the poll: a wake after it (for a result the poll did not see) sets it again.
        flag.0.store(false, Ordering::Relaxed);
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        while !flag.0.load(Ordering::Acquire) {
            thread::yield_now();
        }
    }
}

fn model(bound: Option<usize>, f: impl Fn() + Sync + Send + 'static) {
    let mut b = Builder::new();
    if b.preemption_bound.is_none() {
        b.preemption_bound = bound;
    }
    b.check(f);
}

/// Runs `rounds[c]` flushes on client `c`'s thread (client 0 on the model's own thread).
fn run(w: Arc<World>, rounds: &'static [u64]) {
    let handles: Vec<_> = (1..rounds.len())
        .map(|c| {
            let w = w.clone();
            thread::spawn(move || {
                for r in 1..=rounds[c] {
                    let _ = w.flush(c, r);
                }
            })
        })
        .collect();
    for r in 1..=rounds[0] {
        let _ = w.flush(0, r);
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(!w.g.submitted().1, "a flush is still in flight after every client returned");
}

#[test]
fn two_clients_are_released_only_by_a_later_flush() {
    model(None, || run(World::new(0, 0), &[1, 1]));
}

#[test]
fn a_client_flushing_twice_with_another_once_hands_the_lead_on() {
    model(Some(3), || run(World::new(0, 0), &[2, 1]));
}

#[test]
fn three_clients_share_flushes_and_a_tentative_join_can_be_named_leader() {
    model(Some(2), || run(World::new(0, 0), &[1, 1, 1]));
}

#[test]
fn an_error_reaches_every_waiter_of_the_failed_flush() {
    model(Some(2), || run(World::new(1, 0), &[1, 1, 1]));
    model(None, || run(World::new(2, 0), &[1, 1]));
}

#[test]
fn a_leader_that_leaves_sends_its_waiters_back_and_the_group_goes_on() {
    model(Some(3), || run(World::new(0, 1), &[1, 1]));
    model(Some(2), || run(World::new(0, 2), &[1, 1, 1]));
}

#[test]
fn a_failed_flush_leaves_the_next_flushes_working() {
    // Client 0's second flush comes after flush 1 failed (as leader or waiter): it must still be released by a later
    // flush that holds its second write, with that flush's result.
    model(Some(3), || run(World::new(1, 0), &[2, 1]));
    // The flush handed on to a waiter fails: its other waiter gets the error, nobody gets flush 1's success for it.
    model(Some(2), || run(World::new(2, 0), &[1, 1, 1]));
}

#[test]
fn a_leader_that_leaves_and_flushes_again_is_released_by_a_later_flush() {
    model(Some(3), || run(World::new(0, 1), &[2, 1]));
    model(Some(3), || run(World::new(0, 2), &[2, 1]));
}

/// Two completions overlap: client 0's completion of flush 1 (which names client 1 leader of flush 2) may still be
/// scanning slots while client 1 completes flush 2. Client 2 joined as a waiter for flush 2 before either; whatever the
/// interleaving, it is released exactly by flush 2, with its result, and the group ends idle at 2.
#[test]
fn overlapping_completions_release_each_waiter_by_its_own_flush() {
    model(None, || {
        let w = World::new(2, 0);
        // Set up on one thread: 0 leads 1, then 1 and 2 wait for 2.
        assert_eq!(w.g.join(0), Join::Lead(1));
        assert_eq!(w.g.join(1), Join::Wait(2));
        assert_eq!(w.g.join(2), Join::Wait(2));
        let w0 = w.clone();
        let completer = thread::spawn(move || {
            let c = w0.g.complete(0, 1, Ok(()), CLIENTS);
            assert_eq!(c.released, 0, "flush 1 released a client that joined after it was submitted");
            assert!(matches!(c.next, Next::Handed { seq: 2, .. }), "{c:?}");
        });
        let w1 = w.clone();
        let next = thread::spawn(move || {
            // Whoever was named leader of 2 completes it (with the failure the world prescribes for 2).
            loop {
                match w1.g.check(1, 2) {
                    Some(Wake::Lead) => {
                        let c = w1.g.complete(1, 2, Err(7), CLIENTS);
                        assert_eq!(c.released, 1, "{c:?}");
                        assert_eq!(c.next, Next::Idle);
                        return true;
                    }
                    Some(other) => panic!("client 1 got {other:?}"),
                    None => {}
                }
                match w1.g.check(2, 2) {
                    // Client 2 was named instead: client 1 is then released by it (checked below).
                    Some(Wake::Lead) => return false,
                    _ => thread::yield_now(),
                }
            }
        });
        let got = block_on(poll_fn(|cx| w.g.poll(2, 2, cx.waker())));
        let one_led = next.join().unwrap();
        completer.join().unwrap();
        if one_led {
            assert_eq!(got, Wake::Flushed(Err(7)), "client 2 must get flush 2's own result");
        } else {
            assert_eq!(got, Wake::Lead);
            let c = w.g.complete(2, 2, Err(7), CLIENTS);
            assert_eq!(c.released, 1);
            assert_eq!(w.g.check(1, 2), Some(Wake::Flushed(Err(7))));
        }
        assert_eq!(w.g.submitted(), (2, false));
    });
}

/// A client slot reused for a second flush registers a new waker while the first flush's completer may still be
/// waking the slot: the second wait must be woken through the new waker (`block_on` makes a fresh one per wait and
/// spins on it only), never left with the stale one. Both clients flush twice.
#[test]
fn a_reused_client_slot_is_woken_through_its_new_waker() {
    model(Some(2), || run(World::new(0, 0), &[2, 2]));
}
