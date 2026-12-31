//! The whole engine against a `BTreeMap` model: random puts, deletes and appends (a record relative to its base,
//! which replay may find only in a table), puts with an expiry, changes of an expiry (relative too) under a clock
//! that moves and a rule that refuses some expired keys (compactions drop the others: nothing live or refused is
//! lost, no older copy comes back), group-commit batches of several records, long overwrite runs, flushes,
//! compactions (after every flush, and forced ones), power cuts at random writes (inside flushes and compactions
//! too) under every crash mode, recoveries; every read and a full merge scan must match the model (a batch in flight
//! at a crash all there or all absent), the extents the tables, and the levels below L0 must hold tables apart and
//! sorted. Without compaction (the 7.3a mode) flushes pile up in L0. Some keys are longer than the 256 bytes a table
//! bound keeps and share those 256 bytes, so reads and compactions run on cut bounds. After every op what the engine
//! keeps about cleanups holds too (`Db::check_baseline`: nothing a shadow-mode cleanup ran against counts as a new
//! delete, and no table it flagged holds a key the bottom level still has).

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
    /// A put that expires `ttl` after the clock.
    PutEx {
        k: u8,
        len: u16,
        ttl: u8,
    },
    /// A new expiry `ttl` after the clock (0: none) for the key, if it is there.
    Expire {
        k: u8,
        ttl: u8,
    },
    /// The clock moves on.
    Advance {
        by: u8,
    },
    /// One group commit of several puts, deletes and appends (`len` 0: a delete; odd: an append), puts with an
    /// expiry (2 modulo 8) and changes of an expiry (4 modulo 8).
    Batch(Vec<(u8, u16)>),
    Get {
        k: u8,
    },
    /// Puts to the same few keys, many times (versions to drop).
    Overwrite {
        k: u8,
        n: u8,
    },
    /// A full merge scan against the model.
    Scan,
    /// A forced compaction (the picker's best even below its trigger), after the running one.
    Compact,
    /// `n` steps of the running compaction (one starts if the picker wants one); interleaved runs only.
    Step {
        n: u8,
    },
    /// A read of the tables left open across the next ops (it keeps its `Version`), and the end of every open
    /// read: each finds what the tables held when it began.
    OpenGet {
        k: u8,
    },
    FinishGets,
    /// A flush, then a removal of every table (as FLUSHALL drops the tables).
    FlushAll,
    Flush,
    /// The power goes at the `n`th write or flush from now; the crash then keeps what `mode` says.
    Cut {
        n: u8,
        mode: u8,
        seed: u64,
    },
    /// A clean restart (everything acknowledged is flushed).
    Restart,
    /// A cleanup (after the running compaction), in the shadow mode or the merge mode; interleaved runs advance it
    /// by `Step` ops, the others run it to its end.
    Cleanup {
        shadow: bool,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0u8..48, prop_oneof![0u16..64, 0u16..3000, 4000u16..9000]).prop_map(|(k, len)| Op::Put { k, len }),
        2 => (0u8..48).prop_map(|k| Op::Del { k }),
        2 => (0u8..48, 0u16..200).prop_map(|(k, len)| Op::Append { k, len }),
        3 => (0u8..48, prop_oneof![0u16..64, 0u16..3000, 4000u16..9000], 0u8..20)
            .prop_map(|(k, len, ttl)| Op::PutEx { k, len, ttl }),
        2 => (0u8..48, 0u8..20).prop_map(|(k, ttl)| Op::Expire { k, ttl }),
        2 => (0u8..12).prop_map(|by| Op::Advance { by }),
        2 => prop::collection::vec((0u8..48, prop_oneof![0u16..64, 0u16..3000]), 2..8).prop_map(Op::Batch),
        3 => (0u8..48).prop_map(|k| Op::Get { k }),
        1 => (0u8..48, 1u8..40).prop_map(|(k, n)| Op::Overwrite { k, n }),
        1 => Just(Op::Scan),
        1 => Just(Op::Compact),
        3 => (1u8..40).prop_map(|n| Op::Step { n }),
        1 => (0u8..48).prop_map(|k| Op::OpenGet { k }),
        1 => Just(Op::FinishGets),
        1 => Just(Op::FlushAll),
        2 => Just(Op::Flush),
        1 => (1u8..30, 0u8..5, any::<u64>()).prop_map(|(n, mode, seed)| Op::Cut { n, mode, seed }),
        1 => Just(Op::Restart),
        1 => any::<bool>().prop_map(|shadow| Op::Cleanup { shadow }),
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

/// What a run did.
#[derive(Debug, Default)]
struct Ran {
    flushes: u64,
    recoveries: u64,
    /// Most tables, most L0 tables at once.
    most: usize,
    most_l0: usize,
    compactions: u64,
    /// Compactions into each level.
    into: [u64; lsm::LEVELS],
    /// Neighbours in a level below L0 whose cut bounds overlap (seen after ops), flush commits that waited for a
    /// compaction's, compactions a removal made stale, open reads finished.
    ties: u64,
    commit_busy: u64,
    stale: u64,
    open_reads: u64,
    /// Cleanups begun, their committed steps, those that reached their end.
    cleanups: u64,
    cleanup_steps: u64,
    cleanups_done: u64,
    /// Stepped cleanups that ran out of room.
    cleanups_no_room: u64,
    /// Expired values merges turned into tombstones, and keys found expired but still stored at a check.
    expired: u64,
    dead_kept: u64,
    /// Shadow-mode cleanups that ran to their end, those that set the baseline, and the checks of it after ops that
    /// had something to check (`Db::check_baseline`: flagged tables; the tables as such a cleanup left them).
    shadow_ends: u64,
    baselines: u64,
    flag_checks: u64,
    quiet_checks: u64,
}

/// How a run compacts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// No compaction: flushes pile up in L0.
    L0Only,
    /// The level config of the area, a block cache.
    Area,
    /// Tiny tables and levels: several levels hold tables; a block cache.
    Tiny,
}

/// Neighbours in levels below L0 whose cut bounds overlap.
fn ties(v: &lsm::Version) -> u64 {
    (1..lsm::LEVELS)
        .map(|l| {
            v.level(l)
                .windows(2)
                .filter(|w| {
                    let (a, b) = (w[0].meta(), w[1].meta());
                    !(a.largest.as_bound().is_below(&b.smallest.key) || b.largest.as_bound().is_below(&a.smallest.key))
                })
                .count() as u64
        })
        .sum()
}

/// Runs the ops in `mode` (with `interleave`, compactions advance only by `Step` ops, between the others); returns
/// what it did.
fn run(ops: &[Op], step_sort: bool, wal_sectors: u64, how: Mode, interleave: bool) -> Ran {
    let cfg = config(layout(64, wal_sectors, 1536));
    let opts = match how {
        Mode::L0Only => Opts::l0_only(&cfg),
        Mode::Area => Opts { cache: 64 << 10, interleave, ..Opts::compacting() },
        Mode::Tiny => Opts { cache: 32 << 10, interleave, ..Opts::tiny() },
    };
    let compact = how != Mode::L0Only;
    let mut db = Db::format_with(cfg, opts);
    db.step_sort = step_sort;
    // A clock that starts past 0, and a rule that refuses an expired key now and then.
    db.now = 1000;
    db.refuse = 64;
    let mut m = Model::default();
    let mut cut: Option<CrashMode> = None;
    let mut ran = Ran::default();
    for (i, op) in ops.iter().enumerate() {
        let r = match *op {
            Op::Put { k, len } => m.write(&mut db, &mkey(k), Some(&value(k.into(), i as u64, len.into()))),
            Op::Del { k } => m.write(&mut db, &mkey(k), None),
            Op::Append { k, len } => {
                m.write_batch(&mut db, &[(&mkey(k), common::Op::Append(&value(k.into(), i as u64, len.into())))])
            }
            Op::PutEx { k, len, ttl } => {
                let e = db.now + u64::from(ttl);
                m.write_batch(&mut db, &[(&mkey(k), common::Op::PutEx(&value(k.into(), i as u64, len.into()), e))])
            }
            Op::Expire { k, ttl } => {
                let e = if ttl == 0 { 0 } else { db.now + u64::from(ttl) };
                m.write_batch(&mut db, &[(&mkey(k), common::Op::Expire(e))])
            }
            Op::Advance { by } => {
                let now = db.now + u64::from(by);
                m.advance(&mut db, now);
                Ok(())
            }
            Op::Batch(ref ops) => {
                let now = db.now;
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
                            l if l % 8 == 2 => common::Op::PutEx(&values[j], now + u64::from(l % 19) + 1),
                            l if l % 16 == 4 => common::Op::Expire(0),
                            l if l % 8 == 4 => common::Op::Expire(now + u64::from(l % 19) + 1),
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
            Op::Overwrite { k, n } => (|| {
                for j in 0..u64::from(n) {
                    let kk = mkey(k.wrapping_add((j % 3) as u8) % 48);
                    m.write(&mut db, &kk, Some(&value(k.into(), (i as u64) << 8 | j, 40 + (j as usize * 7) % 300)))?;
                }
                Ok(())
            })(),
            Op::Scan => {
                let got = db.scan();
                assert_eq!(got.len(), m.acked.len(), "op {i}: scan count");
                assert!(got == m.acked, "op {i}: scan differs from the model");
                m.check_raw(&mut db);
                ran.dead_kept += m.dead.keys().filter(|k| db.raw(k).is_some()).count() as u64;
                Ok(())
            }
            Op::Compact if compact => db.compact(true).map(|_| ()),
            Op::Compact => Ok(()),
            Op::Step { n } if compact && interleave => db.step_running(n.into()),
            Op::Step { .. } => Ok(()),
            Op::OpenGet { k } => {
                db.open_get(&mkey(k));
                Ok(())
            }
            Op::FinishGets => {
                ran.open_reads += db.gets.len() as u64;
                db.finish_gets();
                Ok(())
            }
            Op::FlushAll => (|| {
                db.flush()?;
                // Durable or not at a power cut: every key gone, or the tables as they were.
                m.pending = m.acked.keys().chain(m.dead.keys()).map(|k| (k.clone(), OwnedOp::Delete)).collect();
                m.sealed = vec![m.pending.len()];
                let ids: Vec<u64> = db.engine.version().tables().iter().map(|t| t.id()).collect();
                if !ids.is_empty() {
                    db.remove(&ids)?;
                }
                m.clear();
                Ok(())
            })(),
            Op::Flush => db.flush().map(|_| ()),
            Op::Cut { n, mode: md, seed } => {
                if cut.is_none() {
                    db.disk.fail_in(n.into());
                    cut = Some(mode(md, seed));
                }
                Ok(())
            }
            Op::Restart => Err(Dead),
            Op::Cleanup { shadow } if compact => (|| {
                db.finish_running()?;
                db.cleanup_keep = if shadow { db.shadow_keep() } else { Some(0) };
                let r = if interleave { db.begin_cleanup().map(|_| ()) } else { db.cleanup().map(|_| ()) };
                db.cleanup_keep = None;
                r
            })(),
            Op::Cleanup { .. } => Ok(()),
        };
        ran.flushes += db.counts.flushes;
        ran.compactions += db.counts.compactions;
        assert_eq!(db.counts.no_room, 0, "op {i}: a compaction found no room");
        ran.commit_busy += db.counts.commit_busy;
        ran.stale += db.counts.stale;
        ran.cleanups += db.counts.cleanups;
        ran.cleanup_steps += db.counts.cleanup_steps;
        ran.cleanups_done += db.counts.cleanups_done;
        ran.cleanups_no_room += db.counts.cleanups_no_room;
        ran.expired += db.counts.expired;
        ran.shadow_ends += db.counts.shadow_ends;
        ran.baselines += db.counts.baselines;
        ran.ties += ties(&db.engine.version());
        for (a, b) in ran.into.iter_mut().zip(db.counts.into) {
            *a += b;
        }
        db.counts = Counts::default();
        ran.most = ran.most.max(db.engine.version().tables().len());
        ran.most_l0 = ran.most_l0.max(db.engine.version().level(0).len());
        if r.is_ok() {
            db.check_extents();
            // What the engine keeps about cleanups (which deletes are new) holds after every op.
            db.check_baseline();
            ran.flag_checks += db.counts.flag_checks;
            ran.quiet_checks += db.counts.quiet_checks;
            db.counts = Counts::default();
        } else {
            let crash = if db.disk.is_dead() { cut.take().unwrap_or(CrashMode::LoseAll) } else { CrashMode::LoseAll };
            let image = db.disk.crash(crash);
            let mut back = Db::recover_with(cfg, image, opts)
                .unwrap_or_else(|e| panic!("op {i}: recovery under {crash:?}: {e:?}"));
            back.inherit(&db);
            db = back;
            db.step_sort = step_sort;
            ran.recoveries += 1;
            db.check_extents();
            db.check_levels();
            m.verify(&mut db);
        }
        if compact {
            // Compaction keeps L0 bounded: the trigger, plus the flush that reached it before its compaction ran
            // (a power cut can stop a compaction; recovery leaves L0 as it was).
            // Interleaved: flushes stall at `l0_stop` until compactions caught up.
            let l0 = db.engine.version().level(0).len();
            let lc = db.engine.level_config();
            let bound = if interleave { lc.l0_stop } else { lc.l0_trigger + 1 };
            assert!(l0 <= bound || r.is_err(), "op {i}: {l0} L0 tables");
        }
    }
    // The end: a restart, then every key, and the merge scan.
    let image = db.disk.crash(CrashMode::LoseAll);
    let mut back = Db::recover_with(cfg, image, opts).unwrap();
    back.inherit(&db);
    let mut db = back;
    db.check_extents();
    db.check_levels();
    m.verify(&mut db);
    assert!(db.scan() == m.acked, "the final scan differs from the model");
    ran
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn engine_matches_a_btreemap(ops in prop::collection::vec(op(), 1..300), step_sort: bool, small_log: bool) {
        run(&ops, step_sort, if small_log { 12 } else { 64 }, Mode::L0Only, false);
    }

    #[test]
    fn engine_with_compaction_matches_a_btreemap(
        ops in prop::collection::vec(op(), 1..300),
        step_sort: bool,
        tiny: bool,
        interleave: bool,
    ) {
        run(&ops, step_sort, 32, if tiny { Mode::Tiny } else { Mode::Area }, interleave);
    }
}

fn long_ops(seed: u64) -> Vec<Op> {
    let mut rng = Rng(seed);
    (0..3000)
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
        .collect()
}

/// Puts with an expiry, changes of expiries and steps of the clock between `ops`.
fn with_expiries(ops: Vec<Op>, seed: u64) -> Vec<Op> {
    let mut rng = Rng(seed);
    let mut out = Vec::new();
    for op in ops {
        out.push(op);
        match rng.below(12) {
            0..=2 => {
                let (k, len, ttl) = (rng.below(200) as u8, rng.below(1500) as u16, rng.below(60) as u8);
                out.push(Op::PutEx { k, len, ttl });
            }
            3 => out.push(Op::Expire { k: rng.below(200) as u8, ttl: rng.below(40) as u8 }),
            4..=6 => out.push(Op::Advance { by: rng.below(5) as u8 }),
            _ => {}
        }
    }
    out
}

/// A long fixed run without compaction: many tables, many flushes forced by the log, many crashes.
#[test]
fn long_run_with_many_tables() {
    let r = run(&with_expiries(long_ops(0x7AB1E5), 1), true, 32, Mode::L0Only, false);
    eprintln!("{r:?}");
    assert!(r.flushes > 100 && r.recoveries > 100 && r.most > 50, "{r:?}");
}

/// The same run with compaction: L0 stays bounded, compactions reach deeper levels, the table count stays small;
/// tables of a level whose cut bounds tie occur.
#[test]
fn long_run_with_compaction() {
    let mut ops = with_expiries(long_ops(0x7AB1E5), 2);
    // Scans now and then.
    for i in (0..ops.len()).step_by(97) {
        ops.insert(i, Op::Scan);
    }
    // Cleanups now and then, in both modes.
    for (n, i) in (50..ops.len()).step_by(181).enumerate() {
        ops.insert(i, Op::Cleanup { shadow: n % 2 == 0 });
    }
    let r = run(&ops, true, 32, Mode::Area, false);
    eprintln!("{r:?}");
    assert!(r.flushes > 100 && r.recoveries > 100 && r.compactions > 30, "{r:?}");
    assert!(r.most_l0 <= 5 && r.most < 30, "{r:?}");
    // Tiny levels: compactions into at least three levels.
    assert!(r.expired > 50 && r.dead_kept > 0, "{r:?}");
    // Shadow-mode cleanups set the baseline, and it was checked while tables were flagged.
    assert!(r.baselines > 3 && r.flag_checks > 50 && r.quiet_checks > 20, "{r:?}");
    let r = run(&ops, true, 32, Mode::Tiny, false);
    eprintln!("{r:?}");
    assert!(r.expired > 50 && r.dead_kept > 0, "{r:?}");
    assert!(r.baselines > 3 && r.flag_checks > 50 && r.quiet_checks > 20, "{r:?}");
    assert!(r.compactions > 100 && r.into.iter().filter(|&&n| n > 0).count() >= 3, "{r:?}");
    assert!(r.cleanups_done > 0 && r.cleanup_steps > 0, "{r:?}");
    assert!(r.most_l0 <= 3 && r.ties > 0, "{r:?}");
}

/// The run with compactions advanced in steps between the other ops, reads left open across them, FLUSHALLs: flush
/// commits wait for compaction commits, removals make running compactions stale, open reads keep their tables.
#[test]
fn long_run_with_interleaved_compaction() {
    let mut ops = with_expiries(long_ops(0x1E7E4), 3);
    let mut rng = Rng(0x57E9);
    let mut i = 0;
    while i < ops.len() {
        let extra = match rng.below(12) {
            0..=4 => Some(Op::Step { n: rng.below(4) as u8 + 1 }),
            5 => Some(Op::OpenGet { k: rng.below(200) as u8 }),
            6 => Some(Op::FinishGets),
            7 if rng.below(20) == 0 => Some(Op::FlushAll),
            8 if i % 7 == 0 => Some(Op::Cleanup { shadow: i % 2 == 0 }),
            _ => None,
        };
        if let Some(op) = extra {
            ops.insert(i, op);
            i += 1;
        }
        i += 1;
    }
    let (mut busy, mut stale, mut steps) = (0, 0, 0);
    for how in [Mode::Area, Mode::Tiny] {
        let r = run(&ops, true, 32, how, true);
        eprintln!("{how:?}: {r:?}");
        assert!(r.flushes > 100 && r.recoveries > 100 && r.compactions > 20, "{r:?}");
        assert!(r.open_reads > 100 && r.expired > 50, "{r:?}");
        // Cleanups advanced in steps between flushes and compactions: the baseline was set and checked.
        assert!(r.baselines > 3 && r.flag_checks > 50 && r.quiet_checks > 10, "{r:?}");
        busy += r.commit_busy;
        stale += r.stale;
        steps += r.cleanup_steps;
    }
    assert!(steps > 0, "no cleanup step ran between other ops");
    assert!(busy > 0 && stale > 0, "{busy} flush commits waited, {stale} compactions went stale");
}

/// Two L0 tables whose keys lie on both sides of an L6 table compact into an output spanning it: the picker takes
/// the L6 table too (it overlaps the inputs' whole range, though neither input alone), so L6 stays apart.
#[test]
fn an_output_level_table_between_two_inputs_joins_the_compaction() {
    let ops = [
        Op::Put { k: 30, len: 0 },
        Op::Flush,
        Op::Compact,
        Op::Put { k: 31, len: 0 },
        Op::Flush,
        Op::Put { k: 0, len: 0 },
        Op::Flush,
        Op::Flush,
    ];
    let ran = run(&ops, false, 32, Mode::Tiny, false);
    assert!(ran.compactions >= 2, "{ran:?}");
}

/// A cleanup in the shadow mode (told to keep nearly all of the area free) runs out of room in a later step: it is
/// abandoned, no compaction was refused, and nothing is lost.
#[test]
fn a_stepped_cleanup_out_of_room_is_no_refused_compaction() {
    let ops = [
        Op::Put { k: 20, len: 0 },
        Op::Put { k: 0, len: 0 },
        Op::Put { k: 3, len: 4069 },
        Op::Put { k: 0, len: 0 },
        Op::Put { k: 11, len: 4069 },
        Op::Put { k: 4, len: 0 },
        Op::Append { k: 0, len: 3 },
        Op::Cut { n: 22, mode: 0, seed: 1325816893796848316 },
        Op::Append { k: 20, len: 120 },
        Op::FlushAll,
        Op::Del { k: 34 },
        Op::Del { k: 43 },
        Op::Put { k: 24, len: 7 },
        Op::Put { k: 5, len: 5 },
        Op::Del { k: 45 },
        Op::Put { k: 11, len: 54 },
        Op::Flush,
        Op::Put { k: 19, len: 37 },
        Op::Compact,
        Op::Flush,
        Op::Cleanup { shadow: true },
        Op::Put { k: 23, len: 6580 },
        Op::Flush,
        Op::Overwrite { k: 12, n: 39 },
        Op::Flush,
        Op::Step { n: 19 },
    ];
    let r = run(&ops, true, 32, Mode::Area, true);
    assert!(r.cleanups_no_room > 0, "{r:?}");
}
