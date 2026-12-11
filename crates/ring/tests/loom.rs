//! Loom model checks of the ring's memory ordering: every interleaving (exhaustive, no preemption bound) of a producer
//! and a consumer thread must deliver each item once, in order, and drop leftovers. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p spsc-ring --release --tests` (the `loom` stage of `cargo xtask ci`).

#![cfg(loom)]

use loom::{model::Builder, sync::Arc, thread};
use spsc_ring::Ring;

/// Explores every interleaving (no preemption bound): these models are small enough to finish in about a second in
/// release. If one grows too slow, bound it (`LOOM_MAX_PREEMPTIONS`; loom's docs suggest 2–3).
fn model(f: impl Fn() + Sync + Send + 'static) {
    // `Builder::new` leaves the bound unset unless `LOOM_MAX_PREEMPTIONS` is.
    Builder::new().check(f);
}

/// A heap ring shared with spawned threads (`loom::thread::spawn` needs `'static`). Freed by [`free`] after joining.
fn leak<T, const N: usize>() -> (*mut Ring<T, N>, &'static Ring<T, N>) {
    let raw = Box::into_raw(Box::new(Ring::new()));
    // SAFETY: `raw` is a live allocation, freed only by `free` after every user is gone.
    (raw, unsafe { &*raw })
}

/// # Safety
/// Every reference to the ring (handles included) must be gone.
unsafe fn free<T, const N: usize>(raw: *mut Ring<T, N>) {
    // SAFETY: `raw` came from `Box::into_raw` and the caller guarantees no references remain.
    drop(unsafe { Box::from_raw(raw) });
}

#[test]
fn single_items_arrive_in_order() {
    model(|| {
        let (raw, ring) = leak::<u32, 2>();
        let (mut tx, mut rx) = ring.split().unwrap();
        let producer = thread::spawn(move || {
            for i in 0..3 {
                while tx.try_push(i).is_err() {
                    thread::yield_now();
                }
            }
        });
        for i in 0..3 {
            loop {
                if let Some(v) = rx.try_pop() {
                    assert_eq!(v, i);
                    break;
                }
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        assert_eq!(rx.try_pop(), None);
        // SAFETY: the producer's thread was joined and `rx` is not used again (handles have no `Drop`).
        unsafe { free(raw) };
    });
}

#[test]
fn batches_arrive_in_order() {
    model(|| {
        let (raw, ring) = leak::<u32, 4>();
        let (mut tx, mut rx) = ring.split().unwrap();
        const ITEMS: [u32; 5] = [10, 11, 12, 13, 14];
        let producer = thread::spawn(move || {
            let mut sent = 0;
            while sent < ITEMS.len() {
                let n = tx.push_slice(&ITEMS[sent..]);
                if n == 0 {
                    thread::yield_now();
                }
                sent += n;
            }
        });
        let mut got = Vec::new();
        let mut out = [0; 3];
        while got.len() < ITEMS.len() {
            let n = rx.pop_slice(&mut out);
            if n == 0 {
                thread::yield_now();
            }
            got.extend_from_slice(&out[..n]);
        }
        producer.join().unwrap();
        assert_eq!(got, ITEMS);
        // SAFETY: as in `single_items_arrive_in_order`.
        unsafe { free(raw) };
    });
}

/// Owned items through `push_iter` and `consume`; the consumer stops early and the ring drops the rest. Loom fails
/// the model if an `Arc` leaks, and a double drop would underflow its count.
#[test]
fn owned_items_through_push_iter_and_consume() {
    model(|| {
        let (raw, ring) = leak::<Arc<u32>, 2>();
        let (mut tx, mut rx) = ring.split().unwrap();
        let producer = thread::spawn(move || {
            let mut items = (0..3).map(Arc::new).peekable();
            while items.peek().is_some() {
                if tx.push_iter(&mut items) == 0 {
                    thread::yield_now();
                }
            }
        });
        let mut next = 0;
        while next < 2 {
            let n = rx.consume(2, |v| {
                assert_eq!(*v, next);
                next += 1;
            });
            if n == 0 {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        // SAFETY: as in `single_items_arrive_in_order`. The drop frees the item still in the ring.
        unsafe { free(raw) };
    });
}
