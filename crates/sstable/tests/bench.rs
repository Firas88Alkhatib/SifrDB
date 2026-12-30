//! Micro-benchmarks, logged and not asserted: `cargo test -p sstable --release --test bench -- --ignored --nocapture`.
//! A table of 1M entries (16-byte keys, 64-byte values; also 1 KiB values): build throughput, block decode (CRC
//! included), point get inside a decoded block, bloom probes and its measured false-positive rate, and whole-table
//! gets through the in-memory `Table` (filter, index, block decode, block get) for present and absent keys.

use std::hint::black_box;
use std::time::Instant;

use sstable::{Builder, Crc32c, Lookup, Options, Table};

fn crc() -> (&'static str, Crc32c) {
    if std::is_x86_feature_detected!("sse4.2") {
        // SAFETY: just detected.
        ("sse4.2", unsafe { Crc32c::sse42() })
    } else {
        ("software", Crc32c::SOFTWARE)
    }
}

fn key(i: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[..4].copy_from_slice(b"user");
    k[4..].copy_from_slice(&format!("{i:012}").as_bytes()[..12]);
    k
}

/// splitmix64: a random order of indices.
fn shuffle(n: u64) -> Vec<u64> {
    let mut v: Vec<u64> = (0..n).collect();
    let mut s = 0x1234_5678u64;
    for i in (1..v.len()).rev() {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        v.swap(i, ((z ^ (z >> 31)) % (i as u64 + 1)) as usize);
    }
    v
}

fn ns(start: Instant, n: usize) -> f64 {
    start.elapsed().as_nanos() as f64 / n as f64
}

#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn build_and_read() {
    let (name, crc) = crc();
    println!("crc32c: {name}");
    for (n, vlen) in [(1_000_000u64, 64usize), (100_000, 1024)] {
        let value = vec![b'v'; vlen];
        let keys: Vec<[u8; 16]> = (0..n).map(key).collect();
        let mut out = Vec::with_capacity((n as usize) * (vlen + 24) * 11 / 10);
        let t = Instant::now();
        let mut b = Builder::new(Options::new(1, n, crc)).unwrap();
        for k in &keys {
            b.add(&mut out, k, Lookup::plain(&value)).unwrap();
        }
        let f = b.finish(&mut out, 1, n).unwrap();
        let s = t.elapsed().as_secs_f64();
        let raw = n as f64 * (16 + vlen) as f64;
        println!(
            "{n} x {vlen} B: build {:.0} MB/s of entries ({:.0} ns/entry), table {:.1} MB for {:.1} MB raw, {} blocks, \
             index {} pages, filter {} pages",
            raw / s / 1e6,
            s * 1e9 / n as f64,
            out.len() as f64 / 1e6,
            raw / 1e6,
            f.data_blocks,
            f.index.pages,
            f.filter.pages,
        );
        let table = Table::open(crc, &out).unwrap();

        // Block decode (CRC over the page plus the trailer checks).
        let blocks = table.index().len();
        let rounds = 20_000.min(blocks * 4);
        let t = Instant::now();
        for i in 0..rounds {
            black_box(table.block(black_box(i % blocks)).unwrap());
        }
        println!("  block decode: {:.0} ns", ns(t, rounds));

        // Point gets inside one decoded block.
        let block = table.block(blocks / 2).unwrap();
        let mut in_block = Vec::new();
        let mut it = block.iter();
        it.seek_to_first().unwrap();
        while it.valid() {
            in_block.push(it.key().to_vec());
            it.next().unwrap();
        }
        let order = shuffle(in_block.len() as u64);
        let reps = 200_000 / in_block.len() + 1;
        let t = Instant::now();
        let mut hits = 0;
        for _ in 0..reps {
            for &i in &order {
                hits += block.get(black_box(&in_block[i as usize])).unwrap().is_some() as usize;
            }
        }
        assert_eq!(hits, reps * in_block.len());
        println!("  get in a decoded block ({} entries): {:.1} ns", in_block.len(), ns(t, hits));

        // Bloom probes, present and absent (keys copied in lookup order first: no key fetch misses timed).
        let present: Vec<[u8; 16]> = shuffle(n).into_iter().map(|i| keys[i as usize]).collect();
        let absent: Vec<[u8; 16]> = shuffle(n).into_iter().map(|i| key(n + i)).collect();
        let t = Instant::now();
        let mut yes = 0;
        for k in &present {
            yes += table.filter().may_contain(black_box(k)) as usize;
        }
        let present_ns = ns(t, n as usize);
        assert_eq!(yes, n as usize);
        let t = Instant::now();
        let mut fp = 0;
        for k in &absent {
            fp += table.filter().may_contain(black_box(k)) as usize;
        }
        println!(
            "  bloom probe: present {present_ns:.1} ns, absent {:.1} ns, false positives {:.3} % at {} bits/key, \
             k = {}",
            ns(t, n as usize),
            fp as f64 * 100.0 / n as f64,
            f.bits_per_key,
            f.bloom_k
        );

        // Index lookups alone.
        let t = Instant::now();
        for k in &present {
            black_box(table.index().find(black_box(k)).unwrap());
        }
        println!("  index find ({blocks} blocks): {:.0} ns", ns(t, n as usize));

        // Whole-table gets.
        let t = Instant::now();
        let mut hits = 0;
        for k in &present {
            hits += matches!(table.get(black_box(k)).unwrap(), Some(Lookup::Value { .. })) as usize;
        }
        println!("  table get, present: {:.0} ns", ns(t, n as usize));
        assert_eq!(hits, n as usize);
        let t = Instant::now();
        for k in &absent {
            black_box(table.get(black_box(k)).unwrap());
        }
        println!("  table get, absent: {:.0} ns", ns(t, n as usize));

        // Full iteration.
        let t = Instant::now();
        let mut it = table.iter();
        it.seek_to_first().unwrap();
        let mut count = 0;
        while it.valid() {
            count += 1;
            it.next().unwrap();
        }
        assert_eq!(count, n);
        println!("  iteration: {:.0} MB/s of entries", raw / t.elapsed().as_secs_f64() / 1e6);
    }
}

/// Space: data pages against the entries' bytes, for values around the page-packing edges; and the block shape.
#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn space() {
    let (_, crc) = crc();
    for vlen in [64usize, 1024, 2150, 4200] {
        let n = 20_000u64;
        let value = vec![b'v'; vlen];
        let mut out = Vec::new();
        let mut b = Builder::new(Options::new(1, n, crc)).unwrap();
        for i in 0..n {
            b.add(&mut out, &key(i), Lookup::plain(&value)).unwrap();
        }
        let f = b.finish(&mut out, 1, n).unwrap();
        let raw = n as f64 * (16 + vlen) as f64;
        println!(
            "{vlen:>5} B values: data/entries {:.3}, table/entries {:.3}, {:.2} pages per block, \
             {:.1} entries per block",
            f64::from(f.data_pages) * 4096.0 / raw,
            out.len() as f64 / raw,
            f64::from(f.data_pages) / f64::from(f.data_blocks),
            n as f64 / f64::from(f.data_blocks),
        );
    }
}
