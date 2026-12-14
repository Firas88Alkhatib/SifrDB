//! The store against a `BTreeMap` model: random sequences of every command, with loans taken and released at random
//! times, under a generous cap (the store must agree with the model exactly) and a tight one (a refused write changes
//! nothing; a write never takes the store past its cap; the charge always equals the sum of entry costs). Hashes come
//! from `crates/shard`'s key hash, or from a degenerate one (every key collides) so equality decides lookups.

#![cfg(not(miri))]

use std::collections::BTreeMap;

use kv::{Cond, KvError, Loan, Store};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Op {
    Set(u8, Vec<u8>, Cond),
    GetSet(u8, Vec<u8>),
    Del(u8),
    Get(u8),
    Exists(u8),
    Strlen(u8),
    Incr(u8, i64),
    Append(u8, Vec<u8>),
    Lend(u8),
    Release(usize),
    Flush,
}

fn key(k: u8) -> Vec<u8> {
    // Some keys share a length (and a prefix), some are longer than 16 bytes (another hash path).
    match k % 4 {
        0 => vec![b'k', k],
        1 => format!("key-{k}").into_bytes(),
        2 => vec![k; 20 + k as usize % 40],
        _ => vec![b'x', b'y'],
    }
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..40),
        any::<i64>().prop_map(|v| v.to_string().into_bytes()),
        (-3i64..3).prop_map(|v| v.to_string().into_bytes()),
        Just(b"9223372036854775807".to_vec()),
        Just(b"-9223372036854775808".to_vec()),
        Just(b"007".to_vec()),
        (0usize..300).prop_map(|n| vec![b'v'; n]),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let k = 0u8..12;
    prop_oneof![
        3 => (k.clone(), value(), prop_oneof![Just(Cond::Always), Just(Cond::Nx), Just(Cond::Xx)])
            .prop_map(|(k, v, c)| Op::Set(k, v, c)),
        1 => (k.clone(), value()).prop_map(|(k, v)| Op::GetSet(k, v)),
        1 => k.clone().prop_map(Op::Del),
        1 => k.clone().prop_map(Op::Get),
        1 => k.clone().prop_map(Op::Exists),
        1 => k.clone().prop_map(Op::Strlen),
        2 => (k.clone(), prop_oneof![Just(1i64), Just(-1), Just(i64::MAX), Just(i64::MIN), any::<i64>()])
            .prop_map(|(k, d)| Op::Incr(k, d)),
        2 => (k.clone(), value()).prop_map(|(k, v)| Op::Append(k, v)),
        2 => k.prop_map(Op::Lend),
        1 => any::<usize>().prop_map(Op::Release),
        1 => Just(Op::Flush),
    ]
}

/// Redis INCRBY on the model.
fn model_incr(m: &mut BTreeMap<Vec<u8>, Vec<u8>>, k: &[u8], d: i64) -> Result<i64, KvError> {
    let cur = match m.get(k) {
        None => 0,
        Some(v) => resp::parse_i64(v).ok_or(KvError::NotInteger)?,
    };
    cur.checked_add(d).ok_or(KvError::Overflow)
}

fn run(ops: &[Op], cap: usize, hash: &dyn Fn(&[u8]) -> u64) -> Result<(), TestCaseError> {
    let mut s = Store::new(cap);
    let mut m: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    // Loans with the bytes they must keep showing.
    let mut loans: Vec<(Loan, Vec<u8>)> = Vec::new();
    let tight = cap < usize::MAX / 2;
    for op in ops {
        let before = s.used();
        let snapshot = m.clone();
        // `Some(Err(Oom))` for writes the store refused for memory: the model must stay as it was.
        let mut refused = false;
        match op {
            Op::Set(k, v, c) => {
                let k = key(*k);
                let exists = m.contains_key(&k);
                let want = match c {
                    Cond::Always => true,
                    Cond::Nx => !exists,
                    Cond::Xx => exists,
                };
                match s.set(hash(&k), &k, v, *c) {
                    Ok(set) => {
                        prop_assert_eq!(set, want);
                        if want {
                            m.insert(k, v.clone());
                        }
                    }
                    Err(e) => {
                        prop_assert_eq!(e, KvError::Oom);
                        refused = true;
                    }
                }
            }
            Op::GetSet(k, v) => {
                let k = key(*k);
                match s.getset(hash(&k), &k, v) {
                    Ok(old) => {
                        prop_assert_eq!(old.as_ref().map(|o| o.as_slice().to_vec()), m.get(&k).cloned());
                        m.insert(k, v.clone());
                    }
                    Err(e) => {
                        prop_assert_eq!(e, KvError::Oom);
                        refused = true;
                    }
                }
            }
            Op::Del(k) => {
                let k = key(*k);
                prop_assert_eq!(s.del(hash(&k), &k), m.remove(&k).is_some());
            }
            Op::Get(k) => {
                let k = key(*k);
                prop_assert_eq!(s.get(hash(&k), &k).map(|v| v.as_slice().to_vec()), m.get(&k).cloned());
            }
            Op::Exists(k) => {
                let k = key(*k);
                prop_assert_eq!(s.exists(hash(&k), &k), m.contains_key(&k));
            }
            Op::Strlen(k) => {
                let k = key(*k);
                prop_assert_eq!(s.strlen(hash(&k), &k), m.get(&k).map_or(0, Vec::len));
            }
            Op::Incr(k, d) => {
                let k = key(*k);
                let want = model_incr(&mut m, &k, *d);
                match s.incr_by(hash(&k), &k, *d) {
                    Err(KvError::Oom) if want.is_ok() => refused = true,
                    got => {
                        prop_assert_eq!(got, want);
                        if let Ok(n) = want {
                            m.insert(k, n.to_string().into_bytes());
                        }
                    }
                }
            }
            Op::Append(k, v) => {
                let k = key(*k);
                match s.append(hash(&k), &k, v) {
                    Ok(len) => {
                        let e = m.entry(k).or_default();
                        e.extend_from_slice(v);
                        prop_assert_eq!(len, e.len());
                    }
                    Err(e) => {
                        prop_assert_eq!(e, KvError::Oom);
                        refused = true;
                    }
                }
            }
            Op::Lend(k) => {
                let k = key(*k);
                if let Some(v) = s.get(hash(&k), &k) {
                    loans.push((v.lend(), v.as_slice().to_vec()));
                }
            }
            Op::Release(i) => {
                if !loans.is_empty() {
                    let (loan, want) = loans.swap_remove(i % loans.len());
                    prop_assert_eq!(loan.as_slice(), &want[..]);
                    loan.release();
                }
            }
            Op::Flush => {
                s.flush();
                m.clear();
            }
        }
        if refused {
            prop_assert!(tight, "a write was refused under a generous cap: {:?}", op);
            prop_assert_eq!(&m, &snapshot);
            prop_assert_eq!(s.used(), before, "a refused write changed the charge");
        }
        prop_assert_eq!(s.used(), s.charged());
        prop_assert!(s.used() <= cap.max(before), "{:?} took the store to {} over its cap {}", op, s.used(), cap);
        prop_assert_eq!(s.len(), m.len());
        for (lk, lv) in &m {
            prop_assert_eq!(s.get(hash(lk), lk).map(|v| v.as_slice()), Some(&lv[..]));
        }
        for (loan, want) in &loans {
            prop_assert_eq!(loan.as_slice(), &want[..]);
        }
    }
    for (loan, _) in loans {
        loan.release();
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn store_matches_the_model(ops in proptest::collection::vec(op(), 1..120), seed in any::<u64>()) {
        let h = shard::KeyHasher::new(seed);
        run(&ops, usize::MAX, &|k| h.hash(k))?;
    }

    #[test]
    fn store_matches_the_model_when_every_key_collides(ops in proptest::collection::vec(op(), 1..120)) {
        run(&ops, usize::MAX, &|_| 7)?;
    }

    #[test]
    fn a_tight_cap_refuses_growth_and_nothing_else(
        ops in proptest::collection::vec(op(), 1..150),
        cap in 0usize..2000,
    ) {
        let h = shard::KeyHasher::new(1);
        run(&ops, cap, &|k| h.hash(k))?;
    }
}
