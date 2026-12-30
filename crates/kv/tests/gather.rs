//! MGET's part (`kv::gather`, roadmap 8.1c): nil, empty, copied, lent and repeated values in request order, over the
//! active store, frozen ones and values read from the tables; a read asked for or a failure leaves nothing lent; lent
//! bytes stay as they were while the keys change; a release word gives everything back once; and any sequence of
//! writes, freezes, flushes and MGETs (some kept while later writes run) against a map.
//!
//! Under miri the proptest runner is left out; a fixed pseudo-random run of the same check stays.

mod common;

use std::collections::BTreeMap;

use common::{Rng, h};
use kv::{
    Memtables, Value,
    exec::{self, Args, Exec, KeyList, NoTables, Op, Outcome, TableState},
    gather::{COPY_MAX, GatherError, Item, Mentions, RawPart, Reads, gather, release},
    logged::NoLog,
    mem::MAX_FROZEN,
};
use proptest::prelude::*;

/// The keys of a request of which this store owns some (`None`: another core's).
struct Keys<'a>(Vec<Option<&'a [u8]>>);

impl KeyList for Keys<'_> {
    fn count(&self) -> usize {
        self.0.len()
    }
    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        self.0[i].map(|k| (h(k), k))
    }
}

fn mine<'a>(keys: &[&'a [u8]]) -> Keys<'a> {
    Keys(keys.iter().map(|k| Some(*k)).collect())
}

fn set(mem: &mut Memtables, key: &[u8], v: &[u8]) {
    let args = Args::Key { hash: h(key), key, value: v, n: 0, expiry: 0 };
    let r = exec::execute::<NoLog>(mem, None, Op::Set, args, &NoTables, 0, &mut Vec::new());
    assert!(matches!(r, Exec::Done(Outcome::Ok)), "{r:?}");
}

fn del(mem: &mut Memtables, key: &[u8], below: TableState<'_>) {
    let args = Args::Key { hash: h(key), key, value: &[], n: 0, expiry: 0 };
    let r = exec::execute::<NoLog>(mem, None, Op::Del, args, &below, 0, &mut Vec::new());
    assert!(matches!(r, Exec::Done(Outcome::Int(_))), "{r:?}");
}

fn loans(mem: &Memtables, key: &[u8]) -> usize {
    mem.active().get(h(key), key).expect("the key is there").loans()
}

/// The values behind a raw part, read as the requester reads them.
fn read(p: &RawPart) -> Vec<Option<Vec<u8>>> {
    (0..p.n)
        .map(|i| {
            // SAFETY: the part is not released yet: its items and their bytes are live and unwritten.
            let item: Item = unsafe { *p.items.add(i) };
            // SAFETY: as above.
            (!item.is_nil()).then(|| unsafe { std::slice::from_raw_parts(item.ptr, item.len) }.to_vec())
        })
        .collect()
}

fn give_back(p: RawPart) -> usize {
    // SAFETY: each part is given back once, after its last read.
    unsafe { release(p.raw) }
}

#[test]
fn every_kind_of_value_in_request_order() {
    let mut mem = Memtables::new(1 << 20);
    let (edge, over) = (vec![1u8; COPY_MAX], vec![2u8; COPY_MAX + 1]);
    set(&mut mem, b"empty", b"");
    set(&mut mem, b"small", b"abc");
    set(&mut mem, b"edge", &edge);
    set(&mut mem, b"over", &over);
    let mut keys = mine(&[b"over", b"none", b"empty", b"small", b"over", b"edge", b"small", b"none"]);
    // Another core's keys take no place in the part.
    keys.0.insert(0, None);
    keys.0.insert(4, None);
    let p = gather(&mem, &keys, &Reads::new(), 0, 0).unwrap();
    let cost = p.block_cost();
    assert!(cost > 0 && p.charge() == cost);
    let p = p.into_raw();
    let v = |b: &[u8]| Some(b.to_vec());
    let want = vec![v(&over), None, v(b""), v(b"abc"), v(&over), v(&edge), v(b"abc"), None];
    assert_eq!(read(&p), want);
    assert_eq!((loans(&mem, b"over"), loans(&mem, b"edge"), loans(&mem, b"small")), (2, 0, 0));
    assert_eq!(p.raw & 1, 1, "a part's word is marked");
    assert_eq!(give_back(p), cost);
    assert_eq!(loans(&mem, b"over"), 0);
    // A part of no key at all.
    let p = gather(&mem, &Keys(vec![None, None]), &Reads::new(), 7, 0).unwrap();
    let cost = p.block_cost();
    let p = p.into_raw();
    assert_eq!((p.n, give_back(p)), (0, 7 + cost));
}

/// Enough copied bytes to grow the block several times (its items' offsets move with it).
#[test]
fn the_block_grows_with_its_copies() {
    let mut mem = Memtables::new(1 << 20);
    let names: Vec<Vec<u8>> = (0..60u8).map(|i| vec![b'k', i]).collect();
    let value = |i: usize| vec![i as u8; if i.is_multiple_of(7) { 400 } else { 200 + i % 57 }];
    for (i, k) in names.iter().enumerate() {
        set(&mut mem, k, &value(i));
    }
    let keys: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
    let p = gather(&mem, &mine(&keys), &Reads::new(), 0, 0).unwrap().into_raw();
    assert_eq!(read(&p), (0..60).map(|i| Some(value(i))).collect::<Vec<_>>());
    give_back(p);
}

/// A block that doubled past a page run it does not need is cut to its size, copies and loans as they were; the largest
/// part there is takes the run of its bytes; a small block is left alone.
#[test]
fn a_large_block_is_trimmed() {
    let exact = |n: usize, copied: usize| kv::heap_cost(Value::footprint_of(16 + 24 * n + copied));
    // The second one doubles from 180 KB to 360 KB (a 512 KiB run) for 190 KB. Miri trims from 1 KiB on.
    let cases: &[(usize, usize, usize)] =
        if cfg!(miri) { &[(20, 100, 1)] } else { &[(1023, 256, 0), (1023, 160, 1), (10, 200, 0)] };
    for &(n, len, lent) in cases {
        let mut mem = Memtables::new(1 << 24);
        let names: Vec<Vec<u8>> = (0..n).map(|i: usize| i.to_string().into_bytes()).collect();
        let value = |i: usize| vec![i as u8; if i < lent { 5000 } else { len }];
        for (i, k) in names.iter().enumerate() {
            set(&mut mem, k, &value(i));
        }
        let keys: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        let part = gather(&mem, &mine(&keys), &Reads::new(), 0, 0).unwrap();
        let (cost, copied) = (part.block_cost(), (n - lent) * len);
        if n > 10 {
            assert_eq!(cost, exact(n, copied), "{n} of {len}");
        } else {
            assert!(cost > exact(n, copied) && cost <= 2 * exact(n, copied), "{cost} for {copied}");
        }
        let p = part.into_raw();
        assert_eq!(read(&p), (0..n).map(|i| Some(value(i))).collect::<Vec<_>>());
        assert_eq!(give_back(p), cost);
        for (i, k) in names.iter().enumerate() {
            assert_eq!(loans(&mem, k), 0, "key {i}");
        }
    }
}

/// A plain loan's word goes through the same release.
#[test]
fn a_loan_word_is_released_too() {
    let v = Value::try_from_slice(b"lent").unwrap();
    let raw = v.lend().into_raw();
    assert_eq!(v.loans(), 1);
    // SAFETY: the loan just made, released once.
    assert_eq!(unsafe { release(raw) }, 0);
    assert_eq!(v.loans(), 0);
}

/// A key that must be read is asked for by its index with everything lent before it given back; the values read stay
/// with the caller's list until they are lent; a dropped part gives everything back too.
#[test]
fn a_read_asked_for_leaves_nothing_lent() {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    let big = vec![5u8; 1000];
    set(&mut mem, b"a", &big);
    let list = [&b"a"[..], b"cold1", b"a", b"cold2", b"cold1", b"cold3"];
    let keys = mine(&list);
    let mentions = Mentions::new(&keys).unwrap();
    let mut reads = Reads::new();
    assert_eq!(gather(&mem, &keys, &reads, 0, 0).err(), Some(GatherError::Read(1)));
    assert_eq!(loans(&mem, b"a"), 0);
    assert!(!mentions.share(&keys, &mut reads, 1).unwrap(), "nothing read yet");
    // Added out of order: the list stays sorted.
    reads.insert(3, None).unwrap();
    reads.insert(1, Some(Value::try_from_slice(&big).unwrap())).unwrap();
    assert!(reads.has(1) && reads.has(3) && !reads.has(0) && !reads.has(4));
    assert_eq!(gather(&mem, &keys, &reads, 9, 0).err(), Some(GatherError::Read(4)));
    assert_eq!(loans(&mem, b"a"), 0);
    // The repeated key takes the first one's state; the last one has none to take.
    assert!(mentions.share(&keys, &mut reads, 4).unwrap());
    assert!(!mentions.share(&keys, &mut reads, 5).unwrap());
    reads.insert(5, Some(Value::try_from_slice(b"tiny").unwrap())).unwrap();
    let part = gather(&mem, &keys, &reads, 1234, 0).unwrap();
    let cost = 1234 + part.block_cost();
    assert_eq!((part.charge(), part.items().len()), (cost, 6));
    assert_eq!(loans(&mem, b"a"), 2);
    drop(part);
    assert_eq!(loans(&mem, b"a"), 0);
    let p = gather(&mem, &keys, &reads, 1234, 0).unwrap().into_raw();
    // The list goes first: the part keeps the values.
    drop(reads);
    let v = |b: &[u8]| Some(b.to_vec());
    assert_eq!(read(&p), vec![v(&big), v(&big), v(&big), None, v(&big), v(b"tiny")]);
    // SAFETY: items 1 and 4 of the live part.
    let (first, again) = unsafe { ((*p.items.add(1)).ptr, (*p.items.add(4)).ptr) };
    assert_eq!(first, again, "a repeated key's value is there once");
    assert_eq!(give_back(p), cost);
}

/// Lent bytes stay while the key is overwritten, appended to, deleted, frozen and flushed.
#[test]
fn lent_values_survive_writes() {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    let old = vec![1u8; 900];
    for k in [b"set", b"app", b"del", b"frz"] {
        set(&mut mem, k, &old);
    }
    let list = [&b"set"[..], b"app", b"del", b"frz"];
    let p = gather(&mem, &mine(&list), &Reads::new(), 0, 0).unwrap().into_raw();
    set(&mut mem, b"set", b"new");
    mem.active_mut().append(h(b"app"), b"app", b"more").unwrap();
    del(&mut mem, b"del", TableState::Absent);
    mem.freeze().unwrap();
    let q = gather(&mem, &mine(&list), &Reads::new(), 0, 0).unwrap().into_raw();
    mem.flushed();
    assert_eq!(read(&p), vec![Some(old.clone()); 4]);
    let app = [&old[..], b"more"].concat();
    assert_eq!(read(&q), vec![Some(b"new".to_vec()), Some(app), None, Some(old.clone())]);
    give_back(p);
    assert_eq!(read(&q)[3], Some(old), "the other part keeps its own loan");
    give_back(q);
}

// ---------------------------------------------------------------------------------------------------------------------
// Against a model

type Map = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

#[derive(Clone, Debug)]
enum Step {
    Set(u8, u16),
    Del(u8),
    Freeze,
    Flush,
    /// Keys (`None`: another core's); flush the oldest frozen store after this many reads; keep the part for a while.
    MGet(Vec<Option<u8>>, u8, bool),
}

fn name(k: u8) -> Vec<u8> {
    vec![b'k', k]
}

fn state<'a>(tables: &'a Map, k: &[u8]) -> TableState<'a> {
    match tables.get(k) {
        Some(Some(v)) => TableState::plain(v),
        Some(None) => TableState::Deleted,
        None => TableState::Absent,
    }
}

fn flush(mem: &mut Memtables, tables: &mut Map) {
    let Some(f) = mem.to_flush().cloned() else { return };
    for (k, v) in f.iter_all() {
        tables.insert(k.to_vec(), v.map(|v| v.as_slice().to_vec()));
    }
    mem.flushed();
}

/// A part not released yet: what it must still show, and its charge.
type Kept = (RawPart, Vec<Option<Vec<u8>>>, usize);

fn check(steps: &[Step]) {
    let mut mem = Memtables::new(1 << 24);
    let (mut tables, mut model) = (Map::new(), BTreeMap::<Vec<u8>, Vec<u8>>::new());
    let mut kept: Vec<Kept> = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        match step {
            Step::Set(k, len) => {
                let v: Vec<u8> = (0..*len).map(|i| (i as u8) ^ (n as u8)).collect();
                set(&mut mem, &name(*k), &v);
                model.insert(name(*k), v);
            }
            Step::Del(k) => {
                del(&mut mem, &name(*k), state(&tables, &name(*k)));
                model.remove(&name(*k));
            }
            Step::Freeze if mem.frozen().len() < MAX_FROZEN => {
                mem.freeze().unwrap();
            }
            Step::Freeze => {}
            Step::Flush => flush(&mut mem, &mut tables),
            Step::MGet(ks, flush_after, keep) => {
                let names: Vec<Option<Vec<u8>>> = ks.iter().map(|k| k.map(name)).collect();
                let keys = Keys(names.iter().map(|k| k.as_deref()).collect());
                let mentions = Mentions::new(&keys).unwrap();
                let (mut reads, mut asked) = (Reads::new(), 0u8);
                let part = loop {
                    match gather(&mem, &keys, &reads, n, 0) {
                        Ok(p) => break p,
                        Err(GatherError::Oom) => panic!("no memory"),
                        Err(GatherError::Read(i)) => {
                            assert!(!reads.has(i), "asked for a key it has");
                            if !mentions.share(&keys, &mut reads, i).unwrap() {
                                let k = names[i].as_ref().unwrap();
                                let v = match state(&tables, k) {
                                    TableState::Value { data: v, .. } => Some(Value::try_from_slice(v).unwrap()),
                                    _ => None,
                                };
                                reads.insert(i, v).unwrap();
                            }
                            asked += 1;
                            if asked == *flush_after {
                                flush(&mut mem, &mut tables);
                            }
                        }
                    }
                };
                let want: Vec<_> = names.iter().flatten().map(|k| model.get(k).cloned()).collect();
                let charge = n + part.block_cost();
                let raw = part.into_raw();
                assert_eq!(read(&raw), want, "step {n}");
                if *keep {
                    kept.push((raw, want, charge));
                } else {
                    assert_eq!(give_back(raw), charge);
                }
            }
        }
        if kept.len() > 3 {
            let (raw, want, charge) = kept.remove(0);
            assert_eq!(read(&raw), want, "a kept part changed by step {n}");
            assert_eq!(give_back(raw), charge);
        }
    }
    for (raw, want, charge) in kept {
        assert_eq!(read(&raw), want, "a kept part changed");
        assert_eq!(give_back(raw), charge);
    }
    for s in core::iter::once(mem.active()).chain(mem.frozen().iter().map(|f| &**f)) {
        assert!(s.iter().all(|(_, v)| v.loans() == 0), "a loan was not given back");
    }
}

fn step() -> impl Strategy<Value = Step> {
    let len = prop_oneof![Just(0u16), 1..40u16, 250..262u16, 257..2000u16];
    prop_oneof![
        5 => (0..12u8, len).prop_map(|(k, l)| Step::Set(k, l)),
        2 => (0..12u8).prop_map(Step::Del),
        1 => Just(Step::Freeze),
        1 => Just(Step::Flush),
        4 => (prop::collection::vec(prop::option::weighted(0.8, 0..16u8), 0..20), 0..6u8, any::<bool>())
            .prop_map(|(k, f, keep)| Step::MGet(k, f, keep)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn parts_match_a_model(steps in prop::collection::vec(step(), 1..80)) {
        check(&steps);
    }
}

#[test]
fn parts_match_a_model_fixed_run() {
    let mut r = Rng(0x81c);
    for _ in 0..if cfg!(miri) { 2 } else { 200 } {
        let steps: Vec<Step> = (0..60)
            .map(|_| match r.below(12) {
                0..=3 => Step::Set(r.below(12) as u8, [0, 3, 256, 257, 700][r.below(5) as usize]),
                4 => Step::Del(r.below(12) as u8),
                5 | 6 => Step::Freeze,
                7 => Step::Flush,
                _ => {
                    let n = r.below(14);
                    let keys = (0..n).map(|_| (r.below(5) > 0).then(|| r.below(16) as u8)).collect();
                    Step::MGet(keys, r.below(6) as u8, r.below(2) == 0)
                }
            })
            .collect();
        check(&steps);
    }
}
