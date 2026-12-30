//! `sstable::Filter::parse` / `decode` on arbitrary pages with bloom parameters from the input: it accepts exactly the
//! filters whose parameters are in range and whose blocks fit before the CRC, and its answers are deterministic and
//! the same through `may_contain` and `may_contain_hash`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{PAGE, Reader, crc, fix_sst_part, pages};
use sstable::{BlockHandle, Filter, Footer, MAX_BITS_PER_KEY};

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let mode = r.u8();
    let bloom_blocks = u32::from(r.u16() % 200);
    let bloom_k = r.u8() % 32;
    let hash_seed = r.u64();
    let n = usize::from(r.u8() % 32);
    let probe = r.bytes(n).to_vec();
    let mut img = pages(&mut r, 3);
    let fpages = (img.len() / PAGE) as u32;
    let f = Footer {
        table_id: 9,
        total_pages: 3 + fpages,
        data_pages: 1,
        data_blocks: 1,
        index: BlockHandle { page: 1, pages: 1 },
        filter: BlockHandle { page: 2, pages: fpages },
        bloom_blocks,
        bloom_k,
        bits_per_key: 10,
        restart_interval: 16,
        entries: 1,
        tombstones: 0,
        min_lsn: 0,
        max_lsn: 0,
        expiring: 0,
        min_expiry: 0,
        max_expiry: 0,
        hash_seed,
    };
    if mode & 1 == 0 {
        fix_sst_part(crc, 9, 2, &mut img);
        assert_eq!(Filter::decode(crc, &f, &img).is_ok(), Filter::parse(&f, &img).is_ok());
    }
    let fits =
        (1..=MAX_BITS_PER_KEY).contains(&bloom_k) && bloom_blocks >= 1 && bloom_blocks as usize * 64 + 4 <= img.len();
    let parsed = Filter::parse(&f, &img);
    assert_eq!(parsed.is_ok(), fits, "blocks {bloom_blocks}, k {bloom_k}, {} pages", fpages);
    if let Ok(filter) = parsed {
        let a = filter.may_contain(&probe);
        assert_eq!(a, filter.may_contain_hash(filter.hash(&probe)));
        assert_eq!(a, filter.may_contain(&probe));
    }
});
