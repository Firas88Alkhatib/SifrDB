//! `wal::recover` over a region built from arbitrary bytes. The mode byte picks fix-ups applied to every sector in
//! log order (magic and version, the slot's sequence number, the chain to the previous sector, the CRC), so the
//! fuzzer reaches the batch and record checks behind them. Recovery never panics, reads only inside the region and
//! at most every sector once plus a batch and the look-ahead, and what it returns is consistent: LSNs in sequence from
//! the start, record counts, record data that reads the same through every accessor, an end inside one lap.

#![no_main]

use std::convert::Infallible;

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{Reader, crc, wal_sector_crc};
use wal::{Config, Position, RecoverError, SECTOR_HEADER_LEN, SectorSource, recover};

const LOG_ID: u32 = 0x51F2_DB00;

/// A region in memory that counts the sectors read and checks every read is inside it.
struct Counted<'a> {
    region: &'a [u8],
    size: usize,
    reads: u64,
}

impl SectorSource for Counted<'_> {
    type Error = Infallible;

    fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), Infallible> {
        // An empty read happens (the rest of a one-sector batch) and must be a no-op for the source.
        assert!(buf.len().is_multiple_of(self.size), "read of {} bytes", buf.len());
        let at = slot as usize * self.size;
        assert!(at + buf.len() <= self.region.len(), "read past the region: slot {slot}, {} bytes", buf.len());
        buf.copy_from_slice(&self.region[at..at + buf.len()]);
        self.reads += (buf.len() / self.size) as u64;
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let size = [512u32, 1024, 4096][usize::from(r.u8() % 3)];
    let region = 1 + u64::from(r.u8() % 32);
    let batch = 1 + u32::from(r.u8()) % region.min(8) as u32;
    let mode = r.u8();
    let start = if mode & 0x20 != 0 {
        Position { seq: r.u64() >> (r.u8() % 64), next_lsn: r.u64() >> (r.u8() % 64), chain: r.u32() }
    } else {
        Position::GENESIS
    };
    let cfg = Config::new(size, region, batch, LOG_ID, crc).expect("a valid configuration");
    let s = size as usize;
    let mut disk = vec![0u8; region as usize * s];
    let fill = r.rest();
    let n = fill.len().min(disk.len());
    disk[..n].copy_from_slice(&fill[..n]);
    // Fix-ups in log order from the start: slot `seq % region` holds sector `seq`.
    let mut chain = start.chain;
    for k in 0..region {
        let seq = start.seq.wrapping_add(k);
        let slot = (seq % region) as usize;
        let sec = &mut disk[slot * s..(slot + 1) * s];
        if mode & 1 != 0 {
            sec[0..4].copy_from_slice(b"SWAL");
            sec[4] = 1;
            sec[5] = 0;
        }
        if mode & 2 != 0 {
            sec[8..16].copy_from_slice(&seq.to_le_bytes());
        }
        if mode & 4 != 0 {
            sec[24..28].copy_from_slice(&chain.to_le_bytes());
        }
        if mode & 8 != 0 {
            let c = wal_sector_crc(crc, LOG_ID, sec);
            sec[28..32].copy_from_slice(&c.to_le_bytes());
        }
        chain = u32::from_le_bytes([sec[28], sec[29], sec[30], sec[31]]);
    }

    let mut src = Counted { region: &disk, size: s, reads: 0 };
    let mut buf = vec![0u8; cfg.batch_bytes()];
    let (mut lsns, mut bytes) = (Vec::new(), 0usize);
    let result = recover(&cfg, &mut src, start, &mut buf, |rec| {
        let mut v = vec![0u8; rec.len()];
        assert_eq!(rec.copy_to(&mut v), Some(rec.len()));
        let joined: Vec<u8> = rec.chunks().flatten().copied().collect();
        assert_eq!(joined, v);
        assert!(rec.chunks().all(|c| !c.is_empty() && c.len() <= s - SECTOR_HEADER_LEN));
        if let Some(c) = rec.as_contiguous() {
            assert_eq!(c, &v[..]);
        }
        assert!(!rec.is_empty() || rec.as_contiguous() == Some(&[]));
        if !rec.is_empty() {
            assert!(rec.copy_to(&mut vec![0u8; rec.len() - 1]).is_none());
        }
        lsns.push(rec.lsn());
        bytes += rec.len() + 16;
    });
    assert!(src.reads <= region + 3 * u64::from(batch), "{} sector reads in a region of {region}", src.reads);
    assert!(lsns.iter().enumerate().all(|(i, &l)| l == start.next_lsn + i as u64), "LSNs out of sequence");
    assert!(bytes <= disk.len());
    match result {
        Ok(done) => {
            assert_eq!(done.records, lsns.len() as u64);
            assert_eq!(done.next.next_lsn, start.next_lsn + done.records);
            assert_eq!(done.oldest_seq, start.seq);
            let advanced = done.next.seq - start.seq;
            assert!(advanced <= region && done.batches <= advanced && (done.batches == 0) == (advanced == 0));
            if let Some(p) = done.pad_through {
                assert!(p >= done.next.seq && p < done.next.seq + u64::from(batch), "pad_through {p} of {done:?}");
            }
        }
        Err(RecoverError::Start(p)) => assert!(!cfg.start_ok(p) && p == start && lsns.is_empty()),
        Err(RecoverError::Corrupt { seq, .. }) => assert!(seq >= start.seq && seq - start.seq <= region),
        Err(e) => panic!("unexpected {e:?}"),
    }
    if !cfg.start_ok(start) {
        assert_eq!(result, Err(RecoverError::Start(start)));
    }
});
