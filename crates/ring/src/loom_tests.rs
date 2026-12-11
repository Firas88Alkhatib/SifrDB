//! Loom models inside the crate, so they can start the indices near `usize::MAX` ([`Ring::starting_at`] is private).
//! They cover what `tests/loom.rs` does not: `pop_batch`, partial batches split at the end of the slot array, `len`/
//! `is_empty`/`is_full` from every side while the others run, and two threads racing for `split`. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p spsc-ring --release --tests` (the `loom` stage of `cargo xtask ci`).

use core::mem::MaybeUninit;

use loom::{
    model::Builder,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use super::Ring;

/// Exhaustive exploration (no preemption bound).
fn model(f: impl Fn() + Sync + Send + 'static) {
    // `Builder::new` leaves the bound unset unless `LOOM_MAX_PREEMPTIONS` is.
    Builder::new().check(f);
}

/// A heap ring starting at `start`, shared with spawned threads (`loom::thread::spawn` needs `'static`). Freed by
/// [`free`] after joining.
fn leak<T, const N: usize>(start: usize) -> (*mut Ring<T, N>, &'static Ring<T, N>) {
    let raw = Box::into_raw(Box::new(Ring::starting_at(start)));
    // SAFETY: `raw` is a live allocation, freed only by `free` after every user is gone.
    (raw, unsafe { &*raw })
}

/// # Safety
/// Every reference to the ring (handles included) must be gone.
unsafe fn free<T, const N: usize>(raw: *mut Ring<T, N>) {
    // SAFETY: `raw` came from `Box::into_raw` and the caller guarantees no references remain.
    drop(unsafe { Box::from_raw(raw) });
}

/// Owned items (`Arc`: loom reports a leak, and a double drop breaks its count) pushed with `push_iter` and moved out
/// with `pop_batch`. Capacity 2 starting at `usize::MAX`: the first item is in slot 1, so a 2-item batch on either side
/// is split into a run at the end of the array and one at its start, and the producer's batches are cut short when the
/// ring is full.
#[test]
fn pop_batch_moves_owned_items_from_push_iter_across_the_wrap() {
    model(|| {
        let (raw, ring) = leak::<Arc<u32>, 2>(usize::MAX);
        let (mut tx, mut rx) = ring.split().unwrap();
        let producer = thread::spawn(move || {
            let mut items = (0..3).map(Arc::new).peekable();
            let mut calls = 0;
            while items.peek().is_some() {
                if tx.push_iter(&mut items) == 0 {
                    thread::yield_now();
                }
                calls += 1;
            }
            assert!(calls >= 2, "3 items cannot fit in one batch of a 2-slot ring");
        });
        let mut next = 0;
        let mut out = [const { MaybeUninit::<Arc<u32>>::uninit() }; 2];
        while next < 3 {
            let n = rx.pop_batch(&mut out);
            assert!(n <= 2);
            for slot in &mut out[..n] {
                // SAFETY: `pop_batch` initialized `out[..n]`; each is read (moved out) once.
                let item = unsafe { slot.assume_init_read() };
                assert_eq!(*item, next);
                next += 1;
            }
            if n == 0 {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        assert_eq!(rx.pop_batch(&mut out), 0);
        assert!(ring.is_empty());
        // SAFETY: the producer's thread was joined and `rx` is not used again (handles have no `Drop`).
        unsafe { free(raw) };
    });
}

/// `push_slice` and `consume` with partial batches split at the end of the slot array (4 slots starting at slot 2,
/// indices wrapping past `usize::MAX`); the consumer stops early and the ring is dropped with items in it.
#[test]
fn push_slice_and_consume_partial_batches_across_the_wrap() {
    model(|| {
        let (raw, ring) = leak::<u32, 4>(usize::MAX - 1);
        let (mut tx, mut rx) = ring.split().unwrap();
        const ITEMS: [u32; 6] = [10, 11, 12, 13, 14, 15];
        let producer = thread::spawn(move || {
            let mut sent = 0;
            while sent < ITEMS.len() {
                // At most 3 per call, so a call can straddle the end of the array.
                let n = tx.push_slice(&ITEMS[sent..ITEMS.len().min(sent + 3)]);
                if n == 0 {
                    thread::yield_now();
                }
                sent += n;
            }
        });
        let mut got = Vec::new();
        while got.len() < 4 {
            let n = rx.consume(3, |v| got.push(v));
            assert!(n <= 3);
            if n == 0 {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        // The last batch may have taken more than 4.
        assert_eq!(got, ITEMS[..got.len()]);
        assert_eq!(rx.len(), ITEMS.len() - got.len());
        // SAFETY: as above.
        unsafe { free(raw) };
    });
}

/// `len`, `is_empty` and `is_full` on the handles while the other side runs (2 items through a 4-slot ring starting
/// at `usize::MAX`, so the indices wrap): the snapshots stay within the items that exist, and what a handle's
/// snapshot promises for its own side holds (the other side only makes it truer).
#[test]
fn handle_len_snapshots_stay_in_bounds_while_the_other_side_runs() {
    model(|| {
        let (raw, ring) = leak::<u32, 4>(usize::MAX);
        let (mut tx, mut rx) = ring.split().unwrap();
        let producer = thread::spawn(move || {
            for (pushed, item) in [7, 8].into_iter().enumerate() {
                // At most `pushed` items are in the ring before this push, and it never looks full.
                let len = tx.len();
                assert!(len <= pushed, "producer len {len} with {pushed} pushed");
                assert!(!tx.is_full());
                assert_eq!(tx.try_push(item), Ok(()));
                // The consumer may already have taken it.
                let len = tx.len();
                assert!(len <= pushed + 1, "producer len {len} after {} pushes", pushed + 1);
            }
        });
        let mut popped = 0;
        while popped < 2 {
            let empty = rx.is_empty();
            let len = rx.len();
            assert!(len <= 2 - popped, "consumer len {len} with {popped} of 2 popped");
            assert!(!rx.is_full());
            // Only the producer moves `tail`, and only forward: non-empty stays non-empty for us.
            assert!(empty || len > 0, "consumer saw non-empty, then len 0");
            // So every item the snapshot counted can be popped now.
            for _ in 0..len {
                assert_eq!(rx.try_pop(), Some(7 + popped as u32));
                popped += 1;
            }
            if len == 0 {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        assert!(ring.is_empty() && rx.is_empty());
        // SAFETY: the producer's thread was joined and `rx` is not used again.
        unsafe { free(raw) };
    });
}

/// [`Ring::len`] from a thread with no handle while 2 items go through a ring whose indices start at `usize::MAX`:
/// it never counts more than were pushed, nor more than `N`.
fn ring_len_from_an_observer<const N: usize>() {
    model(|| {
        let (raw, ring) = leak::<u32, N>(usize::MAX);
        let (mut tx, mut rx) = ring.split().unwrap();
        let producer = thread::spawn(move || {
            for item in [7, 8] {
                while tx.try_push(item).is_err() {
                    thread::yield_now();
                }
            }
        });
        let consumer = thread::spawn(move || {
            for item in [7, 8] {
                loop {
                    if let Some(v) = rx.try_pop() {
                        assert_eq!(v, item);
                        break;
                    }
                    thread::yield_now();
                }
            }
        });
        let len = ring.len();
        assert!(len <= N.min(2), "ring len {len} with 2 items ever pushed, capacity {N}");
        producer.join().unwrap();
        consumer.join().unwrap();
        assert!(ring.is_empty());
        // SAFETY: both threads were joined, so the handles are gone.
        unsafe { free(raw) };
    });
}

/// Capacity 4: loading `tail` before `head` (or `head` without `Acquire`) can pair a new `head` with an old `tail`,
/// whose wrapped difference is huge (clamped to 4 > 2).
#[test]
fn ring_len_from_an_observer_pairs_head_with_a_newer_tail() {
    ring_len_from_an_observer::<4>();
}

/// Capacity 1: between the observer's two loads both sides can move, so `tail` can be 2 ahead of the `head` it saw;
/// the result must still be clamped to the capacity.
#[test]
fn ring_len_from_an_observer_is_clamped_to_the_capacity() {
    ring_len_from_an_observer::<1>();
}

/// Two threads race to split one ring: exactly one gets the handles.
#[test]
fn concurrent_split_has_exactly_one_winner() {
    model(|| {
        let (raw, ring) = leak::<u32, 2>(0);
        let wins = Arc::new(AtomicUsize::new(0));
        let other = {
            let wins = wins.clone();
            thread::spawn(move || {
                if let Some((mut tx, _rx)) = ring.split() {
                    wins.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(tx.try_push(1), Ok(()));
                }
            })
        };
        if let Some((mut tx, _rx)) = ring.split() {
            wins.fetch_add(1, Ordering::Relaxed);
            assert_eq!(tx.try_push(2), Ok(()));
        }
        other.join().unwrap();
        assert_eq!(wins.load(Ordering::Relaxed), 1);
        assert_eq!(ring.len(), 1);
        // SAFETY: the other thread was joined; every handle is dropped.
        unsafe { free(raw) };
    });
}

/// A non-atomic note one side writes before it moves an item, read by a thread that only looked at a `len` snapshot.
/// The snapshot loads synchronize like the push/pop loads they mirror, so a snapshot that shows the move also shows
/// the note (loom reports a data race on the cell otherwise).
struct Note(loom::cell::UnsafeCell<u32>);

// SAFETY: the models only access the cell in a happens-before order (that is what they check; loom flags any race).
unsafe impl Sync for Note {}

impl Note {
    fn new() -> Arc<Self> {
        Arc::new(Self(loom::cell::UnsafeCell::new(0)))
    }

    fn write(&self, value: u32) {
        // SAFETY: see `impl Sync`; a racing access is a model failure, which loom reports.
        self.0.with_mut(|p| unsafe { *p = value });
    }

    fn read(&self) -> u32 {
        // SAFETY: as in `write`.
        self.0.with(|p| unsafe { *p })
    }
}

/// The producer waits for `is_empty` (no pop of its own): it then sees what the consumer did before taking the item.
#[test]
fn producer_len_synchronizes_with_the_consumers_pop() {
    model(|| {
        let (raw, ring) = leak::<u32, 2>(usize::MAX);
        let (mut tx, mut rx) = ring.split().unwrap();
        let note = Note::new();
        let consumer = {
            let note = note.clone();
            thread::spawn(move || {
                while rx.consume(1, |_| note.write(5)) == 0 {
                    thread::yield_now();
                }
            })
        };
        assert_eq!(tx.try_push(1), Ok(()));
        while !tx.is_empty() {
            thread::yield_now();
        }
        assert_eq!(note.read(), 5);
        consumer.join().unwrap();
        // SAFETY: the consumer's thread was joined and `tx` is not used again.
        unsafe { free(raw) };
    });
}

/// The consumer waits for a non-empty `len` (no pop): it then sees what the producer did before pushing.
#[test]
fn consumer_len_synchronizes_with_the_producers_push() {
    model(|| {
        let (raw, ring) = leak::<u32, 2>(usize::MAX);
        let (mut tx, rx) = ring.split().unwrap();
        let note = Note::new();
        let producer = {
            let note = note.clone();
            thread::spawn(move || {
                note.write(5);
                assert_eq!(tx.try_push(1), Ok(()));
            })
        };
        while rx.is_empty() {
            thread::yield_now();
        }
        assert_eq!(note.read(), 5);
        producer.join().unwrap();
        // SAFETY: the producer's thread was joined and `rx` is not used again.
        unsafe { free(raw) };
    });
}

/// An observer with no handle waits for a non-empty [`Ring::len`]: it then sees what the producer did before pushing.
#[test]
fn ring_len_synchronizes_with_the_producers_push() {
    model(|| {
        let (raw, ring) = leak::<u32, 2>(usize::MAX);
        let (mut tx, _rx) = ring.split().unwrap();
        let note = Note::new();
        let producer = {
            let note = note.clone();
            thread::spawn(move || {
                note.write(5);
                assert_eq!(tx.try_push(1), Ok(()));
            })
        };
        while ring.is_empty() {
            thread::yield_now();
        }
        assert_eq!(note.read(), 5);
        producer.join().unwrap();
        // SAFETY: the producer's thread was joined; `_rx` is never used.
        unsafe { free(raw) };
    });
}
