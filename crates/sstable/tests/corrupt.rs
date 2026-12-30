//! Damage: a single bit flip anywhere is caught by the CRC of the part it lands in (footer, index, filter: the table
//! does not open; a data block: every key of that block is an error, every other key still right); mutations with
//! the CRCs forged to match, random bytes and structured random blocks and footers never panic any decoder or loop
//! (the cargo-fuzz targets come in roadmap 7.2b: these are the same entry points). Skipped under miri.

#![cfg(not(miri))]

mod common;

use common::{CRC, build, exercise, expiry, handles, key, lookup, model, options, reseal};
use proptest::prelude::*;
use sstable::{Block, Error, Filter, Footer, Index, PAGE, Table};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn any_bit_flip_is_detected(
        opts in options(),
        m in model(60),
        page in any::<prop::sample::Index>(),
        bit in 0usize..PAGE * 8,
    ) {
        let (mut bytes, f) = build(opts, &m);
        let blocks = handles(&bytes);
        let page = page.index(f.total_pages as usize);
        bytes[page * PAGE + bit / 8] ^= 1 << (bit % 8);
        let hit = blocks.iter().position(|h| h.range().contains(&(page * PAGE)));
        let Some(hit) = hit else {
            // Footer, index or filter.
            prop_assert_eq!(Table::open(CRC, &bytes).map(|_| ()), Err(Error::Checksum));
            return Ok(());
        };
        let t = Table::open(CRC, &bytes).unwrap();
        let mut in_block = 0;
        for (k, v) in &m {
            let i = t.index().find(k).unwrap().unwrap();
            if i == hit {
                prop_assert_eq!(t.get(k), Err(Error::Checksum));
                in_block += 1;
            } else {
                prop_assert_eq!(t.get(k), Ok(Some(lookup(v))));
            }
        }
        prop_assert!(in_block > 0);
        let mut it = t.iter();
        let mut r = it.seek_to_first();
        while r.is_ok() && it.valid() {
            r = it.next();
        }
        prop_assert_eq!(r, Err(Error::Checksum));
    }

    #[test]
    fn forged_mutations_never_panic(
        opts in options(),
        m in model(60),
        edits in prop::collection::vec((any::<prop::sample::Index>(), 1u8..=255), 1..8),
        probes in prop::collection::vec(key(), 0..20),
    ) {
        let (mut bytes, f) = build(opts, &m);
        let blocks = handles(&bytes);
        for (at, x) in &edits {
            let at = at.index(bytes.len());
            bytes[at] ^= x;
        }
        reseal(&mut bytes, &f, &blocks);
        let mut all: Vec<Vec<u8>> = m.keys().cloned().collect();
        all.extend(probes);
        exercise(&bytes, &all);
    }

    #[test]
    fn random_bytes_never_panic(
        pages in 1usize..4,
        seed in prop::collection::vec(any::<u8>(), 0..64),
        probes in prop::collection::vec(key(), 0..10),
    ) {
        let mut bytes = vec![0u8; pages * PAGE];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = seed.get(i % seed.len().max(1)).copied().unwrap_or(0) ^ (i as u8).wrapping_mul(31);
        }
        let _ = Footer::parse(&bytes[..PAGE]);
        let _ = Footer::decode(CRC, &bytes[..PAGE]);
        exercise_block(&bytes, &probes);
        exercise(&bytes, &probes);
    }

    /// Blocks with a plausible trailer (restart count, entry end, ascending restarts) over random entries.
    #[test]
    fn structured_random_blocks_never_panic(
        pages in 1usize..3,
        entries in prop::collection::vec(any::<u8>(), 1..600),
        restarts in prop::collection::btree_set(1u32..600, 0..20),
        probes in prop::collection::vec(key(), 0..10),
    ) {
        let mut b = vec![0u8; pages * PAGE];
        b[..entries.len()].copy_from_slice(&entries);
        let end = entries.len() as u32;
        let rs: Vec<u32> = std::iter::once(0).chain(restarts.into_iter().filter(|&r| r < end)).collect();
        let tail = b.len() - 12;
        let at = tail - 4 * rs.len();
        for (i, r) in rs.iter().enumerate() {
            b[at + 4 * i..at + 4 * i + 4].copy_from_slice(&r.to_le_bytes());
        }
        b[tail..tail + 4].copy_from_slice(&(rs.len() as u32).to_le_bytes());
        b[tail + 4..tail + 8].copy_from_slice(&end.to_le_bytes());
        prop_assert!(Block::parse(&b).is_ok());
        exercise_block(&b, &probes);
        get_agrees_with_seek(&b, &probes)?;
    }

    /// Hand-encoded blocks that validate but that the builder would not write: any restart points, `shared` below the
    /// common prefix. `get` and `seek` agree with each other and with the keys.
    #[test]
    fn unusual_valid_blocks_agree(
        entries in prop::collection::btree_map(
            key(),
            prop::option::of((prop::collection::vec(any::<u8>(), 0..20), expiry())),
            1..60,
        ),
        restart_picks in prop::collection::vec(any::<bool>(), 60),
        shared_picks in prop::collection::vec(any::<prop::sample::Index>(), 60),
        probes in prop::collection::vec(key(), 0..20),
    ) {
        let mut data = Vec::new();
        let mut restarts = Vec::new();
        let mut prev: &[u8] = &[];
        for (i, (k, v)) in entries.iter().enumerate() {
            let restart = i == 0 || restart_picks[i];
            let common = prev.iter().zip(k).take_while(|(a, b)| a == b).count();
            let shared = if restart { 0 } else { shared_picks[i].index(common + 1) };
            if restart {
                restarts.push(data.len() as u32);
            }
            let tag = v.as_ref().map_or(0, |(v, e)| (v.len() * 2 + usize::from(*e != 0)) + 1);
            for x in [shared, k.len() - shared, tag] {
                let mut x = x as u32;
                while x >= 0x80 {
                    data.push(x as u8 | 0x80);
                    x >>= 7;
                }
                data.push(x as u8);
            }
            data.extend_from_slice(&k[shared..]);
            if let Some((v, e)) = v {
                if *e != 0 {
                    data.extend_from_slice(&e.to_le_bytes());
                }
                data.extend_from_slice(v);
            }
            prev = k;
        }
        let len = (data.len() + 4 * restarts.len() + 12).div_ceil(PAGE) * PAGE;
        let mut b = data.clone();
        b.resize(len - 12 - 4 * restarts.len(), 0);
        for r in &restarts {
            b.extend_from_slice(&r.to_le_bytes());
        }
        b.extend_from_slice(&(restarts.len() as u32).to_le_bytes());
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        let block = Block::parse(&b).unwrap();
        prop_assert_eq!(block.validate(), Ok(entries.len()));
        for (k, v) in &entries {
            prop_assert_eq!(block.get(k), Ok(Some(lookup(v))));
        }
        get_agrees_with_seek(&b, &probes)?;
    }

    /// Consistent footers (each field then perturbed with some chance), then index and filter parses over random
    /// pages: the layout checks, and the index and filter decoders past them.
    #[test]
    fn structured_random_footers_never_panic(
        (data, blocks, index, bloom, k) in (1u32..5, 1u32..5, 1u32..3, 1u32..130, 1u8..=24),
        noise in prop::collection::vec((0usize..128, any::<u8>()), 0..3),
        body in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let filter = (bloom * 64 + 4).div_ceil(PAGE as u32);
        let f = Footer {
            table_id: 1,
            total_pages: data + index + filter + 1,
            data_pages: data,
            data_blocks: blocks.min(data),
            index: sstable::BlockHandle { page: data, pages: index },
            filter: sstable::BlockHandle { page: data + index, pages: filter },
            bloom_blocks: bloom,
            bloom_k: k,
            bits_per_key: 10,
            restart_interval: 16,
            entries: 9,
            tombstones: 2,
            min_lsn: 1,
            max_lsn: 5,
            hash_seed: 3,
            expiring: 7,
            min_expiry: 1,
            max_expiry: u64::MAX,
        };
        let mut p = [0u8; PAGE];
        f.encode(CRC, &mut p);
        prop_assert_eq!(Footer::decode(CRC, &p), Ok(f));
        for (at, x) in &noise {
            p[*at] ^= x;
        }
        if let Ok(f) = Footer::parse(&p) {
            let fill = |pages: u32| {
                let len = (pages as usize).min(8) * PAGE;
                (0..len).map(|i| body.get(i % body.len().max(1)).copied().unwrap_or(0)).collect::<Vec<u8>>()
            };
            let ib = fill(f.index.pages);
            if let Ok(ix) = Index::parse(&f, &ib) {
                let _ = (ix.find(b"k"), ix.locate(b""), ix.largest());
            }
            let fb = fill(f.filter.pages);
            if let Ok(fl) = Filter::parse(&f, &fb) {
                let _ = fl.may_contain(b"k");
            }
        }
    }
}

/// On a block that validates (sorted keys, well formed), `get` answers what `seek` finds, and `seek` finds the first
/// key at or above the target; probes are the block's keys, their neighbours and `extra`.
fn get_agrees_with_seek(bytes: &[u8], extra: &[Vec<u8>]) -> Result<(), TestCaseError> {
    let b = Block::parse(bytes).unwrap();
    if b.validate().is_err() {
        return Ok(());
    }
    let mut keys = Vec::new();
    let mut it = b.iter();
    it.seek_to_first().unwrap();
    while it.valid() {
        keys.push((it.key().to_vec(), it.value().unwrap()));
        it.next().unwrap();
    }
    let mut probes: Vec<Vec<u8>> = extra.to_vec();
    for (k, _) in &keys {
        probes.push(k.clone());
        let mut a = k.clone();
        a.push(0);
        probes.push(a);
        if let Some((_, head)) = k.split_last() {
            probes.push(head.to_vec());
        }
    }
    for p in &probes {
        let want = keys.iter().find(|(k, _)| k >= p);
        it.seek(p).unwrap();
        prop_assert_eq!(it.valid().then(|| (it.key().to_vec(), it.value().unwrap())), want.cloned());
        let got = b.get(p).unwrap();
        prop_assert_eq!(got, want.filter(|(k, _)| k == p).map(|(_, v)| *v), "probe {:?}", p);
    }
    Ok(())
}

fn exercise_block(bytes: &[u8], probes: &[Vec<u8>]) {
    let Ok(b) = Block::parse(bytes) else { return };
    for p in probes {
        let _ = b.get(p);
    }
    let _ = b.first_key();
    let _ = b.validate();
    let mut it = b.iter();
    let mut steps = 0;
    if it.seek_to_first().is_ok() {
        while it.valid() && it.next().is_ok() {
            steps += 1;
            assert!(steps <= bytes.len() / 3, "iteration does not end");
        }
    }
    for p in probes {
        let _ = it.seek(p);
    }
}
