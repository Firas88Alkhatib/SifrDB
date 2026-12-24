//! Test harness: a writer over an in-memory region, with a model of which records are acknowledged, crashes that
//! tear the batch in flight, and recovery that collects owned records.

#![allow(dead_code)]

use wal::{Config, Crc32c, Position, RecoverError, Recovered, Resume, SECTOR_HEADER_LEN, SliceSource, Writer, recover};

pub const LOG_ID: u32 = 0x51F2_DB00;

/// Deterministic record data for `lsn` (so a recovered record can be checked without storing it twice).
pub fn data(lsn: u64, len: usize) -> Vec<u8> {
    let mut x = lsn.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ len as u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

pub fn config(sector: u32, region: u64, batch: u32) -> Config {
    Config::new(sector, region, batch, LOG_ID, Crc32c::SOFTWARE).unwrap()
}

/// How one sector of a torn batch reached the disk.
#[derive(Clone, Copy, Debug)]
pub enum Fate {
    Written,
    Lost,
    /// The first `n` bytes landed (`n < sector size`), the rest kept the old contents.
    Partial(usize),
    /// The sector holds garbage derived from the seed.
    Garbage(u64),
}

/// A batch as sealed: where it went and which records it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    pub first_seq: u64,
    pub sectors: u32,
    pub first_lsn: u64,
    pub records: u64,
}

pub struct Log {
    pub cfg: Config,
    pub w: Writer<Vec<u8>>,
    pub disk: Vec<u8>,
    /// Acknowledged (durable) records, from the checkpoint on.
    pub acked: Vec<(u64, Vec<u8>)>,
    /// Records of the active batch, then of the batch in flight.
    pub active: Vec<(u64, Vec<u8>)>,
    pub in_flight: Vec<(u64, Vec<u8>)>,
    /// Durable batches since the checkpoint.
    pub batches: Vec<Batch>,
    /// Where recovery starts.
    pub checkpoint: Position,
}

impl Log {
    pub fn new(cfg: Config, disk: Vec<u8>) -> Self {
        assert_eq!(disk.len() as u64, cfg.region_sectors() * u64::from(cfg.sector_size()));
        Self::resume(cfg, disk, Resume::FRESH, Position::GENESIS, Vec::new())
    }

    /// A writer continuing at `at`, for a log that recovery reads from `checkpoint`, with `acked` recovered.
    pub fn resume(cfg: Config, disk: Vec<u8>, at: Resume, checkpoint: Position, acked: Vec<(u64, Vec<u8>)>) -> Self {
        assert_eq!(checkpoint.seq, at.oldest_seq);
        let buf = || vec![0xEEu8; cfg.batch_bytes()];
        let w = Writer::new(cfg, [buf(), buf()], at).unwrap();
        Self { cfg, w, disk, acked, active: Vec::new(), in_flight: Vec::new(), batches: Vec::new(), checkpoint }
    }

    /// Appends a record of `len` bytes, flushing and checkpointing as needed.
    pub fn append(&mut self, len: usize) -> u64 {
        let lsn = self.w.next_lsn();
        let d = data(lsn, len);
        loop {
            match self.w.append(&d) {
                Ok(l) => {
                    assert_eq!(l, lsn);
                    self.active.push((l, d));
                    return l;
                }
                Err(wal::AppendError::BatchFull) => self.flush(),
                Err(wal::AppendError::NeedsFlush) => {
                    self.flush();
                    self.checkpoint();
                }
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// Recovery will start at the durable end from now on.
    pub fn checkpoint(&mut self) {
        let p = self.w.durable_position();
        self.w.release(p).unwrap();
        self.checkpoint = p;
        self.acked.clear();
        self.batches.clear();
    }

    /// Seals the active batch; `None` if empty.
    pub fn seal(&mut self) -> Option<wal::Sealed> {
        let s = match self.w.seal() {
            Ok(s) => s?,
            Err(wal::SealError::NeedsFlush) => {
                self.checkpoint();
                self.w.seal().unwrap()?
            }
            Err(e) => panic!("{e:?}"),
        };
        assert_eq!(s.records as usize, self.active.len());
        self.in_flight = std::mem::take(&mut self.active);
        Some(s)
    }

    /// Writes the in-flight batch with each sector's fate (`fate(i)` for sector `i`).
    pub fn write(&mut self, mut fate: impl FnMut(usize) -> Fate) {
        let size = self.cfg.sector_size() as usize;
        let (sealed, buf) = self.w.in_flight().unwrap();
        for run in sealed.runs() {
            for k in 0..run.sectors as usize {
                let i = run.first as usize + k;
                let src = &buf[i * size..(i + 1) * size];
                let at = (run.slot as usize + k) * size;
                let dst = &mut self.disk[at..at + size];
                match fate(i) {
                    Fate::Written => dst.copy_from_slice(src),
                    Fate::Lost => {}
                    Fate::Partial(n) => dst[..n].copy_from_slice(&src[..n]),
                    Fate::Garbage(seed) => dst.copy_from_slice(&data(seed, size)),
                }
            }
        }
    }

    /// Seals, writes and completes the active batch.
    pub fn flush(&mut self) {
        let Some(s) = self.seal() else { return };
        self.write(|_| Fate::Written);
        self.w.complete().unwrap();
        let first_lsn = s.end.next_lsn - s.records;
        self.batches.push(Batch { first_seq: s.first_seq, sectors: s.sectors, first_lsn, records: s.records });
        self.acked.append(&mut self.in_flight);
    }

    /// Recovers from the checkpoint with `cfg`.
    pub fn recover_with(&self, cfg: &Config) -> (Result<Recovered, RecoverError<std::convert::Infallible>>, Recs) {
        recover_disk(cfg, &self.disk, self.checkpoint)
    }

    pub fn recover(&self) -> (Result<Recovered, RecoverError<std::convert::Infallible>>, Recs) {
        self.recover_with(&self.cfg)
    }
}

pub type Recs = Vec<(u64, Vec<u8>)>;

pub fn recover_disk(
    cfg: &Config,
    disk: &[u8],
    start: Position,
) -> (Result<Recovered, RecoverError<std::convert::Infallible>>, Recs) {
    let mut buf = vec![0u8; cfg.batch_bytes()];
    let mut out = Vec::new();
    let mut src = SliceSource::new(disk, cfg.sector_size());
    let r = recover(cfg, &mut src, start, &mut buf, |rec| {
        let mut v = vec![0u8; rec.len()];
        assert_eq!(rec.copy_to(&mut v), Some(rec.len()));
        let joined: Vec<u8> = rec.chunks().flatten().copied().collect();
        assert_eq!(joined, v, "chunks and copy_to agree");
        if let Some(c) = rec.as_contiguous() {
            assert_eq!(c, &v[..]);
        }
        assert!(rec.chunks().all(|c| !c.is_empty() && c.len() <= cfg.sector_size() as usize - SECTOR_HEADER_LEN));
        out.push((rec.lsn(), v));
    });
    (r, out)
}

/// Writes a sector header per the documented layout (independently of the crate's encoder) and returns its CRC.
pub fn forge(s: &mut [u8], seq: u64, used: usize, off: u32, len: u32, prev: u32) -> u32 {
    s[0..4].copy_from_slice(b"SWAL");
    s[4] = 1;
    s[5] = 0;
    s[6..8].copy_from_slice(&(used as u16).to_le_bytes());
    s[8..16].copy_from_slice(&seq.to_le_bytes());
    s[16..20].copy_from_slice(&off.to_le_bytes());
    s[20..24].copy_from_slice(&len.to_le_bytes());
    s[24..28].copy_from_slice(&prev.to_le_bytes());
    let c = Crc32c::SOFTWARE;
    let crc = c.extend(c.extend(c.checksum(&LOG_ID.to_le_bytes()), &s[..28]), &s[SECTOR_HEADER_LEN..]);
    s[28..32].copy_from_slice(&crc.to_le_bytes());
    crc
}
