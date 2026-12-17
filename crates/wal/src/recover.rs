//! Recovery: reads the log batch by batch from a start [`Position`], hands every record of every complete batch to
//! a callback, and finds where the writer continues. See the crate docs for the torn-tail and corruption rules.

use core::convert::Infallible;

use crate::format::{
    Config, Header, Position, RECORD_HEADER_LEN, SECTOR_HEADER_LEN, check_sector, parse_record_header,
};
use crate::writer::Resume;

/// The log's region, read by slot.
pub trait SectorSource {
    type Error;
    /// Reads the `buf.len() / sector_size` consecutive slots starting at `slot` into `buf` (whole sectors; recovery
    /// never asks past the region's last slot).
    fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
}

/// A region held in memory: `region_sectors * sector_size` bytes.
pub struct SliceSource<'a> {
    region: &'a [u8],
    sector_size: usize,
}

impl<'a> SliceSource<'a> {
    pub fn new(region: &'a [u8], sector_size: u32) -> Self {
        Self { region, sector_size: sector_size as usize }
    }
}

impl SectorSource for SliceSource<'_> {
    type Error = Infallible;

    fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), Infallible> {
        let at = slot as usize * self.sector_size;
        buf.copy_from_slice(&self.region[at..at + buf.len()]);
        Ok(())
    }
}

/// What is wrong with a log that recovery refuses to read past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corruption {
    /// The batch at `seq` is incomplete or damaged, but sector `found` (a well-formed sector of this log, in the slot
    /// it belongs to) belongs to a later batch. With one batch in flight, a later batch exists only once this one was
    /// durable: the damage is not a torn write.
    LaterBatch { found: u64 },
    /// The batch at `seq` is complete and every sector CRC matches, but its records are not well formed (bad record
    /// CRC, LSN out of sequence, a record running past the batch, or sectors used out of order).
    Records,
    /// The batch at `seq` claims more sectors than `batch_sectors` or runs past the region (a writer with a larger
    /// configuration, or damage).
    Batch,
}

/// Why recovery stopped with an error. Records of the batches before `seq` were already handed to the callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverError<E> {
    /// The source failed.
    Io(E),
    /// The buffer holds fewer than `batch_bytes()` bytes.
    Buffer {
        needed: usize,
        got: usize,
    },
    /// The start position is out of range ([`Config::start_ok`]: seq past `max_seq`, LSN 0 or past `max_lsn`).
    Start(Position),
    Corrupt {
        seq: u64,
        kind: Corruption,
    },
}

/// The outcome of a recovery that found the end of the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovered {
    /// Where the writer continues: the first sector after the last complete batch, its LSN and chain.
    pub next: Position,
    /// The start recovery was given.
    pub oldest_seq: u64,
    /// Sectors of an unacknowledged (torn or never completed) batch were found at `next.seq..`: the last of them.
    /// The writer's first batch must overwrite them ([`Resume::pad_through`]).
    pub pad_through: Option<u64>,
    /// Records handed to the callback.
    pub records: u64,
    /// Complete batches read.
    pub batches: u64,
}

impl Recovered {
    /// Where a [`Writer`](crate::Writer) continues this log.
    pub fn resume(&self) -> Resume {
        Resume { at: self.next, oldest_seq: self.oldest_seq, pad_through: self.pad_through }
    }
}

/// A recovered record, borrowed from recovery's buffer. Its data may span sectors: read it with
/// [`chunks`](Self::chunks), [`as_contiguous`](Self::as_contiguous) or [`copy_to`](Self::copy_to).
#[derive(Clone, Copy)]
pub struct Record<'a> {
    lsn: u64,
    len: usize,
    batch: &'a [u8],
    /// Stream position of the first data byte.
    pos: usize,
    size: usize,
}

/// LSN and length only: no dump of the batch buffer.
impl core::fmt::Debug for Record<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Record").field("lsn", &self.lsn).field("len", &self.len).finish_non_exhaustive()
    }
}

impl<'a> Record<'a> {
    pub fn lsn(&self) -> u64 {
        self.lsn
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The data as slices in order (one per sector it touches; none for an empty record).
    pub fn chunks(&self) -> Chunks<'a> {
        Chunks { batch: self.batch, size: self.size, pos: self.pos, left: self.len }
    }

    /// The data, when it lies in one sector (or is empty).
    pub fn as_contiguous(&self) -> Option<&'a [u8]> {
        let mut c = self.chunks();
        match (c.next(), c.next()) {
            (None, _) => Some(&[]),
            (Some(a), None) => Some(a),
            _ => None,
        }
    }

    /// Copies the data to the front of `out`; `None` if `out` is shorter than [`len`](Self::len).
    pub fn copy_to(&self, out: &mut [u8]) -> Option<usize> {
        let out = out.get_mut(..self.len)?;
        let mut at = 0;
        for c in self.chunks() {
            out[at..at + c.len()].copy_from_slice(c);
            at += c.len();
        }
        Some(self.len)
    }
}

/// The data of a [`Record`], sector by sector.
#[derive(Clone, Debug)]
pub struct Chunks<'a> {
    batch: &'a [u8],
    size: usize,
    pos: usize,
    left: usize,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.left == 0 {
            return None;
        }
        let cap = self.size - SECTOR_HEADER_LEN;
        let (i, off) = (self.pos / cap, self.pos % cap);
        let n = self.left.min(cap - off);
        let at = i * self.size + SECTOR_HEADER_LEN + off;
        self.pos += n;
        self.left -= n;
        Some(&self.batch[at..at + n])
    }
}

/// Reads sectors `seq..seq + buf.len() / size` into `buf`, in up to two reads when they wrap the region's end.
fn read_seqs<S: SectorSource>(cfg: &Config, src: &mut S, seq: u64, buf: &mut [u8]) -> Result<(), S::Error> {
    let size = cfg.sector_size() as usize;
    let slot = cfg.slot(seq);
    let first = ((cfg.region_sectors() - slot) as usize).min(buf.len() / size);
    let (a, b) = buf.split_at_mut(first * size);
    src.read(slot, a)?;
    if !b.is_empty() {
        src.read(0, b)?;
    }
    Ok(())
}

/// Recovers the log that starts at `start` ([`Position::GENESIS`] for a new log, or a checkpoint; in range per
/// [`Config::start_ok`]): calls `on_record`
/// for every record of every complete batch, in LSN order, and returns where the log ends. `buf` (at least
/// `cfg.batch_bytes()`, e.g. a writer buffer not in use yet) holds one batch at a time. Nothing allocates; the scan
/// reads each sector of the log once (plus up to `2 * batch_sectors` sectors after its end) and stops after one lap
/// of the region at most.
pub fn recover<S: SectorSource>(
    cfg: &Config,
    src: &mut S,
    start: Position,
    buf: &mut [u8],
    mut on_record: impl FnMut(Record<'_>),
) -> Result<Recovered, RecoverError<S::Error>> {
    let size = cfg.sector_size() as usize;
    let Some(buf) = buf.get_mut(..cfg.batch_bytes()) else {
        return Err(RecoverError::Buffer { needed: cfg.batch_bytes(), got: buf.len() });
    };
    // With the start in range, no seq below `limit + 2 * batch_sectors` and no LSN of one lap overflows.
    if !cfg.start_ok(start) {
        return Err(RecoverError::Start(start));
    }
    let limit = start.seq + cfg.region_sectors();
    let mut at = start;
    let mut done = Recovered { next: start, oldest_seq: start.seq, pad_through: None, records: 0, batches: 0 };
    'batches: while at.seq < limit {
        read_seqs(cfg, src, at.seq, &mut buf[..size]).map_err(RecoverError::Io)?;
        let first = match check_sector(cfg, &buf[..size], at.seq) {
            Some(h) if h.batch_off == 0 && h.prev == at.chain => h,
            _ => break,
        };
        let len = first.batch_len;
        if len > cfg.batch_sectors() || at.seq + u64::from(len) > limit {
            return Err(RecoverError::Corrupt { seq: at.seq, kind: Corruption::Batch });
        }
        let bytes = len as usize * size;
        read_seqs(cfg, src, at.seq + 1, &mut buf[size..bytes]).map_err(RecoverError::Io)?;
        let mut chain = first.crc;
        for i in 1..len {
            let s = &buf[i as usize * size..(i as usize + 1) * size];
            match check_sector(cfg, s, at.seq + u64::from(i)) {
                Some(Header { batch_off, batch_len, prev, crc, .. })
                    if batch_off == i && batch_len == len && prev == chain =>
                {
                    chain = crc;
                }
                _ => break 'batches,
            }
        }
        let batch = &buf[..bytes];
        let Some(records) = check_records(cfg, batch, at.next_lsn) else {
            return Err(RecoverError::Corrupt { seq: at.seq, kind: Corruption::Records });
        };
        let mut pos = 0;
        for lsn in at.next_lsn..at.next_lsn + records {
            let (_, len, _) = record_header_at(batch, size, pos);
            let len = len as usize;
            on_record(Record { lsn, len, batch, pos: pos + RECORD_HEADER_LEN, size });
            pos += RECORD_HEADER_LEN + len;
        }
        at = Position { seq: at.seq + u64::from(len), next_lsn: at.next_lsn + records, chain };
        done.records += records;
        done.batches += 1;
    }
    done.next = at;
    done.pad_through = leftovers(cfg, src, at.seq, limit, buf)?;
    Ok(done)
}

/// The record header at stream position `pos` of a batch (the caller checked it is inside the stream).
fn record_header_at(batch: &[u8], size: usize, pos: usize) -> (u64, u32, u32) {
    let mut h = [0u8; RECORD_HEADER_LEN];
    let mut at = 0;
    for c in (Chunks { batch, size, pos, left: RECORD_HEADER_LEN }) {
        h[at..at + c.len()].copy_from_slice(c);
        at += c.len();
    }
    parse_record_header(&h)
}

/// Checks the records of a complete batch (every sector valid and chained) and returns how many it holds: the used
/// bytes form a prefix (full sectors, then at most one partial, then empty ones), records tile the stream exactly,
/// LSNs run on from `next_lsn`, every record CRC matches.
fn check_records(cfg: &Config, batch: &[u8], next_lsn: u64) -> Option<u64> {
    let size = cfg.sector_size() as usize;
    let cap = cfg.cap();
    let mut total = 0;
    let mut short = false;
    for s in batch.chunks_exact(size) {
        let used = usize::from(u16::from_le_bytes([s[6], s[7]]));
        if short && used != 0 {
            return None;
        }
        short = used < cap;
        total += used;
    }
    let crc = cfg.crc();
    let (mut pos, mut lsn) = (0, next_lsn);
    while pos < total {
        if total - pos < RECORD_HEADER_LEN {
            return None;
        }
        let (l, len, want) = record_header_at(batch, size, pos);
        let len = len as usize;
        if l != lsn || len > total - pos - RECORD_HEADER_LEN {
            return None;
        }
        let mut h = [0u8; 12];
        h[..8].copy_from_slice(&l.to_le_bytes());
        h[8..].copy_from_slice(&(len as u32).to_le_bytes());
        let mut c = crc.checksum(&h);
        for chunk in (Chunks { batch, size, pos: pos + RECORD_HEADER_LEN, left: len }) {
            c = crc.extend(c, chunk);
        }
        if c != want {
            return None;
        }
        pos += RECORD_HEADER_LEN + len;
        lsn += 1;
    }
    Some(lsn - next_lsn)
}

/// After the log ends at `end` (no complete batch starts there): looks at sectors `end..end + 2 * batch_sectors` for
/// well-formed sectors of this log in their own slots. One whose batch starts after `end` means the log is damaged,
/// not torn ([`Corruption::LaterBatch`]); the others are leftovers of the unacknowledged batch at `end`, which the
/// writer must overwrite: returns the last.
fn leftovers<S: SectorSource>(
    cfg: &Config,
    src: &mut S,
    end: u64,
    limit: u64,
    buf: &mut [u8],
) -> Result<Option<u64>, RecoverError<S::Error>> {
    let size = cfg.sector_size() as usize;
    let batch = u64::from(cfg.batch_sectors());
    let stop = limit.min(end + 2 * batch);
    let mut last = None;
    let mut seq = end;
    while seq < stop {
        let n = (stop - seq).min(batch);
        let chunk = &mut buf[..n as usize * size];
        read_seqs(cfg, src, seq, chunk).map_err(RecoverError::Io)?;
        for (i, s) in chunk.chunks_exact(size).enumerate() {
            let at = seq + i as u64;
            if let Some(h) = check_sector(cfg, s, at) {
                if h.batch_start(at) > end {
                    return Err(RecoverError::Corrupt { seq: end, kind: Corruption::LaterBatch { found: at } });
                }
                last = Some(at);
            }
        }
        seq += n;
    }
    // A leftover's batch started at or before `end` and has at most `batch_sectors` sectors.
    match last {
        Some(l) if l >= end + batch => Err(RecoverError::Corrupt { seq: end, kind: Corruption::Batch }),
        _ => Ok(last),
    }
}
