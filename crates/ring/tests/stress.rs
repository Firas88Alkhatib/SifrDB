//! Two-thread stress tests: a producer and a consumer thread move a numbered sequence through a small ring with a mix
//! of single and batch operations; the consumer checks that every number arrives once, in order. Sizes shrink in debug
//! builds and under miri (which checks the same code for data races and leaks).

#![cfg(not(loom))]

use std::{hint::spin_loop, mem::MaybeUninit, thread};

use spsc_ring::Ring;

/// Items per run: millions in release, enough to wrap the ring many times in debug, a few thousand under miri.
const ITEMS: u64 = if cfg!(miri) {
    2_000
} else if cfg!(debug_assertions) {
    2_000_000
} else {
    20_000_000
};

/// Waits for the other side. Under miri, yielding lets the other thread run sooner.
fn backoff() {
    if cfg!(miri) {
        thread::yield_now();
    } else {
        spin_loop();
    }
}

#[test]
fn sequence_survives_mixed_single_and_batch_operations() {
    let ring: Ring<u64, 64> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    thread::scope(|s| {
        s.spawn(move || {
            let mut next = 0u64;
            let mut batch = [0u64; 24];
            while next < ITEMS {
                match next % 3 {
                    0 => {
                        if tx.try_push(next).is_ok() {
                            next += 1;
                        } else {
                            backoff();
                        }
                    }
                    1 => {
                        let n = (ITEMS - next).min(batch.len() as u64) as usize;
                        for (i, slot) in batch[..n].iter_mut().enumerate() {
                            *slot = next + i as u64;
                        }
                        let written = tx.push_slice(&batch[..n]);
                        if written == 0 {
                            backoff();
                        }
                        next += written as u64;
                    }
                    _ => {
                        let end = ITEMS.min(next + 7);
                        let written = tx.push_iter(next..end);
                        if written == 0 {
                            backoff();
                        }
                        next += written as u64;
                    }
                }
            }
        });
        let mut expected = 0u64;
        let mut out = [0u64; 16];
        let mut out_uninit = [MaybeUninit::<u64>::uninit(); 32];
        while expected < ITEMS {
            let got = match expected % 4 {
                0 => match rx.try_pop() {
                    Some(v) => {
                        assert_eq!(v, expected);
                        1
                    }
                    None => 0,
                },
                1 => {
                    let n = rx.pop_slice(&mut out);
                    for (i, v) in out[..n].iter().enumerate() {
                        assert_eq!(*v, expected + i as u64);
                    }
                    n
                }
                2 => {
                    let n = rx.pop_batch(&mut out_uninit);
                    for (i, v) in out_uninit[..n].iter().enumerate() {
                        // SAFETY: `pop_batch` initialized `out_uninit[..n]`.
                        assert_eq!(unsafe { v.assume_init() }, expected + i as u64);
                    }
                    n
                }
                _ => {
                    let mut i = expected;
                    rx.consume(40, |v| {
                        assert_eq!(v, i);
                        i += 1;
                    })
                }
            };
            if got == 0 {
                backoff();
            }
            expected += got as u64;
        }
        assert_eq!(rx.try_pop(), None);
    });
    assert!(ring.is_empty());
}

/// Heap-owning items: the consumer stops early, the ring drops what is left. Miri reports a leak or a double free.
#[test]
fn owned_items_are_moved_once_and_leftovers_dropped() {
    const OWNED: u64 = if cfg!(miri) { 500 } else { 200_000 };
    let ring: Ring<Box<u64>, 16> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    thread::scope(|s| {
        s.spawn(move || {
            let mut next = 0u64;
            while next < OWNED {
                match tx.try_push(Box::new(next)) {
                    Ok(()) => next += 1,
                    Err(_) => backoff(),
                }
            }
        });
        let mut expected = 0u64;
        // Leave some items in the ring.
        while expected < OWNED - 10 {
            let max = (OWNED - 10 - expected).min(5) as usize;
            let got = rx.consume(max, |v| {
                assert_eq!(*v, expected);
                expected += 1;
            });
            if got == 0 {
                backoff();
            }
        }
    });
    assert_eq!(ring.len(), 10);
}

/// Owned items through the batch paths (`push_iter` in, `pop_batch` out) with every `len` snapshot checked while the
/// other side runs: from the producer, the consumer and a third thread with no handle. The ring is small (8) so the
/// sides keep catching up with each other and the batches are cut and split at the end of the slot array.
#[test]
fn owned_batches_with_len_snapshots_from_three_threads() {
    const OWNED: u64 = if cfg!(miri) { 600 } else { 300_000 };
    const N: usize = 8;
    let ring: Ring<Box<u64>, N> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    let observations = thread::scope(|s| {
        let ring = &ring;
        let done = &done;
        let observer = s.spawn(move || {
            let mut observations = 0u64;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let len = ring.len();
                assert!(len <= N, "ring len {len}");
                observations += 1;
                backoff();
            }
            observations
        });
        s.spawn(move || {
            let mut next = 0u64;
            while next < OWNED {
                assert!(tx.len() <= N);
                let end = OWNED.min(next + 5);
                let written = tx.push_iter((next..end).map(Box::new));
                if written == 0 {
                    backoff();
                }
                next += written as u64;
            }
        });
        let mut expected = 0u64;
        let mut out = [const { MaybeUninit::<Box<u64>>::uninit() }; 6];
        while expected < OWNED {
            assert!(rx.len() <= N);
            let n = rx.pop_batch(&mut out);
            for slot in &mut out[..n] {
                // SAFETY: `pop_batch` initialized `out[..n]`; each is moved out once.
                assert_eq!(*unsafe { slot.assume_init_read() }, expected);
                expected += 1;
            }
            if n == 0 {
                backoff();
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        observer.join().unwrap()
    });
    assert!(observations > 0, "the observer ran");
    assert!(ring.is_empty());
}
