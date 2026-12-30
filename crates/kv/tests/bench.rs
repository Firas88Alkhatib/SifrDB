//! Micro-benchmarks of the hit path, logged and not asserted: `cargo test -p kv --release --test bench -- --ignored
//! --nocapture`. GET, SET and GETSET (overwrites, same size) of 16-byte keys and 64-byte values over 100k keys, in a
//! random order: the store's methods called directly (the floor) against
//! `exec::execute` on memtables, without and with older data below (a hit in the active store must cost the same),
//! unlogged and logged (a log that keeps nothing). INCR of counters and APPEND of one byte (`in_place_writes`)
//! through `exec::execute`, likewise.

use std::hint::black_box;
use std::time::Instant;

use kv::{
    Cond, Log, Memtables, Store,
    exec::{self, Args, Exec, NoTables, Op, Outcome},
    logged::NoLog,
};

const N: u64 = 100_000;
const ROUNDS: u64 = 20;

fn key(i: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[..4].copy_from_slice(b"user");
    k[4..].copy_from_slice(&format!("{i:012}").as_bytes()[..12]);
    k
}

/// The kernel's key hash stand-in: a cheap multiplicative hash of the index.
fn hash(i: u64) -> u64 {
    i.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// The access order: a fixed pseudo-random permutation.
fn order() -> Vec<u64> {
    let mut v: Vec<u64> = (0..N).collect();
    let mut x = 0x1234_5678u64;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
    v
}

struct Discard;

impl Log for Discard {
    type Error = ();
    fn append(&mut self, parts: &[&[u8]]) -> Result<u64, ()> {
        black_box(parts);
        Ok(1)
    }
}

fn time(label: &str, mut f: impl FnMut(u64)) {
    let ord = order();
    // Warm up once.
    for &i in &ord {
        f(i);
    }
    let t = Instant::now();
    for _ in 0..ROUNDS {
        for &i in &ord {
            f(i);
        }
    }
    let ns = t.elapsed().as_nanos() as f64 / (ROUNDS * N) as f64;
    println!("{label:<44} {ns:6.1} ns/op");
}

/// The store's methods called directly, inlined into the timing loop: the floor any dispatch adds to. (A copy of the
/// kernel's old `run`, a match over these behind `#[inline(never)]`, measured 160-250 ns per GET hit here against
/// 21 ns direct on the same store, an artefact of that function's placement rather than of its code, so it is not
/// the baseline.)
#[inline(always)]
fn direct(s: &mut Store, op: Op, hash: u64, key: &[u8], value: &[u8]) -> i64 {
    match op {
        Op::Get => s.get(hash, key).map_or(-1, |v| v.len() as i64),
        Op::Set => i64::from(s.set(hash, key, value, Cond::Always).unwrap_or(false)),
        Op::GetSet => s.getset(hash, key, value).ok().flatten().map_or(-1, |v| v.len() as i64),
        _ => 0,
    }
}

/// The same through `exec::execute` (what the kernel's `execute` calls now), not inlined into the caller.
#[inline(never)]
fn new_run<L: Log>(mem: &mut Memtables, log: Option<&mut L>, op: Op, hash: u64, key: &[u8], value: &[u8]) -> i64 {
    let args = Args::Key { hash, key, value, n: 1, expiry: 0 };
    // A runtime value, as the kernel's clock is: a constant would fold the expiry compare away.
    let now = black_box(1_800_000_000_000);
    match exec::execute(mem, log, op, args, &NoTables, now, &mut Vec::new()) {
        Exec::Done(Outcome::Value(v)) => v.len() as i64,
        Exec::Done(Outcome::Old(v)) => v.len() as i64,
        Exec::Done(Outcome::Ok) => 1,
        Exec::Done(Outcome::Int(n)) => n,
        _ => 0,
    }
}

#[test]
#[ignore]
fn hit_path() {
    let value = [b'v'; 64];
    let keys: Vec<[u8; 16]> = (0..N).map(key).collect();
    // The op is a runtime value, as in the kernel (no constant folding of the dispatch).
    let op = |o: Op| black_box(o);
    for older in [false, true] {
        let mut mem = Memtables::new(usize::MAX);
        mem.set_tables(older);
        for i in 0..N {
            mem.active_mut().set(hash(i), &keys[i as usize], &value, Cond::Always).unwrap();
        }
        let tag = if older { "older data" } else { "memory only" };
        // Both paths find every key (a miss would be cheaper and skew the numbers).
        for i in 0..N {
            let k = &keys[i as usize];
            assert_eq!(direct(mem.active_mut(), Op::Get, hash(i), k, &value), 64);
            assert_eq!(new_run::<NoLog>(&mut mem, None, Op::Get, hash(i), k, &value), 64);
        }
        // Before and after alternate on the same store (a write moves values around the heap: later runs miss
        // the cache more, so neither side always goes first).
        for round in 0..2 {
            for o in [Op::Get, Op::Set, Op::GetSet] {
                let store = |mem: &mut Memtables| {
                    time(&format!("store: {o:?}, {tag}"), |i| {
                        black_box(direct(mem.active_mut(), op(o), hash(i), &keys[i as usize], &value));
                    })
                };
                let after = |mem: &mut Memtables| {
                    time(&format!("exec: {o:?}, {tag}"), |i| {
                        black_box(new_run::<NoLog>(mem, None, op(o), hash(i), &keys[i as usize], &value));
                    })
                };
                if round == 0 {
                    store(&mut mem);
                    after(&mut mem);
                } else {
                    after(&mut mem);
                    store(&mut mem);
                }
            }
            time(&format!("store: set_logged, {tag}"), |i| {
                let _ = black_box(mem.active_mut().set_logged(
                    &mut Discard,
                    hash(i),
                    &keys[i as usize],
                    &value,
                    Cond::Always,
                ));
            });
            time(&format!("exec: SET logged, {tag}"), |i| {
                black_box(new_run(&mut mem, Some(&mut Discard), op(Op::Set), hash(i), &keys[i as usize], &value));
            });
        }
    }
}

/// INCR (`n` is 1 for every key: `new_run` passes it) and APPEND of one byte to values that start at 64 bytes, so a key
/// is reallocated once in the run.
#[test]
#[ignore]
fn in_place_writes() {
    let keys: Vec<[u8; 16]> = (0..N).map(key).collect();
    for (op, start, value) in [(Op::IncrBy, &b"1000000"[..], &b""[..]), (Op::Append, &[b'v'; 64], b"x")] {
        for logged in [false, true] {
            let mut mem = Memtables::new(usize::MAX);
            mem.set_tables(true);
            for i in 0..N {
                mem.active_mut().set(hash(i), &keys[i as usize], start, Cond::Always).unwrap();
            }
            let tag = if logged { "logged" } else { "unlogged" };
            time(&format!("exec: {op:?}, {tag}"), |i| {
                let (op, k) = (black_box(op), &keys[i as usize]);
                black_box(match logged {
                    true => new_run(&mut mem, Some(&mut Discard), op, hash(i), k, value),
                    false => new_run::<NoLog>(&mut mem, None, op, hash(i), k, value),
                });
            });
            assert_eq!(mem.active().used(), mem.active().charged());
        }
    }
}
