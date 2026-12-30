//! The table against a `BTreeMap` model: random sorted sets (shared prefixes, empty keys, tombstones, expiries, values
//! around a page and larger, large keys) under random options; every present key gets its value or tombstone, absent
//! keys (random ones and the neighbours of present ones) are absent, iteration and seeks (with a few steps after each)
//! match the model, every block validates, the footer's counts and expiry range match. Also: the SSE4.2 CRC builds the
//! same bytes. Skipped under miri (too slow; proptest persists failures to files).

#![cfg(not(miri))]

mod common;

use common::{CRC, Model, build, expiry, key, lookup, model, options, owned};
use proptest::prelude::*;
use sstable::{Crc32c, Options, Table};

/// Keys next to present ones: one byte longer or shorter, last byte changed.
fn neighbours(m: &Model) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for k in m.keys().take(64) {
        let mut a = k.clone();
        a.push(0);
        v.push(a);
        if let Some((last, head)) = k.split_last() {
            v.push(head.to_vec());
            let mut b = head.to_vec();
            b.push(last.wrapping_add(1));
            v.push(b);
        }
    }
    v
}

fn check(opts: Options, m: &Model, probes: &[Vec<u8>]) -> Result<(), TestCaseError> {
    let (bytes, f) = build(opts, m);
    let t = Table::open(CRC, &bytes).unwrap();
    prop_assert_eq!(f.entries, m.len() as u64);
    prop_assert_eq!(f.tombstones, m.values().filter(|v| v.is_none()).count() as u64);
    let expiries: Vec<u64> = m.values().flatten().map(|v| v.1).filter(|&e| e != 0).collect();
    prop_assert_eq!(f.expiring, expiries.len() as u64);
    prop_assert_eq!(f.min_expiry, expiries.iter().copied().min().unwrap_or(0));
    prop_assert_eq!(f.max_expiry, expiries.iter().copied().max().unwrap_or(0));
    prop_assert_eq!(t.smallest().unwrap(), m.keys().next().unwrap().as_slice());
    prop_assert_eq!(t.largest().unwrap(), m.keys().next_back().unwrap().as_slice());
    let mut blocks = 0;
    for i in 0..t.index().len() {
        blocks += t.block(i).unwrap().validate().unwrap();
    }
    prop_assert_eq!(blocks, m.len());
    for (k, v) in m {
        prop_assert!(t.filter().may_contain(k));
        prop_assert_eq!(t.get(k).unwrap(), Some(lookup(v)), "key {:?}", k);
    }
    let mut targets: Vec<Vec<u8>> = probes.to_vec();
    targets.extend(neighbours(m));
    for p in &targets {
        prop_assert_eq!(t.get(p).unwrap().map(owned), m.get(p).cloned(), "probe {:?}", p);
    }
    // Full iteration.
    let mut it = t.iter();
    it.seek_to_first().unwrap();
    let mut seen = Vec::new();
    while it.valid() {
        seen.push((it.key().to_vec(), owned(it.value().unwrap())));
        it.next().unwrap();
    }
    prop_assert_eq!(seen, m.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>());
    // Seeks, then a few steps.
    targets.extend(m.keys().take(32).cloned());
    targets.push(Vec::new());
    for p in &targets {
        it.seek(p).unwrap();
        let mut want = m.range(p.clone()..);
        for _ in 0..3 {
            match want.next() {
                Some((k, v)) => {
                    prop_assert!(it.valid(), "seek {:?}: ended before {:?}", p, k);
                    prop_assert_eq!(it.key(), k.as_slice());
                    prop_assert_eq!(owned(it.value().unwrap()), v.clone());
                }
                None => prop_assert!(!it.valid(), "seek {:?}: {:?} past the end", p, it.key()),
            }
            it.next().unwrap();
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn table_matches_model(opts in options(), m in model(200), probes in prop::collection::vec(key(), 0..40)) {
        check(opts, &m, &probes)?;
    }

    /// Many small entries: many blocks, restarts and separators, few large ones.
    #[test]
    fn many_small_entries(
        opts in options(),
        m in prop::collection::btree_map(
            prop::collection::vec(any::<u8>(), 0..6),
            prop::option::of((prop::collection::vec(any::<u8>(), 0..30), expiry())),
            1..1500,
        ),
        probes in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..6), 0..100),
    ) {
        check(opts, &m, &probes)?;
    }
}

#[test]
fn sse42_builds_the_same_table() {
    if !std::is_x86_feature_detected!("sse4.2") {
        return;
    }
    // SAFETY: just detected.
    let hw = unsafe { Crc32c::sse42() };
    let m: Model = (0..3000u32)
        .map(|i| {
            (
                format!("key{i:06}").into_bytes(),
                (i % 7 != 0).then(|| (vec![i as u8; (i % 300) as usize], u64::from(i % 3))),
            )
        })
        .collect();
    let (a, _) = build(Options::new(5, 3000, CRC), &m);
    let (b, _) = build(Options::new(5, 3000, hw), &m);
    assert_eq!(a, b);
    let t = Table::open(hw, &a).unwrap();
    for (k, v) in &m {
        assert_eq!(t.get(k).unwrap(), Some(lookup(v)));
    }
}
