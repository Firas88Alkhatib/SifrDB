//! Unit tests: entries, order, seeks and ranges, the arena (chunks, large blocks, the cap boundary, garbage) and the
//! source's bookkeeping (everything freed once, a refused write changes nothing). Run under miri too.

extern crate std;

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, vec, vec::Vec};

use super::*;

/// What a [`Source`] saw.
#[derive(Default)]
struct Ledger {
    /// Live blocks by address: their layout.
    live: BTreeMap<usize, Layout>,
    allocs: usize,
    /// Fail every allocation from this count on.
    fail_from: Option<usize>,
    /// Round footprints up to a power of two (as the kernel heap's page runs).
    pow2: bool,
}

/// The global allocator, checked: every block freed once with its own layout.
#[derive(Clone, Default)]
struct Source(Rc<RefCell<Ledger>>);

// SAFETY: forwards to `Global`.
unsafe impl ChunkSource for Source {
    fn alloc(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let mut l = self.0.borrow_mut();
        assert!(layout.size() > 0);
        if l.fail_from.is_some_and(|f| l.allocs >= f) {
            return None;
        }
        l.allocs += 1;
        let p = Global.alloc(layout)?;
        assert!(l.live.insert(p.as_ptr() as usize, layout).is_none());
        Some(p)
    }

    unsafe fn free(&mut self, ptr: NonNull<u8>, layout: Layout) {
        assert_eq!(self.0.borrow_mut().live.remove(&(ptr.as_ptr() as usize)), Some(layout), "freed with its layout");
        // SAFETY: allocated by `Global` with this layout (checked above).
        unsafe { Global.free(ptr, layout) }
    }

    fn footprint(&self, layout: Layout) -> usize {
        if self.0.borrow().pow2 { layout.size().next_power_of_two() } else { layout.size() }
    }
}

impl Source {
    fn live(&self) -> usize {
        self.0.borrow().live.len()
    }

    fn live_bytes(&self) -> usize {
        let l = self.0.borrow();
        l.live.values().map(|layout| if l.pow2 { layout.size().next_power_of_two() } else { layout.size() }).sum()
    }
}

const CHUNK: usize = 512;
/// Largest part bumped in a `CHUNK` arena.
const SMALL: usize = CHUNK / 4;

fn table(chunk: usize, cap: usize) -> (Memtable<Source>, Source) {
    let src = Source::default();
    (Memtable::new(Config { chunk_size: chunk, cap, seed: 7 }, src.clone()).unwrap(), src)
}

fn entries<S: ChunkSource>(m: &Memtable<S>) -> Vec<(Vec<u8>, Option<Vec<u8>>, u64)> {
    m.iter()
        .map(|(k, e)| match e {
            Lookup::Value(v, s) => (k.to_vec(), Some(v.to_vec()), s),
            Lookup::Deleted(s) => (k.to_vec(), None, s),
        })
        .collect()
}

fn keys(it: Iter<'_>) -> Vec<Vec<u8>> {
    it.map(|(k, _)| k.to_vec()).collect()
}

#[test]
fn config_is_checked() {
    let new = |chunk_size| Memtable::new(Config { chunk_size, cap: 1 << 20, seed: 0 }, Global).err();
    assert_eq!(new(MIN_CHUNK - 8), Some(ConfigError::ChunkSize));
    assert_eq!(new(MIN_CHUNK + 4), Some(ConfigError::ChunkSize));
    assert_eq!(new(usize::MAX & !7), Some(ConfigError::ChunkSize));
    assert_eq!(new(MIN_CHUNK), None);
    assert_eq!(new(DEFAULT_CHUNK), None);
}

#[test]
fn empty_takes_no_memory() {
    let (m, src) = table(CHUNK, 1 << 20);
    assert!(m.is_empty() && m.get(b"").is_none() && m.iter().next().is_none() && m.seek(b"a").next().is_none());
    assert_eq!((m.bytes_used(), m.garbage(), src.0.borrow().allocs), (0, 0, 0));
    drop(m);
    assert_eq!(src.live(), 0);
}

#[test]
fn empty_key_and_value() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    m.insert(b"", b"", 1).unwrap();
    m.insert(b"a", b"", 2).unwrap();
    m.insert(b"b", b"x", 3).unwrap();
    assert_eq!(m.get(b""), Some(Lookup::Value(b"", 1)));
    assert_eq!(m.get(b"a"), Some(Lookup::Value(b"", 2)));
    assert_eq!(keys(m.iter()), [&b""[..], b"a", b"b"]);
    m.delete(b"", 4).unwrap();
    assert_eq!(m.get(b""), Some(Lookup::Deleted(4)));
    assert_eq!(m.len(), 3);
}

#[test]
fn overwrite_delete_reinsert() {
    let (mut m, src) = table(1024, 1 << 20);
    m.insert(b"k", b"0123456789", 1).unwrap();
    let used = m.bytes_used();
    // Same length and shorter: in place, no memory.
    m.insert(b"k", b"abcdefghij", 2).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Value(b"abcdefghij", 2)), 0));
    m.insert(b"k", b"abc", 3).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Value(b"abc", 3)), 7));
    // Back up to the slot's size: the tail is live again.
    m.insert(b"k", b"ABCDEFGHIJ", 4).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Value(b"ABCDEFGHIJ", 4)), 0));
    m.delete(b"k", 5).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Deleted(5)), 10));
    m.insert(b"k", b"xy", 6).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Value(b"xy", 6)), 8));
    assert_eq!(m.bytes_used(), used);
    // Longer than the slot: a new slot, the old one all garbage.
    m.insert(b"k", b"0123456789A", 7).unwrap();
    assert_eq!((m.get(b"k"), m.garbage()), (Some(Lookup::Value(b"0123456789A", 7)), 10));
    assert_eq!(m.bytes_used(), used, "still in the first chunk");
    // A delete of an absent key leaves a tombstone.
    m.delete(b"absent", 8).unwrap();
    assert_eq!(m.get(b"absent"), Some(Lookup::Deleted(8)));
    assert_eq!(m.len(), 2);
    drop(m);
    assert_eq!(src.live(), 0);
}

#[test]
fn order_with_tombstones() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    let ks: [&[u8]; 7] = [b"b", b"a", b"ab", b"", b"\xff", b"aa", b"b\x00"];
    for (i, k) in ks.iter().enumerate() {
        m.insert(k, k, i as u64).unwrap();
    }
    m.delete(b"ab", 10).unwrap();
    m.delete(b"c", 11).unwrap();
    let want: Vec<(Vec<u8>, Option<Vec<u8>>, u64)> = vec![
        (b"".to_vec(), Some(b"".to_vec()), 3),
        (b"a".to_vec(), Some(b"a".to_vec()), 1),
        (b"aa".to_vec(), Some(b"aa".to_vec()), 5),
        (b"ab".to_vec(), None, 10),
        (b"b".to_vec(), Some(b"b".to_vec()), 0),
        (b"b\x00".to_vec(), Some(b"b\x00".to_vec()), 6),
        (b"c".to_vec(), None, 11),
        (b"\xff".to_vec(), Some(b"\xff".to_vec()), 4),
    ];
    assert_eq!(entries(&m), want);
    let frozen = m.freeze();
    assert_eq!(frozen.iter().count(), 8);
    assert_eq!(frozen.get(b"ab"), Some(Lookup::Deleted(10)));
    assert_eq!(frozen.get(b"b\x00").map(|l| l.seq()), Some(6));
}

#[test]
fn prefix_ties_and_bytes_past_eight() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    // Sorted; many share their zero-padded 8-byte prefix and only the bytes after it, or the length, decide.
    let sorted: [&[u8]; 12] = [
        b"",
        b"\x00",
        b"\x00\x00",
        b"a",
        b"a\x00",
        b"a\x00\x00\x00\x00\x00\x00\x00",
        b"a\x00\x00\x00\x00\x00\x00\x00\x00",
        b"abcdefg",
        b"abcdefgh",
        b"abcdefgh\x00",
        b"abcdefghi",
        b"\xff\xff\xff\xff\xff\xff\xff\xff\xff",
    ];
    for (i, k) in sorted.iter().enumerate().rev() {
        m.insert(k, k, i as u64).unwrap();
    }
    assert_eq!(keys(m.iter()), sorted.map(<[u8]>::to_vec));
    for (i, k) in sorted.iter().enumerate() {
        assert_eq!(m.get(k), Some(Lookup::Value(k, i as u64)));
        assert_eq!(keys(m.seek(k)), sorted[i..].iter().map(|k| k.to_vec()).collect::<Vec<_>>());
        let after = keys(m.range((Bound::Excluded(*k), Bound::Unbounded)));
        assert_eq!(after, sorted[i + 1..].iter().map(|k| k.to_vec()).collect::<Vec<_>>());
    }
    assert!(m.get(b"abcdefgh\x01").is_none() && m.get(b"a\x00\x00").is_none());
}

#[test]
fn misses_with_differing_and_tying_prefixes() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    for k in [&b"abcdefgh1"[..], b"abcdefgh3", b"m", b"m\x00\x00"] {
        m.insert(k, b"v", 1).unwrap();
    }
    // Prefix differs from every key: before all, between, after all.
    for k in [&b"0"[..], b"b", b"zz", b""] {
        assert!(m.get(k).is_none(), "{k:?}");
    }
    // Prefix ties with a stored key, the bytes after it (or the length) differ.
    for k in [&b"abcdefgh"[..], b"abcdefgh0", b"abcdefgh2", b"abcdefgh4", b"abcdefgh1\x00", b"m\x00", b"m\x00\x00\x00"]
    {
        assert!(m.get(k).is_none(), "{k:?}");
    }
    assert_eq!(keys(m.seek(b"abcdefgh2")), [&b"abcdefgh3"[..], b"m", b"m\x00\x00"]);
    assert_eq!(keys(m.seek(b"abcdefgh")), [&b"abcdefgh1"[..], b"abcdefgh3", b"m", b"m\x00\x00"]);
    assert_eq!(keys(m.seek(b"m\x00")), [b"m\x00\x00"]);
    assert_eq!(keys(m.seek(b"b")), [&b"m"[..], b"m\x00\x00"]);
    assert!(m.seek(b"m\x00\x00\x00").next().is_none());
    // A hit after misses that compared the same node.
    assert_eq!(m.get(b"abcdefgh3"), Some(Lookup::Value(b"v", 1)));
}

#[test]
fn never_fits_on_an_empty_memtable() {
    // A value whose block alone passes the cap: refused as never fitting, not as full, even when empty.
    let big = vec![1u8; 2 * CHUNK];
    let (mut m, src) = table(CHUNK, 2 * CHUNK);
    assert_eq!(m.insert(b"k", &big, 1), Err(Error::NeverFits));
    assert_eq!((m.bytes_used(), src.0.borrow().allocs), (0, 0));
    // A key whose node passes the cap.
    assert_eq!(m.insert(&big, b"v", 2), Err(Error::NeverFits));
    // The block fits, but not with the chunk the node needs: still never.
    let (mut m, _src) = table(CHUNK, LARGE_HDR + big.len() + CHUNK - 1);
    assert_eq!(m.insert(b"k", &big, 1), Err(Error::NeverFits));
    // A cap below one chunk: no small write ever fits.
    let (mut m, _src) = table(CHUNK, CHUNK - 1);
    assert_eq!(m.delete(b"k", 1), Err(Error::NeverFits));
    // Fits an empty memtable but not this one: full (a retry in a new memtable succeeds).
    let cap = CHUNK + LARGE_HDR + big.len();
    let (mut m, _src) = table(CHUNK, cap);
    m.insert(b"a", b"small", 1).unwrap();
    m.insert(b"b", &[2; SMALL + 1], 2).unwrap();
    assert_eq!(m.insert(b"k", &big, 3), Err(Error::Full));
    let (mut fresh, _src) = table(CHUNK, cap);
    fresh.insert(b"k", &big, 3).unwrap();
    // An overwrite that outgrows the cap.
    let (mut m, _src) = table(CHUNK, CHUNK + 100);
    m.insert(b"k", b"v", 1).unwrap();
    assert_eq!(m.insert(b"k", &big, 2), Err(Error::NeverFits));
    assert_eq!(m.get(b"k"), Some(Lookup::Value(b"v", 1)));
}

#[test]
fn refused_write_keeps_the_height_sequence() {
    // Two memtables, one of which sees refused writes in between: same towers afterwards (same RNG state).
    let block = [0; SMALL + 1];
    let (mut a, _sa) = table(CHUNK, 1 << 20);
    let (mut b, _sb) = table(CHUNK, CHUNK + LARGE_HDR + block.len());
    a.insert(b"big", &block, 0).unwrap();
    b.insert(b"big", &block, 0).unwrap();
    for i in 0..3u8 {
        a.insert(&[i], b"v", 1).unwrap();
        b.insert(&[i], b"v", 1).unwrap();
        assert_eq!(b.insert(&[b'x', i], &block, 2), Err(Error::Full));
        assert_eq!(a.rng, b.rng);
    }
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "memtable: LSN 4 written after 5")]
fn lower_lsn_overwrite_panics_in_debug() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    m.insert(b"k", b"v", 5).unwrap();
    let _ = m.insert(b"k", b"w", 4);
}

#[test]
fn seek_and_range() {
    let (mut m, _src) = table(CHUNK, 1 << 20);
    for k in [b"b", b"d", b"f"] {
        m.insert(k, b"v", 1).unwrap();
    }
    let all = || vec![b"b".to_vec(), b"d".to_vec(), b"f".to_vec()];
    assert_eq!(keys(m.seek(b"")), all());
    assert_eq!(keys(m.seek(b"a")), all());
    assert_eq!(keys(m.seek(b"b")), all());
    assert_eq!(keys(m.seek(b"c")), [b"d", b"f"]);
    assert_eq!(keys(m.seek(b"f")), [b"f"]);
    assert!(m.seek(b"f\x00").next().is_none());
    assert!(m.seek(b"z").next().is_none());
    let (b, d, f): (&[u8], &[u8], &[u8]) = (b"b", b"d", b"f");
    assert_eq!(keys(m.range(..)), all());
    assert_eq!(keys(m.range(b..d)), [b"b"]);
    assert_eq!(keys(m.range(b..=d)), [b"b", b"d"]);
    assert_eq!(keys(m.range(d..)), [b"d", b"f"]);
    assert_eq!(keys(m.range(..=f)), all());
    assert_eq!(keys(m.range(..f)), [b"b", b"d"]);
    assert_eq!(keys(m.range((Bound::Excluded(b), Bound::Excluded(f)))), [b"d"]);
    assert_eq!(keys(m.range((Bound::Excluded(f), Bound::Unbounded))), Vec::<Vec<u8>>::new());
    assert_eq!(keys(m.range(f..b)), Vec::<Vec<u8>>::new());
    let mut it = m.range(b..d);
    assert!(it.next().is_some() && it.next().is_none() && it.next().is_none(), "fused");
}

#[test]
fn chunk_remainder_is_skipped() {
    let (mut m, src) = table(CHUNK, 1 << 20);
    // A node with a 2-byte key and 6-byte value takes 56 + 16 * height bytes: several fit the 504 usable bytes.
    let mut i = 0u8;
    while src.live() < 2 {
        m.insert(&[b'a', i], &[i; 6], u64::from(i)).unwrap();
        i += 1;
    }
    assert!(i >= 3, "several entries in the first chunk ({i})");
    // Entries that fit no chunk's remainder but are still small (bumped, not large blocks).
    let long = [b'z'; 40];
    while src.live() < 3 {
        m.insert(&[b'b', i], &long, u64::from(i)).unwrap();
        i += 1;
    }
    assert_eq!(m.bytes_used(), 3 * CHUNK);
    assert_eq!(src.live_bytes(), m.bytes_used());
    for (j, (k, e)) in m.iter().enumerate() {
        let want: &[u8] = if k[0] == b'a' { &[k[1]; 6] } else { &long };
        assert_eq!(e, Lookup::Value(want, u64::from(k[1])), "entry {j}");
    }
}

#[test]
fn large_parts_get_their_own_blocks() {
    let (mut m, src) = table(CHUNK, 1 << 20);
    // A value larger than a quarter chunk: its own block, the node bumped.
    let big = vec![7u8; SMALL + 1];
    m.insert(b"v", &big, 1).unwrap();
    assert_eq!((src.live(), m.bytes_used()), (2, CHUNK + LARGE_HDR + SMALL + 1));
    // A key larger than a whole chunk: the node is large, the small value is bumped.
    let key = vec![b'k'; 3 * CHUNK];
    m.insert(&key, b"small", 2).unwrap();
    assert_eq!(src.live(), 3);
    // Both large.
    let key2 = vec![b'l'; CHUNK];
    m.insert(&key2, &big, 3).unwrap();
    assert_eq!(src.live(), 5);
    assert_eq!(m.get(b"v"), Some(Lookup::Value(&big, 1)));
    assert_eq!(m.get(&key), Some(Lookup::Value(b"small", 2)));
    assert_eq!(m.get(&key2), Some(Lookup::Value(&big, 3)));
    assert_eq!(src.live_bytes(), m.bytes_used());
    // A larger value over a large one: a new block; a shorter one: in place.
    let bigger = vec![8u8; 2 * CHUNK];
    m.insert(b"v", &bigger, 4).unwrap();
    assert_eq!((src.live(), m.garbage()), (6, SMALL + 1));
    m.insert(b"v", b"tiny", 5).unwrap();
    assert_eq!((src.live(), m.garbage()), (6, SMALL + 1 + 2 * CHUNK - 4));
    assert_eq!(m.get(b"v"), Some(Lookup::Value(b"tiny", 5)));
    // A small value outgrowing its slot moves to the arena; a large one to a block.
    m.insert(&key, &[1; 40], 6).unwrap();
    assert_eq!(m.get(&key), Some(Lookup::Value(&[1; 40], 6)));
    assert_eq!(src.live_bytes(), m.bytes_used());
    drop(m);
    assert_eq!(src.live(), 0);
}

#[test]
fn megabyte_values() {
    let n = if cfg!(miri) { 64 << 10 } else { (8 << 20) + 1 };
    let (mut m, src) = table(DEFAULT_CHUNK, 64 << 20);
    let v: Vec<u8> = (0..n).map(|i| i as u8).collect();
    m.insert(b"big", &v, 1).unwrap();
    m.insert(b"big2", &v[..n / 2], 2).unwrap();
    assert_eq!(m.get(b"big"), Some(Lookup::Value(&v, 1)));
    assert_eq!(m.get(b"big2"), Some(Lookup::Value(&v[..n / 2], 2)));
    assert_eq!(src.live_bytes(), m.bytes_used());
}

#[test]
fn cap_boundary_chunks() {
    // Exactly one chunk: the first write takes it, writes that fit it pass, the next one is refused.
    let (mut m, src) = table(CHUNK, CHUNK);
    let mut i = 0u8;
    let r = loop {
        let r = m.insert(&[i], b"value", u64::from(i));
        if r.is_err() {
            break r;
        }
        i += 1;
    };
    assert_eq!(r, Err(Error::Full));
    assert!(i >= 3);
    assert_eq!((m.bytes_used(), m.len(), src.live()), (CHUNK, usize::from(i), 1));
    // An overwrite that fits its slot, and a delete, need no memory: never refused.
    m.insert(&[0], b"VALUE", 100).unwrap();
    m.delete(&[1], 101).unwrap();
    // A value outgrowing its slot needs memory: refused, unchanged.
    let before = entries(&m);
    assert_eq!(m.insert(&[0], &[9; SMALL], 102), Err(Error::Full));
    assert_eq!(entries(&m), before);
    assert_eq!(m.bytes_used(), CHUNK);
    // One byte under a chunk: nothing ever fits.
    let (mut m, src) = table(CHUNK, CHUNK - 1);
    assert_eq!(m.insert(b"", b"", 1), Err(Error::NeverFits));
    assert_eq!((m.bytes_used(), src.0.borrow().allocs), (0, 0));
}

#[test]
fn cap_boundary_large_and_rounding() {
    let big = vec![1u8; SMALL + 1];
    let need = CHUNK + LARGE_HDR + big.len();
    for (cap, ok) in [(need, true), (need - 1, false)] {
        let (mut m, src) = table(CHUNK, cap);
        let r = m.insert(b"k", &big, 1);
        assert_eq!(r, if ok { Ok(()) } else { Err(Error::NeverFits) }, "cap {cap}");
        // A refused write takes nothing: not the chunk it needed besides the block.
        assert_eq!((m.bytes_used(), src.live()), if ok { (need, 2) } else { (0, 0) });
    }
    // The cap counts the source's rounding.
    let src = Source::default();
    src.0.borrow_mut().pow2 = true;
    let rounded = CHUNK + (LARGE_HDR + big.len()).next_power_of_two();
    let mut m = Memtable::new(Config { chunk_size: CHUNK, cap: rounded - 1, seed: 1 }, src.clone()).unwrap();
    assert_eq!(m.insert(b"k", &big, 1), Err(Error::NeverFits));
    let mut m2 = Memtable::new(Config { chunk_size: CHUNK, cap: rounded, seed: 1 }, src.clone()).unwrap();
    m2.insert(b"k", &big, 1).unwrap();
    assert_eq!(m2.bytes_used(), rounded);
    m.insert(b"k", b"small", 1).unwrap();
    drop((m, m2));
    assert_eq!(src.live(), 0);
}

#[test]
fn out_of_memory_changes_nothing() {
    let big = vec![3u8; SMALL + 1];
    let key = vec![b'k'; CHUNK];
    // Fail at each allocation of the writes needing two: two blocks (node and value), a block and a chunk.
    for (key, fail) in [(&key[..], 0), (&key[..], 1), (b"k", 0), (b"k", 1)] {
        let (mut m, src) = table(CHUNK, 1 << 20);
        src.0.borrow_mut().fail_from = Some(fail);
        assert_eq!(m.insert(key, &big, 1), Err(Error::OutOfMemory), "failing allocation {fail}");
        assert_eq!((m.len(), m.bytes_used(), src.live()), (0, 0, 0));
        assert!(m.get(key).is_none() && m.iter().next().is_none());
        src.0.borrow_mut().fail_from = None;
        m.insert(key, &big, 2).unwrap();
        assert_eq!(m.get(key), Some(Lookup::Value(&big, 2)));
        assert_eq!((src.live(), src.0.borrow().allocs), (2, fail + 2));
    }
    // An overwrite that needs a new block.
    let (mut m, src) = table(CHUNK, 1 << 20);
    m.insert(b"k", b"v", 1).unwrap();
    src.0.borrow_mut().fail_from = Some(1);
    assert_eq!(m.insert(b"k", &big, 2), Err(Error::OutOfMemory));
    assert_eq!((m.get(b"k"), m.garbage(), m.bytes_used()), (Some(Lookup::Value(b"v", 1)), 0, CHUNK));
}

#[test]
fn many_keys_every_height() {
    let n = if cfg!(miri) { 300 } else { 20_000 };
    let (mut m, src) = table(4096, usize::MAX);
    // Reverse insertion order, then every other key deleted.
    for i in (0..n).rev() {
        m.insert(&(i as u32).to_be_bytes(), &(i as u64).to_le_bytes(), i as u64).unwrap();
    }
    for i in (0..n).step_by(2) {
        m.delete(&(i as u32).to_be_bytes(), (n + i) as u64).unwrap();
    }
    assert!(m.height > 2 && m.height <= MAX_HEIGHT, "height {}", m.height);
    assert_eq!(m.len(), n);
    for (i, (k, e)) in m.iter().enumerate() {
        assert_eq!(k, (i as u32).to_be_bytes());
        let value = (i as u64).to_le_bytes();
        let want = if i % 2 == 0 { Lookup::Deleted((n + i) as u64) } else { Lookup::Value(&value, i as u64) };
        assert_eq!(e, want);
    }
    assert_eq!(src.live_bytes(), m.bytes_used());
}

#[test]
fn heights_follow_a_half() {
    let (mut m, _src) = table(CHUNK, 1);
    let mut counts = [0usize; MAX_HEIGHT + 1];
    let n = if cfg!(miri) { 4_000 } else { 400_000 };
    for _ in 0..n {
        let (h, rng) = m.random_height();
        m.rng = rng;
        counts[h] += 1;
    }
    // P(h) = (1/2)^h: within 15% for the first four levels.
    for (h, want) in [(1, 0.5), (2, 0.25), (3, 0.125), (4, 0.0625)] {
        let got = counts[h] as f64 / n as f64;
        assert!((got / want - 1.0).abs() < 0.15, "height {h}: {got}");
    }
    assert_eq!(counts[0], 0);
}

#[test]
fn send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Memtable<Global>>();
    check::<Frozen<Global>>();
}
