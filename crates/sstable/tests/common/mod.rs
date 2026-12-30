//! Shared by the property tests: a model strategy (sorted keys with shared prefixes, tombstones, large keys and
//! values), building a table from a model, and resealing CRCs after a mutation.

#![allow(dead_code)]

use std::collections::BTreeMap;

use proptest::prelude::*;
use sstable::{BlockHandle, Builder, Crc32c, Footer, Lookup, Options, PAGE, Table};

pub const CRC: Crc32c = Crc32c::SOFTWARE;

/// A value and its expiry (0: none), or `None` for a tombstone.
pub type Val = Option<(Vec<u8>, u64)>;

/// Key → value.
pub type Model = BTreeMap<Vec<u8>, Val>;

/// Keys over a small alphabet (long shared prefixes, `0x00` and `0xFF` edges), arbitrary short keys, and rare large
/// keys.
pub fn key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        8 => prop::collection::vec(prop::sample::select(vec![0u8, b'a', b'b', 0xFF]), 0..12),
        3 => prop::collection::vec(any::<u8>(), 0..40),
        1 => (prop::collection::vec(prop::sample::select(vec![b'a', b'b']), 0..4), 4000usize..9000)
            .prop_map(|(head, n)| { let mut k = head; k.resize(n, b'k'); k }),
    ]
}

/// No expiry, the extremes, ones like real times.
pub fn expiry() -> impl Strategy<Value = u64> {
    prop_oneof![
        4 => Just(0),
        1 => Just(1),
        1 => Just(u64::MAX),
        2 => 1u64..=u64::MAX,
        2 => 1_700_000_000_000u64..1_900_000_000_000,
    ]
}

/// Tombstones, small values, values around the tag's one-byte limit, around a page and larger, with and without an
/// expiry.
pub fn value() -> impl Strategy<Value = Val> {
    let data = prop_oneof![
        5 => prop::collection::vec(any::<u8>(), 0..80),
        1 => (60usize..130, any::<u8>()).prop_map(|(n, b)| vec![b; n]),
        1 => (4060usize..4110, any::<u8>()).prop_map(|(n, b)| vec![b; n]),
        1 => (5000usize..14000, any::<u8>()).prop_map(|(n, b)| vec![b; n]),
    ];
    prop_oneof![
        2 => Just(None),
        8 => (data, expiry()).prop_map(Some),
    ]
}

pub fn model(max: usize) -> impl Strategy<Value = Model> {
    prop::collection::btree_map(key(), value(), 1..max)
}

/// Table options: restart intervals from 1 to more than a block holds, every bits-per-key, filters sized for fewer
/// keys than the table has or more.
pub fn options() -> impl Strategy<Value = Options> {
    (prop_oneof![Just(1u16), Just(2), Just(16), Just(1000)], 1u8..=24, 0u64..400, any::<u64>(), any::<u64>()).prop_map(
        |(restart_interval, bits_per_key, expected_keys, hash_seed, table_id)| Options {
            restart_interval,
            bits_per_key,
            expected_keys,
            hash_seed,
            ..Options::new(table_id, 0, CRC)
        },
    )
}

pub fn lookup(v: &Val) -> Lookup<'_> {
    v.as_ref().map_or(Lookup::Deleted, |(data, expiry)| Lookup::Value { data, expiry: *expiry })
}

pub fn owned(l: Lookup<'_>) -> Val {
    match l {
        Lookup::Value { data, expiry } => Some((data.to_vec(), expiry)),
        Lookup::Deleted => None,
    }
}

pub fn build(opts: Options, m: &Model) -> (Vec<u8>, Footer) {
    let mut out = Vec::new();
    let mut b = Builder::new(opts).unwrap();
    for (k, v) in m {
        b.add(&mut out, k, lookup(v)).unwrap();
    }
    let f = b.finish(&mut out, 3, 3 + m.len() as u64).unwrap();
    (out, f)
}

/// Every data block's handle, from a good table.
pub fn handles(t: &[u8]) -> Vec<BlockHandle> {
    let t = Table::open(CRC, t).unwrap();
    (0..t.index().len()).map(|i| t.index().entry(i).unwrap().1).collect()
}

/// Rewrites every CRC of a (mutated) table at the places the original layout had them, so the decoders see the
/// mutation past their checksum.
pub fn reseal(t: &mut [u8], f: &Footer, blocks: &[BlockHandle]) {
    for h in blocks.iter().chain([&f.index, &f.filter]) {
        let r = h.range();
        let body = r.end - 4;
        let mut seed = [0u8; 12];
        seed[..8].copy_from_slice(&f.table_id.to_le_bytes());
        seed[8..].copy_from_slice(&h.page.to_le_bytes());
        let c = CRC.extend(CRC.checksum(&seed), &t[r.start..body]);
        t[body..r.end].copy_from_slice(&c.to_le_bytes());
    }
    let n = t.len();
    let c = CRC.checksum(&t[n - PAGE..n - 4]);
    t[n - 4..].copy_from_slice(&c.to_le_bytes());
}

/// Exercises every read path of a possibly malformed table; only checks that nothing panics and loops end.
pub fn exercise(bytes: &[u8], probes: &[Vec<u8>]) {
    let Ok(t) = Table::open(CRC, bytes) else { return };
    let _ = (t.smallest(), t.largest());
    for p in probes {
        let _ = t.get(p);
    }
    for i in 0..t.index().len() {
        if let Ok(b) = t.block(i) {
            let _ = b.validate();
        }
    }
    let mut it = t.iter();
    let mut steps = 0usize;
    if it.seek_to_first().is_ok() {
        while it.valid() && it.next().is_ok() {
            steps += 1;
            // An entry takes at least 3 bytes: more steps than that would mean a loop.
            assert!(steps <= bytes.len() / 3, "iteration does not end");
        }
    }
    for p in probes.iter().take(8) {
        let _ = it.seek(p);
        let _ = it.next();
    }
}
