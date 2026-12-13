//! Multi-thread stress test of the remote-free path: an owner thread allocates buffers and hands them to freer threads
//! (the kernel's other cores), which return them with `give_back` while the owner keeps allocating (and so reclaiming)
//! and freeing locally. Every buffer must come back exactly once: the owner tracks which buffers are out, and a buffer
//! handed out while it is still out (a lost or duplicated return) fails the test. Sizes shrink in debug builds and
//! under miri (which checks the same code for data races, with several scheduler seeds in `cargo xtask ci`).

#![cfg(not(loom))]

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use dma_pool::{AllocError, Local, Shared, SizeClass};

const FREERS: usize = 3;
/// Buffers the owner hands out in total.
const ROUNDS: usize = if cfg!(miri) {
    60
} else if cfg!(debug_assertions) {
    50_000
} else {
    500_000
};

#[test]
fn remote_frees_from_many_threads_return_every_buffer_once() {
    let class = SizeClass::Packet;
    // One chunk: the owner runs out often, so it reclaims often, racing the freers' pushes.
    let max_chunks = 1;
    let buffers = max_chunks * class.per_chunk();
    let links: Vec<AtomicU32> = (0..buffers).map(|_| AtomicU32::new(0)).collect();
    let chunks: Vec<AtomicU64> = (0..max_chunks).map(|_| AtomicU64::new(0)).collect();
    let states: Vec<AtomicU8> = (0..buffers).map(|_| AtomicU8::new(0)).collect();
    let mut free = vec![0u32; buffers];
    let shared = Shared::new(class, &links, &chunks, &states).unwrap();
    let mut local = Local::new(&shared, &mut free).unwrap();
    // Set by the owner before it sends a buffer to a freer, cleared by the freer right before `give_back`: the owner
    // must never be handed a buffer whose flag is still set (a freer still holds it).
    let with_freer: Vec<AtomicBool> = (0..buffers).map(|_| AtomicBool::new(false)).collect();
    let returned = Mutex::new(0usize);

    thread::scope(|s| {
        let mut senders = Vec::new();
        for _ in 0..FREERS {
            let (tx, rx) = mpsc::sync_channel::<u32>(64);
            senders.push(tx);
            let (shared, returned, with_freer) = (&shared, &returned, &with_freer);
            s.spawn(move || {
                let mut n = 0;
                for index in rx {
                    assert!(with_freer[index as usize].swap(false, Ordering::Relaxed), "buffer {index} sent twice");
                    shared.give_back(index);
                    n += 1;
                }
                *returned.lock().unwrap() += n;
            });
        }
        let mut handed = 0;
        let mut local_frees = 0;
        while handed < ROUNDS {
            match local.alloc(|| Some(0)) {
                Ok(buf) => {
                    // Relaxed on purpose: only the pool's own edge (give_back's Release, reclaim's Acquire) makes the
                    // freer's clear visible here; without it this load may still see `true`.
                    let held = with_freer[buf.index as usize].load(Ordering::Relaxed);
                    assert!(!held, "buffer {} handed out while a freer holds it", buf.index);
                    handed += 1;
                    if handed % 5 == 0 {
                        // Some frees stay on the owner.
                        local.free(buf.index);
                        local_frees += 1;
                    } else {
                        with_freer[buf.index as usize].store(true, Ordering::Relaxed);
                        senders[handed % FREERS].send(buf.index).unwrap();
                    }
                }
                Err(AllocError::Exhausted) => thread::yield_now(),
                Err(AllocError::OutOfChunks) => unreachable!("grow never fails here"),
            }
        }
        assert!(local_frees > 0);
        drop(senders);
    });

    // Every freer finished: whatever is still on the remote stack comes back now.
    local.reclaim();
    assert!(*returned.lock().unwrap() > 0, "no remote frees happened");
    assert_eq!(local.free_count(), buffers, "a buffer was lost or returned twice");
    let mut indices: Vec<u32> = (0..buffers).map(|_| local.alloc(|| None).unwrap().index).collect();
    indices.sort_unstable();
    indices.dedup();
    assert_eq!(indices.len(), buffers);
}
