//! Multi-thread stress test of the flush group: client threads write (a per-client counter), flush through the group
//! (join; lead: snapshot the counters as the "device" sees them at submission, complete; or wait: park until woken)
//! and check that the flush that released them was submitted after their write. A lost wake leaves a thread parked:
//! it parks with a timeout and fails if one expires with nothing published. Sizes shrink in debug builds and under
//! miri (which checks the same code for data races, with several scheduler seeds in `cargo xtask ci`).

#![cfg(not(loom))]

use std::{
    future::poll_fn,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Wake as StdWake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use flushgroup::{FlushGroup, Join, Next, Wake};

const CLIENTS: usize = 4;
const ROUNDS: u64 = if cfg!(miri) {
    12
} else if cfg!(debug_assertions) {
    3_000
} else {
    30_000
};
/// A park this long without a wake means a lost wake.
const LOST: Duration = Duration::from_secs(20);
/// Sequences remembered (a ring of snapshots; a client waits for at most two flushes, so far fewer are live).
const SNAPS: usize = 64;

struct World {
    g: FlushGroup<CLIENTS>,
    written: [AtomicU64; CLIENTS],
    /// For sequence `s` at `s % SNAPS`: `s`, then each client's `written` at its submission.
    snaps: Vec<[AtomicU64; CLIENTS + 1]>,
    failed: AtomicBool,
}

struct Unpark {
    thread: Thread,
    woken: AtomicBool,
}

impl StdWake for Unpark {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

fn block_on(w: &World, me: usize, t: u64) -> Wake {
    let un = Arc::new(Unpark { thread: thread::current(), woken: AtomicBool::new(false) });
    let waker = Waker::from(un.clone());
    let mut cx = Context::from_waker(&waker);
    let mut f = pin!(poll_fn(|cx| w.g.poll(me, t, cx.waker())));
    loop {
        un.woken.store(false, Ordering::Relaxed);
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        let start = Instant::now();
        while !un.woken.load(Ordering::Acquire) {
            if w.failed.load(Ordering::Relaxed) {
                panic!("client {me}: another client failed");
            }
            assert!(start.elapsed() < LOST, "client {me}: no wake for flush {t} in {LOST:?}: lost");
            thread::park_timeout(Duration::from_millis(50));
        }
    }
}

impl World {
    fn lead(&self, me: usize, mut s: u64) {
        loop {
            let snap = &self.snaps[s as usize % SNAPS];
            for (c, w) in self.written.iter().enumerate() {
                snap[c + 1].store(w.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            snap[0].store(s, Ordering::Relaxed);
            if s % 7 == 3 {
                thread::yield_now();
            }
            match self.g.complete(me, s, Ok(()), CLIENTS).next {
                Next::Me(n) => s = n,
                Next::Idle | Next::Handed { .. } => return,
            }
        }
    }

    fn flush(&self, me: usize, round: u64) {
        self.written[me].store(round, Ordering::Relaxed);
        let mut j = self.g.join(me);
        let s = loop {
            match j {
                Join::Lead(s) => {
                    self.lead(me, s);
                    break s;
                }
                Join::Wait(t) => match block_on(self, me, t) {
                    Wake::Flushed(r) => {
                        assert_eq!(r, Ok(()));
                        break t;
                    }
                    Wake::Lead => {
                        self.lead(me, t);
                        break t;
                    }
                    Wake::Retry => j = self.g.join(me),
                },
            }
        };
        let snap = &self.snaps[s as usize % SNAPS];
        // The snapshot may have been overwritten by a much later flush (64 sequences on): then it only grew.
        let seen = snap[me + 1].load(Ordering::Relaxed);
        let at = snap[0].load(Ordering::Relaxed);
        assert!(at >= s, "client {me}: flush {s}'s snapshot missing (slot holds {at})");
        assert!(seen >= round, "client {me} round {round}: released by flush {s}, submitted before its write ({seen})");
    }
}

#[test]
fn clients_flushing_at_once_are_released_only_after_their_writes_were_flushed() {
    let w = Arc::new(World {
        g: FlushGroup::new(),
        written: std::array::from_fn(|_| AtomicU64::new(0)),
        snaps: (0..SNAPS).map(|_| std::array::from_fn(|_| AtomicU64::new(0))).collect(),
        failed: AtomicBool::new(false),
    });
    let handles: Vec<_> = (0..CLIENTS)
        .map(|c| {
            let w = w.clone();
            thread::spawn(move || {
                struct Fail<'a>(&'a AtomicBool);
                impl Drop for Fail<'_> {
                    fn drop(&mut self) {
                        if thread::panicking() {
                            self.0.store(true, Ordering::Relaxed);
                        }
                    }
                }
                let _f = Fail(&w.failed);
                for r in 1..=ROUNDS {
                    w.flush(c, r);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("a client failed");
    }
    let (s, in_flight) = w.g.submitted();
    assert!(!in_flight);
    // Shared: far fewer flushes than client flushes (each client did ROUNDS).
    assert!(s <= ROUNDS * CLIENTS as u64, "{s} flushes");
    // Thousands of rounds on 4 threads always overlap somewhere: a group that never shared a flush (every client
    // leading its own) would pass the checks above without exercising a waiter (miri's dozen rounds may not overlap).
    if !cfg!(miri) {
        assert!(s < ROUNDS * CLIENTS as u64, "no flush was shared in {s} flushes");
    }
    println!("{} client flushes in {s} group flushes", ROUNDS * CLIENTS as u64);
}
