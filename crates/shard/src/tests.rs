//! Hash and routing: stability, spread over 1..=64 cores, independence from the table's bits, seed dependence.

extern crate std;

use std::{format, vec, vec::Vec};

use super::{KeyHasher, owner};

fn keys(n: usize) -> Vec<Vec<u8>> {
    (0..n).map(|i| format!("key:{i}").into_bytes()).collect()
}

/// The hash is a pure function of (seed, key): pinned values, so a change of the function (which would move every
/// key to another core across an upgrade once data is persistent) is a deliberate one.
#[test]
fn hash_values_are_pinned() {
    let h = KeyHasher::new(0);
    let got: Vec<u64> = [&b""[..], b"a", b"abc", b"abcd", b"0123456789abcdef", b"0123456789abcdefg", &[7u8; 100]]
        .iter()
        .map(|k| h.hash(k))
        .collect();
    // Every length class differs, and calling again gives the same values.
    let again: Vec<u64> = [&b""[..], b"a", b"abc", b"abcd", b"0123456789abcdef", b"0123456789abcdefg", &[7u8; 100]]
        .iter()
        .map(|k| h.hash(k))
        .collect();
    assert_eq!(got, again);
    let mut sorted = got.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "two keys of different length classes collide: {got:x?}");
    assert_eq!(got, PINNED, "the key hash changed: {got:#x?}");
}

const PINNED: [u64; 7] = [
    0x0409_638e_e2bd_e459,
    0x28d2_0533_09d2_8531,
    0x02a4_f1d7_cb51_6c72,
    0x48df_e2b0_9ab5_2113,
    0xc304_e72c_387c_d229,
    0xb496_f8f3_0660_0195,
    0x45bd_5812_586b_b532,
];

/// Every byte of keys of every length class (0..=3, 4..=16, 17..=48, > 48 with tails) changes the hash.
#[test]
fn every_byte_matters() {
    let h = KeyHasher::new(0x1234_5678);
    for len in 1..=130 {
        let base: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
        let hb = h.hash(&base);
        for i in 0..len {
            let mut k = base.clone();
            k[i] ^= 1;
            assert_ne!(h.hash(&k), hb, "flipping byte {i} of a {len}-byte key does not change the hash");
        }
        // The length is mixed in: a zero-extended key differs.
        let mut longer = base.clone();
        longer.push(0);
        assert_ne!(h.hash(&longer), hb, "len {len}");
    }
}

#[test]
fn the_seed_changes_the_hash_and_the_owner() {
    let ks = keys(1000);
    let (a, b) = (KeyHasher::new(1), KeyHasher::new(2));
    let differ = ks.iter().filter(|k| a.hash(k) != b.hash(k)).count();
    assert_eq!(differ, ks.len());
    let moved = ks.iter().filter(|k| owner(a.hash(k), 4) != owner(b.hash(k), 4)).count();
    // About 3/4 of the keys change owner with 4 cores.
    assert!(moved > 600 && moved < 900, "{moved} of 1000 keys moved");
}

/// Owners are in range and stable, and spread evenly over every core count from 1 to 64 (each core within 15% of the
/// mean with 64 Ki keys; a chi-square bound on top).
#[test]
fn owners_spread_evenly_over_1_to_64_cores() {
    let h = KeyHasher::new(0xfeed_beef);
    let hashes: Vec<u64> = keys(1 << 16).iter().map(|k| h.hash(k)).collect();
    for cores in 1..=64 {
        let mut count = vec![0usize; cores];
        for &x in &hashes {
            let o = owner(x, cores);
            assert!(o < cores);
            assert_eq!(o, owner(x, cores));
            count[o] += 1;
        }
        let mean = hashes.len() as f64 / cores as f64;
        let mut chi = 0.0;
        for (core, &c) in count.iter().enumerate() {
            let dev = (c as f64 - mean).abs() / mean;
            assert!(dev < 0.15, "{cores} cores: core {core} has {c} keys, mean {mean:.0}");
            chi += (c as f64 - mean).powi(2) / mean;
        }
        // Degrees of freedom `cores - 1`; this bound is far in the tail for every count used here.
        let bound = (cores as f64 - 1.0) * 2.0 + 30.0;
        assert!(chi < bound, "{cores} cores: chi-square {chi:.1} over {bound:.1}");
    }
}

/// Owner boundaries move monotonically: a hash owned by core `c` of `n` lies in the `c`-th slice of bits 24..56.
#[test]
fn owner_is_a_monotone_reduction_of_the_middle_bits() {
    for cores in [1usize, 2, 3, 4, 7, 64, 256] {
        assert_eq!(owner(0, cores), 0);
        assert_eq!(owner(u64::MAX, cores), cores - 1);
        // Bits outside 24..56 never change the owner.
        assert_eq!(owner(0xFF00_0000_00FF_FFFF, cores), 0);
        let mut last = 0;
        for step in 0..1000u64 {
            let mid = step * (u64::from(u32::MAX) / 1000);
            let o = owner(mid << 24, cores);
            assert!(o >= last && o < cores);
            last = o;
        }
    }
}

/// The keys of one core still use every bucket-index bit and every control-byte value of a hashbrown table: the
/// low 16 bits and the top 7 bits are spread within one owner's keys (64 cores, the worst case).
#[test]
fn one_cores_keys_spread_over_the_table_bits() {
    let h = KeyHasher::new(99);
    let mine: Vec<u64> = keys(1 << 18).iter().map(|k| h.hash(k)).filter(|&x| owner(x, 64) == 5).collect();
    assert!(mine.len() > 3500, "{}", mine.len());
    let mut top = [0usize; 128];
    let mut low = [0usize; 256];
    for &x in &mine {
        top[(x >> 57) as usize] += 1;
        low[(x & 0xFF) as usize] += 1;
    }
    let (tmean, lmean) = (mine.len() as f64 / 128.0, mine.len() as f64 / 256.0);
    assert!(top.iter().all(|&c| (c as f64) > tmean * 0.4), "control bytes cluster: {top:?}");
    assert!(low.iter().all(|&c| (c as f64) > lmean * 0.3), "bucket bits cluster: {low:?}");
}
