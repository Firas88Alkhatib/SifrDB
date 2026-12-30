//! `sstable::Index::parse` / `decode` on arbitrary pages against a footer built from the input (bit 1 of the mode byte
//! takes the block count from the block's own trailer, so the fuzzer gets past that check): an accepted index has the
//! footer's block count, strictly ascending separators and handles tiling the data pages, no entry with an expiry;
//! `find` and `locate` agree with a linear scan.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{PAGE, Reader, crc, fix_sst_part, pages};
use sstable::{Block, BlockHandle, Footer, Index, Lookup};

/// The sum of the `pages` varints of the block's entry values, if it parses and every value holds two varints.
fn tiled_pages(img: &[u8]) -> Option<u32> {
    let b = Block::parse(img).ok()?;
    let mut it = b.iter();
    it.seek_to_first().ok()?;
    let mut sum = 0u32;
    while it.valid() {
        let Some(Lookup::Value { data: v, .. }) = it.value() else { return None };
        let mut words = v.split_inclusive(|b| b & 0x80 == 0);
        let (_, pages) = (words.next()?, words.next()?);
        let pages = pages.iter().rev().fold(0u64, |n, b| n << 7 | u64::from(b & 0x7F));
        sum = sum.checked_add(u32::try_from(pages).ok()?)?;
        it.next().ok()?;
    }
    Some(sum)
}

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let mode = r.u8();
    let mut data_blocks = 1 + u32::from(r.u16() % 512);
    let mut data_pages = r.u32() % 100_000;
    let n = usize::from(r.u8() % 32);
    let probe = r.bytes(n).to_vec();
    let mut img = pages(&mut r, 2);
    if mode & 2 != 0 {
        let t = img.len() - 12;
        data_blocks = u32::from_le_bytes([img[t], img[t + 1], img[t + 2], img[t + 3]]);
    }
    if mode & 4 != 0 {
        // The data pages the entries' handles add up to (read with the block cursor), so the fuzzer can change one
        // handle without matching the total by hand.
        data_pages = tiled_pages(&img).unwrap_or(data_pages);
    }
    let ipages = (img.len() / PAGE) as u32;
    let f = Footer {
        table_id: 7,
        total_pages: data_pages + ipages + 2,
        data_pages,
        data_blocks,
        index: BlockHandle { page: data_pages, pages: ipages },
        filter: BlockHandle { page: data_pages + ipages, pages: 1 },
        bloom_blocks: 1,
        bloom_k: 6,
        bits_per_key: 10,
        restart_interval: 16,
        entries: u64::from(data_blocks),
        tombstones: 0,
        min_lsn: 0,
        max_lsn: 0,
        expiring: 0,
        min_expiry: 0,
        max_expiry: 0,
        hash_seed: 0,
    };
    if mode & 1 == 0 {
        fix_sst_part(crc, 7, data_pages, &mut img);
        assert_eq!(Index::decode(crc, &f, &img).map(|i| i.len()), Index::parse(&f, &img).map(|i| i.len()));
    }
    let Ok(ix) = Index::parse(&f, &img) else { return };
    assert_eq!(ix.len() as u64, u64::from(data_blocks));
    let mut seps = Vec::new();
    let mut next = 0u64;
    for i in 0..ix.len() {
        let (sep, h) = ix.entry(i).expect("an entry of a parsed index");
        assert!(h.pages >= 1 && u64::from(h.page) == next);
        next += u64::from(h.pages);
        assert!(seps.last().is_none_or(|p: &Vec<u8>| p.as_slice() < sep));
        seps.push(sep.to_vec());
        assert_eq!(ix.find(sep), Ok(Some(i)));
    }
    assert_eq!(next, u64::from(data_pages));
    assert!(ix.entry(ix.len()).is_err());
    assert_eq!(ix.largest(), Ok(seps.last().expect("at least one block").as_slice()));
    let want = seps.iter().position(|s| s.as_slice() >= probe.as_slice());
    assert_eq!(ix.find(&probe), Ok(want));
    assert_eq!(ix.locate(&probe), Ok(want.map(|i| ix.entry(i).expect("in range").1)));
});
