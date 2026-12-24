//! A whole table decoded from arbitrary pages with `sstable::Table::open` (every CRC the structure lets us find is
//! recomputed first, unless the mode byte's bit 0 is set), then walked: the cursor ends within the table's size, and
//! when every data block decodes and validates it yields exactly the blocks' entries in order; `get` finds every key
//! the filter and the index lead to its own block; lookups, seeks, smallest and largest never panic.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{PAGE, Reader, crc, fix_sst_table, pages};
use sstable::{Lookup, Table};

type Entry = (Vec<u8>, Option<Vec<u8>>);

fn owned(v: Lookup<'_>) -> Option<Vec<u8>> {
    match v {
        Lookup::Value(v) => Some(v.to_vec()),
        Lookup::Deleted => None,
    }
}

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let mode = r.u8();
    let n = usize::from(r.u8() % 32);
    let probe = r.bytes(n).to_vec();
    let mut img = pages(&mut r, 12);
    if mode & 1 == 0 {
        fix_sst_table(crc, &mut img);
    }
    let Ok(t) = Table::open(crc, &img) else { return };
    assert_eq!(t.footer().total_pages as usize * PAGE, img.len());
    let _ = (t.get(&probe), t.smallest(), t.largest());

    // Block by block.
    let mut blocks: Vec<Entry> = Vec::new();
    let mut all_valid = true;
    for i in 0..t.index().len() {
        let Ok(b) = t.block(i) else {
            all_valid = false;
            continue;
        };
        if b.validate().is_err() {
            all_valid = false;
            continue;
        }
        let mut it = b.iter();
        it.seek_to_first().expect("a validated block");
        while it.valid() {
            let (k, v) = (it.key().to_vec(), owned(it.value().expect("valid")));
            if t.filter().may_contain(&k) && t.index().find(&k) == Ok(Some(i)) {
                assert_eq!(t.get(&k).map(|l| l.map(owned)), Ok(Some(v.clone())), "get({k:?}) in block {i}");
            }
            blocks.push((k, v));
            it.next().expect("a validated block");
        }
    }

    // The table cursor.
    let mut it = t.iter();
    let mut walked: Vec<Entry> = Vec::new();
    let mut ok = it.seek_to_first().is_ok();
    while ok && it.valid() {
        walked.push((it.key().to_vec(), owned(it.value().expect("valid"))));
        assert!(walked.len() <= img.len() / 3, "the cursor does not end");
        ok = it.next().is_ok();
    }
    if all_valid {
        assert!(ok, "the cursor failed over valid blocks");
        assert!(walked == blocks, "the cursor and the blocks disagree");
    }
    let _ = it.seek(&probe);
});
