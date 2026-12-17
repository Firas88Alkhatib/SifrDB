//! Property tests: any sequence of appends, seals, completions and checkpoints recovers exactly (both sector sizes,
//! region wrap); crashes that tear the batch in flight, repeated with resumes, never lose an acknowledged record nor
//! return part of a batch; a single bit flip anywhere is a clean torn tail (last batch) or `LaterBatch`; arbitrary
//! damage only ever shortens the log; arbitrary and forged regions never panic the decoder (the cargo-fuzz target is
//! deferred to `cargo xtask fuzz`). Skipped under miri (too slow; proptest persists failures to files).

#![cfg(not(miri))]

mod common;

use common::{Fate, Log, Recs, config, data, forge, recover_disk};
use proptest::prelude::*;
use wal::{Config, Corruption, Crc32c, Position, RecoverError, SECTOR_HEADER_LEN};

#[derive(Clone, Debug)]
enum Op {
    /// A record; the length is picked from `(selector, raw)` once the configuration is known.
    Append(u8, u32),
    Flush,
    Checkpoint,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (any::<u8>(), any::<u32>()).prop_map(|(s, x)| Op::Append(s, x)),
        2 => Just(Op::Flush),
        1 => Just(Op::Checkpoint),
    ]
}

/// `(sector size, region sectors, batch sectors)`, with regions from one batch to a few.
fn shape() -> impl Strategy<Value = (u32, u64, u32)> {
    (prop_oneof![Just(512u32), Just(4096)], 1u32..=5, 0u64..12).prop_map(|(s, b, extra)| (s, u64::from(b) + extra, b))
}

fn record_len(cfg: &Config, sel: u8, x: u32) -> usize {
    let cap = cfg.sector_size() as usize - SECTOR_HEADER_LEN;
    let max = cfg.batch_sectors() as usize * cap - 16;
    let x = x as usize;
    match sel % 4 {
        0 | 1 => x % 64,
        2 => x % (2 * cap).min(max + 1),
        _ => x % (max + 1),
    }
}

fn run(log: &mut Log, ops: &[Op]) {
    for op in ops {
        match *op {
            Op::Append(s, x) => {
                let len = record_len(&log.cfg, s, x);
                log.append(len);
            }
            Op::Flush => log.flush(),
            Op::Checkpoint => {
                log.flush();
                log.checkpoint();
            }
        }
    }
}

fn fill(cfg: &Config, seed: u64) -> Vec<u8> {
    data(seed, (cfg.region_sectors() * u64::from(cfg.sector_size())) as usize)
}

fn fate() -> impl Strategy<Value = Fate> {
    prop_oneof![
        3 => Just(Fate::Written),
        2 => Just(Fate::Lost),
        2 => any::<u16>().prop_map(|n| Fate::Partial(usize::from(n))),
        1 => any::<u64>().prop_map(Fate::Garbage),
    ]
}

/// Whether every sector of the in-flight batch is on the disk byte for byte.
fn landed(log: &Log) -> bool {
    let size = log.cfg.sector_size() as usize;
    let (sealed, buf) = log.w.in_flight().unwrap();
    sealed.runs().iter().all(|run| {
        (0..run.sectors as usize).all(|k| {
            let i = run.first as usize + k;
            let at = (run.slot as usize + k) * size;
            log.disk[at..at + size] == buf[i * size..(i + 1) * size]
        })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn round_trip((sector, region, batch) in shape(), ops in prop::collection::vec(op(), 0..60), seed: u64) {
        let cfg = config(sector, region, batch);
        let mut log = Log::new(cfg, fill(&cfg, seed));
        run(&mut log, &ops);
        log.flush();
        let (r, recs) = log.recover();
        let r = r.unwrap();
        prop_assert_eq!(&recs, &log.acked);
        prop_assert_eq!(r.next, log.w.durable_position());
        prop_assert_eq!(r.pad_through, None);
        prop_assert_eq!(r.batches, log.batches.len() as u64);
        prop_assert_eq!(r.records, recs.len() as u64);
    }

    /// Crash with the last batch torn, recover, resume, repeat; then a clean end.
    #[test]
    fn torn_tails_lose_only_the_unacknowledged_batch(
        (sector, region, batch) in shape(),
        cycles in prop::collection::vec(
            (prop::collection::vec(op(), 0..20), 0u32..3000, prop::collection::vec(fate(), 5)),
            1..5,
        ),
        tail in prop::collection::vec(op(), 0..10),
        seed: u64,
    ) {
        let cfg = config(sector, region, batch);
        let mut log = Log::new(cfg, fill(&cfg, seed));
        for (ops, last, fates) in &cycles {
            run(&mut log, ops);
            log.append(record_len(&cfg, 3, *last));
            log.seal().unwrap();
            let size = sector as usize;
            log.write(|i| match fates[i % fates.len()] {
                Fate::Partial(n) => Fate::Partial(n % size),
                f => f,
            });
            let all = landed(&log);
            let (r, recs) = log.recover();
            let r = r.unwrap();
            let mut expect = log.acked.clone();
            if all {
                expect.extend(log.in_flight.iter().cloned());
            }
            prop_assert_eq!(&recs, &expect, "landed {}", all);
            if all {
                prop_assert_eq!(r.next, log.w.in_flight().unwrap().0.end);
            } else {
                prop_assert_eq!(r.next, log.w.durable_position());
            }
            let checkpoint = log.checkpoint;
            log = Log::resume(cfg, log.disk.clone(), r.resume(), checkpoint, recs);
        }
        run(&mut log, &tail);
        log.flush();
        let (r, recs) = log.recover();
        let r = r.unwrap();
        prop_assert_eq!(&recs, &log.acked);
        prop_assert_eq!((r.next, r.pad_through), (log.w.durable_position(), None));
    }

    /// One bit flip in a sector of the log: in the last batch it reads as a torn write, earlier it is `LaterBatch`.
    /// Either way the records before the damaged batch come back exactly, and nothing after it.
    #[test]
    fn single_bit_flip_is_detected(
        (sector, region, batch) in shape(),
        ops in prop::collection::vec(op(), 1..40),
        pick: (u32, u32, u32),
        seed: u64,
    ) {
        let cfg = config(sector, region, batch);
        let mut log = Log::new(cfg, fill(&cfg, seed));
        run(&mut log, &ops);
        log.flush();
        prop_assume!(!log.batches.is_empty());
        let k = pick.0 as usize % log.batches.len();
        let b = log.batches[k];
        let seq = b.first_seq + u64::from(pick.1 % b.sectors);
        let bit = pick.2 as usize % (sector as usize * 8);
        let at = (seq % region) as usize * sector as usize + bit / 8;
        let mut disk = log.disk.clone();
        disk[at] ^= 1 << (bit % 8);
        let (r, recs) = recover_disk(&cfg, &disk, log.checkpoint);
        let before: Recs = log.acked.iter().filter(|(l, _)| *l < b.first_lsn).cloned().collect();
        prop_assert_eq!(&recs, &before);
        if k + 1 == log.batches.len() {
            let r = r.unwrap();
            prop_assert_eq!(r.next.seq, b.first_seq);
            // The batch's other sectors are leftovers to pad over.
            prop_assert_eq!(r.pad_through.is_some(), b.sectors > 1);
        } else {
            let found = log.batches[k + 1].first_seq;
            prop_assert_eq!(r, Err(RecoverError::Corrupt { seq: b.first_seq, kind: Corruption::LaterBatch { found } }));
        }
    }

    /// Arbitrary overwrites anywhere: the records that come back are an exact prefix of the acknowledged ones.
    #[test]
    fn damage_never_yields_a_wrong_record(
        (sector, region, batch) in shape(),
        ops in prop::collection::vec(op(), 1..40),
        hits in prop::collection::vec((any::<u32>(), 1usize..64, any::<u64>()), 1..6),
        seed: u64,
    ) {
        let cfg = config(sector, region, batch);
        let mut log = Log::new(cfg, fill(&cfg, seed));
        run(&mut log, &ops);
        log.flush();
        let mut disk = log.disk.clone();
        for &(at, len, s) in &hits {
            let at = at as usize % disk.len();
            let end = (at + len).min(disk.len());
            disk[at..end].copy_from_slice(&data(s, end - at));
        }
        let (_, recs) = recover_disk(&cfg, &disk, log.checkpoint);
        prop_assert!(recs.len() <= log.acked.len());
        prop_assert_eq!(&recs[..], &log.acked[..recs.len()]);
    }

    /// The SSE4.2 path equals the software path at every length, alignment and starting CRC.
    #[test]
    fn sse42_matches_software(bytes in prop::collection::vec(any::<u8>(), 0..600), skip in 0usize..8, init: u32) {
        if !std::is_x86_feature_detected!("sse4.2") {
            return Ok(());
        }
        // SAFETY: just detected.
        let hw = unsafe { Crc32c::sse42() };
        let d = &bytes[skip.min(bytes.len())..];
        prop_assert_eq!(hw.extend(init, d), Crc32c::SOFTWARE.extend(init, d));
    }

    /// Random bytes and a random start: recovery returns (no panic, no endless loop).
    #[test]
    fn random_region_never_panics(
        (sector, region, batch) in shape(),
        seed: u64,
        seq in prop_oneof![any::<u64>(), (0u64..200).prop_map(|d| u64::MAX - d), 0u64..1000],
        lsn in prop_oneof![any::<u64>(), (0u64..20_000).prop_map(|d| u64::MAX - d), 0u64..1000],
        chain: u32,
    ) {
        let cfg = config(sector, region, batch);
        let disk = fill(&cfg, seed);
        let start = Position { seq, next_lsn: lsn, chain };
        let (r, recs) = recover_disk(&cfg, &disk, start);
        if !cfg.start_ok(start) {
            prop_assert_eq!(r, Err(RecoverError::Start(start)));
            prop_assert!(recs.is_empty());
        } else if let Ok(r) = r {
            prop_assert!(r.next.seq >= start.seq);
        }
    }

    /// Forged sectors (correct CRC and chain, arbitrary shape fields and payloads) drive the record decoder through
    /// its checks: it never panics, and every record it returns fits its batch.
    #[test]
    fn forged_sectors_never_panic(
        (sector, region, batch) in shape(),
        forged in prop::collection::vec(
            (any::<u16>(), 0u32..6, 0u32..6, any::<bool>(), any::<u64>(), any::<u8>()),
            1..16,
        ),
    ) {
        let cfg = config(sector, region, batch);
        let size = sector as usize;
        let mut disk = vec![0u8; region as usize * size];
        let mut chain = 0;
        let sectors = forged.iter().enumerate().take(region as usize);
        for (seq, &(used, off, len, chain_ok, payload_seed, lsn_hint)) in sectors {
            let s = &mut disk[seq * size..(seq + 1) * size];
            let used = usize::from(used) % (size - SECTOR_HEADER_LEN + 1);
            let mut payload = data(payload_seed, size - SECTOR_HEADER_LEN);
            // Sometimes plant a plausible record header at the front.
            if lsn_hint & 1 == 1 {
                payload[..8].copy_from_slice(&1u64.to_le_bytes());
                payload[8..12].copy_from_slice(&(u32::from(lsn_hint) * 7).to_le_bytes());
            }
            s[SECTOR_HEADER_LEN..].copy_from_slice(&payload);
            let prev = if chain_ok { chain } else { chain ^ 1 };
            chain = forge(s, seq as u64, used, off, len.max(1), prev);
        }
        let mut n = 0u64;
        let mut buf = vec![0; cfg.batch_bytes()];
        let mut src = wal::SliceSource::new(&disk, sector);
        let r = wal::recover(&cfg, &mut src, Position::GENESIS, &mut buf, |rec| {
            n += 1;
            assert!(rec.len() <= cfg.batch_bytes());
            assert_eq!(rec.chunks().map(<[u8]>::len).sum::<usize>(), rec.len());
        });
        if let Ok(r) = r {
            prop_assert_eq!(r.records, n);
        }
    }
}
