//! `sstable::Block::decode` / `parse` on arbitrary pages (CRC recomputed unless the mode byte's bit 0 is set), then
//! lookups, seeks and iteration. Iteration is bounded by the block's size; on a block that `validate`s (keys strictly
//! ascending), `get` and `seek` agree with the iterated entries for every key and for a probe.

#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{PAGE, Reader, crc, fix_sst_part, pages};
use sstable::{Block, BlockHandle, Lookup};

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
    let page_no = u32::from(r.u8());
    let n = usize::from(r.u8() % 32);
    let probe = r.bytes(n).to_vec();
    let mut img = pages(&mut r, 3);
    let handle = BlockHandle { page: page_no, pages: (img.len() / PAGE) as u32 };
    if mode & 1 == 0 {
        fix_sst_part(crc, 7, page_no, &mut img);
    }
    let parsed = Block::parse(&img);
    match Block::decode(crc, 7, handle, &img) {
        Ok(_) => assert!(parsed.is_ok()),
        Err(e) if mode & 1 == 0 => assert_eq!(Err(e), parsed.map(|_| ())),
        Err(_) => {}
    }
    let Ok(b) = parsed else { return };
    let _ = b.first_key();
    let _ = b.get(&probe);
    // Iteration: at most one entry per 3 bytes (each has 3 varints).
    let mut it = b.iter();
    let mut entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    let mut ok = it.seek_to_first().is_ok();
    while ok && it.valid() {
        entries.push((it.key().to_vec(), owned(it.value().expect("valid"))));
        assert!(entries.len() <= img.len() / 3, "iteration does not end");
        ok = it.next().is_ok();
    }
    let ascending = entries.windows(2).all(|w| w[0].0 < w[1].0);
    match b.validate() {
        Ok(n) => assert!(ok && ascending && n == entries.len()),
        Err(_) => {
            assert!(!ok || !ascending, "validate refused a block that iterates in order");
            return;
        }
    }
    let map: BTreeMap<_, _> = entries.iter().cloned().collect();
    for (k, v) in &entries {
        assert_eq!(b.get(k).map(|l| l.map(owned)), Ok(Some(v.clone())), "get({k:?})");
        it.seek(k).expect("seek in a valid block");
        assert!(it.valid() && it.key() == k.as_slice());
    }
    assert_eq!(b.get(&probe).map(|l| l.map(owned)), Ok(map.get(&probe).cloned()));
    it.seek(&probe).expect("seek in a valid block");
    match map.range(probe.clone()..).next() {
        Some((k, v)) => assert!(it.valid() && it.key() == k.as_slice() && it.value().map(owned) == Some(v.clone())),
        None => assert!(!it.valid()),
    }
});
