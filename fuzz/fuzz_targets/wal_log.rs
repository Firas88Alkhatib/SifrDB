//! Differential: a log written by `wal::Writer` (records, group commits and checkpoints chosen by the input), then a
//! crash that tears the batch in flight (each sector written, lost, written in part or overwritten with garbage), then
//! `wal::recover` from the checkpoint. Recovery must return exactly the acknowledged records, or those plus the whole
//! torn batch (never a part of it); all of it when every sector of that batch landed.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{Reader, crc};
use wal::{AppendError, Config, Position, Resume, SealError, SliceSource, Writer, recover};

const LOG_ID: u32 = 0x51F2_DB00;

type Recs = Vec<(u64, Vec<u8>)>;

/// Deterministic record data, so the input only picks lengths.
fn data(lsn: u64, len: usize) -> Vec<u8> {
    let mut x = lsn.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

struct Log {
    cfg: Config,
    w: Writer<Vec<u8>>,
    disk: Vec<u8>,
    acked: Recs,
    active: Recs,
    checkpoint: Position,
}

impl Log {
    /// Writes the in-flight batch, sector `i` per `fate(i)`: 0 written, 1 lost, 2 the first `n` bytes, 3 garbage.
    fn write(&mut self, mut fate: impl FnMut(usize) -> (u8, usize)) -> bool {
        let size = self.cfg.sector_size() as usize;
        let (sealed, buf) = self.w.in_flight().expect("a batch in flight");
        let mut whole = true;
        for run in sealed.runs() {
            for k in 0..run.sectors as usize {
                let i = run.first as usize + k;
                let src = &buf[i * size..(i + 1) * size];
                let at = (run.slot as usize + k) * size;
                let dst = &mut self.disk[at..at + size];
                match fate(i) {
                    (0, _) => dst.copy_from_slice(src),
                    (1, _) => whole = false,
                    (2, n) => {
                        let n = n % size;
                        dst[..n].copy_from_slice(&src[..n]);
                        whole &= dst == src;
                    }
                    (_, n) => {
                        dst.copy_from_slice(&data(n as u64 ^ 0xBAD, size));
                        whole &= dst == src;
                    }
                }
            }
        }
        whole
    }

    fn seal(&mut self) -> bool {
        match self.w.seal() {
            Ok(s) => s.is_some(),
            Err(SealError::NeedsFlush) => {
                self.release();
                self.w.seal().expect("sealed after a release").is_some()
            }
            Err(SealError::Busy) => panic!("busy: every batch completes before the next"),
        }
    }

    fn flush(&mut self) {
        if self.seal() {
            assert!(self.write(|_| (0, 0)));
            self.w.complete().expect("a batch in flight");
            self.acked.append(&mut self.active);
        }
    }

    /// Recovery starts at the durable end from now on.
    fn release(&mut self) {
        let p = self.w.durable_position();
        self.w.release(p).expect("release at the durable end");
        self.checkpoint = p;
        self.acked.clear();
    }

    fn append(&mut self, len: usize) {
        let d = data(self.w.next_lsn(), len);
        for _ in 0..4 {
            match self.w.append(&d) {
                Ok(lsn) => return self.active.push((lsn, d)),
                Err(AppendError::BatchFull) => self.flush(),
                Err(AppendError::NeedsFlush) => {
                    self.flush();
                    self.release();
                }
                Err(AppendError::TooLarge { .. } | AppendError::LogFull) => return,
            }
        }
        panic!("a record of {len} bytes was never appended");
    }
}

fuzz_target!(|input: &[u8]| {
    let mut r = Reader::new(input);
    let size = [512u32, 1024][usize::from(r.u8() & 1)];
    let region = 2 + u64::from(r.u8() % 40);
    let batch = 1 + u32::from(r.u8()) % region.min(6) as u32;
    let cfg = Config::new(size, region, batch, LOG_ID, crc()).expect("a valid configuration");
    let buf = || vec![0u8; cfg.batch_bytes()];
    let w = Writer::new(cfg, [buf(), buf()], Resume::FRESH).expect("a fresh writer");
    let disk = vec![r.u8(); region as usize * size as usize];
    let mut log = Log { cfg, w, disk, acked: Vec::new(), active: Vec::new(), checkpoint: Position::GENESIS };
    for _ in 0..256 {
        if r.is_empty() {
            break;
        }
        match r.u8() % 8 {
            0..=4 => {
                let len = usize::from(r.u16()) % (cfg.batch_bytes() + 64);
                log.append(len >> (r.u8() % 8));
            }
            5 | 6 => log.flush(),
            _ => {
                log.flush();
                log.release();
            }
        }
    }
    // The crash: the active batch (if any) is sealed and torn.
    let mut torn = Vec::new();
    let mut whole = false;
    if !log.active.is_empty() && log.seal() {
        let fates: Vec<(u8, usize)> = (0..batch).map(|_| (r.u8() % 4, usize::from(r.u16()))).collect();
        whole = log.write(|i| fates[i]);
        torn = std::mem::take(&mut log.active);
    }

    let mut out: Recs = Vec::new();
    let mut rbuf = vec![0u8; cfg.batch_bytes()];
    let mut src = SliceSource::new(&log.disk, size);
    let done = recover(&cfg, &mut src, log.checkpoint, &mut rbuf, |rec| {
        let mut v = vec![0u8; rec.len()];
        rec.copy_to(&mut v);
        out.push((rec.lsn(), v));
    })
    .unwrap_or_else(|e| panic!("recovery failed after a torn write: {e:?}"));
    let mut all = log.acked.clone();
    all.extend(torn.iter().cloned());
    if whole {
        assert!(out == all, "the batch landed whole but was not recovered");
    } else {
        assert!(out == log.acked || out == all, "recovered {} records, acknowledged {}", out.len(), log.acked.len());
    }
    assert_eq!(done.next.next_lsn, log.checkpoint.next_lsn + out.len() as u64);
    assert_eq!(done.records, out.len() as u64);
});
