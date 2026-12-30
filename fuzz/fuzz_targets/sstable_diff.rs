//! Differential: entries split from the input (`sifrdb_fuzz::split_entries`), options from its first bytes, built into
//! a table with `sstable::Builder`, opened and compared with a `BTreeMap`: every key's `get`, absent neighbours of
//! every key, the full iteration, seeks, smallest and largest, the footer's counts (tombstones, expiries), every block
//! validating.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{Entries, Reader, Val, crc, owned, split_entries};
use sstable::{Builder, Lookup, MAX_BITS_PER_KEY, Options, Table};

fn get(t: &Table<'_>, k: &[u8]) -> Option<Val> {
    t.get(k).unwrap_or_else(|e| panic!("get({k:?}): {e}")).map(owned)
}

fuzz_target!(|data: &[u8]| {
    let mut r = Reader::new(data);
    let restart_interval = [1, 2, 3, 16][usize::from(r.u8() % 4)];
    let bits_per_key = 1 + r.u8() % MAX_BITS_PER_KEY;
    let expected_keys = u64::from(r.u8());
    let (hash_seed, table_id) = (r.u64(), r.u64());
    let n_probes = usize::from(r.u8() % 8);
    let probes: Vec<Vec<u8>> = (0..n_probes)
        .map(|_| {
            let n = usize::from(r.u8() % 8);
            r.bytes(n).to_vec()
        })
        .collect();
    let entries: Entries = split_entries(&mut r, 2000);
    if entries.is_empty() {
        return;
    }
    let opts = Options { hash_seed, bits_per_key, restart_interval, ..Options::new(table_id, expected_keys, crc()) };
    let mut b = Builder::new(opts).expect("valid options");
    let mut out = Vec::new();
    for (k, v) in &entries {
        let v = v.as_ref().map_or(Lookup::Deleted, |(d, e)| Lookup::Value { data: d, expiry: e.unwrap_or(0) });
        b.add(&mut out, k, v).expect("keys in order, entries small");
    }
    let f = b.finish(&mut out, 3, 5).expect("a non-empty table");
    let t = Table::open(crc(), &out).expect("a built table opens");
    assert_eq!(*t.footer(), f);
    assert_eq!(f.entries, entries.len() as u64);
    assert_eq!(f.tombstones, entries.values().filter(|v| v.is_none()).count() as u64);
    let expiries: Vec<u64> = entries.values().filter_map(|v| v.as_ref()?.1).collect();
    let bounds = (expiries.iter().min().copied().unwrap_or(0), expiries.iter().max().copied().unwrap_or(0));
    assert_eq!((f.expiring, (f.min_expiry, f.max_expiry)), (expiries.len() as u64, bounds));
    assert_eq!((f.table_id, f.min_lsn, f.max_lsn), (table_id, 3, 5));
    for i in 0..t.index().len() {
        t.block(i).expect("a built block decodes").validate().expect("a built block validates");
    }

    for (k, v) in &entries {
        assert_eq!(get(&t, k), Some(v.clone()), "get({k:?})");
        let mut above = k.clone();
        above.push(0);
        assert_eq!(get(&t, &above), entries.get(&above).cloned());
        if let Some((_, shorter)) = k.split_last() {
            assert_eq!(get(&t, shorter), entries.get(shorter).cloned());
        }
    }
    let first = entries.keys().next().expect("non-empty");
    let last = entries.keys().next_back().expect("non-empty");
    assert_eq!((t.smallest(), t.largest()), (Ok(first.as_slice()), Ok(last.as_slice())));

    let mut it = t.iter();
    it.seek_to_first().expect("seek_to_first");
    for (k, v) in &entries {
        assert!(it.valid() && it.key() == k.as_slice() && it.value().map(owned) == Some(v.clone()));
        it.next().expect("next");
    }
    assert!(!it.valid());

    for p in probes.iter().chain(entries.keys().take(16)) {
        assert_eq!(get(&t, p), entries.get(p).cloned());
        it.seek(p).expect("seek");
        match entries.range(p.clone()..).next() {
            Some((k, v)) => assert!(it.valid() && it.key() == k.as_slice() && it.value().map(owned) == Some(v.clone())),
            None => assert!(!it.valid()),
        }
    }
});
