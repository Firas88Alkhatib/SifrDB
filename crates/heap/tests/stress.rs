//! Multi-thread stress test: four threads act as four cores of one heap. Each allocates blocks of random sizes (small
//! classes, aligned layouts, large blocks), fills them with its own pattern, frees some itself and sends others to a
//! random other thread, which checks the pattern and frees them there (remote frees, racing the owner's allocations
//! and drains). A block handed to two holders at once, a lost remote free or a torn link shows up as a pattern
//! mismatch, a crash, or pages left in the source after every core is trimmed. Sizes shrink in debug builds and under
//! miri (which checks the same code for data races, with several scheduler seeds in `cargo xtask ci`).
//!
//! Every thread sets the shared stop flag when it exits, by panic too (a drop guard), and every wait checks it, so a
//! failure fails the test instead of hanging it.

#![cfg(not(loom))]

mod common;

use std::{
    alloc::Layout,
    sync::{
        Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
};

use common::HostPages;
use heap::Heap;

const THREADS: usize = 4;
const ROUNDS: usize = if cfg!(miri) {
    100
} else if cfg!(debug_assertions) {
    40_000
} else {
    400_000
};

/// A block in flight between threads: pointer, layout, fill byte.
struct Sent {
    p: *mut u8,
    size: usize,
    align: usize,
    tag: u8,
}

// SAFETY: the block is handed over whole: the sender never touches it again.
unsafe impl Send for Sent {}

/// Sets the stop flag when its thread ends, by panic too.
struct StopOnExit<'a>(&'a AtomicBool);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

fn xorshift(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

fn pick_layout(r: u64) -> Layout {
    let size = match r % 100 {
        0..=59 => 1 + (r >> 8) as usize % 256,
        60..=84 => 257 + (r >> 8) as usize % 4000,
        85..=96 => 4097 + (r >> 8) as usize % (28 * 1024),
        _ => 32 * 1024 + 1 + (r >> 8) as usize % (200 * 1024),
    };
    let align = if (r >> 40) % 8 == 0 { 1 << ((r >> 44) % 13) } else { 8 };
    Layout::from_size_align(size, align).unwrap()
}

/// Whether only the first and last 64 bytes of a block are filled and checked: in optimized builds (speed) and under
/// miri (byte-wise accesses are slow there); enough to catch a block shared by two holders.
const ENDS_ONLY: bool = !cfg!(debug_assertions) || cfg!(miri);

fn ranges(size: usize) -> [std::ops::Range<usize>; 2] {
    if ENDS_ONLY && size > 128 { [0..64, size - 64..size] } else { [0..size, size..size] }
}

fn fill(p: *mut u8, size: usize, tag: u8) {
    for r in ranges(size) {
        // SAFETY: the caller passes a block it owns of at least `size` bytes.
        unsafe { std::ptr::write_bytes(p.add(r.start), tag, r.len()) }
    }
}

fn check(p: *mut u8, size: usize, tag: u8, me: usize) {
    for r in ranges(size) {
        // SAFETY: the caller passes a block it owns of at least `size` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(p.add(r.start), r.len()) };
        assert!(bytes.iter().all(|&b| b == tag), "thread {me}: block {p:p} ({size} bytes) was overwritten");
    }
}

#[test]
fn threads_as_cores_allocate_and_free_across_each_other() {
    let h: Box<Heap<HostPages, THREADS>> = Box::new(Heap::new(HostPages::new()));
    let stop = AtomicBool::new(false);
    let done = AtomicUsize::new(0);
    let remote_frees = AtomicUsize::new(0);
    let barrier = Barrier::new(THREADS);
    let mut senders: Vec<SyncSender<Sent>> = Vec::new();
    let mut receivers: Vec<Receiver<Sent>> = Vec::new();
    for _ in 0..THREADS {
        let (tx, rx) = mpsc::sync_channel(256);
        senders.push(tx);
        receivers.push(rx);
    }
    thread::scope(|s| {
        for (me, rx) in receivers.into_iter().enumerate() {
            let (h, stop, done, remote_frees, barrier) = (&*h, &stop, &done, &remote_frees, &barrier);
            let senders: Vec<SyncSender<Sent>> = senders.clone();
            s.spawn(move || {
                let _guard = StopOnExit(stop);
                let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ ((me as u64 + 1) * 0x1234_5678);
                let mut own: Vec<(*mut u8, Layout, u8)> = Vec::new();
                let mut freed_here = 0;
                let receive = |freed_here: &mut usize| {
                    while let Ok(sent) = rx.try_recv() {
                        let p = sent.p;
                        check(p, sent.size, sent.tag, me);
                        let l = Layout::from_size_align(sent.size, sent.align).unwrap();
                        // SAFETY: the sender allocated `p` with `l` and gave it up; we act as core `me` alone.
                        unsafe { h.dealloc(me, p, l) };
                        *freed_here += 1;
                    }
                };
                barrier.wait();
                for round in 0..ROUNDS {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let r = xorshift(&mut seed);
                    let l = pick_layout(r);
                    // SAFETY: we act as core `me` alone.
                    let p = unsafe { h.alloc(me, l) };
                    assert!(!p.is_null(), "thread {me}: {l:?} failed");
                    assert!(p.addr().is_multiple_of(l.align()));
                    let tag = (me as u8) << 6 | (round as u8 & 63);
                    fill(p, l.size(), tag);
                    match (r >> 20) % 4 {
                        // Send it to another thread.
                        0 | 1 => {
                            let to = (me + 1 + (r >> 24) as usize % (THREADS - 1)) % THREADS;
                            let sent = Sent { p, size: l.size(), align: l.align(), tag };
                            match senders[to].try_send(sent) {
                                Ok(()) => {}
                                Err(TrySendError::Full(back) | TrySendError::Disconnected(back)) => {
                                    own.push((back.p, l, tag))
                                }
                            }
                        }
                        _ => own.push((p, l, tag)),
                    }
                    // Free some of our own (keeps a working set of up to ~64 blocks).
                    while own.len() > 64 || (!own.is_empty() && (r >> 32) % 3 == 0 && own.len() > 8) {
                        let i = (xorshift(&mut seed) as usize) % own.len();
                        let (p, l, tag) = own.swap_remove(i);
                        check(p, l.size(), tag, me);
                        // SAFETY: ours, allocated with `l`.
                        unsafe { h.dealloc(me, p, l) };
                        if own.len() <= 64 {
                            break;
                        }
                    }
                    if round % 16 == 0 {
                        receive(&mut freed_here);
                    }
                }
                for (p, l, tag) in own.drain(..) {
                    check(p, l.size(), tag, me);
                    // SAFETY: ours.
                    unsafe { h.dealloc(me, p, l) };
                }
                done.fetch_add(1, Ordering::SeqCst);
                // Keep freeing what others send until every thread finished sending.
                while done.load(Ordering::SeqCst) < THREADS {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    receive(&mut freed_here);
                    thread::yield_now();
                }
                receive(&mut freed_here);
                remote_frees.fetch_add(freed_here, Ordering::SeqCst);
            });
        }
        drop(senders);
    });
    assert!(!stop.load(Ordering::SeqCst), "a thread failed");
    let remote = remote_frees.load(Ordering::SeqCst);
    assert!(remote > ROUNDS / 4, "only {remote} remote frees: the threads did not exchange blocks");
    for core in 0..THREADS {
        // SAFETY: the threads are joined; one thread acts as each core in turn.
        unsafe { h.trim(core) };
    }
    assert_eq!(h.source().pages_out(), 0, "pages left after freeing everything");
}

/// Remote frees racing span release: two threads (cores) allocate 32 KiB blocks (two per span, so spans empty and are
/// released all the time), free one of each pair themselves and send the other to the other thread, which writes it
/// (its last use) and frees it remotely. The owner drains those frees while its own frees release spans: a span or
/// chunk released while a block of it is still out (or waiting on the stack) would be carved again and hand that block
/// to a second holder (a pattern mismatch), or the chunk would go back to the source while in use (miri reports it).
#[test]
fn remote_frees_race_span_release() {
    const PAIRS: usize = if cfg!(miri) {
        60
    } else if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    const SIZE: usize = 32 * 1024;
    let h: Box<Heap<HostPages, 2>> = Box::new(Heap::new(HostPages::new()));
    let stop = AtomicBool::new(false);
    let barrier = Barrier::new(2);
    let remote = AtomicUsize::new(0);
    let shrinks = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let (tx0, rx0) = mpsc::sync_channel::<Sent>(64);
    let (tx1, rx1) = mpsc::sync_channel::<Sent>(64);
    let l = Layout::from_size_align(SIZE, 8).unwrap();
    thread::scope(|s| {
        for (me, (tx, rx)) in [(tx1, rx0), (tx0, rx1)].into_iter().enumerate() {
            let (h, stop, barrier, remote, shrinks, done) = (&*h, &stop, &barrier, &remote, &shrinks, &done);
            s.spawn(move || {
                let _guard = StopOnExit(stop);
                let mut freed = 0;
                let mut last_units = 0;
                let mut seen_shrink = 0;
                let receive = |freed: &mut usize| {
                    while let Ok(sent) = rx.try_recv() {
                        check(sent.p, SIZE, sent.tag, me);
                        // The freer's last write, then the remote free.
                        fill(sent.p, SIZE, !sent.tag);
                        // SAFETY: the other thread allocated it with `l` and gave it up; we act as core `me` alone.
                        unsafe { h.dealloc(me, sent.p, l) };
                        *freed += 1;
                    }
                };
                barrier.wait();
                for i in 0..PAIRS {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let tag = ((me as u8) << 7) | (i as u8 & 0x7F);
                    // SAFETY: we act as core `me` alone.
                    let (a, b) = unsafe { (h.alloc(me, l), h.alloc(me, l)) };
                    assert!(!a.is_null() && !b.is_null(), "thread {me}: allocation failed");
                    fill(a, SIZE, tag);
                    fill(b, SIZE, tag ^ 0x55);
                    let mut sent = Sent { p: b, size: SIZE, align: 8, tag: tag ^ 0x55 };
                    loop {
                        match tx.try_send(sent) {
                            Ok(()) => break,
                            Err(TrySendError::Full(back)) => {
                                sent = back;
                                receive(&mut freed);
                                if stop.load(Ordering::Relaxed) {
                                    return;
                                }
                                thread::yield_now();
                            }
                            Err(TrySendError::Disconnected(_)) => panic!("thread {me}: peer gone"),
                        }
                    }
                    check(a, SIZE, tag, me);
                    // SAFETY: ours, allocated with `l`.
                    unsafe { h.dealloc(me, a, l) };
                    receive(&mut freed);
                    if i % 64 == 0 {
                        // SAFETY: we act as core `me` alone.
                        let units = unsafe { h.stats(me) }.units_in_spans;
                        seen_shrink += usize::from(units < last_units);
                        last_units = units;
                    }
                    if i % 1000 == 999 {
                        // SAFETY: we act as core `me` alone.
                        unsafe { h.collect(me) };
                    }
                }
                done.fetch_add(1, Ordering::SeqCst);
                while done.load(Ordering::SeqCst) < 2 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    receive(&mut freed);
                    thread::yield_now();
                }
                receive(&mut freed);
                remote.fetch_add(freed, Ordering::SeqCst);
                shrinks.fetch_add(seen_shrink, Ordering::SeqCst);
            });
        }
    });
    assert!(!stop.load(Ordering::SeqCst), "a thread failed");
    assert_eq!(remote.load(Ordering::SeqCst), 2 * PAIRS, "every sent block was freed remotely");
    if !cfg!(miri) {
        assert!(shrinks.load(Ordering::SeqCst) > 0, "no span was ever released during the run");
    }
    for core in 0..2 {
        // SAFETY: the threads are joined; one thread acts as each core in turn.
        unsafe { h.trim(core) };
    }
    assert_eq!(h.source().pages_out(), 0, "pages left after freeing everything");
}
