//! A long deterministic run for miri (`cargo xtask ci`: Stacked and Tree Borrows, leak check, several seeds): every
//! write path (new keys of every size class, in-place and relocating overwrites, tombstones, refused writes at the
//! cap), lookups and iterators interleaved; at each refusal the table is checked against a `BTreeMap`, frozen, read
//! and dropped, and a new one takes over (the flush cycle). The memtable has one writer and no threads; this exercises its raw-pointer arena.

use std::collections::BTreeMap;

use memtable::{Config, Error, Global, Lookup, Memtable};

/// xorshift64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn every_path_interleaved() {
    let rounds = if cfg!(miri) { 1_500 } else { 200_000 };
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let config = Config { chunk_size: 512, cap: 12 << 10, seed: 3 };
    let mut m = Memtable::new(config, Global).unwrap();
    let mut model = Model::new();
    let mut full = 0;
    for seq in 1..=rounds {
        let r = rng.next();
        let k = r % 64;
        let key: Vec<u8> = match k % 4 {
            0 => vec![k as u8],
            1 => format!("key:{k:04}").into_bytes(),
            2 => vec![b'L'; 100 + k as usize * 3],
            _ => vec![],
        };
        let len = match (r >> 8) % 8 {
            0..=4 => (r >> 16) as usize % 24,
            5 | 6 => (r >> 16) as usize % 140,
            _ => 129 + (r >> 16) as usize % 600,
        };
        match (r >> 40) % 8 {
            0..=3 => {
                let v = vec![seq as u8; len];
                match m.insert(&key, &v, seq) {
                    Ok(()) => drop(model.insert(key, (Some(v), seq))),
                    Err(Error::Full) => {
                        full += 1;
                        rotate(&mut m, &mut model, config);
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            4 => match m.delete(&key, seq) {
                Ok(()) => drop(model.insert(key, (None, seq))),
                Err(Error::Full) => {
                    full += 1;
                    rotate(&mut m, &mut model, config);
                }
                Err(e) => panic!("{e:?}"),
            },
            5 => {
                let got = m.get(&key);
                let want =
                    model.get(&key).map(|(v, s)| v.as_deref().map_or(Lookup::Deleted(*s), |v| Lookup::Value(v, *s)));
                assert_eq!(got, want);
            }
            6 => {
                let got: Vec<&[u8]> = m.seek(&key).take(4).map(|(k, _)| k).collect();
                let want: Vec<&[u8]> = model.range(key.clone()..).take(4).map(|(k, _)| &k[..]).collect();
                assert_eq!(got, want);
            }
            _ => assert_eq!(m.iter().count(), model.len()),
        }
    }
    assert!(full >= if cfg!(miri) { 2 } else { 300 }, "the cap was reached often ({full})");
    rotate(&mut m, &mut model, config);
}

type Model = BTreeMap<Vec<u8>, (Option<Vec<u8>>, u64)>;

/// Checks `m` against `model`, freezes and drops it; a new empty memtable and model take over.
fn rotate(m: &mut Memtable<Global>, model: &mut Model, config: Config) {
    let old = std::mem::replace(m, Memtable::new(config, Global).unwrap());
    assert!(old.bytes_used() <= config.cap);
    let frozen = old.freeze();
    assert!(frozen.iter().map(|(k, e)| (k, e.seq())).eq(model.iter().map(|(k, (_, s))| (&k[..], *s))));
    for (k, (v, s)) in model.iter() {
        let want = v.as_deref().map_or(Lookup::Deleted(*s), |v| Lookup::Value(v, *s));
        assert_eq!(frozen.get(k), Some(want));
    }
    model.clear();
}
