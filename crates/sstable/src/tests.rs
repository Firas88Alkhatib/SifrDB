//! Unit tests: varints, separators, block edges (exactly full page, entries of a page and more, empty key and value,
//! tombstones), builder refusals, the bloom filter, CRC seeding, the footer.

use std::{format, vec, vec::Vec};

use proptest::prelude::*;

use super::*;
use crate::{block::lcp, builder::Sink};

const CRC: Crc32c = Crc32c::SOFTWARE;

fn opts(expected: u64) -> Options {
    Options { hash_seed: 7, ..Options::new(42, expected, CRC) }
}

/// Builds a table from `(key, value)` pairs (None = tombstone) in order.
fn build(o: Options, entries: &[(&[u8], Option<&[u8]>)]) -> (Vec<u8>, Footer) {
    let mut out = Vec::new();
    let mut b = Builder::new(o).unwrap();
    for (k, v) in entries {
        b.add(&mut out, k, v.map_or(Lookup::Deleted, Lookup::Value)).unwrap();
    }
    let f = b.finish(&mut out, 1, 9).unwrap();
    assert_eq!(out.len(), f.total_pages as usize * PAGE);
    (out, f)
}

fn val(b: &[u8]) -> Option<Lookup<'_>> {
    Some(Lookup::Value(b))
}

fn all(t: &Table<'_>) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut it = t.iter();
    it.seek_to_first().unwrap();
    let mut v = Vec::new();
    while it.valid() {
        let value = match it.value().unwrap() {
            Lookup::Value(x) => Some(x.to_vec()),
            Lookup::Deleted => None,
        };
        v.push((it.key().to_vec(), value));
        it.next().unwrap();
    }
    v
}

#[test]
fn varints_round_trip_and_reject_overflow() {
    for v in [0u32, 1, 0x7F, 0x80, 0x3FFF, 0x4000, 0x1F_FFFF, 0x20_0000, 0xFFF_FFFF, 0x1000_0000, u32::MAX] {
        let mut b = Vec::new();
        put_varint(&mut b, v);
        assert_eq!(b.len(), varint_len(v), "{v:#x}");
        let mut p = 0;
        assert_eq!(get_varint(&b, &mut p), Some(v));
        assert_eq!(p, b.len());
        // Truncated: refused.
        let mut p = 0;
        assert_eq!(get_varint(&b[..b.len() - 1], &mut p), None);
    }
    // A 5th byte above 0x0F overflows u32; a 6th byte never comes.
    for bad in [&[0xFF, 0xFF, 0xFF, 0xFF, 0x10][..], &[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]] {
        let mut p = 0;
        assert_eq!(get_varint(bad, &mut p), None);
    }
}

proptest! {
    #[test]
    fn separator_lies_between(
        mut a in prop::collection::vec(any::<u8>(), 0..8),
        mut b in prop::collection::vec(any::<u8>(), 0..8),
    ) {
        if a == b { b.push(0); }
        if a > b { core::mem::swap(&mut a, &mut b); }
        let mut s = Vec::new();
        crate::builder::separator(&a, &b, &mut s);
        prop_assert!(a.as_slice() <= s.as_slice() && s.as_slice() < b.as_slice(), "{a:?} {s:?} {b:?}");
        prop_assert!(s.len() <= a.len().max(lcp(&a, &b) + 1));
    }
}

#[test]
fn separators_are_short() {
    let mut s = Vec::new();
    crate::builder::separator(b"apple-long-key", b"banana", &mut s);
    assert_eq!(s, b"b");
    crate::builder::separator(b"abc", b"abcdef", &mut s);
    assert_eq!(s, b"abcd");
    crate::builder::separator(b"abc1", b"abc3", &mut s);
    assert_eq!(s, b"abc2");
    crate::builder::separator(b"abc1", b"abc2", &mut s);
    assert_eq!(s, b"abc1");
    crate::builder::separator(b"ab\xff", b"ac", &mut s);
    assert_eq!(s, b"ab\xff");
}

#[test]
fn single_entry_table() {
    let (t, f) = build(opts(1), &[(b"key", Some(b"value"))]);
    assert_eq!((f.data_pages, f.data_blocks, f.index.pages, f.filter.pages, f.total_pages), (1, 1, 1, 1, 4));
    assert_eq!((f.entries, f.tombstones, f.min_lsn, f.max_lsn, f.table_id, f.hash_seed), (1, 0, 1, 9, 42, 7));
    let t = Table::open(CRC, &t).unwrap();
    assert_eq!(t.get(b"key"), Ok(val(b"value")));
    for absent in [&b""[..], b"ke", b"key\0", b"kez", b"a", b"z"] {
        assert_eq!(t.get(absent), Ok(None), "{absent:?}");
    }
    assert_eq!((t.smallest(), t.largest()), (Ok(&b"key"[..]), Ok(&b"key"[..])));
    assert_eq!(all(&t), vec![(b"key".to_vec(), Some(b"value".to_vec()))]);
    assert_eq!(*t.footer(), f);
}

#[test]
fn empty_table_is_refused() {
    let mut out = Vec::new();
    let mut b = Builder::new(opts(0)).unwrap();
    assert_eq!(b.finish(&mut out, 0, 0), Err(BuildError::Empty));
    assert!(out.is_empty());
}

#[test]
fn empty_key_empty_value_and_tombstones() {
    let (t, f) = build(opts(4), &[(b"", Some(b"")), (b"a", None), (b"b", Some(b"")), (b"c", None)]);
    assert_eq!((f.entries, f.tombstones), (4, 2));
    let t = Table::open(CRC, &t).unwrap();
    assert_eq!(t.get(b""), Ok(val(b"")));
    assert_eq!(t.get(b"a"), Ok(Some(Lookup::Deleted)));
    assert_eq!(t.get(b"b"), Ok(val(b"")));
    assert_eq!(t.get(b"c"), Ok(Some(Lookup::Deleted)));
    assert_eq!(t.get(b"d"), Ok(None));
    assert_eq!(t.smallest(), Ok(&b""[..]));
    assert_eq!(all(&t).len(), 4);
}

/// A first entry of `key` "k" and `v` value bytes is `3 + (varint of v + 1) + 1 + v` bytes; with one restart and
/// the trailer it takes `entry + 16` of the block.
fn one_entry_block_len(v: usize) -> usize {
    3 + varint_len(v as u32 + 1) - 1 + 1 + v + 16
}

#[test]
fn exactly_full_page_and_one_byte_more() {
    // The largest value that fills a one-page block exactly.
    let v = (0..PAGE).rev().find(|&v| one_entry_block_len(v) == PAGE).unwrap();
    let value = vec![0xA5; v];
    let (t, f) = build(opts(1), &[(b"k", Some(&value))]);
    assert_eq!((f.data_pages, f.data_blocks), (1, 1));
    let tt = Table::open(CRC, &t).unwrap();
    assert_eq!(tt.get(b"k"), Ok(val(&value)));
    // The entry area ends exactly at the restart array: no padding.
    assert_eq!(read_u32(&t, PAGE - 8), Some((PAGE - 16) as u32));

    let value = vec![0xA5; v + 1];
    let (t, f) = build(opts(1), &[(b"k", Some(&value))]);
    assert_eq!((f.data_pages, f.data_blocks), (2, 1));
    assert_eq!(Table::open(CRC, &t).unwrap().get(b"k"), Ok(val(&value)));
}

#[test]
fn full_page_of_small_entries_then_next_block() {
    // 16-byte keys, 40-byte values: count how many fit one page, then check the block boundary.
    let keys: Vec<[u8; 16]> = (0..200u32).map(|i| *format!("key-{i:012}").as_bytes().first_chunk().unwrap()).collect();
    let value = [b'v'; 40];
    let entries: Vec<(&[u8], Option<&[u8]>)> = keys.iter().map(|k| (&k[..], Some(&value[..]))).collect();
    let (t, f) = build(opts(200), &entries);
    assert!(f.data_blocks >= 3 && f.data_pages == f.data_blocks, "{f:?}");
    let tt = Table::open(CRC, &t).unwrap();
    for i in 0..tt.index().len() {
        let b = tt.block(i).unwrap();
        let n = b.validate().unwrap();
        // Every block but the last is too full for one more entry of this size (at most a restart's worth).
        let end = read_u32(&t, i * PAGE + PAGE - 8).unwrap() as usize;
        let restarts = b.restarts();
        assert_eq!(restarts, n.div_ceil(DEFAULT_RESTART_INTERVAL as usize));
        if i + 1 < tt.index().len() {
            let room = PAGE - 12 - 4 * restarts - end;
            assert!(room < 3 + 16 + 40 + 4, "block {i}: {room} bytes left");
        }
    }
    for (k, _) in &entries {
        assert_eq!(tt.get(k), Ok(val(&value)));
    }
    assert_eq!(all(&tt).len(), 200);
}

#[test]
fn large_values_get_their_own_blocks() {
    let small = [b's'; 10];
    let v4096 = vec![1u8; 4096];
    let v4097 = vec![2u8; 4097];
    let big = vec![3u8; 3 * PAGE + 100];
    let (t, f) = build(
        opts(6),
        &[
            (b"a", Some(&small)),
            (b"b", Some(&v4096)),
            (b"c", Some(&v4097)),
            (b"d", Some(&small)),
            (b"e", Some(&big)),
            (b"f", None),
        ],
    );
    let tt = Table::open(CRC, &t).unwrap();
    let handles: Vec<BlockHandle> = (0..tt.index().len()).map(|i| tt.index().entry(i).unwrap().1).collect();
    let pages: Vec<u32> = handles.iter().map(|h| h.pages).collect();
    // a | b (2 pages) | c (2 pages) | d | e (4 pages) | f: a small entry after a large one starts a new block.
    assert_eq!(pages, [1, 2, 2, 1, 4, 1]);
    assert_eq!(f.data_pages, 11);
    assert_eq!(tt.get(b"b"), Ok(val(&v4096)));
    assert_eq!(tt.get(b"c"), Ok(val(&v4097)));
    assert_eq!(tt.get(b"e"), Ok(val(&big)));
    assert_eq!(tt.get(b"f"), Ok(Some(Lookup::Deleted)));
    assert_eq!(tt.get(b"bb"), Ok(None));
    assert_eq!(all(&tt).len(), 6);
    // Large keys too.
    let key = vec![b'K'; 5000];
    let (t, f) = build(opts(2), &[(&key, Some(b"x")), (b"L", Some(b"y"))]);
    assert_eq!(f.data_blocks, 2);
    let tt = Table::open(CRC, &t).unwrap();
    assert_eq!(tt.get(&key), Ok(val(b"x")));
    assert_eq!(tt.largest(), Ok(&b"L"[..]));
    assert_eq!(tt.smallest(), Ok(&key[..]));
}

#[test]
fn out_of_order_and_duplicates_change_nothing() {
    let mut out = Vec::new();
    let mut b = Builder::new(opts(4)).unwrap();
    b.add(&mut out, b"b", Lookup::Value(b"1")).unwrap();
    assert_eq!(b.add(&mut out, b"b", Lookup::Value(b"2")), Err(BuildError::OutOfOrder));
    assert_eq!(b.add(&mut out, b"a", Lookup::Deleted), Err(BuildError::OutOfOrder));
    assert_eq!(b.add(&mut out, b"", Lookup::Deleted), Err(BuildError::OutOfOrder));
    b.add(&mut out, b"c", Lookup::Value(b"3")).unwrap();
    assert_eq!(b.entries(), 2);
    b.finish(&mut out, 1, 9).unwrap();
    let (reference, _) = build(opts(4), &[(b"b", Some(b"1")), (b"c", Some(b"3"))]);
    assert_eq!(out, reference);
}

#[test]
#[cfg(not(miri))]
fn too_large_entry_is_refused() {
    // Zeroed memory from the OS: never touched, the size check comes first.
    let huge = vec![0u8; MAX_ENTRY + 1];
    let mut out = Vec::new();
    let mut b = Builder::new(opts(1)).unwrap();
    assert_eq!(b.add(&mut out, b"k", Lookup::Value(&huge)), Err(BuildError::TooLarge));
    assert_eq!(b.add(&mut out, &huge[..MAX_ENTRY], Lookup::Value(b"x")), Err(BuildError::TooLarge));
    assert_eq!(b.add(&mut out, &huge, Lookup::Deleted), Err(BuildError::TooLarge));
    assert_eq!(b.entries(), 0);
    assert!(out.is_empty());
}

#[test]
fn lsn_range_and_options_are_checked() {
    let mut out = Vec::new();
    let mut b = Builder::new(opts(1)).unwrap();
    b.add(&mut out, b"k", Lookup::Deleted).unwrap();
    assert_eq!(b.finish(&mut out, 5, 4), Err(BuildError::LsnRange));
    for (o, e) in [
        (Options { bits_per_key: 0, ..opts(1) }, OptionsError::BitsPerKey),
        (Options { bits_per_key: MAX_BITS_PER_KEY + 1, ..opts(1) }, OptionsError::BitsPerKey),
        (Options { restart_interval: 0, ..opts(1) }, OptionsError::RestartInterval),
        (Options { expected_keys: u64::MAX, ..opts(1) }, OptionsError::FilterTooLarge),
        (Options { expected_keys: 1 << 40, ..opts(1) }, OptionsError::FilterTooLarge),
    ] {
        assert_eq!(Builder::new(o).map(|_| ()), Err(e), "{o:?}");
    }
}

/// Fails the `n`th write.
struct FailAt(usize, Vec<u8>);

impl Sink for FailAt {
    type Error = &'static str;

    fn write(&mut self, pages: &[u8]) -> Result<(), &'static str> {
        assert!(pages.len().is_multiple_of(PAGE) && !pages.is_empty());
        if self.0 == 0 {
            return Err("disk on fire");
        }
        self.0 -= 1;
        self.1.extend_from_slice(pages);
        Ok(())
    }
}

#[test]
fn a_sink_error_poisons_the_builder() {
    let value = [0u8; 5000];
    let mut sink = FailAt(0, Vec::new());
    let mut b = Builder::new(opts(3)).unwrap();
    b.add(&mut sink, b"a", Lookup::Value(&value)).unwrap();
    // The second entry starts a block: the first goes to the sink, which fails.
    assert_eq!(b.add(&mut sink, b"b", Lookup::Value(&value)), Err(BuildError::Sink("disk on fire")));
    assert_eq!(b.add(&mut sink, b"c", Lookup::Value(&value)), Err(BuildError::Poisoned));
    assert_eq!(b.finish(&mut sink, 0, 0), Err(BuildError::Poisoned));
    // Each of finish's writes failing.
    for n in 1..=4 {
        let mut sink = FailAt(n, Vec::new());
        let mut b = Builder::new(opts(3)).unwrap();
        b.add(&mut sink, b"a", Lookup::Value(&value)).unwrap();
        b.add(&mut sink, b"b", Lookup::Value(&value)).unwrap();
        assert_eq!(b.finish(&mut sink, 0, 0), Err(BuildError::Sink("disk on fire")), "{n}");
    }
}

#[test]
fn pages_stream_out_as_blocks_fill() {
    let value = [7u8; 1200];
    let mut out = Vec::new();
    let mut b = Builder::new(opts(100)).unwrap();
    for i in 0..100u32 {
        b.add(&mut out, &i.to_be_bytes(), Lookup::Value(&value)).unwrap();
        // Four 1200-byte entries don't fit a page: a block per 3 entries, written once the next starts.
        assert_eq!(b.pages_written() as usize, i as usize / 3);
        assert_eq!(out.len(), b.pages_written() as usize * PAGE);
    }
}

#[test]
fn bloom_has_no_false_negatives_and_a_bounded_false_positive_rate() {
    let n = 20_000u32;
    let mut out = Vec::new();
    let mut b = Builder::new(opts(u64::from(n))).unwrap();
    for i in 0..n {
        b.add(&mut out, &(2 * i).to_be_bytes(), Lookup::Deleted).unwrap();
    }
    let f = b.finish(&mut out, 0, 0).unwrap();
    assert_eq!((f.bloom_k, f.bloom_blocks), (6, (n * 10).div_ceil(512)));
    let t = Table::open(CRC, &out).unwrap();
    for i in 0..n {
        assert!(t.filter().may_contain(&(2 * i).to_be_bytes()));
    }
    let probes = 100_000u32;
    let fp = (0..probes).filter(|i| t.filter().may_contain(&(2 * i + 1).to_be_bytes())).count();
    let rate = fp as f64 / f64::from(probes);
    // RocksDB measures ~0.95 % for its cache-local filter at 10 bits/key; allow noise.
    assert!(rate < 0.015, "false positive rate {rate}");
}

#[test]
fn bloom_overfilled_still_has_no_false_negatives() {
    let mut out = Vec::new();
    let mut b = Builder::new(opts(1)).unwrap();
    for i in 0..5000u32 {
        b.add(&mut out, &i.to_be_bytes(), Lookup::Deleted).unwrap();
    }
    let f = b.finish(&mut out, 0, 0).unwrap();
    assert_eq!(f.bloom_blocks, 1);
    let t = Table::open(CRC, &out).unwrap();
    for i in 0..5000u32 {
        assert_eq!(t.get(&i.to_be_bytes()), Ok(Some(Lookup::Deleted)));
    }
}

#[test]
fn bloom_k_table() {
    let ks: Vec<u8> = (0..=MAX_BITS_PER_KEY + 1).map(bloom_k).collect();
    assert_eq!(ks, [0, 1, 1, 2, 3, 3, 4, 5, 5, 6, 6, 7, 8, 8, 8, 9, 9, 10, 10, 11, 11, 11, 11, 12, 12, 0]);
}

#[test]
fn block_crc_is_seeded_with_table_and_page() {
    let (t, f) = build(opts(2), &[(b"a", Some(&[1u8; 5000])), (b"b", Some(&[2u8; 5000]))]);
    let tt = Table::open(CRC, &t).unwrap();
    let (_, h0) = tt.index().entry(0).unwrap();
    let (_, h1) = tt.index().entry(1).unwrap();
    let b0 = &t[h0.range()];
    assert!(Block::decode(CRC, f.table_id, h0, b0).is_ok());
    // Another table id, or the block taken for another block's place: refused.
    assert_eq!(Block::decode(CRC, f.table_id + 1, h0, b0).map(|_| ()), Err(Error::Checksum));
    assert_eq!(Block::decode(CRC, f.table_id, h1, b0).map(|_| ()), Err(Error::Checksum));
    assert_eq!(Block::decode(CRC, f.table_id, BlockHandle { page: 0, pages: 3 }, b0).map(|_| ()), Err(Error::Length));
    // A table whose blocks were swapped: every get is an error, never the other key's value.
    let mut swapped = t.clone();
    swapped.copy_within(h1.range(), 0);
    swapped[h1.range()].copy_from_slice(b0);
    let st = Table::open(CRC, &swapped).unwrap();
    assert_eq!(st.get(b"a"), Err(Error::Checksum));
    assert_eq!(st.get(b"b"), Err(Error::Checksum));
}

#[test]
fn footer_round_trips_and_checks_its_fields() {
    let (t, f) = build(opts(3), &[(b"a", None), (b"b", Some(b"1")), (b"c", None)]);
    let page: &[u8; PAGE] = t[t.len() - PAGE..].try_into().unwrap();
    assert_eq!(Footer::decode(CRC, page), Ok(f));
    let mut again = [0u8; PAGE];
    f.encode(CRC, &mut again);
    assert_eq!(&again, page);
    // Damage with a fixed CRC: each check answers.
    let reencode = |m: &dyn Fn(&mut [u8; PAGE])| {
        let mut p = *page;
        m(&mut p);
        let c = CRC.checksum(&p[..PAGE - 4]);
        p[PAGE - 4..].copy_from_slice(&c.to_le_bytes());
        Footer::decode(CRC, &p)
    };
    assert_eq!(reencode(&|p| p[0] ^= 1), Err(Error::Magic));
    assert_eq!(reencode(&|p| p[8] = 2), Err(Error::Version(2)));
    assert!(matches!(reencode(&|p| p[12] = 1), Err(Error::Malformed(_))));
    assert!(matches!(reencode(&|p| p[200] = 1), Err(Error::Malformed(_))));
    assert!(matches!(reencode(&|p| p[24] += 1), Err(Error::Malformed(_))));
    // 100 filter blocks need two pages, the footer says one.
    assert!(matches!(reencode(&|p| p[52..56].copy_from_slice(&100u32.to_le_bytes())), Err(Error::Malformed(_))));
    assert!(matches!(reencode(&|p| p[56] = 0), Err(Error::Malformed(_))));
    assert!(matches!(reencode(&|p| p[72] = 9), Err(Error::Malformed(_))));
    assert!(matches!(reencode(&|p| p[80] = 10), Err(Error::Malformed(_))));
    assert_eq!(Footer::decode(CRC, &page[1..]), Err(Error::Length));
    let mut p = *page;
    p[100] ^= 0x10;
    assert_eq!(Footer::decode(CRC, &p), Err(Error::Checksum));
}

#[test]
fn block_cursor_seeks() {
    let keys: Vec<Vec<u8>> = (0..50u32).map(|i| format!("k{:03}", i * 2).into_bytes()).collect();
    let entries: Vec<(&[u8], Option<&[u8]>)> = keys.iter().map(|k| (&k[..], Some(&b"v"[..]))).collect();
    for interval in [1u16, 2, 16, 1000] {
        let (t, _) = build(Options { restart_interval: interval, ..opts(50) }, &entries);
        let tt = Table::open(CRC, &t).unwrap();
        let b = tt.block(0).unwrap();
        assert_eq!(b.restarts(), 50usize.div_ceil(interval as usize));
        let mut it = b.iter();
        for i in 0..100u32 {
            let target = format!("k{i:03}").into_bytes();
            it.seek(&target).unwrap();
            let want = i.div_ceil(2) * 2;
            if want < 100 {
                assert_eq!(it.key(), format!("k{want:03}").as_bytes(), "interval {interval}, seek {i}");
            } else {
                assert!(!it.valid());
            }
        }
        it.seek(b"").unwrap();
        assert_eq!(it.key(), b"k000");
        it.seek(b"l").unwrap();
        assert!(!it.valid());
    }
}

#[test]
fn table_cursor_seeks_across_blocks_and_past_separators() {
    // Separators fall between the blocks' keys: a seek between them must land on the next block's first key.
    let big = [0u8; 4100];
    let (t, _) = build(opts(4), &[(b"aa", Some(&big)), (b"ac", Some(&big)), (b"ba", Some(&big)), (b"bc", Some(&big))]);
    let tt = Table::open(CRC, &t).unwrap();
    assert_eq!(tt.index().len(), 4);
    let mut it = tt.iter();
    for (target, want) in
        [(&b""[..], Some(&b"aa"[..])), (b"ab", Some(b"ac")), (b"ad", Some(b"ba")), (b"b", Some(b"ba"))]
            .into_iter()
            .chain([(&b"bb"[..], Some(&b"bc"[..])), (b"bc", Some(b"bc")), (b"bd", None), (b"z", None)])
    {
        it.seek(target).unwrap();
        assert_eq!(it.valid().then(|| it.key()), want, "{target:?}");
    }
}

/// The small table whose bytes `format_is_pinned` checks.
fn pinned_table() -> Vec<u8> {
    let big = [0x5Au8; 5000];
    let entries: [(&[u8], Option<&[u8]>); 6] = [
        (b"", Some(b"empty key")),
        (b"apple", Some(b"red")),
        (b"apricot", None),
        (b"banana", Some(&[0xFF; 1500])),
        (b"cherry", Some(&big)),
        (b"date", Some(b"")),
    ];
    let o = Options { hash_seed: 0x0123_4567_89AB_CDEF, restart_interval: 2, ..Options::new(9, 6, CRC) };
    build(o, &entries).0
}

/// The bloom filter's hash is `shard::KeyHasher`, and the filter is on disk: pinned values, so a change of the hash
/// (or of any byte of the format) is a deliberate one, with a new `FORMAT_VERSION`.
#[test]
fn format_is_pinned() {
    for (seed, key, want) in [
        (0u64, &b""[..], 0x0409_638e_e2bd_e459u64),
        (0, b"a", 0x28d2_0533_09d2_8531),
        (7, b"hello world", 0x322c_4f69_ae26_cba6),
        (u64::MAX, &[0xA5u8; 40][..], 0xec70_e369_910e_8acb),
        (0x0123_4567_89AB_CDEF, b"apricot", 0x7a6f_ff94_94a3_5f1c),
    ] {
        assert_eq!(shard::KeyHasher::new(seed).hash(key), want, "seed {seed:#x}, key {key:?}");
    }
    let t = pinned_table();
    // The first entries spelled out (restart interval 2): `shared`, `unshared`, `tag`, key, value.
    assert_eq!(&t[..12], b"\x00\x00\x0aempty key");
    assert_eq!(&t[12..23], b"\x00\x05\x04applered");
    assert_eq!(&t[23..33], b"\x00\x07\x00apricot");
    assert_eq!(&t[33..43], b"\x00\x06\xdd\x0bbanana");
    // Data pages 0..4 (`cherry` has a block of 2), index, filter, footer; every byte pinned by a CRC.
    assert_eq!((t.len(), CRC.checksum(&t)), (7 * PAGE, 0xb692_0837));
}

/// Entries that cross every packing case: small ones filling and spilling pages, a large one, small ones after it.
fn mixed_entries() -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut v = Vec::new();
    for i in 0..40u32 {
        v.push((format!("a{i:04}").into_bytes(), Some(vec![i as u8; 100 + 37 * (i as usize % 5)])));
    }
    v.push((b"b-large".to_vec(), Some(vec![1; 6000])));
    for i in 0..30u32 {
        v.push((format!("c{i:04}").into_bytes(), (i % 3 != 0).then(|| vec![2; 900])));
    }
    v
}

fn refs(v: &[(Vec<u8>, Option<Vec<u8>>)]) -> Vec<(&[u8], Option<&[u8]>)> {
    v.iter().map(|(k, x)| (&k[..], x.as_deref())).collect()
}

#[test]
#[cfg(not(miri))]
fn refused_adds_anywhere_change_no_byte() {
    let entries = mixed_entries();
    let (reference, f) = build(opts(80), &refs(&entries));
    // The sequence crosses block boundaries, spills and a large block.
    let t = Table::open(CRC, &reference).unwrap();
    let pages: Vec<u32> = (0..t.index().len()).map(|i| t.index().entry(i).unwrap().1.pages).collect();
    assert!(pages.contains(&2) && f.data_blocks >= 5, "{pages:?}");
    // Zeroed memory from the OS, never touched: the size check comes first.
    let huge = vec![0u8; MAX_ENTRY + 1];
    let mut out = Vec::new();
    let mut b = Builder::new(opts(80)).unwrap();
    for (i, (k, v)) in entries.iter().enumerate() {
        if i > 0 {
            let prev = &entries[i - 1].0;
            assert_eq!(b.add(&mut out, prev, Lookup::Deleted), Err(BuildError::OutOfOrder), "{i}");
            assert_eq!(b.add(&mut out, b"", Lookup::Value(b"x")), Err(BuildError::OutOfOrder), "{i}");
        }
        assert_eq!(b.add(&mut out, k, Lookup::Value(&huge)), Err(BuildError::TooLarge), "{i}");
        let pages = b.pages_written();
        assert_eq!(out.len(), pages as usize * PAGE);
        b.add(&mut out, k, v.as_deref().map_or(Lookup::Deleted, Lookup::Value)).unwrap();
    }
    assert_eq!(b.add(&mut out, b"zz", Lookup::Value(&huge)), Err(BuildError::TooLarge));
    b.finish(&mut out, 1, 9).unwrap();
    assert_eq!(out, reference);
}

#[test]
fn finish_errors_then_retry() {
    let mut out = Vec::new();
    let mut b = Builder::new(opts(2)).unwrap();
    assert_eq!(b.finish(&mut out, 1, 9), Err(BuildError::Empty));
    b.add(&mut out, b"a", Lookup::Value(b"1")).unwrap();
    assert_eq!(b.finish(&mut out, 10, 9), Err(BuildError::LsnRange));
    assert!(out.is_empty());
    b.add(&mut out, b"b", Lookup::Deleted).unwrap();
    assert_eq!(b.finish(&mut out, 1, 9).map(|f| f.entries), Ok(2));
    let (reference, _) = build(opts(2), &[(b"a", Some(b"1")), (b"b", None)]);
    assert_eq!(out, reference);
    assert_eq!(b.add(&mut out, b"c", Lookup::Deleted), Err(BuildError::Finished));
    assert_eq!(b.finish(&mut out, 1, 9), Err(BuildError::Finished));
    assert_eq!(out, reference);
}

#[test]
fn two_page_block_with_entries_across_the_page_boundary() {
    let keys: Vec<Vec<u8>> = (0..40u32).map(|i| format!("key{:03}", i * 2).into_bytes()).collect();
    let values: Vec<Vec<u8>> = (0..40u32).map(|i| vec![i as u8; 700]).collect();
    let entries: Vec<(&[u8], Option<&[u8]>)> = keys.iter().zip(&values).map(|(k, v)| (&k[..], Some(&v[..]))).collect();
    for interval in [1u16, 4, 16] {
        let (t, _) = build(Options { restart_interval: interval, ..opts(40) }, &entries);
        let tt = Table::open(CRC, &t).unwrap();
        let (_, h) = tt.index().entry(0).unwrap();
        assert_eq!(h.pages, 2);
        let b = tt.block(0).unwrap();
        let n = b.validate().unwrap();
        // More than a page of entries: one of them straddles byte 4096.
        assert!(n * (700 + 6) > PAGE && n < 40, "{n}");
        for i in 0..80u32 {
            let k = format!("key{i:03}").into_bytes();
            let want = (i % 2 == 0).then(|| Lookup::Value(&values[i as usize / 2][..]));
            assert_eq!(tt.get(&k).unwrap(), want, "interval {interval} key {i}");
            if (i as usize / 2) < n {
                assert_eq!(b.get(&k).unwrap(), want);
            }
            let mut it = b.iter();
            it.seek(&k).unwrap();
            let next = i.div_ceil(2) as usize;
            if next < n {
                assert_eq!(it.key(), &keys[next][..]);
                assert_eq!(it.value(), Some(Lookup::Value(&values[next][..])));
            } else {
                assert!(!it.valid());
            }
        }
    }
}

/// A restart offset inside the block's last entry (fuzzing found `validate` accepting one, roadmap 7.2b): the cursor
/// and `validate` refuse it, so a lookup's binary search can never land mid-entry in a validated block.
#[test]
fn restart_inside_the_last_entry_is_refused() {
    // Entries "apple" = "red" (0..11), "apricot" tombstone (11..19), "banana" = "" (19..28); restarts 0 and 27.
    let mut b = vec![0u8; PAGE];
    let entries = b"\x00\x05\x04applered\x02\x05\x00ricot\x00\x06\x01banana";
    b[..entries.len()].copy_from_slice(entries);
    let tail = PAGE - 12;
    b[tail - 8..tail - 4].copy_from_slice(&0u32.to_le_bytes());
    b[tail - 4..tail].copy_from_slice(&27u32.to_le_bytes());
    b[tail..tail + 4].copy_from_slice(&2u32.to_le_bytes());
    b[tail + 4..tail + 8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    let block = Block::parse(&b).unwrap();
    assert_eq!(block.validate(), Err(Error::Malformed("entry crosses a restart point")));
    let mut it = block.iter();
    it.seek_to_first().unwrap();
    it.next().unwrap();
    assert_eq!(it.next(), Ok(()));
    assert_eq!(it.key(), b"banana");
    assert!(it.next().is_err() && !it.valid());
    // The same entries with the second restart where an entry starts are fine.
    b[tail - 4..tail].copy_from_slice(&19u32.to_le_bytes());
    assert_eq!(Block::parse(&b).unwrap().validate(), Ok(3));
}
