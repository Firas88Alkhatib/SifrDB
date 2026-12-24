//! The engine against a `BTreeMap` model: random puts, deletes and appends (a record relative to its base, which
//! replay may find only in a table), group-commit batches of several records, flushes (many tables, overlapping
//! L0), power cuts at random writes under every crash mode, recoveries; every read must match the model (a batch in
//! flight at a crash all there or all absent), and the extents the tables. Some keys are longer than the 256 bytes a
//! table bound keeps and share those 256 bytes, so reads run on cut bounds.

mod common;

use common::*;
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Op {
    Put {
        k: u8,
        len: u16,
    },
    Del {
        k: u8,
    },
    Append {
        k: u8,
        len: u16,
    },
    /// One group commit of several puts, deletes and appends (`len` 0: a delete; odd: an append).
    Batch(Vec<(u8, u16)>),
    Get {
        k: u8,
    },
    Flush,
    /// The power goes at the `n`th write or flush from now; the crash then keeps what `mode` says.
    Cut {
        n: u8,
        mode: u8,
        seed: u64,
    },
    /// A clean restart (everything acknowledged is flushed).
    Restart,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0u8..48, prop_oneof![0u16..64, 0u16..3000, 4000u16..9000]).prop_map(|(k, len)| Op::Put { k, len }),
        2 => (0u8..48).prop_map(|k| Op::Del { k }),
        2 => (0u8..48, 0u16..200).prop_map(|(k, len)| Op::Append { k, len }),
        2 => prop::collection::vec((0u8..48, prop_oneof![0u16..64, 0u16..3000]), 2..8).prop_map(Op::Batch),
        3 => (0u8..48).prop_map(|k| Op::Get { k }),
        2 => Just(Op::Flush),
        1 => (1u8..30, 0u8..5, any::<u64>()).prop_map(|(n, mode, seed)| Op::Cut { n, mode, seed }),
        1 => Just(Op::Restart),
    ]
}

/// Key `k`: keys 40 to 47 are longer than a table bound (`MAX_BOUND`, 256 bytes) and share their first 256 bytes
/// (key 40 is exactly them).
fn mkey(k: u8) -> Vec<u8> {
    if !(40..48).contains(&k) {
        return key(k.into());
    }
    let mut v = vec![b'p'; lsm::MAX_BOUND];
    if k > 40 {
        v.extend_from_slice(format!("{k:03}").as_bytes());
        v.extend(std::iter::repeat_n(b'q', usize::from(k % 3) * 100));
    }
    v
}

fn mode(m: u8, seed: u64) -> CrashMode {
    CrashMode::all(seed)[m as usize % 5]
}

/// Runs the ops; returns (flushes, recoveries, tables at most).
fn run(ops: &[Op], step_sort: bool, wal_sectors: u64) -> (u64, u64, usize) {
    let cfg = config(layout(64, wal_sectors, 1536));
    let mut db = Db::format(cfg);
    db.step_sort = step_sort;
    let mut m = Model::default();
    let mut cut: Option<CrashMode> = None;
    let (mut flushes, mut recoveries, mut most) = (0, 0, 0);
    for (i, op) in ops.iter().enumerate() {
        let r = match *op {
            Op::Put { k, len } => m.write(&mut db, &mkey(k), Some(&value(k.into(), i as u64, len.into()))),
            Op::Del { k } => m.write(&mut db, &mkey(k), None),
            Op::Append { k, len } => {
                m.write_batch(&mut db, &[(&mkey(k), common::Op::Append(&value(k.into(), i as u64, len.into())))])
            }
            Op::Batch(ref ops) => {
                let keys: Vec<Vec<u8>> = ops.iter().map(|&(k, _)| mkey(k)).collect();
                let values: Vec<Vec<u8>> = ops
                    .iter()
                    .enumerate()
                    .map(|(j, &(k, len))| value(k.into(), (i * 8 + j) as u64, len.into()))
                    .collect();
                let batch: Vec<(&[u8], common::Op<'_>)> = ops
                    .iter()
                    .enumerate()
                    .map(|(j, &(_, len))| {
                        let op = match len {
                            0 => common::Op::Delete,
                            l if l % 2 == 1 => common::Op::Append(&values[j][..usize::from(l).min(100)]),
                            _ => common::Op::Put(&values[j]),
                        };
                        (keys[j].as_slice(), op)
                    })
                    .collect();
                m.write_batch(&mut db, &batch)
            }
            Op::Get { k } => {
                let got = db.get(&mkey(k));
                assert_eq!(got, m.acked.get(&mkey(k)).cloned(), "op {i}: get {k}");
                Ok(())
            }
            Op::Flush => db.flush().map(|_| ()),
            Op::Cut { n, mode: md, seed } => {
                if cut.is_none() {
                    db.disk.fail_in(n.into());
                    cut = Some(mode(md, seed));
                }
                Ok(())
            }
            Op::Restart => Err(Dead),
        };
        flushes += db.counts.flushes;
        db.counts.flushes = 0;
        most = most.max(db.engine.version().tables().len());
        if r.is_ok() {
            db.check_extents();
        } else {
            let crash = if db.disk.is_dead() { cut.take().unwrap_or(CrashMode::LoseAll) } else { CrashMode::LoseAll };
            let image = db.disk.crash(crash);
            db = Db::recover(cfg, image).unwrap_or_else(|e| panic!("op {i}: recovery under {crash:?}: {e:?}"));
            db.step_sort = step_sort;
            recoveries += 1;
            db.check_extents();
            m.verify(&mut db);
        }
    }
    // The end: a restart, then every key.
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut db = Db::recover(cfg, image).unwrap();
    db.check_extents();
    m.verify(&mut db);
    (flushes, recoveries, most)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn engine_matches_a_btreemap(ops in prop::collection::vec(op(), 1..300), step_sort: bool, small_log: bool) {
        run(&ops, step_sort, if small_log { 12 } else { 64 });
    }
}

/// A long fixed run: many tables (no compaction yet), many flushes forced by the log, many crashes.
#[test]
fn long_run_with_many_tables() {
    let mut rng = Rng(0x7AB1E5);
    let ops: Vec<Op> = (0..3000)
        .map(|_| match rng.below(20) {
            0..=9 => Op::Put { k: rng.below(200) as u8, len: rng.below(1500) as u16 },
            10 => Op::Append { k: rng.below(200) as u8, len: rng.below(100) as u16 },
            11 => Op::Del { k: rng.below(200) as u8 },
            12 => Op::Batch((0..rng.below(6) + 2).map(|_| (rng.below(200) as u8, rng.below(600) as u16)).collect()),
            13..=16 => Op::Get { k: rng.below(200) as u8 },
            17 => Op::Flush,
            18 => Op::Cut { n: rng.below(20) as u8 + 1, mode: rng.below(5) as u8, seed: rng.next() },
            _ => Op::Restart,
        })
        .collect();
    let (flushes, recoveries, most) = run(&ops, true, 32);
    eprintln!("{flushes} flushes, {recoveries} recoveries, up to {most} tables");
    assert!(flushes > 100 && recoveries > 100 && most > 50, "{flushes} {recoveries} {most}");
}
