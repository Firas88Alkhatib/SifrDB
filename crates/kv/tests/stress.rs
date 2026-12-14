//! A long deterministic run of every store operation with many loans outstanding, released out of order through
//! their raw parts (the kernel's cross-core path), for miri (`cargo xtask ci`: Stacked and Tree Borrows, leak check):
//! every allocation of values, keys and the table is freed exactly once and no loan reads freed or changed bytes.

use kv::{Cond, Loan, Store};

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
fn loans_and_writes_interleaved() {
    let rounds = if cfg!(miri) { 400 } else { 20_000 };
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut store = Store::new(64 * 1024);
    let mut loans: Vec<(usize, Vec<u8>)> = Vec::new();
    for i in 0..rounds {
        let k = [b'k', (rng.next() % 16) as u8];
        let h = u64::from(k[1] % 3);
        let len = (rng.next() % 40) as usize;
        let data = vec![(i % 251) as u8; len];
        match rng.next() % 9 {
            0 | 1 => {
                let _ = store.set(h, &k, &data, Cond::Always);
            }
            2 => {
                let _ = store.append(h, &k, &data);
            }
            3 => {
                let _ = store.incr_by(h, &k, 3);
            }
            4 => {
                if let Ok(Some(old)) = store.getset(h, &k, &data) {
                    let want = old.as_slice().to_vec();
                    loans.push((old.into_loan().into_raw(), want));
                }
            }
            5 => {
                store.del(h, &k);
            }
            6 => {
                if let Some(v) = store.get(h, &k) {
                    loans.push((v.lend().into_raw(), v.as_slice().to_vec()));
                }
            }
            7 if !loans.is_empty() => {
                let (raw, want) = loans.swap_remove((rng.next() as usize) % loans.len());
                // SAFETY: each raw loan is rebuilt once, on this thread (the owner).
                let loan = unsafe { Loan::from_raw(raw) };
                assert_eq!(loan.as_slice(), &want[..]);
                loan.release();
            }
            _ => {
                if rng.next() % 50 == 0 {
                    store.flush();
                }
            }
        }
        assert_eq!(store.used(), store.charged());
    }
    for (raw, want) in loans {
        // SAFETY: as above.
        let loan = unsafe { Loan::from_raw(raw) };
        assert_eq!(loan.as_slice(), &want[..]);
        loan.release();
    }
}
