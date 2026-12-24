//! Property test against a model: random sequences of allocations (all classes, aligned layouts, large blocks),
//! frees and reallocs on four simulated cores (one thread; any core may free any block, so remote frees happen),
//! `collect` and `trim`. Live blocks never overlap, are aligned, and keep their contents; at the end, with everything
//! freed and every core trimmed, every page is back in the source.

#![cfg(not(loom))]

mod common;

use std::{alloc::Layout, collections::BTreeMap};

use common::HostPages;
use heap::Heap;
use proptest::prelude::*;

const CORES: usize = 4;

#[derive(Clone, Debug)]
enum Op {
    Alloc { core: usize, size: usize, align_shift: u32, zeroed: bool },
    Free { core: usize, pick: usize },
    Realloc { core: usize, pick: usize, size: usize },
    Collect { core: usize },
    Trim { core: usize },
}

fn size() -> impl Strategy<Value = usize> {
    prop_oneof![
        8 => 1usize..=256,
        4 => 257usize..=4096,
        3 => 4097usize..=32 * 1024,
        1 => 32usize * 1024 + 1..=300 * 1024,
        1 => prop_oneof![Just(1usize << 20), Just((2usize << 20) + 1)],
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let core = 0..CORES;
    prop_oneof![
        10 => (core.clone(), size(), prop_oneof![6 => 0u32..=4, 1 => 5u32..=13], any::<bool>())
            .prop_map(|(core, size, align_shift, zeroed)| Op::Alloc { core, size, align_shift, zeroed }),
        7 => (core.clone(), any::<usize>()).prop_map(|(core, pick)| Op::Free { core, pick }),
        3 => (core.clone(), any::<usize>(), size()).prop_map(|(core, pick, size)| Op::Realloc { core, pick, size }),
        1 => core.clone().prop_map(|core| Op::Collect { core }),
        1 => core.prop_map(|core| Op::Trim { core }),
    ]
}

/// A live block in the model: its layout and the byte it is filled with.
struct Live {
    layout: Layout,
    tag: u8,
}

/// Bytes filled and checked at each end of a block under miri (all of it otherwise): byte-wise accesses to megabyte
/// blocks take minutes there, and the ends are where a neighbour would overlap.
const MIRI_ENDS: usize = 256;

/// The byte ranges of a `len`-byte block that are filled and checked.
fn ranges(len: usize) -> [std::ops::Range<usize>; 2] {
    if cfg!(miri) && len > 2 * MIRI_ENDS { [0..MIRI_ENDS, len - MIRI_ENDS..len] } else { [0..len, len..len] }
}

fn fill(p: *mut u8, len: usize, tag: u8) {
    for r in ranges(len) {
        // SAFETY: the caller passes a live block of at least `len` bytes.
        unsafe { std::ptr::write_bytes(p.add(r.start), tag, r.len()) }
    }
}

fn check(p: *mut u8, len: usize, tag: u8) {
    for r in ranges(len) {
        // SAFETY: the caller passes a live block of at least `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(p.add(r.start), r.len()) };
        assert!(bytes.iter().all(|&b| b == tag), "block {p:p} ({len} bytes) lost its contents");
    }
}

/// Inserts a block into the model after checking it overlaps no live block and is aligned.
fn insert(live: &mut BTreeMap<usize, (*mut u8, Live)>, p: *mut u8, l: Live) {
    let (start, end) = (p.addr(), p.addr() + l.layout.size().max(1));
    assert!(start.is_multiple_of(l.layout.align()), "{p:p} not aligned for {:?}", l.layout);
    if let Some((&s, (_, prev))) = live.range(..=start).next_back() {
        assert!(s + prev.layout.size().max(1) <= start, "{p:p} overlaps the live block at {s:#x}");
    }
    if let Some((&s, _)) = live.range(start..).next() {
        assert!(end <= s, "{p:p} overlaps the live block at {s:#x}");
    }
    live.insert(start, (p, l));
}

fn run(ops: Vec<Op>) {
    let h: Box<Heap<HostPages, CORES>> = Box::new(Heap::new(HostPages::new()));
    let mut live: BTreeMap<usize, (*mut u8, Live)> = BTreeMap::new();
    let mut next_tag = 1u8;
    let mut tag = || {
        next_tag = next_tag.wrapping_add(1).max(1);
        next_tag
    };
    let nth = |live: &BTreeMap<usize, (*mut u8, Live)>, pick: usize| live.keys().nth(pick % live.len()).copied();
    for op in ops {
        match op {
            Op::Alloc { core, size, align_shift, zeroed } => {
                let layout = Layout::from_size_align(size, 1 << align_shift).unwrap();
                // SAFETY: one thread; calls do not overlap.
                let p = unsafe { if zeroed { h.alloc_zeroed(core, layout) } else { h.alloc(core, layout) } };
                assert!(!p.is_null(), "{layout:?} failed");
                if zeroed {
                    check(p, size, 0);
                }
                let t = tag();
                fill(p, size, t);
                insert(&mut live, p, Live { layout, tag: t });
            }
            Op::Free { core, pick } => {
                let Some(key) = (!live.is_empty()).then(|| nth(&live, pick)).flatten() else { continue };
                let (p, l) = live.remove(&key).unwrap();
                check(p, l.layout.size(), l.tag);
                // SAFETY: `p` came from `h` with this layout.
                unsafe { h.dealloc(core, p, l.layout) };
            }
            Op::Realloc { core, pick, size } => {
                let Some(key) = (!live.is_empty()).then(|| nth(&live, pick)).flatten() else { continue };
                let (p, l) = live.remove(&key).unwrap();
                check(p, l.layout.size(), l.tag);
                // SAFETY: `p` came from `h` with this layout; `size` is non-zero.
                let q = unsafe { h.realloc(core, p, l.layout, size) };
                assert!(!q.is_null());
                // The kept prefix (under miri its first bytes only: the old block's middle was never filled there).
                let kept = l.layout.size().min(size);
                check(q, if cfg!(miri) { kept.min(MIRI_ENDS) } else { kept }, l.tag);
                let t = tag();
                fill(q, size, t);
                let layout = Layout::from_size_align(size, l.layout.align()).unwrap();
                insert(&mut live, q, Live { layout, tag: t });
            }
            // SAFETY: one thread.
            Op::Collect { core } => unsafe { h.collect(core) },
            // SAFETY: one thread.
            Op::Trim { core } => unsafe { h.trim(core) },
        }
    }
    for (i, (_, (p, l))) in std::mem::take(&mut live).into_iter().enumerate() {
        check(p, l.layout.size(), l.tag);
        // SAFETY: as above; spread over the cores.
        unsafe { h.dealloc(i % CORES, p, l.layout) };
    }
    for core in 0..CORES {
        // SAFETY: one thread.
        unsafe { h.trim(core) };
    }
    assert_eq!(h.source().pages_out(), 0, "the heap kept pages with nothing live");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: if cfg!(miri) { 3 } else { 256 },
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn heap_matches_the_model(ops in proptest::collection::vec(op(), 1..if cfg!(miri) { 40 } else { 400 })) {
        run(ops);
    }
}

/// A fixed heavy sequence (not shrunk): many blocks of one class across several chunks, freed from other cores in a
/// scrambled order, interleaved with new allocations.
#[test]
fn scrambled_remote_frees_across_chunks() {
    let n = if cfg!(miri) { 150 } else { 20_000 };
    let mut ops = Vec::new();
    for i in 0..n {
        ops.push(Op::Alloc { core: i % 2, size: 700 + i % 300, align_shift: 3, zeroed: false });
        if i % 3 == 2 {
            ops.push(Op::Free { core: (i * 7) % CORES, pick: i * 2_654_435_761 });
        }
    }
    run(ops);
}
