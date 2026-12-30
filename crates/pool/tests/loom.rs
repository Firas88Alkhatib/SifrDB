//! Loom model checks of the remote-free stack's memory ordering: every interleaving (no preemption bound) of freer
//! threads pushing (`give_back`) and the owner taking the stack (`reclaim`) must return each buffer exactly once, and
//! the freer's last write to a buffer must happen before the owner's next use of it. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p dma-pool --release --tests` (the `loom` stage of `cargo xtask ci`).

#![cfg(loom)]

use loom::{cell::UnsafeCell, model::Builder, sync::atomic::Ordering, thread};

use dma_pool::{
    Local, Shared, SizeClass,
    sync::{AtomicU8, AtomicU32, AtomicU64},
};

fn model(f: impl Fn() + Sync + Send + 'static) {
    Builder::new().check(f);
}

/// The shared metadata of a one-chunk block pool plus one fake "buffer content" cell per buffer that a test uses.
struct Pool {
    links: Vec<AtomicU32>,
    chunks: Vec<AtomicU64>,
    states: Vec<AtomicU8>,
    /// What a freer last wrote into buffer `i` (only the first few buffers are used).
    contents: Vec<UnsafeCell<u32>>,
}

const USED: usize = 3;

impl Pool {
    fn new(chunks: usize) -> Pool {
        let n = chunks * SizeClass::Block.per_chunk();
        Pool {
            links: (0..n).map(|_| AtomicU32::new(0)).collect(),
            chunks: (0..chunks).map(|_| AtomicU64::new(0)).collect(),
            states: (0..n).map(|_| AtomicU8::new(0)).collect(),
            contents: (0..USED).map(|_| UnsafeCell::new(0)).collect(),
        }
    }

    fn shared(&self) -> Shared<'_> {
        Shared::new(SizeClass::Block, &self.links, &self.chunks, &self.states).unwrap()
    }
}

/// A pool and its shared part, leaked so threads (`'static`) can use them. A few KiB per model iteration; plain
/// `Box::leak` (not loom's `Arc`, whose leak check would fail).
fn leak() -> (&'static Pool, &'static Shared<'static>) {
    leak_chunks(1)
}

fn leak_chunks(chunks: usize) -> (&'static Pool, &'static Shared<'static>) {
    let pool: &'static Pool = Box::leak(Box::new(Pool::new(chunks)));
    (pool, Box::leak(Box::new(pool.shared())))
}

/// A freer: writes its tag into the buffer (its last use), then gives it back.
fn free_remotely(pool: &Pool, shared: &Shared<'_>, index: u32, tag: u32) {
    // SAFETY: the freer owns the buffer until `give_back`; loom reports a race if the owner's later read is not
    // ordered after this write.
    pool.contents[index as usize].with_mut(|p| unsafe { *p = tag });
    shared.give_back(index);
}

#[test]
fn concurrent_gives_and_reclaims_return_each_buffer_once_with_its_contents() {
    model(|| {
        let (pool, shared) = leak();
        let mut free = vec![0u32; SizeClass::Block.per_chunk()];
        let mut local = Local::new(shared, &mut free).unwrap();
        // Carve the chunk; take buffers 0..USED out.
        let bufs: Vec<u32> = (0..USED).map(|_| local.alloc(|| Some(0)).unwrap().index).collect();
        let before = local.free_count();
        let freers: Vec<_> = bufs[1..]
            .iter()
            .map(|&index| thread::spawn(move || free_remotely(pool, shared, index, 100 + index)))
            .collect();
        // The owner frees buffer 0 locally and reclaims while the freers push, until both came back (a yield lets loom
        // run the freers; without one it does not explore the freers going first).
        local.free(bufs[0]);
        let mut got = 0;
        while got < USED - 1 {
            got += local.reclaim();
            thread::yield_now();
        }
        assert_eq!(local.free_count(), before + USED);
        // Every buffer handed out again carries its freer's write, read without a race.
        let mut seen = Vec::new();
        for _ in 0..USED {
            let index = local.alloc(|| None).unwrap().index;
            if index as usize >= 1 && (index as usize) < USED {
                // SAFETY: the buffer is back with the owner; loom checks the read is ordered after the freer's write.
                let value = pool.contents[index as usize].with(|p| unsafe { *p });
                assert_eq!(value, 100 + index);
            }
            seen.push(index);
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), USED);
        for freer in freers {
            freer.join().unwrap();
        }
        assert_eq!(local.reclaim(), 0);
    });
}

/// The owner grows the pool (`ensure_carved`) while a freer gives a buffer back: it comes back once, apart from the
/// new chunk's.
#[test]
fn growing_while_a_buffer_comes_back_keeps_both() {
    let mut builder = Builder::new();
    // Handing out both chunks at the end is an atomic load per buffer, past loom's default of 1000 steps.
    builder.max_branches = 10_000;
    builder.check(|| {
        let (pool, shared) = leak_chunks(2);
        let n = SizeClass::Block.per_chunk();
        let mut free = vec![0u32; 2 * n];
        let mut local = Local::new(shared, &mut free).unwrap();
        let index = local.alloc(|| Some(0)).unwrap().index;
        let freer = thread::spawn(move || free_remotely(pool, shared, index, 7));
        local.ensure_carved(n + 1, || Some(dma_pool::CHUNK_SIZE as u64)).unwrap();
        let mut got = local.reclaim();
        while got == 0 {
            thread::yield_now();
            got = local.reclaim();
        }
        freer.join().unwrap();
        assert_eq!((got, local.reclaim(), local.free_count()), (1, 0, 2 * n));
        let mut seen = vec![false; 2 * n];
        for _ in 0..2 * n {
            let i = local.alloc(|| None).unwrap().index as usize;
            assert!(!std::mem::replace(&mut seen[i], true), "buffer {i} handed out twice");
        }
    });
}

/// The owner reads a returned buffer's contents right after a reclaim that raced the push (no join in between): the
/// Release/Acquire pair alone must order the freer's write before the read.
#[test]
fn a_reclaimed_buffer_is_ordered_after_the_freers_write() {
    model(|| {
        let (pool, shared) = leak();
        let mut free = vec![0u32; SizeClass::Block.per_chunk()];
        let mut local = Local::new(shared, &mut free).unwrap();
        let index = local.alloc(|| Some(0)).unwrap().index;
        let freer = thread::spawn(move || free_remotely(pool, shared, index, 7));
        // Spins (yielding, so loom runs the freer) until the buffer is back, then reads it before joining.
        while local.reclaim() == 0 {
            thread::yield_now();
        }
        // SAFETY: the buffer is back with the owner; loom checks the read is ordered after the freer's write.
        let value = pool.contents[index as usize].with(|p| unsafe { *p });
        assert_eq!(value, 7);
        freer.join().unwrap();
    });
}

/// Bounded model for the three-thread ABA scenario (unbounded is far too large). Bound 3 covers the ABA window: the
/// freer of `b` preempted between its head load and its CAS while the owner takes the stack, reuses `a`, and `a` is
/// freed again (the second freer and the owner each run once inside that window).
fn model_bounded(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = Builder::new();
    builder.preemption_bound.get_or_insert(3);
    builder.check(f);
}

/// ABA with two freers and an owner that reuses a reclaimed buffer: freer 2 returns `a`; freer 1 returns `b` and may
/// read `head == a` and link `b → a` just before the owner takes the whole stack (with `a`), writes `a`, and lends it
/// back to freer 2, which returns it again, so freer 1's CAS from `a` succeeds against the re-pushed `a`. Every
/// interleaving must hand back `b` once and `a` exactly twice (once per free), never a buffer that is not out, each
/// carrying its last writer's value (owner → freer 2 → owner is ordered: loom reports a race otherwise).
#[test]
fn aba_reuse_while_a_push_is_in_flight() {
    model_bounded(|| {
        let (pool, shared) = leak();
        let mailbox: &'static AtomicU32 = Box::leak(Box::new(AtomicU32::new(0)));
        let mut free = vec![0u32; SizeClass::Block.per_chunk()];
        let mut local = Local::new(shared, &mut free).unwrap();
        let (a, b) = (local.alloc(|| Some(0)).unwrap().index, local.alloc(|| None).unwrap().index);
        let before = local.free_count();
        let freer1 = thread::spawn(move || free_remotely(pool, shared, b, 11));
        let freer2 = thread::spawn(move || {
            free_remotely(pool, shared, a, 21);
            // Wait until the owner lends `a` back.
            while mailbox.load(Ordering::Acquire) == 0 {
                thread::yield_now();
            }
            // SAFETY: `a` is this thread's again (the mailbox's Acquire orders the owner's write before this read).
            assert_eq!(pool.contents[a as usize].with(|p| unsafe { *p }), 30);
            free_remotely(pool, shared, a, 22);
        });
        // Buffers out with a freer, and the value each must carry when it comes back.
        let mut out: Vec<(u32, u32)> = vec![(a, 21), (b, 11)];
        let mut lent_again = false;
        while !out.is_empty() || !lent_again {
            // The reclaimed buffers are on top of the LIFO stack: take them all before freeing any again.
            let back: Vec<u32> = (0..local.reclaim()).map(|_| local.alloc(|| None).unwrap().index).collect();
            for index in back {
                let at = out.iter().position(|&(i, _)| i == index);
                let (_, tag) = out.swap_remove(at.unwrap_or_else(|| panic!("buffer {index} came back but is not out")));
                // SAFETY: the buffer is back with the owner; loom checks the read is ordered after the freer's write.
                assert_eq!(pool.contents[index as usize].with(|p| unsafe { *p }), tag);
                if index == a && !lent_again {
                    // Reuse `a` at once (while freer 1's push may still be in flight), then lend it to freer 2.
                    // SAFETY: the owner holds `a` now.
                    pool.contents[a as usize].with_mut(|p| unsafe { *p = 30 });
                    lent_again = true;
                    out.push((a, 22));
                    mailbox.store(1, Ordering::Release);
                } else {
                    local.free(index);
                }
            }
            thread::yield_now();
        }
        freer1.join().unwrap();
        freer2.join().unwrap();
        assert_eq!(local.reclaim(), 0, "a buffer came back twice");
        // `a` (after its second return) and `b` were freed locally in the loop: the whole chunk is free, once.
        assert_eq!(local.free_count(), before + 2);
        assert_eq!(local.free_count(), SizeClass::Block.per_chunk());
    });
}
