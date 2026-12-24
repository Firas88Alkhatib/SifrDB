//! The memtable against a `BTreeMap` model: random sequences of inserts, deletes, lookups, seeks, ranges and full
//! iterations, with small and large keys and values, in small chunks (every part size path; also sizes that are no
//! power of two) and a 4 KiB one, under a generous cap (it must agree with the model exactly) and a tight one (a
//! refused write changes nothing, only writes that need memory are refused, the cap is never passed, a write refused
//! as full fits a new memtable), with a source that charges exact sizes or rounds to powers of two. Also checks the
//! garbage count and that every block is freed. Runs under miri with a few cases (no failure persistence there).

use std::{cell::RefCell, collections::BTreeMap, ops::Bound, ptr::NonNull, rc::Rc};

use memtable::{ChunkSource, Config, Error, Global, Lookup, Memtable};
use proptest::{prelude::*, test_runner::Config as RunnerConfig};

type Model = BTreeMap<Vec<u8>, (Option<Vec<u8>>, u64)>;

/// Global allocator counting live blocks and their footprint; with `pow2`, footprints round up to a power of two
/// (as the kernel heap's page runs).
#[derive(Clone, Default)]
struct Counted {
    live: Rc<RefCell<(usize, usize)>>,
    pow2: bool,
}

// SAFETY: forwards to `Global`.
unsafe impl ChunkSource for Counted {
    fn alloc(&mut self, layout: std::alloc::Layout) -> Option<NonNull<u8>> {
        let p = Global.alloc(layout)?;
        let fp = self.footprint(layout);
        let mut c = self.live.borrow_mut();
        c.0 += 1;
        c.1 += fp;
        Some(p)
    }

    unsafe fn free(&mut self, ptr: NonNull<u8>, layout: std::alloc::Layout) {
        let fp = self.footprint(layout);
        let mut c = self.live.borrow_mut();
        c.0 -= 1;
        c.1 -= fp;
        // SAFETY: from `Global.alloc` with this layout.
        unsafe { Global.free(ptr, layout) }
    }

    fn footprint(&self, layout: std::alloc::Layout) -> usize {
        if self.pow2 { layout.size().next_power_of_two() } else { layout.size() }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Insert(u8, Vec<u8>),
    Delete(u8),
    Get(u8),
    Seek(u8),
    Range(Bound<u8>, Bound<u8>),
    Iter,
}

fn key(k: u8) -> Vec<u8> {
    // Keys that tie on their 8-byte prefix (zero bytes, a common start), and keys larger than a 256-byte chunk.
    match k % 7 {
        0 => vec![],
        1 => vec![k],
        2 => vec![b'p', b'r', b'e', b'f', b'i', b'x', b'e', b's', k],
        3 => vec![b'p', b'r', b'e', b'f', b'i', b'x', b'e', b's'],
        4 => vec![b'L'; 50 + k as usize * 23],
        5 => vec![b'z'; k as usize],
        _ => vec![0; k as usize % 11],
    }
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 0..24),
        2 => (0usize..120).prop_map(|n| vec![b'v'; n]),
        1 => (100usize..1500).prop_map(|n| (0..n).map(|i| i as u8).collect()),
    ]
}

fn bound() -> impl Strategy<Value = Bound<u8>> {
    prop_oneof![Just(Bound::Unbounded), (0u8..30).prop_map(Bound::Included), (0u8..30).prop_map(Bound::Excluded)]
}

fn op() -> impl Strategy<Value = Op> {
    let k = 0u8..30;
    prop_oneof![
        6 => (k.clone(), value()).prop_map(|(k, v)| Op::Insert(k, v)),
        2 => k.clone().prop_map(Op::Delete),
        2 => k.clone().prop_map(Op::Get),
        1 => k.prop_map(Op::Seek),
        1 => (bound(), bound()).prop_map(|(a, b)| Op::Range(a, b)),
        1 => Just(Op::Iter),
    ]
}

fn owned(it: memtable::Iter<'_>) -> Vec<(Vec<u8>, Option<Vec<u8>>, u64)> {
    it.map(|(k, e)| match e {
        Lookup::Value(v, s) => (k.to_vec(), Some(v.to_vec()), s),
        Lookup::Deleted(s) => (k.to_vec(), None, s),
    })
    .collect()
}

fn model_range(model: &Model, lo: Bound<Vec<u8>>, hi: Bound<Vec<u8>>) -> Vec<(Vec<u8>, Option<Vec<u8>>, u64)> {
    // BTreeMap panics on an empty or inverted range; the memtable yields nothing.
    let inverted = match (&lo, &hi) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b || (a == b && !matches!((&lo, &hi), (Bound::Included(_), Bound::Included(_))))
        }
        _ => false,
    };
    if inverted {
        return Vec::new();
    }
    model.range((lo, hi)).map(|(k, (v, s))| (k.clone(), v.clone(), *s)).collect()
}

fn as_bytes(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(k) => Bound::Included(k),
        Bound::Excluded(k) => Bound::Excluded(k),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn run(ops: &[Op], chunk_size: usize, cap: usize, seed: u64, pow2: bool) -> Result<(), TestCaseError> {
    let src = Counted { live: Rc::default(), pow2 };
    let fp = |n: usize| if pow2 { n.next_power_of_two() } else { n };
    let config = Config { chunk_size, cap, seed };
    let mut m = Memtable::new(config, src.clone()).unwrap();
    let mut model = Model::new();
    // Value slot bytes ever allocated, and each key's slot size: garbage = slots - live value bytes.
    let mut slots = 0usize;
    let mut caps: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
    let mut seq = 0u64;
    for op in ops {
        seq += 1;
        match op {
            Op::Insert(k, _) | Op::Delete(k) => {
                let k = key(*k);
                let v = match op {
                    Op::Insert(_, v) => Some(v.clone()),
                    _ => None,
                };
                let used = m.bytes_used();
                let r = match &v {
                    Some(v) => m.insert(&k, v, seq),
                    None => m.delete(&k, seq),
                };
                let len = v.as_ref().map_or(0, Vec::len);
                let slot = caps.get(&k).copied();
                match r {
                    Ok(()) => {
                        if slot.is_none_or(|c| len > c) {
                            slots += len;
                            caps.insert(k.clone(), len);
                        }
                        model.insert(k, (v, seq));
                    }
                    Err(e @ (Error::Full | Error::NeverFits)) => {
                        prop_assert_eq!(m.bytes_used(), used, "a refused write takes nothing");
                        prop_assert!(slot.is_none_or(|c| len > c), "a write needing no memory was refused");
                        // At most a chunk and two blocks with their headers: the node (header, a tower of 16-byte
                        // links, key) and the value, each rounded up to 8.
                        let node = 16 + 32 + memtable::MAX_HEIGHT * 16 + k.len() + 8;
                        let worst = fp(chunk_size) + fp(node) + fp(16 + len + 8);
                        if e == Error::Full {
                            prop_assert!(used + worst > cap, "refused with room: used {}, cap {}", used, cap);
                            // Full means a new memtable takes it (or, with another tower height, never fits).
                            let mut fresh = Memtable::new(config, Global).unwrap();
                            let again = match &v {
                                Some(v) => fresh.insert(&k, v, seq),
                                None => fresh.delete(&k, seq),
                            };
                            prop_assert!(again != Err(Error::Full), "full again in an empty memtable");
                        } else {
                            prop_assert!(worst > cap, "never fits, yet {} <= cap {}", worst, cap);
                        }
                    }
                    Err(e) => prop_assert!(false, "{:?}", e),
                }
                prop_assert!(m.bytes_used() <= cap);
                prop_assert_eq!(m.bytes_used(), src.live.borrow().1);
            }
            Op::Get(k) => {
                let k = key(*k);
                let want = model.get(&k).map(|(v, s)| match v {
                    Some(v) => Lookup::Value(v, *s),
                    None => Lookup::Deleted(*s),
                });
                prop_assert_eq!(m.get(&k), want);
            }
            Op::Seek(k) => {
                let k = key(*k);
                prop_assert_eq!(owned(m.seek(&k)), model_range(&model, Bound::Included(k.clone()), Bound::Unbounded));
            }
            Op::Range(a, b) => {
                let a = a.map(key);
                let b = b.map(key);
                let got = owned(m.range((as_bytes(&a), as_bytes(&b))));
                prop_assert_eq!(got, model_range(&model, a, b));
            }
            Op::Iter => {
                prop_assert_eq!(owned(m.iter()), model_range(&model, Bound::Unbounded, Bound::Unbounded));
            }
        }
    }
    let live: usize = model.values().map(|(v, _)| v.as_ref().map_or(0, Vec::len)).sum();
    prop_assert_eq!(m.garbage(), slots - live);
    prop_assert_eq!(m.len(), model.len());
    prop_assert_eq!(owned(m.iter()), model_range(&model, Bound::Unbounded, Bound::Unbounded));
    let frozen = m.freeze();
    for k in model.keys() {
        prop_assert_eq!(frozen.get(k).map(|l| l.seq()), Some(model[k].1));
    }
    drop(frozen);
    prop_assert_eq!(*src.live.borrow(), (0, 0), "every block freed");
    Ok(())
}

fn runner() -> RunnerConfig {
    if cfg!(miri) {
        RunnerConfig { cases: 3, failure_persistence: None, ..RunnerConfig::default() }
    } else {
        RunnerConfig::with_cases(512)
    }
}

/// Chunk sizes: the smallest, two that are no power of two, and 4 KiB.
fn chunk() -> impl Strategy<Value = usize> {
    prop_oneof![Just(256usize), Just(264), Just(520), Just(4096)]
}

fn ops(max: usize) -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(op(), 0..if cfg!(miri) { max / 8 } else { max })
}

proptest! {
    #![proptest_config(runner())]

    #[test]
    fn agrees_with_btreemap(ops in ops(300), chunk in chunk(), seed in any::<u64>(), pow2 in any::<bool>()) {
        run(&ops, chunk, usize::MAX, seed, pow2)?;
    }

    #[test]
    fn tight_cap_refuses_cleanly(
        ops in ops(300),
        chunk in chunk(),
        chunks in 1usize..6,
        seed in any::<u64>(),
        pow2 in any::<bool>(),
    ) {
        run(&ops, chunk, chunks * chunk + chunks * 700, seed, pow2)?;
    }
}
