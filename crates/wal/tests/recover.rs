//! Recovery scenarios, one at a time: empty and fresh regions, round trip, torn tails (and resuming after them), stale
//! sectors of an older lap and of another log, mid-log corruption, malformed records, configuration and I/O errors.

mod common;

use common::{Fate, LOG_ID, Log, config, data, recover_disk};
use wal::{Config, Corruption, Crc32c, Position, RecoverError, Resume, SECTOR_HEADER_LEN, SectorSource, recover};

fn disk(cfg: &Config, fill: u8) -> Vec<u8> {
    vec![fill; (cfg.region_sectors() * u64::from(cfg.sector_size())) as usize]
}

#[test]
fn empty_region_is_an_empty_log() {
    for fill in [0x00, 0xFF] {
        let cfg = config(512, 32, 4);
        let (r, recs) = recover_disk(&cfg, &disk(&cfg, fill), Position::GENESIS);
        let r = r.unwrap();
        assert!(recs.is_empty());
        assert_eq!((r.next, r.pad_through, r.records, r.batches), (Position::GENESIS, None, 0, 0));
        assert_eq!(r.resume(), Resume::FRESH);
    }
}

#[test]
fn round_trip_with_spanning_records_and_record_api() {
    for sector in [512, 4096] {
        let cfg = config(sector, 64, 4);
        let mut log = Log::new(cfg, disk(&cfg, 0));
        for len in [0, 1, 15, 16, 17, 479, 480, 481, 1000, 1904] {
            log.append(len);
        }
        log.flush();
        log.append(3);
        log.flush();
        let (r, recs) = log.recover();
        let r = r.unwrap();
        assert_eq!(recs, log.acked);
        assert_eq!(r.next, log.w.durable_position());
        assert_eq!((r.records, r.batches, r.pad_through), (11, log.batches.len() as u64, None));
    }
}

#[test]
fn record_chunks_follow_sectors() {
    let cfg = config(512, 16, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(10); // stream 0..26
    log.append(1000); // header 26..42, data 42..1042: sectors 0 (438), 1 (480), 2 (82)
    log.flush();
    let mut buf = vec![0; cfg.batch_bytes()];
    let mut src = wal::SliceSource::new(&log.disk, 512);
    let mut seen = 0;
    recover(&cfg, &mut src, Position::GENESIS, &mut buf, |rec| {
        let lens: Vec<usize> = rec.chunks().map(<[u8]>::len).collect();
        match rec.lsn() {
            1 => {
                assert_eq!(lens, [10]);
                assert_eq!(rec.as_contiguous(), Some(&data(1, 10)[..]));
            }
            2 => {
                assert_eq!(lens, [438, 480, 82]);
                assert_eq!(rec.as_contiguous(), None);
                let mut short = [0u8; 999];
                assert_eq!(rec.copy_to(&mut short), None);
            }
            _ => unreachable!(),
        }
        seen += 1;
    })
    .unwrap();
    assert_eq!(seen, 2);
}

#[test]
fn empty_record_and_padding_only_batch() {
    let cfg = config(512, 16, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(0);
    log.flush();
    let mut buf = vec![0; cfg.batch_bytes()];
    let mut src = wal::SliceSource::new(&log.disk, 512);
    recover(&cfg, &mut src, Position::GENESIS, &mut buf, |rec| {
        assert!(rec.is_empty());
        assert_eq!(rec.chunks().count(), 0);
        assert_eq!(rec.as_contiguous(), Some(&[][..]));
    })
    .unwrap();
}

/// A batch whose sectors did not all land is dropped whole, whichever sectors are missing; the next writer pads over
/// its leftovers, and a later crash cannot resurrect them.
#[test]
fn torn_batch_is_dropped_whole_and_padded_over() {
    for missing in 0..4 {
        let cfg = config(512, 64, 4);
        let mut log = Log::new(cfg, disk(&cfg, 0));
        log.append(100);
        log.flush();
        let acked = log.acked.clone();
        log.append(4 * 480 - 16); // one 4-sector record
        log.seal().unwrap();
        log.write(|i| if i == missing { Fate::Lost } else { Fate::Written });
        let (r, recs) = log.recover();
        let r = r.unwrap();
        assert_eq!(recs, acked, "missing {missing}");
        assert_eq!(r.next.seq, 1);
        assert_eq!(r.pad_through, Some(if missing == 3 { 3 } else { 4 }), "missing {missing}");

        // Resume with a 1-sector record: the batch is padded to cover seqs 1..=pad_through.
        let mut log = Log::resume(cfg, log.disk.clone(), r.resume(), log.checkpoint, recs);
        log.append(5);
        let s = log.seal().unwrap();
        assert_eq!((s.first_seq, s.sectors), (1, r.pad_through.unwrap() as u32));
        log.write(|_| Fate::Written);
        log.w.complete().unwrap();
        log.acked.append(&mut log.in_flight);
        // Then a batch that never lands at all: recovery ends cleanly after the padded batch.
        log.append(5);
        log.seal().unwrap();
        let (r, recs) = log.recover();
        let r = r.unwrap();
        assert_eq!(recs, log.acked);
        assert_eq!((r.next, r.pad_through), (log.w.durable_position(), None));
    }
}

/// A torn rewrite of a torn batch's place, whose last sector did not land, leaves the old batch's last sector there
/// with the same shape (`batch_off`, `batch_len`): only the chain tells it apart, and the batch is dropped as torn.
#[test]
fn chain_rejects_a_same_shaped_leftover() {
    let cfg = config(512, 64, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(10);
    log.flush();
    // T1 at seqs 1..=4, one record filling all 4 sectors; seq 1 lost.
    log.append(4 * 480 - 16);
    log.seal().unwrap();
    log.write(|i| if i == 0 { Fate::Lost } else { Fate::Written });
    let (r, recs) = log.recover();
    let r = r.unwrap();
    assert_eq!(r.pad_through, Some(4));
    // T2: a small record padded over seqs 1..=4; its last sector (seq 4) lost, so T1's seq 4 stays.
    let mut log = Log::resume(cfg, log.disk.clone(), r.resume(), log.checkpoint, recs);
    log.append(10);
    let s = log.seal().unwrap();
    assert_eq!((s.first_seq, s.sectors), (1, 4));
    log.write(|i| if i == 3 { Fate::Lost } else { Fate::Written });
    let (r, recs) = log.recover();
    let r = r.unwrap();
    assert_eq!(recs, log.acked);
    assert_eq!((r.next.seq, r.pad_through), (1, Some(4)));
}

#[test]
fn stale_sectors_of_an_older_lap_end_the_log() {
    let cfg = config(512, 8, 2);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    // Fill more than a lap, checkpointing as the region fills.
    for _ in 0..12 {
        log.append(400);
        log.flush();
    }
    let end = log.w.durable_position().seq;
    assert!(end > 8);
    let (r, recs) = log.recover();
    let r = r.unwrap();
    assert_eq!(recs, log.acked);
    assert_eq!((r.next.seq, r.pad_through), (end, None));
}

#[test]
fn another_logs_sectors_are_invisible() {
    let cfg = config(512, 32, 4);
    let mut old = Log::new(cfg, disk(&cfg, 0));
    for _ in 0..20 {
        old.append(300);
        old.flush();
    }
    let new_cfg = Config::new(512, 32, 4, LOG_ID ^ 1, Crc32c::SOFTWARE).unwrap();
    let mut log = Log::new(new_cfg, old.disk.clone());
    log.append(50);
    log.flush();
    let (r, recs) = log.recover();
    let r = r.unwrap();
    assert_eq!(recs, log.acked);
    assert_eq!((r.next.seq, r.pad_through), (1, None));
}

#[test]
fn damage_before_a_later_batch_is_corruption() {
    let cfg = config(512, 64, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    for len in [100, 1000, 100, 1904] {
        log.append(len);
        log.flush();
    }
    let b = log.batches.clone();
    for (k, batch) in b.iter().enumerate() {
        for off in 0..batch.sectors {
            let mut d = log.disk.clone();
            d[((batch.first_seq + u64::from(off)) * 512 + 40) as usize] ^= 0x10;
            let (r, recs) = recover_disk(&cfg, &d, Position::GENESIS);
            let before: Vec<_> = log.acked.iter().filter(|(l, _)| *l < batch.first_lsn).cloned().collect();
            assert_eq!(recs, before, "batch {k} sector {off}");
            if k + 1 == b.len() {
                // The last batch: indistinguishable from a torn write.
                let r = r.unwrap();
                assert_eq!(r.next.seq, batch.first_seq);
                assert!(r.pad_through.is_some());
            } else {
                let found = b[k + 1].first_seq;
                assert_eq!(
                    r,
                    Err(RecoverError::Corrupt { seq: batch.first_seq, kind: Corruption::LaterBatch { found } }),
                    "batch {k} sector {off}"
                );
            }
        }
    }
}

/// Rewrites a sector's CRC after changing its contents (as a writer bug would produce).
fn reseal(cfg: &Config, sector: &mut [u8]) {
    let crc = cfg.crc();
    let c = crc.extend(crc.checksum(&cfg.log_id().to_le_bytes()), &sector[..28]);
    let c = crc.extend(c, &sector[SECTOR_HEADER_LEN..]);
    sector[28..32].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn malformed_records_in_a_valid_batch_are_corruption() {
    let cfg = config(512, 64, 4);
    let build = || {
        let mut log = Log::new(cfg, disk(&cfg, 0));
        log.append(10);
        log.flush();
        log.append(20);
        log.append(30);
        log.flush();
        log
    };
    let log = build();
    let corrupt = Err(RecoverError::Corrupt { seq: 1, kind: Corruption::Records });
    let first = log.acked[..1].to_vec();
    let sector = 512..1024;
    // Record data changed, sector CRC fixed up: the record CRC catches it.
    let mut d = log.disk.clone();
    d[512 + 32 + 16] ^= 1;
    reseal(&cfg, &mut d[sector.clone()]);
    let (r, recs) = recover_disk(&cfg, &d, Position::GENESIS);
    assert_eq!((r, recs), (corrupt, first.clone()));
    // LSN out of sequence.
    let mut d = log.disk.clone();
    d[512 + 32] = 9;
    reseal(&cfg, &mut d[sector.clone()]);
    assert_eq!(recover_disk(&cfg, &d, Position::GENESIS).0, corrupt);
    // A record running past the stream (`used` shortened).
    let mut d = log.disk.clone();
    d[512 + 6] -= 1;
    reseal(&cfg, &mut d[sector.clone()]);
    assert_eq!(recover_disk(&cfg, &d, Position::GENESIS).0, corrupt);
    // Trailing bytes too short for a record header (`used` lengthened).
    let mut d = log.disk.clone();
    d[512 + 6] += 5;
    reseal(&cfg, &mut d[sector.clone()]);
    assert_eq!(recover_disk(&cfg, &d, Position::GENESIS).0, corrupt);
    // A start LSN that does not match the log.
    let start = Position { next_lsn: 2, ..Position::GENESIS };
    let r = recover_disk(&cfg, &log.disk, start).0;
    assert_eq!(r, Err(RecoverError::Corrupt { seq: 0, kind: Corruption::Records }));
}

#[test]
fn used_bytes_out_of_order_are_corruption() {
    let cfg = config(512, 64, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(600); // sectors 0 (480 used) and 1 (136 used)
    log.flush();
    let mut d = log.disk.clone();
    // Sector 0 claims 479 bytes: a partial sector before a non-empty one.
    d[6] = (479u16 & 0xFF) as u8;
    d[7] = (479u16 >> 8) as u8;
    reseal(&cfg, &mut d[..512]);
    // Its chain successor's `prev` no longer matches; fix that too, so only the record check is left.
    let c = u32::from_le_bytes(d[28..32].try_into().unwrap());
    d[512 + 24..512 + 28].copy_from_slice(&c.to_le_bytes());
    reseal(&cfg, &mut d[512..1024]);
    let r = recover_disk(&cfg, &d, Position::GENESIS).0;
    assert_eq!(r, Err(RecoverError::Corrupt { seq: 0, kind: Corruption::Records }));
}

#[test]
fn batch_larger_than_the_configuration_is_corruption() {
    let cfg = config(512, 64, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(3 * 480);
    log.flush();
    let small = config(512, 64, 2);
    let r = recover_disk(&small, &log.disk, Position::GENESIS).0;
    assert_eq!(r, Err(RecoverError::Corrupt { seq: 0, kind: Corruption::Batch }));
}

#[test]
fn buffer_too_small() {
    let cfg = config(512, 64, 4);
    let d = disk(&cfg, 0);
    let mut src = wal::SliceSource::new(&d, 512);
    let mut buf = vec![0; 2047];
    let r = recover(&cfg, &mut src, Position::GENESIS, &mut buf, |_| {});
    assert_eq!(r, Err(RecoverError::Buffer { needed: 2048, got: 2047 }));
}

struct Failing {
    reads: usize,
}

impl SectorSource for Failing {
    type Error = &'static str;
    fn read(&mut self, _slot: u64, _buf: &mut [u8]) -> Result<(), &'static str> {
        self.reads += 1;
        Err("medium error")
    }
}

#[test]
fn io_errors_are_returned() {
    let cfg = config(512, 64, 4);
    let mut buf = vec![0; cfg.batch_bytes()];
    let mut src = Failing { reads: 0 };
    let r = recover(&cfg, &mut src, Position::GENESIS, &mut buf, |_| {});
    assert_eq!(r, Err(RecoverError::Io("medium error")));
    assert_eq!(src.reads, 1);
}

/// Reads never cross the region's end, and a batch that wraps is read in two pieces.
#[test]
fn reads_split_at_the_region_end() {
    struct Checked<'a> {
        disk: &'a [u8],
        region: u64,
        wrapped: bool,
    }
    impl SectorSource for Checked<'_> {
        type Error = ();
        fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), ()> {
            let n = (buf.len() / 512) as u64;
            assert!(n > 0 && buf.len() % 512 == 0 && slot + n <= self.region, "slot {slot} n {n}");
            self.wrapped |= slot == 0 && n > 0;
            let at = slot as usize * 512;
            buf.copy_from_slice(&self.disk[at..at + buf.len()]);
            Ok(())
        }
    }
    let cfg = config(512, 7, 3);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    for _ in 0..6 {
        log.append(2 * 480);
        log.flush();
    }
    let mut src = Checked { disk: &log.disk, region: 7, wrapped: false };
    let mut buf = vec![0; cfg.batch_bytes()];
    let mut n = 0;
    let r = recover(&cfg, &mut src, log.checkpoint, &mut buf, |_| n += 1).unwrap();
    assert_eq!(r.next, log.w.durable_position());
    assert_eq!(n, log.acked.len());
    assert!(src.wrapped);
}

/// A full region (no room for even one more sector before the start) is read to its end and no further.
#[test]
fn full_region_stops_after_one_lap() {
    let cfg = config(512, 4, 2);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(2 * 480 - 16);
    log.flush();
    log.append(2 * 480 - 16);
    log.flush();
    assert_eq!(log.w.append(b"x"), Err(wal::AppendError::NeedsFlush));
    let (r, recs) = log.recover();
    let r = r.unwrap();
    assert_eq!(recs, log.acked);
    assert_eq!((r.next.seq, r.pad_through), (4, None));
}

#[test]
fn partial_and_garbage_sectors_in_a_torn_batch() {
    let cfg = config(4096, 64, 4);
    for fate in [Fate::Partial(0), Fate::Partial(31), Fate::Partial(2048), Fate::Partial(4095), Fate::Garbage(5)] {
        let mut log = Log::new(cfg, disk(&cfg, 0xAB));
        log.append(5000);
        log.flush();
        log.append(4 * 4064 - 16);
        log.seal().unwrap();
        log.write(|i| if i == 2 { fate } else { Fate::Written });
        let (r, recs) = log.recover();
        let r = r.unwrap();
        assert_eq!(recs, log.acked, "{fate:?}");
        assert_eq!((r.next.seq, r.pad_through), (2, Some(5)), "{fate:?}");
    }
}

/// A well-formed sector at `end + batch_sectors` or later whose batch starts at or before the end: no writer with
/// this configuration makes one, so it is `Corruption::Batch`, not a leftover to pad over.
#[test]
fn leftover_beyond_one_batch_is_corruption() {
    let cfg = config(512, 64, 4);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    log.append(10);
    log.flush();
    // The log ends at seq 1; forge seq 5 = 1 + 4 claiming a batch that starts at seq 1 (offset 4 of 5).
    common::forge(&mut log.disk[5 * 512..6 * 512], 5, 0, 4, 5, 0);
    let (r, recs) = log.recover();
    assert_eq!(recs, log.acked);
    assert_eq!(r, Err(RecoverError::Corrupt { seq: 1, kind: Corruption::Batch }));
    // The same sector one slot earlier is a leftover within one batch: padded over.
    let mut log2 = Log::new(cfg, disk(&cfg, 0));
    log2.append(10);
    log2.flush();
    common::forge(&mut log2.disk[4 * 512..5 * 512], 4, 0, 3, 4, 0);
    assert_eq!(log2.recover().0.unwrap().pad_through, Some(4));
}

/// Recovery may use a larger `batch_sectors` than the writer did.
#[test]
fn recovery_with_a_larger_batch_configuration() {
    let cfg = config(512, 64, 2);
    let mut log = Log::new(cfg, disk(&cfg, 0));
    for len in [10, 900, 0, 500] {
        log.append(len);
        log.flush();
    }
    let big = config(512, 64, 8);
    let (r, recs) = log.recover_with(&big);
    assert_eq!(recs, log.acked);
    assert_eq!(r.unwrap().next, log.w.durable_position());
}

/// A batch that wraps the region's end is written in two runs; a crash may land either run alone. Leftovers past the
/// wrap are found in their slots at the region's start.
#[test]
fn torn_batch_across_the_region_end() {
    for landed_run in [1, 0] {
        let cfg = config(512, 8, 4);
        let mut log = Log::new(cfg, disk(&cfg, 0));
        log.append(2 * 480 - 16); // seqs 0..=1
        log.flush();
        log.checkpoint(); // recovery starts at seq 2
        log.append(4 * 480 - 16); // seqs 2..=5
        log.flush();
        log.append(4 * 480 - 16); // seqs 6..=9: slots 6, 7, then 0, 1
        let s = log.seal().unwrap();
        assert_eq!(s.runs().len(), 2);
        let (first, second) = (s.runs()[0], s.runs()[1]);
        assert_eq!((first.slot, first.sectors, second.slot, second.sectors), (6, 2, 0, 2));
        log.write(|i| {
            let in_second = i >= second.first as usize;
            if in_second == (landed_run == 1) { Fate::Written } else { Fate::Lost }
        });
        let (r, recs) = log.recover();
        let r = r.unwrap();
        assert_eq!(recs, log.acked, "run {landed_run}");
        assert_eq!(r.next.seq, 6);
        assert_eq!(r.pad_through, Some(if landed_run == 1 { 9 } else { 7 }), "run {landed_run}");
        // Resume: the padded batch covers the wrap, and the log then recovers exactly.
        let mut log = Log::resume(cfg, log.disk.clone(), r.resume(), log.checkpoint, recs);
        log.append(1);
        log.flush();
        assert_eq!(log.batches[0].sectors as u64, r.pad_through.unwrap() - 6 + 1);
        let (r, recs) = log.recover();
        assert_eq!(recs, log.acked);
        assert_eq!(r.unwrap().next, log.w.durable_position());
    }
}

/// Starts near the top of the `u64` ranges: the highest accepted start writes and recovers a full lap; one past it
/// is refused before any read.
#[test]
fn starts_near_the_top_of_the_ranges() {
    let cfg = config(512, 8, 2);
    let top = Position { seq: cfg.max_seq(), next_lsn: cfg.max_lsn(), chain: 0x1234 };
    assert_eq!(cfg.max_seq(), u64::MAX - 8 - 4);
    let resume = Resume { at: top, oldest_seq: top.seq, pad_through: None };
    let mut log = Log::resume(cfg, disk(&cfg, 0), resume, top, Vec::new());
    // Fill the whole lap with smallest records, so the LSNs run furthest.
    for _ in 0..8 * 30 {
        if log.w.append(b"").is_err() {
            log.seal();
            log.write(|_| Fate::Written);
            log.w.complete().unwrap();
            log.acked.append(&mut log.in_flight);
            if log.w.append(b"").is_err() {
                break;
            }
        }
        let lsn = log.w.next_lsn() - 1;
        log.active.push((lsn, Vec::new()));
    }
    log.flush();
    let end = log.w.durable_position();
    assert_eq!(end.seq, top.seq + 8, "a full lap");
    assert_eq!(end.next_lsn, top.next_lsn + 8 * 30);
    let (r, recs) = log.recover();
    assert_eq!(recs, log.acked);
    assert_eq!(r.unwrap().next, end);
    for bad in [
        Position { seq: top.seq + 1, ..top },
        Position { next_lsn: top.next_lsn + 1, ..top },
        Position { next_lsn: 0, ..Position::GENESIS },
        Position { seq: u64::MAX, next_lsn: u64::MAX, chain: 0 },
    ] {
        let mut src = Failing { reads: 0 };
        let mut buf = vec![0; cfg.batch_bytes()];
        assert_eq!(recover(&cfg, &mut src, bad, &mut buf, |_| {}), Err(RecoverError::Start(bad)));
        assert_eq!(src.reads, 0);
    }
}
