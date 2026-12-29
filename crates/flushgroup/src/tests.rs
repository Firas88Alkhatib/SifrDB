use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Wake as StdWake, Waker},
};

use proptest::prelude::*;

use super::*;

/// A waker that records that it was woken.
#[derive(Default)]
struct Flag {
    woken: AtomicBool,
    count: AtomicUsize,
}

impl StdWake for Flag {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        self.count.fetch_add(1, Ordering::SeqCst);
    }
}

fn flag() -> (Arc<Flag>, Waker) {
    let f = Arc::new(Flag::default());
    (f.clone(), Waker::from(f))
}

#[test]
fn layout_keeps_every_slot_and_the_state_on_its_own_line() {
    assert_eq!(core::mem::align_of::<Slot>(), 64);
    assert_eq!(core::mem::size_of::<Slot>(), 64);
    assert_eq!(core::mem::align_of::<FlushGroup<4>>(), 64);
    let g = FlushGroup::<4>::new();
    let base = &g as *const _ as usize;
    assert_eq!(&g.state as *const _ as usize - base, 0);
    for (i, s) in g.slots.iter().enumerate() {
        assert_eq!((s as *const Slot as usize - base), 64 * (i + 1));
    }
}

#[test]
fn an_idle_group_makes_the_first_joiner_lead_and_completes_to_idle() {
    let g = FlushGroup::<2>::new();
    assert_eq!(g.submitted(), (0, false));
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.submitted(), (1, true));
    assert_eq!(g.complete(0, 1, Ok(()), 2), Completed { released: 0, next: Next::Idle });
    assert_eq!(g.submitted(), (1, false));
    assert_eq!(g.join(1), Join::Lead(2));
    assert_eq!(g.complete(1, 2, Ok(()), 2).next, Next::Idle);
    // The client that led before leads again from its old claim-free target.
    assert_eq!(g.join(0), Join::Lead(3));
}

#[test]
fn a_join_during_a_flush_waits_for_the_next_one_and_is_named_its_leader() {
    let g = FlushGroup::<3>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    let (f1, w1) = flag();
    let (f2, w2) = flag();
    assert_eq!(g.join(1), Join::Wait(2));
    assert_eq!(g.join(2), Join::Wait(2));
    assert_eq!(g.poll(1, 2, &w1), Poll::Pending);
    assert_eq!(g.poll(2, 2, &w2), Poll::Pending);
    // Flush 1 was submitted before their joins: it releases nobody, and flush 2 goes to client 1.
    assert_eq!(g.complete(0, 1, Ok(()), 3), Completed { released: 0, next: Next::Handed { seq: 2, client: 1 } });
    assert_eq!(g.submitted(), (2, true));
    assert!(f1.woken.load(Ordering::SeqCst));
    assert!(!f2.woken.load(Ordering::SeqCst));
    assert_eq!(g.poll(1, 2, &w1), Poll::Ready(Wake::Lead));
    assert_eq!(g.poll(2, 2, &w2), Poll::Pending);
    // Client 0 joins again while 2 is in flight: it waits for 3.
    assert_eq!(g.join(0), Join::Wait(3));
    assert_eq!(g.complete(1, 2, Ok(()), 3), Completed { released: 1, next: Next::Handed { seq: 3, client: 0 } });
    assert!(f2.woken.load(Ordering::SeqCst));
    assert_eq!(g.poll(2, 2, &w2), Poll::Ready(Wake::Flushed(Ok(()))));
    assert_eq!(g.check(0, 3), Some(Wake::Lead));
    assert_eq!(g.complete(0, 3, Ok(()), 3).next, Next::Idle);
    assert_eq!(g.submitted(), (3, false));
}

#[test]
fn an_error_reaches_every_waiter_of_that_flush_and_the_next_one_still_runs() {
    let g = FlushGroup::<4>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    assert_eq!(g.join(2), Join::Wait(2));
    assert_eq!(g.complete(0, 1, Ok(()), 4).next, Next::Handed { seq: 2, client: 1 });
    assert_eq!(g.join(3), Join::Wait(3));
    assert_eq!(g.join(0), Join::Wait(3));
    let c = g.complete(1, 2, Err(0xBEEF), 4);
    assert_eq!(c, Completed { released: 1, next: Next::Handed { seq: 3, client: 0 } });
    assert_eq!(g.check(2, 2), Some(Wake::Flushed(Err(0xBEEF))));
    assert_eq!(g.check(3, 3), None);
    assert_eq!(g.check(0, 3), Some(Wake::Lead));
    assert_eq!(g.complete(0, 3, Ok(()), 4).released, 1);
    assert_eq!(g.check(3, 3), Some(Wake::Flushed(Ok(()))));
    // Every error code, 0 and the largest included, comes through as given.
    for code in [0, 1, 0x7FFF, 0x8000, u16::MAX] {
        let (s, _) = g.submitted();
        assert_eq!(g.join(0), Join::Lead(s + 1));
        assert_eq!(g.join(1), Join::Wait(s + 2));
        g.complete(0, s + 1, Ok(()), 4);
        assert_eq!(g.join(2), Join::Wait(s + 3));
        g.complete(1, s + 2, Ok(()), 4);
        g.complete(2, s + 3, Err(code), 4);
        assert_eq!(g.join(3), Join::Lead(s + 4));
        assert_eq!(g.join(0), Join::Wait(s + 5));
        g.complete(3, s + 4, Ok(()), 4);
        assert_eq!(g.join(1), Join::Wait(s + 6));
        g.complete(0, s + 5, Err(code), 4);
        assert_eq!(g.check(1, s + 6), Some(Wake::Lead));
        g.complete(1, s + 6, Ok(()), 4);
    }
}

#[test]
fn an_abandoned_flush_sends_its_waiters_back_to_join() {
    let g = FlushGroup::<3>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    assert_eq!(g.complete(0, 1, Ok(()), 3).next, Next::Handed { seq: 2, client: 1 });
    assert_eq!(g.join(2), Join::Wait(3));
    assert_eq!(g.join(0), Join::Wait(3));
    // Client 1 leaves its flush 2 without a result: nobody waited for 2, and 3 is handed on.
    assert_eq!(g.abandon(1, 2, 3), Completed { released: 0, next: Next::Handed { seq: 3, client: 0 } });
    // Client 0 leaves 3 too: client 2 is told to join again, and with nobody pending the group goes idle.
    assert_eq!(g.abandon(0, 3, 3), Completed { released: 1, next: Next::Idle });
    assert_eq!(g.check(2, 3), Some(Wake::Retry));
    assert_eq!(g.join(2), Join::Lead(4));
}

#[test]
fn a_waiter_outside_the_scan_makes_the_completer_lead_again() {
    let g = FlushGroup::<3>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(2), Join::Wait(2));
    assert_eq!(g.complete(0, 1, Ok(()), 2), Completed { released: 0, next: Next::Me(2) });
    assert_eq!(g.submitted(), (2, true));
}

#[test]
fn a_registered_waker_is_woken_once_and_a_late_register_sees_the_result() {
    let g = FlushGroup::<2>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    let (f, w) = flag();
    assert_eq!(g.poll(1, 2, &w), Poll::Pending);
    assert_eq!(g.poll(1, 2, &w), Poll::Pending);
    g.complete(0, 1, Ok(()), 2);
    assert_eq!(f.count.load(Ordering::SeqCst), 1);
    // The result is there before any new register: a fresh waker is not needed.
    let (f2, w2) = flag();
    assert_eq!(g.poll(1, 2, &w2), Poll::Ready(Wake::Lead));
    assert_eq!(f2.count.load(Ordering::SeqCst), 0);
}

#[test]
fn a_static_group_needs_no_initialization() {
    static G: FlushGroup<256> = FlushGroup::new();
    assert_eq!(G.join(255), Join::Lead(1));
    assert_eq!(G.complete(255, 1, Ok(()), 256).next, Next::Idle);
}

/// A group whose last submitted flush is `seq` (idle): the test-side constructor for the far sequence numbers.
fn group_at<const N: usize>(seq: u64) -> FlushGroup<N> {
    let g = FlushGroup::<N>::new();
    g.state.0.store(seq << SEQ_SHIFT, Ordering::Relaxed);
    g
}

#[test]
fn the_last_sequence_a_result_word_holds_still_reaches_its_waiters_with_every_field_intact() {
    // Sequence 2^44 - 1, the last one (module docs, "Limits"): the result word's sequence field is then all ones, and
    // the kind and the error code below it must not bleed into it (or into each other). Its waiter gets the failure
    // with the largest code, or a retry when its leader leaves.
    let last = RES_SEQ_MASK;
    for leave in [false, true] {
        let g = group_at::<3>(last - 2);
        assert_eq!(g.join(0), Join::Lead(last - 1));
        assert_eq!(g.join(1), Join::Wait(last));
        assert_eq!(g.join(2), Join::Wait(last));
        assert_eq!(g.complete(0, last - 1, Ok(()), 3).next, Next::Handed { seq: last, client: 1 });
        assert_eq!(g.check(1, last), Some(Wake::Lead));
        assert_eq!(g.check(2, last), None);
        let c = if leave { g.abandon(1, last, 3) } else { g.complete(1, last, Err(u16::MAX), 3) };
        assert_eq!(c, Completed { released: 1, next: Next::Idle });
        let want = if leave { Wake::Retry } else { Wake::Flushed(Err(u16::MAX)) };
        assert_eq!(g.check(2, last), Some(want));
        assert_eq!(g.check(2, last - 1), None, "a result matched the wrong sequence");
        assert_eq!(g.submitted(), (last, false));
    }
}

#[test]
fn a_result_of_an_older_flush_written_late_never_hides_the_newer_one() {
    // A completer that read a client's tentative (older) target can publish that older flush's result after a newer
    // completer named the client the next leader; the client must still see the newer one (`finish`'s `fetch_max`).
    let g = FlushGroup::<3>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    assert_eq!(g.complete(0, 1, Ok(()), 3).next, Next::Handed { seq: 2, client: 1 });
    assert_eq!(g.check(1, 2), Some(Wake::Lead));
    // Replay the late step through `finish` itself: flush 1 in flight, client 1's target the tentative 1 that completer
    // read, completed (failed) by its leader, client 0; then the real state and target back.
    let (state, target) = (g.state.0.load(Ordering::Relaxed), g.slots[1].target.load(Ordering::Relaxed));
    g.state.0.store(1 << SEQ_SHIFT | IN_FLIGHT, Ordering::Relaxed);
    g.slots[1].target.store(1, Ordering::Relaxed);
    assert_eq!(g.complete(0, 1, Err(9), 3).released, 1);
    g.state.0.store(state, Ordering::Relaxed);
    g.slots[1].target.store(target, Ordering::Relaxed);
    assert_eq!(g.check(1, 2), Some(Wake::Lead), "an older flush's result hid the newer one");
    assert_eq!(g.check(1, 1), None);
}

#[test]
fn a_waiter_registered_before_the_result_is_woken_exactly_once_per_publication() {
    // The waker slot under its two orders: register then wake (the waker is taken and woken), and wake with nothing
    // registered (no waker; the next poll sees the result without one).
    let g = FlushGroup::<3>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    assert_eq!(g.join(2), Join::Wait(2));
    let (f2, w2) = flag();
    assert_eq!(g.poll(2, 2, &w2), Poll::Pending);
    // Client 1 never registered: the handoff to it wakes nothing, and its first poll sees `Lead`.
    assert_eq!(g.complete(0, 1, Ok(()), 3).next, Next::Handed { seq: 2, client: 1 });
    assert_eq!(f2.count.load(Ordering::SeqCst), 0, "a waiter of the next flush was woken by this one");
    let (f1, w1) = flag();
    assert_eq!(g.poll(1, 2, &w1), Poll::Ready(Wake::Lead));
    assert_eq!(g.complete(1, 2, Ok(()), 3).released, 1);
    assert_eq!(f2.count.load(Ordering::SeqCst), 1);
    assert_eq!(f1.count.load(Ordering::SeqCst), 0);
    // The waker was taken out: a later flush with nobody registered wakes it no more.
    assert_eq!(g.join(0), Join::Lead(3));
    assert_eq!(g.join(2), Join::Wait(4));
    g.complete(0, 3, Ok(()), 3);
    assert_eq!(f2.count.load(Ordering::SeqCst), 1, "a stale waker was woken again");
}

#[test]
fn a_released_client_that_joins_again_does_not_take_its_old_result_for_the_new_flush() {
    // Its result word still holds the last flush's outcome; a new target must not match it.
    let g = FlushGroup::<2>::new();
    assert_eq!(g.join(0), Join::Lead(1));
    assert_eq!(g.join(1), Join::Wait(2));
    g.complete(0, 1, Ok(()), 2);
    assert_eq!(g.join(0), Join::Wait(3));
    g.complete(1, 2, Err(5), 2);
    assert_eq!(g.check(0, 3), Some(Wake::Lead));
    assert_eq!(g.join(1), Join::Wait(4));
    assert_eq!(g.check(1, 4), None, "client 1 took flush 2's result for flush 4");
    g.complete(0, 3, Ok(()), 2);
    assert_eq!(g.check(1, 4), Some(Wake::Lead));
}

// ---------------------------------------------------------------------------------------------------------------------
// Model: random interleavings of joins, polls, completions and abandons by several clients, single-threaded.
// Skipped under miri: too slow there, and proptest persists failures to files (miri's isolation refuses).
#[cfg(not(miri))]
mod model {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        /// Client index (mod clients) does its next step: join, poll, or complete with the given outcome.
        Step(usize, u8),
        /// A spurious poll of a waiting client (not woken).
        Poke(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            8 => (0usize..8, any::<u8>()).prop_map(|(c, x)| Op::Step(c, x)),
            1 => (0usize..8).prop_map(Op::Poke),
        ]
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum St {
        Idle,
        Leading(u64),
        Waiting(u64),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Done {
        Ok,
        Err(u16),
        Abandoned,
    }

    struct Model {
        clients: usize,
        g: FlushGroup<8>,
        st: Vec<St>,
        flags: Vec<(Arc<Flag>, Waker)>,
        joined_at: Vec<u64>,
        /// Step at which each sequence was submitted (index = seq), and how it completed.
        submitted_at: Vec<Option<u64>>,
        completed: Vec<Option<Done>>,
        step: u64,
        released: u64,
    }

    impl Model {
        fn new(clients: usize) -> Model {
            Model {
                clients,
                g: FlushGroup::new(),
                st: vec![St::Idle; clients],
                flags: (0..clients).map(|_| flag()).collect(),
                joined_at: vec![0; clients],
                submitted_at: vec![None; 1],
                completed: vec![None; 1],
                step: 0,
                released: 0,
            }
        }

        fn note_submission(&mut self) {
            let (s, _) = self.g.submitted();
            while self.submitted_at.len() <= s as usize {
                self.submitted_at.push(Some(self.step));
                self.completed.push(None);
            }
        }

        fn join(&mut self, c: usize) {
            self.joined_at[c] = self.step;
            match self.g.join(c) {
                Join::Lead(s) => self.st[c] = St::Leading(s),
                Join::Wait(t) => {
                    self.st[c] = St::Waiting(t);
                    self.flags[c].0.woken.store(false, Ordering::SeqCst);
                    self.note_submission();
                    self.poll(c);
                    return;
                }
            }
            self.note_submission();
        }

        fn poll(&mut self, c: usize) {
            let St::Waiting(t) = self.st[c] else { return };
            self.flags[c].0.woken.store(false, Ordering::SeqCst);
            let w = self.flags[c].1.clone();
            match self.g.poll(c, t, &w) {
                Poll::Pending => {}
                Poll::Ready(Wake::Lead) => {
                    assert_eq!(self.g.submitted(), (t, true), "client {c} named leader of {t}, not in flight");
                    assert!(self.completed[t as usize].is_none());
                    self.st[c] = St::Leading(t);
                }
                Poll::Ready(Wake::Retry) => {
                    assert_eq!(self.completed[t as usize], Some(Done::Abandoned), "client {c}: retry of {t}");
                    self.st[c] = St::Idle;
                }
                Poll::Ready(Wake::Flushed(r)) => {
                    let want = match r {
                        Ok(()) => Done::Ok,
                        Err(e) => Done::Err(e),
                    };
                    assert_eq!(self.completed[t as usize], Some(want), "client {c}: released by {t}");
                    let sub = self.submitted_at[t as usize].expect("released by a flush never submitted");
                    assert!(
                        self.joined_at[c] < sub,
                        "client {c} joined at {} but flush {t} at {sub}",
                        self.joined_at[c]
                    );
                    self.released += 1;
                    self.st[c] = St::Idle;
                }
            }
        }

        fn finish(&mut self, c: usize, s: u64, done: Done) {
            self.completed[s as usize] = Some(done);
            let r = match done {
                Done::Ok => self.g.complete(c, s, Ok(()), self.clients),
                Done::Err(e) => self.g.complete(c, s, Err(e), self.clients),
                Done::Abandoned => self.g.abandon(c, s, self.clients),
            };
            self.note_submission();
            self.st[c] = St::Idle;
            match r.next {
                Next::Idle => assert_eq!(self.g.submitted(), (s, false)),
                Next::Handed { seq, client } => {
                    assert_eq!(seq, s + 1);
                    assert_eq!(self.st[client], St::Waiting(seq), "handed {seq} to client {client}");
                    assert!(self.flags[client].0.woken.load(Ordering::SeqCst), "the new leader {client} was not woken");
                }
                Next::Me(n) => panic!("no leader found for {n}"),
            }
            // Every waiter of `s` was released (woken): none keeps that target unwoken.
            for (o, st) in self.st.iter().enumerate() {
                if *st == St::Waiting(s) {
                    assert!(self.flags[o].0.woken.load(Ordering::SeqCst), "client {o} waits for {s}, not woken");
                }
            }
        }

        fn step(&mut self, op: Op) {
            self.step += 1;
            match op {
                Op::Step(c, x) => {
                    let c = c % self.clients;
                    match self.st[c] {
                        St::Idle => self.join(c),
                        St::Waiting(_) => {
                            if self.flags[c].0.woken.load(Ordering::SeqCst) {
                                self.poll(c);
                            }
                        }
                        St::Leading(s) => {
                            let done = match x % 8 {
                                0 => Done::Err(u16::from(x)),
                                1 => Done::Abandoned,
                                _ => Done::Ok,
                            };
                            self.finish(c, s, done);
                        }
                    }
                }
                Op::Poke(c) => {
                    let c = c % self.clients;
                    self.poll(c);
                }
            }
        }

        /// Completes everything: leaders finish (ok), woken waiters are polled; a waiter never woken with no leader
        /// left is a lost wake or a lost leader.
        fn drain(&mut self) {
            for _ in 0..1000 {
                self.step += 1;
                let mut progressed = false;
                for c in 0..self.clients {
                    match self.st[c] {
                        St::Leading(s) => {
                            self.finish(c, s, Done::Ok);
                            progressed = true;
                        }
                        St::Waiting(_) if self.flags[c].0.woken.load(Ordering::SeqCst) => {
                            self.poll(c);
                            progressed = true;
                        }
                        _ => {}
                    }
                }
                if self.st.iter().all(|s| *s == St::Idle) {
                    assert!(!self.g.submitted().1);
                    return;
                }
                assert!(progressed, "stuck: {:?}, group {:?}", self.st, self.g.submitted());
            }
            panic!("did not drain: {:?}", self.st);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

        /// Every released client joined before its flush was submitted, got that flush's result, and nothing is left
        /// waiting or leading once leaders finish and woken waiters are polled (no lost wake, no lost leader).
        #[test]
        fn random_interleavings_release_only_after_a_later_flush(
            clients in 1usize..=8,
            ops in proptest::collection::vec(op(), 0..200),
        ) {
            let mut m = Model::new(clients);
            for op in ops {
                m.step(op);
            }
            m.drain();
        }
    }
}

#[test]
fn the_last_sequence_round_trips_through_the_result_word() {
    let g = FlushGroup::<2>::new();
    g.state.0.store((MAX_SEQ - 2) << SEQ_SHIFT, Ordering::SeqCst);
    assert_eq!(g.join(0), Join::Lead(MAX_SEQ - 1));
    assert_eq!(g.join(1), Join::Wait(MAX_SEQ));
    assert_eq!(g.complete(0, MAX_SEQ - 1, Ok(()), 2).next, Next::Handed { seq: MAX_SEQ, client: 1 });
    assert_eq!(g.check(1, MAX_SEQ), Some(Wake::Lead));
    assert_eq!(g.complete(1, MAX_SEQ, Err(9), 2), Completed { released: 0, next: Next::Idle });
    assert_eq!(g.submitted(), (MAX_SEQ, false));
}

#[test]
#[should_panic(expected = "sequence numbers used up")]
fn a_join_past_the_last_sequence_panics_instead_of_wrapping() {
    let g = FlushGroup::<2>::new();
    g.state.0.store(MAX_SEQ << SEQ_SHIFT, Ordering::SeqCst);
    g.join(0);
}
