//! Micro-benchmarks, logged and not asserted: `cargo test -p memtable --release --test bench -- --ignored --nocapture`.
//! Inserts and lookups of 16-byte keys with 64-byte values in random order, at 100k and 1M keys, against `BTreeMap`
//! and hashbrown (the table `crates/kv` uses, with an FxHash-style hasher); iteration throughput and memory per entry.

use std::collections::BTreeMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::hint::black_box;
use std::time::Instant;

use memtable::{Config, DEFAULT_CHUNK, Global, Lookup, Memtable};

#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type HashMap = hashbrown::HashMap<[u8; 16], Vec<u8>, BuildHasherDefault<Fx>>;

fn keys(n: usize) -> Vec<[u8; 16]> {
    // splitmix64 of the index: distinct, in random order.
    (0..n as u64)
        .map(|i| {
            let mut z = i.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            let mut k = [0u8; 16];
            k[..8].copy_from_slice(&(z ^ (z >> 31)).to_be_bytes());
            k[8..].copy_from_slice(&i.to_le_bytes());
            k
        })
        .collect()
}

fn ns(start: Instant, n: usize) -> f64 {
    start.elapsed().as_nanos() as f64 / n as f64
}

#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn insert_get_iterate() {
    let value = [b'v'; 64];
    for n in [100_000usize, 1_000_000] {
        let ks = keys(n);
        let mut lookup_order = ks.clone();
        lookup_order.reverse();
        // Half present, half absent (other indices: the prefix differs from every stored key), interleaved.
        let absent = keys(2 * n);
        let mixed: Vec<[u8; 16]> = lookup_order.iter().zip(&absent[n..]).flat_map(|(a, b)| [*a, *b]).take(n).collect();

        let config = Config { chunk_size: DEFAULT_CHUNK, cap: usize::MAX, seed: 1 };
        let mut m = Memtable::new(config, Global).unwrap();
        let t = Instant::now();
        for (i, k) in ks.iter().enumerate() {
            m.insert(k, &value, i as u64).unwrap();
        }
        let insert = ns(t, n);
        let t = Instant::now();
        let mut hits = 0;
        for k in &lookup_order {
            hits += matches!(black_box(m.get(black_box(k))), Some(Lookup::Value(..))) as usize;
        }
        let get = ns(t, n);
        assert_eq!(hits, n);
        let t = Instant::now();
        let mut hits = 0;
        for k in &mixed {
            hits += m.get(black_box(k)).is_some() as usize;
        }
        let get_mixed = ns(t, n);
        assert_eq!(hits, n / 2);
        let t = Instant::now();
        let bytes: usize = m.iter().map(|(k, e)| k.len() + if let Lookup::Value(v, _) = e { v.len() } else { 0 }).sum();
        let secs = t.elapsed().as_secs_f64();
        let t = Instant::now();
        for (i, k) in ks.iter().enumerate() {
            m.insert(k, &value, (n + i) as u64).unwrap();
        }
        let overwrite = ns(t, n);
        println!(
            "memtable  n={n}: insert {insert:.0} ns, overwrite {overwrite:.0} ns, get {get:.0} ns, get 50% absent \
             {get_mixed:.0} ns, iterate {:.0} MB/s, {:.1} B/entry (data 80)",
            bytes as f64 / secs / 1e6,
            m.bytes_used() as f64 / n as f64,
        );

        let mut b = BTreeMap::new();
        let t = Instant::now();
        for k in &ks {
            b.insert(k.to_vec(), value.to_vec());
        }
        let insert = ns(t, n);
        let t = Instant::now();
        for k in &lookup_order {
            black_box(b.get(black_box(&k[..])));
        }
        let get = ns(t, n);
        let t = Instant::now();
        for k in &mixed {
            black_box(b.get(black_box(&k[..])));
        }
        let get_mixed = ns(t, n);
        let t = Instant::now();
        let bytes: usize = b.iter().map(|(k, v)| k.len() + v.len()).sum();
        let secs = t.elapsed().as_secs_f64();
        println!(
            "BTreeMap  n={n}: insert {insert:.0} ns, get {get:.0} ns, get 50% absent {get_mixed:.0} ns, \
             iterate {:.0} MB/s",
            bytes as f64 / secs / 1e6
        );

        let mut h = HashMap::default();
        let t = Instant::now();
        for k in &ks {
            h.insert(*k, value.to_vec());
        }
        let insert = ns(t, n);
        let t = Instant::now();
        for k in &lookup_order {
            black_box(h.get(black_box(k)));
        }
        let get = ns(t, n);
        let t = Instant::now();
        for k in &mixed {
            black_box(h.get(black_box(k)));
        }
        let get_mixed = ns(t, n);
        println!("hashbrown n={n}: insert {insert:.0} ns, get {get:.0} ns, get 50% absent {get_mixed:.0} ns");
    }
}
