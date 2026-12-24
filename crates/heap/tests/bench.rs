//! Micro-benchmarks, logged and not asserted: `cargo test -p heap --release --test bench -- --ignored --nocapture`.
//! Alloc+free pairs and batches of 256 per size, on one thread and on four threads at once (each its own core), with
//! the host's `std` allocator (glibc malloc) alongside for scale. The in-QEMU figures (`memory::heap_allocator` tests,
//! `measure_*`) are the ones that count for the kernel.

#![cfg(not(loom))]

mod common;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::Barrier,
    thread,
    time::Instant,
};

use common::HostPages;
use heap::Heap;

const SIZES: [usize; 8] = [16, 64, 256, 1024, 4096, 32768, 65536, 1 << 20];
const BATCH: usize = 256;

type H = Heap<HostPages, 4>;

fn rounds(size: usize) -> usize {
    if size > 32768 { 20_000 } else { 2_000_000 }
}

/// Nanoseconds per alloc+free pair of `size` through `alloc`/`free`.
fn pairs(size: usize, alloc: impl Fn(Layout) -> *mut u8, free: impl Fn(*mut u8, Layout)) -> f64 {
    let l = Layout::from_size_align(size, 8).unwrap();
    let n = rounds(size);
    let t = Instant::now();
    for _ in 0..n {
        let p = alloc(l);
        black_box(p);
        free(p, l);
    }
    t.elapsed().as_nanos() as f64 / n as f64
}

/// Nanoseconds per alloc+free in batches of `BATCH`.
fn batches(size: usize, alloc: impl Fn(Layout) -> *mut u8, free: impl Fn(*mut u8, Layout)) -> f64 {
    let l = Layout::from_size_align(size, 8).unwrap();
    let n = (rounds(size) / BATCH).max(8);
    let mut held = vec![std::ptr::null_mut(); BATCH];
    let t = Instant::now();
    for _ in 0..n {
        for p in held.iter_mut() {
            *p = alloc(l);
        }
        for &p in held.iter() {
            free(p, l);
        }
    }
    t.elapsed().as_nanos() as f64 / (n * BATCH) as f64
}

fn heap_fns(h: &H, core: usize) -> (impl Fn(Layout) -> *mut u8 + '_, impl Fn(*mut u8, Layout) + '_) {
    // SAFETY: each thread passes its own core id; calls never overlap on one core.
    (move |l| unsafe { h.alloc(core, l) }, move |p, l| unsafe { h.dealloc(core, p, l) })
}

fn system_fns() -> (impl Fn(Layout) -> *mut u8, impl Fn(*mut u8, Layout)) {
    // SAFETY: valid layouts; each block freed once with its layout.
    (|l| unsafe { System.alloc(l) }, |p, l| unsafe { System.dealloc(p, l) })
}

#[test]
#[ignore]
fn bench_one_thread() {
    let h: Box<H> = Box::new(Heap::new(HostPages::new()));
    for size in SIZES {
        let (a, f) = heap_fns(&h, 0);
        pairs(size, &a, &f);
        let (hp, hb) = (pairs(size, &a, &f), batches(size, &a, &f));
        let (sa, sf) = system_fns();
        let (sp, sb) = (pairs(size, &sa, &sf), batches(size, &sa, &sf));
        println!(
            "one thread, {size:>8} B: heap pair {hp:6.1} ns, batch {hb:6.1} ns | std pair {sp:6.1} ns, batch {sb:6.1} \
             ns"
        );
    }
}

#[test]
#[ignore]
fn bench_four_threads() {
    let h: Box<H> = Box::new(Heap::new(HostPages::new()));
    for size in SIZES {
        for system in [false, true] {
            let barrier = Barrier::new(4);
            let results: Vec<(f64, f64)> = thread::scope(|s| {
                let handles: Vec<_> = (0..4)
                    .map(|core| {
                        let (h, barrier) = (&*h, &barrier);
                        s.spawn(move || {
                            barrier.wait();
                            if system {
                                let (a, f) = system_fns();
                                (pairs(size, &a, &f), batches(size, &a, &f))
                            } else {
                                let (a, f) = heap_fns(h, core);
                                (pairs(size, &a, &f), batches(size, &a, &f))
                            }
                        })
                    })
                    .collect();
                handles.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let worst_pair = results.iter().map(|r| r.0).fold(0.0, f64::max);
            let worst_batch = results.iter().map(|r| r.1).fold(0.0, f64::max);
            let who = if system { "std " } else { "heap" };
            println!(
                "four threads, {size:>8} B, {who}: worst pair {worst_pair:6.1} ns, worst batch {worst_batch:6.1} ns"
            );
        }
    }
}
