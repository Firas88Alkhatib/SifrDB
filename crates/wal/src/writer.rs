//! The group commit writer: records are appended into the active batch buffer, [`Writer::seal`] closes the batch
//! (headers, chain, CRCs, padding) and hands it to the caller to write; [`Writer::complete`] reports it durable.
//!
//! Two buffers alternate: while one batch is in flight the next one fills the other buffer. One batch is in flight at
//! a time ([`SealError::Busy`]); recovery's torn-tail rule depends on it (a batch is only started once every earlier
//! one is durable).

use crate::format::{Config, ConfigError, Position, RECORD_HEADER_LEN, SECTOR_HEADER_LEN, record_header, seal_sector};

/// A batch buffer: `sectors` sectors of `sector_size` bytes, reached one sector at a time, so the kernel can back it
/// with separate DMA pages. Implemented for every contiguous byte buffer.
pub trait SectorBuf {
    /// Sectors of `size` bytes the buffer holds.
    fn sectors(&self, size: usize) -> usize;
    /// Sector `i` (`i < sectors(size)`), exactly `size` bytes.
    fn sector(&self, i: usize, size: usize) -> &[u8];
    /// Sector `i` (`i < sectors(size)`), exactly `size` bytes.
    fn sector_mut(&mut self, i: usize, size: usize) -> &mut [u8];
}

impl<T: AsRef<[u8]> + AsMut<[u8]>> SectorBuf for T {
    fn sectors(&self, size: usize) -> usize {
        self.as_ref().len() / size
    }

    #[inline]
    fn sector(&self, i: usize, size: usize) -> &[u8] {
        &self.as_ref()[i * size..(i + 1) * size]
    }

    #[inline]
    fn sector_mut(&mut self, i: usize, size: usize) -> &mut [u8] {
        &mut self.as_mut()[i * size..(i + 1) * size]
    }
}

/// Where a writer starts: [`Resume::FRESH`] for a new log, or [`Recovered::resume`](crate::Recovered::resume).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume {
    /// The first sector, LSN and chain of the next batch.
    pub at: Position,
    /// The oldest sector recovery still needs (its start): the writer never overwrites its slot.
    pub oldest_seq: u64,
    /// The first batch must cover sectors up to this one (padding with empty sectors): it overwrites the leftovers of
    /// a torn batch, which recovery could otherwise mistake for a continuation of a later batch.
    pub pad_through: Option<u64>,
}

impl Resume {
    /// A new log (its id is the [`Config`]'s).
    pub const FRESH: Self = Self { at: Position::GENESIS, oldest_seq: 0, pad_through: None };
}

/// Why a record was not appended. Nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendError {
    /// The record does not fit an empty batch: it can never be appended with this configuration.
    TooLarge { len: usize, max: usize },
    /// The active batch has no room left: seal it (after the in-flight batch completes), then retry.
    BatchFull,
    /// The region has no room left before the oldest sector recovery still needs (the checkpoint): back-pressure, not
    /// a failure. Flush the memtable, make a checkpoint past the oldest sector durable, [`Writer::release`] up to it,
    /// then retry.
    NeedsFlush,
    /// The LSNs are used up (`u64::MAX`; out of reach from any start [`Config::start_ok`] accepts): permanent.
    LogFull,
}

/// Why [`Writer::seal`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealError {
    /// A batch is still in flight: retry after [`Writer::complete`].
    Busy,
    /// The padding a resumed log needs does not fit before the oldest sector recovery needs: back-pressure as
    /// [`AppendError::NeedsFlush`]; retry after [`Writer::release`].
    NeedsFlush,
}

/// A caller bug: [`Writer::complete`] without a batch in flight, or a bad [`Writer::release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError {
    NotInFlight,
    /// `release` before the current oldest sector, after the durable end of the log, or out of range.
    Release {
        seq: u64,
        oldest: u64,
        durable: u64,
    },
}

/// A contiguous run of sectors to write: `sectors` sectors of the batch buffer starting at sector `first` go to slots
/// `slot..slot + sectors` of the region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub slot: u64,
    pub first: u32,
    pub sectors: u32,
}

/// A sealed batch: the caller writes its runs (from [`Writer::in_flight`]'s buffer), waits until they are durable
/// (FUA or a flush), then calls [`Writer::complete`]. If the write fails, the same bytes may be written again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sealed {
    /// Sequence number of the first sector.
    pub first_seq: u64,
    /// Sectors in the batch (records plus padding).
    pub sectors: u32,
    /// Records in the batch, with LSNs `end.next_lsn - records..end.next_lsn`.
    pub records: u64,
    /// The position after this batch: a checkpoint may record it once the batch is durable.
    pub end: Position,
    runs: [Run; 2],
    nruns: u8,
}

impl Sealed {
    /// One run, or two when the batch wraps around the end of the region.
    pub fn runs(&self) -> &[Run] {
        &self.runs[..usize::from(self.nruns)]
    }
}

/// The group commit writer over two batch buffers of type `B` (module docs).
pub struct Writer<B> {
    cfg: Config,
    bufs: [B; 2],
    /// Index of the buffer being filled.
    active: usize,
    /// Payload stream bytes in the active batch.
    fill: usize,
    /// Records in the active batch.
    records: u64,
    /// First sector, next LSN and chain of the active batch.
    at: Position,
    oldest: u64,
    pad_through: Option<u64>,
    in_flight: Option<Sealed>,
    durable: Position,
}

impl<B: SectorBuf> Writer<B> {
    /// A writer over `bufs` (each at least `cfg.batch_bytes()`), continuing at `resume`.
    pub fn new(cfg: Config, bufs: [B; 2], resume: Resume) -> Result<Self, ConfigError> {
        let size = cfg.sector_size() as usize;
        let batch = cfg.batch_sectors() as usize;
        for b in &bufs {
            if b.sectors(size) < batch {
                return Err(ConfigError::Buffer { needed: cfg.batch_bytes(), got: b.sectors(size) * size });
            }
        }
        let at = resume.at;
        let pad_ok = resume.pad_through.is_none_or(|p| p < at.seq.saturating_add(u64::from(cfg.batch_sectors())));
        // `oldest_seq <= max_seq` keeps every seq the writer can reach (`< oldest + region`) far from overflow.
        let order_ok = resume.oldest_seq <= at.seq && at.seq - resume.oldest_seq <= cfg.region_sectors();
        if !order_ok || resume.oldest_seq > cfg.max_seq() || at.next_lsn == 0 || !pad_ok {
            return Err(ConfigError::Resume);
        }
        Ok(Self {
            cfg,
            bufs,
            active: 0,
            fill: 0,
            records: 0,
            at,
            oldest: resume.oldest_seq,
            pad_through: resume.pad_through.filter(|&p| p >= at.seq),
            in_flight: None,
            durable: at,
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The LSN the next appended record gets.
    pub fn next_lsn(&self) -> u64 {
        self.at.next_lsn
    }

    /// The highest durable LSN (a new log starts at LSN 1, so 0 means none).
    pub fn durable_lsn(&self) -> u64 {
        self.durable.next_lsn - 1
    }

    /// The position after the last durable batch.
    pub fn durable_position(&self) -> Position {
        self.durable
    }

    /// Records appended to the active batch.
    pub fn pending_records(&self) -> u64 {
        self.records
    }

    /// Payload stream bytes in the active batch (records with their headers): the next record of `len` bytes needs
    /// sectors up to `(pending_bytes() + RECORD_HEADER_LEN + len).div_ceil(sector_size - SECTOR_HEADER_LEN)`.
    pub fn pending_bytes(&self) -> usize {
        self.fill
    }

    /// The buffer the active batch fills, for an I/O layer that backs its sectors lazily (the kernel adds DMA pages
    /// before an append that needs them). The caller must leave the bytes of sectors already holding appended data as
    /// they are; [`seal`](Self::seal) rewrites every sector it covers.
    pub fn active_buf_mut(&mut self) -> &mut B {
        &mut self.bufs[self.active]
    }

    /// Slots free before the oldest needed sector, for the active batch.
    fn room(&self) -> u64 {
        (self.oldest + self.cfg.region_sectors()).saturating_sub(self.at.seq)
    }

    /// The oldest sector recovery still needs (the last [`release`](Self::release), or the resume point's start).
    pub fn oldest_seq(&self) -> u64 {
        self.oldest
    }

    /// Slots of the region holding sectors recovery still needs: sealed batches from the oldest needed sector up to
    /// the active batch (the in-flight one included). `used_sectors() + free_sectors() == region_sectors` always.
    pub fn used_sectors(&self) -> u64 {
        self.at.seq - self.oldest
    }

    /// Slots the active batch and later ones may still take before [`AppendError::NeedsFlush`]: the active batch's
    /// records take `pending_bytes().div_ceil(sector_size - SECTOR_HEADER_LEN)` of them once sealed. A caller starts
    /// a flush well before this reaches 0 (e.g. below a third of the region), so writes never wait for one.
    pub fn free_sectors(&self) -> u64 {
        self.room()
    }

    /// Appends one record whose data is `data`; returns its LSN.
    pub fn append(&mut self, data: &[u8]) -> Result<u64, AppendError> {
        self.append_parts(&[data])
    }

    /// Appends one record whose data is the concatenation of `parts` (e.g. an encoded command header, key and
    /// value, without copying them together first); returns its LSN.
    pub fn append_parts(&mut self, parts: &[&[u8]]) -> Result<u64, AppendError> {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let cap = self.cfg.cap();
        let max = self.cfg.batch_sectors() as usize * cap - RECORD_HEADER_LEN;
        // `max < u32::MAX`: `Config::new` caps the batch bytes.
        if len > max {
            return Err(AppendError::TooLarge { len, max });
        }
        let end = self.fill + RECORD_HEADER_LEN + len;
        if end > self.cfg.batch_sectors() as usize * cap {
            return Err(AppendError::BatchFull);
        }
        let lsn = self.at.next_lsn;
        // LSNs end at `u64::MAX` (out of reach from a start `Config::start_ok` accepts); then the log is full.
        let Some(next_lsn) = lsn.checked_add(1) else { return Err(AppendError::LogFull) };
        if end.div_ceil(cap) as u64 > self.room() {
            return Err(AppendError::NeedsFlush);
        }
        let header = record_header(self.cfg.crc(), lsn, parts);
        self.put(&header);
        for p in parts {
            self.put(p);
        }
        self.at.next_lsn = next_lsn;
        self.records += 1;
        Ok(lsn)
    }

    /// Copies `bytes` to the active batch's payload stream at `fill` (the caller checked the room).
    #[inline]
    fn put(&mut self, mut bytes: &[u8]) {
        let size = self.cfg.sector_size() as usize;
        let cap = self.cfg.cap();
        let buf = &mut self.bufs[self.active];
        while !bytes.is_empty() {
            let (i, off) = (self.fill / cap, self.fill % cap);
            let n = bytes.len().min(cap - off);
            let s = buf.sector_mut(i, size);
            s[SECTOR_HEADER_LEN + off..SECTOR_HEADER_LEN + off + n].copy_from_slice(&bytes[..n]);
            self.fill += n;
            bytes = &bytes[n..];
        }
    }

    /// Closes the active batch: pads it to whole sectors (and through `pad_through` after a torn tail), writes the
    /// sector headers and CRCs, and returns it to be written. `Ok(None)` when there is nothing to write.
    pub fn seal(&mut self) -> Result<Option<Sealed>, SealError> {
        if self.in_flight.is_some() {
            return Err(SealError::Busy);
        }
        let size = self.cfg.sector_size() as usize;
        let cap = self.cfg.cap();
        let pad = self.pad_through.map_or(0, |p| p + 1 - self.at.seq);
        let sectors = (self.fill.div_ceil(cap) as u64).max(pad);
        if sectors == 0 {
            return Ok(None);
        }
        if sectors > self.room() {
            return Err(SealError::NeedsFlush);
        }
        let sectors = sectors as u32;
        let cfg = &self.cfg;
        let buf = &mut self.bufs[self.active];
        let mut chain = self.at.chain;
        for i in 0..sectors {
            let used = self.fill.saturating_sub(i as usize * cap).min(cap);
            let s = buf.sector_mut(i as usize, size);
            // Zero what this batch did not write: no stale bytes of an earlier batch reach the disk.
            s[SECTOR_HEADER_LEN + used..].fill(0);
            chain = seal_sector(cfg, s, self.at.seq + u64::from(i), used, i, sectors, chain);
        }
        let first_seq = self.at.seq;
        let slot = self.cfg.slot(first_seq);
        let first_run = (self.cfg.region_sectors() - slot).min(u64::from(sectors)) as u32;
        let mut runs = [Run { slot, first: 0, sectors: first_run }, Run::default()];
        let nruns = if first_run < sectors {
            runs[1] = Run { slot: 0, first: first_run, sectors: sectors - first_run };
            2
        } else {
            1
        };
        let end = Position { seq: first_seq + u64::from(sectors), next_lsn: self.at.next_lsn, chain };
        let sealed = Sealed { first_seq, sectors, records: self.records, end, runs, nruns };
        self.in_flight = Some(sealed);
        self.at = end;
        self.active ^= 1;
        self.fill = 0;
        self.records = 0;
        self.pad_through = None;
        Ok(Some(sealed))
    }

    /// The batch in flight and its buffer (sectors `0..sealed.sectors`), to write or rewrite.
    pub fn in_flight(&self) -> Option<(&Sealed, &B)> {
        self.in_flight.as_ref().map(|s| (s, &self.bufs[self.active ^ 1]))
    }

    /// The in-flight buffer, mutably, for an I/O layer that needs to lend it out (e.g. DMA pages taken out of their
    /// slots while the device owns them). Its sectors `0..sealed.sectors` must hold the sealed bytes again before the
    /// caller rewrites them; the writer itself does not touch them until the next seal of that buffer.
    pub fn in_flight_buf_mut(&mut self) -> Option<&mut B> {
        self.in_flight.as_ref()?;
        Some(&mut self.bufs[self.active ^ 1])
    }

    /// The in-flight batch is durable: its records are acknowledged. Returns the new durable position.
    pub fn complete(&mut self) -> Result<Position, StateError> {
        let sealed = self.in_flight.take().ok_or(StateError::NotInFlight)?;
        self.durable = sealed.end;
        Ok(self.durable)
    }

    /// Recovery will start at `p` from now on (a checkpoint covering everything before it is durable): slots of
    /// older sectors may be reused. `p` must be a durable batch boundary this writer reported (a [`Sealed::end`]
    /// whose batch completed, or [`durable_position`](Self::durable_position)), not before the current oldest, and in
    /// range ([`Config::start_ok`]). Only the order and the range are checked; a debug build also checks that a `p`
    /// at the durable end is the durable position.
    pub fn release(&mut self, p: Position) -> Result<(), StateError> {
        if p.seq < self.oldest || p.seq > self.durable.seq || !self.cfg.start_ok(p) {
            return Err(StateError::Release { seq: p.seq, oldest: self.oldest, durable: self.durable.seq });
        }
        debug_assert!(p.seq != self.durable.seq || p == self.durable, "release({p:?}) is not a batch boundary");
        self.oldest = p.seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Crc32c;
    use crate::format::check_sector;

    use std::vec;
    use std::vec::Vec;

    fn writer(size: u32, region: u64, batch: u32) -> Writer<Vec<u8>> {
        let cfg = Config::new(size, region, batch, 7, Crc32c::SOFTWARE).unwrap();
        let b = || vec![0xA5u8; cfg.batch_bytes()];
        Writer::new(cfg, [b(), b()], Resume::FRESH).unwrap()
    }

    #[test]
    fn small_records_share_a_sector_and_seal_pads_it() {
        let mut w = writer(512, 16, 4);
        assert_eq!(w.seal(), Ok(None), "nothing to write");
        assert_eq!(w.append(b"one"), Ok(1));
        assert_eq!(w.append(b""), Ok(2));
        assert_eq!(w.append(b"three"), Ok(3));
        assert_eq!(w.pending_bytes(), 3 * 16 + 8);
        let active = w.active_buf_mut().as_ptr();
        let s = w.seal().unwrap().unwrap();
        assert_eq!(w.pending_bytes(), 0);
        assert_eq!(w.in_flight().unwrap().1.as_ptr(), active, "the active buffer is the one sealed");
        assert_ne!(w.active_buf_mut().as_ptr(), active, "the other buffer fills next");
        assert_eq!((s.first_seq, s.sectors, s.records), (0, 1, 3));
        assert_eq!(s.runs(), &[Run { slot: 0, first: 0, sectors: 1 }]);
        assert_eq!(s.end, Position { seq: 1, next_lsn: 4, chain: s.end.chain });
        let (_, buf) = w.in_flight().unwrap();
        let sec = buf.sector(0, 512);
        let h = check_sector(w.config(), sec, 0).unwrap();
        assert_eq!((h.used, h.batch_off, h.batch_len, h.prev), (3 * 16 + 8, 0, 1, 0));
        assert_eq!(s.end.chain, h.crc);
        assert!(sec[32 + h.used..].iter().all(|&b| b == 0), "tail zeroed");
        assert_eq!(w.durable_lsn(), 0);
        assert_eq!(w.complete().unwrap(), s.end);
        assert_eq!(w.durable_lsn(), 3);
        assert_eq!(w.complete(), Err(StateError::NotInFlight));
    }

    #[test]
    fn appends_during_flight_go_to_the_next_batch_and_seal_is_busy() {
        let mut w = writer(512, 16, 4);
        w.append(&[1; 600]).unwrap();
        let a = w.seal().unwrap().unwrap();
        assert_eq!(a.sectors, 2);
        w.append(&[2; 10]).unwrap();
        assert_eq!(w.pending_records(), 1);
        assert_eq!(w.seal(), Err(SealError::Busy));
        assert_eq!(w.durable_lsn(), 0);
        w.complete().unwrap();
        let b = w.seal().unwrap().unwrap();
        assert_eq!((b.first_seq, b.sectors, b.records), (2, 1, 1));
        let (_, buf) = w.in_flight().unwrap();
        let h = check_sector(w.config(), buf.sector(0, 512), 2).unwrap();
        assert_eq!(h.prev, a.end.chain, "chained to the previous batch's last sector");
        w.complete().unwrap();
        assert_eq!(w.durable_lsn(), 2);
    }

    #[test]
    fn limits_too_large_batch_full_log_full() {
        let mut w = writer(512, 6, 4);
        let max = 4 * 480 - 16;
        assert_eq!(w.append(&vec![0; max + 1]), Err(AppendError::TooLarge { len: max + 1, max }));
        assert_eq!(w.append(&vec![0; max]), Ok(1));
        assert_eq!(w.append(b""), Err(AppendError::BatchFull));
        let first = w.seal().unwrap().unwrap();
        w.complete().unwrap();
        // Two slots left before the oldest (seq 0) would be overwritten.
        assert_eq!(w.append(&[0; 3 * 480]), Err(AppendError::NeedsFlush));
        w.append(&[0; 2 * 480 - 16]).unwrap();
        assert_eq!(w.append(b""), Err(AppendError::NeedsFlush));
        let s = w.seal().unwrap().unwrap();
        assert_eq!(s.runs(), &[Run { slot: 4, first: 0, sectors: 2 }]);
        w.complete().unwrap();
        let ahead = Position { seq: 7, ..s.end };
        assert_eq!(w.release(ahead), Err(StateError::Release { seq: 7, oldest: 0, durable: 6 }));
        let bad_lsn = Position { next_lsn: 0, ..first.end };
        assert_eq!(w.release(bad_lsn), Err(StateError::Release { seq: 4, oldest: 0, durable: 6 }));
        w.release(first.end).unwrap();
        let behind = Position { seq: 3, ..first.end };
        assert_eq!(w.release(behind), Err(StateError::Release { seq: 3, oldest: 4, durable: 6 }));
        // Wraps: seq 6..9 go to slots 0..3.
        w.append(&[0; 3 * 480 - 16]).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!(s.runs(), &[Run { slot: 0, first: 0, sectors: 3 }]);
        w.complete().unwrap();
        w.release(s.end).unwrap();
        w.append(&[0; 3 * 480 - 16]).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!(s.runs(), &[Run { slot: 3, first: 0, sectors: 3 }]);
        w.complete().unwrap();
        w.release(w.durable_position()).unwrap();
        w.append(&[0; 4 * 480 - 16]).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!(s.runs(), &[Run { slot: 0, first: 0, sectors: 4 }]);
        w.complete().unwrap();
        w.release(s.end).unwrap();
        w.append(&[0; 4 * 480 - 16]).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!(s.runs(), &[Run { slot: 4, first: 0, sectors: 2 }, Run { slot: 0, first: 2, sectors: 2 }]);
    }

    /// A circular log written through checkpoints for many laps of its region: `NeedsFlush` exactly when the next
    /// record's sectors pass the oldest needed one, never `LogFull`, and `used + free == region` after every call.
    #[test]
    fn wraps_many_laps_through_checkpoints_with_exact_accounting() {
        let region = 37;
        let mut w = writer(512, region, 4);
        let check = |w: &Writer<Vec<u8>>| {
            assert_eq!(w.used_sectors() + w.free_sectors(), region);
            assert!(w.oldest_seq() <= w.durable_position().seq);
        };
        let (mut needs_flush, mut lsn) = (0, 1);
        let mut released = Position::GENESIS;
        // Checkpoints lag behind: after each batch, release to the end of the batch 12 batches ago.
        let mut ends: Vec<Position> = Vec::new();
        for i in 0..20_000usize {
            let len = (i * 7919) % 1200;
            let need = (w.pending_bytes() + 16 + len).div_ceil(480) as u64;
            match w.append(&vec![i as u8; len]) {
                Ok(l) => {
                    assert_eq!(l, lsn);
                    lsn += 1;
                }
                Err(AppendError::NeedsFlush) => {
                    assert!(need > w.free_sectors(), "refused with room: {need} <= {}", w.free_sectors());
                    needs_flush += 1;
                    // Flush what is pending, then checkpoint at the durable end.
                    if let Some(_s) = w.seal().unwrap() {
                        w.complete().unwrap();
                    }
                    released = w.durable_position();
                    w.release(released).unwrap();
                    assert_eq!(w.used_sectors(), 0);
                    check(&w);
                    continue;
                }
                Err(AppendError::BatchFull) => {}
                Err(e) => panic!("{e:?}"),
            }
            check(&w);
            if (i % 3 == 0 || w.pending_bytes() > 3 * 480)
                && let Some(s) = w.seal().unwrap()
            {
                check(&w);
                w.complete().unwrap();
                ends.push(s.end);
                if ends.len() > 12 {
                    let p = ends[ends.len() - 13];
                    if p.seq >= released.seq {
                        w.release(p).unwrap();
                        released = p;
                    }
                }
            }
            check(&w);
        }
        assert!(w.durable_position().seq > 50 * region, "only {} sectors written", w.durable_position().seq);
        assert!(needs_flush > 0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "is not a batch boundary")]
    fn release_at_the_durable_end_must_be_the_durable_position() {
        let mut w = writer(512, 16, 4);
        w.append(b"x").unwrap();
        w.seal().unwrap().unwrap();
        let end = w.complete().unwrap();
        let _ = w.release(Position { chain: end.chain ^ 1, ..end });
    }

    /// Padding a resumed log needs more slots than are left: `NeedsFlush`, with the pending records and the padding
    /// kept; after a release the same seal succeeds.
    #[test]
    fn seal_log_full_when_padding_exceeds_room() {
        let cfg = Config::new(512, 8, 4, 7, Crc32c::SOFTWARE).unwrap();
        let b = || vec![0u8; cfg.batch_bytes()];
        // Resumed at seq 6 with oldest 0: 2 slots left, padding through seq 9 needs 4.
        let at = Position { seq: 6, next_lsn: 10, chain: 0 };
        let mut w = Writer::new(cfg, [b(), b()], Resume { at, oldest_seq: 0, pad_through: Some(9) }).unwrap();
        w.append(b"kept").unwrap();
        assert_eq!(w.seal(), Err(SealError::NeedsFlush));
        assert_eq!((w.pending_records(), w.next_lsn()), (1, 11));
        assert_eq!(w.seal(), Err(SealError::NeedsFlush), "nothing changed");
        // A checkpoint at seq 2 (a batch boundary of the earlier life of the log) frees the room.
        w.release(Position { seq: 2, next_lsn: 5, chain: 0 }).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!((s.first_seq, s.sectors, s.records), (6, 4, 1));
        assert_eq!(s.runs(), &[Run { slot: 6, first: 0, sectors: 2 }, Run { slot: 0, first: 2, sectors: 2 }]);
    }

    #[test]
    fn in_flight_bytes_never_change_while_appending() {
        let mut w = writer(512, 32, 4);
        assert!(w.in_flight_buf_mut().is_none());
        assert!(w.in_flight().is_none());
        w.append(&[1; 700]).unwrap();
        let s = w.seal().unwrap().unwrap();
        let before = w.in_flight().unwrap().1[..s.sectors as usize * 512].to_vec();
        assert!(w.in_flight_buf_mut().is_some());
        // Fill the other buffer to the brim, then fail appends: none of it touches the in-flight bytes.
        while w.append(&[2; 100]).is_ok() {}
        assert_eq!(w.append(&[3; 100]), Err(AppendError::BatchFull));
        assert_eq!(w.seal(), Err(SealError::Busy));
        assert_eq!(&w.in_flight().unwrap().1[..before.len()], &before[..]);
        w.complete().unwrap();
        assert!(w.in_flight_buf_mut().is_none());
    }

    #[test]
    fn resume_range_checks() {
        let cfg = Config::new(512, 8, 4, 7, Crc32c::SOFTWARE).unwrap();
        let b = || vec![0u8; cfg.batch_bytes()];
        let top = cfg.max_seq();
        let ok =
            Resume { at: Position { seq: top + 8, next_lsn: u64::MAX, chain: 0 }, oldest_seq: top, pad_through: None };
        let mut w = Writer::new(cfg, [b(), b()], ok).unwrap();
        // The last LSN is u64::MAX - 1; then the log is full rather than overflowing.
        assert_eq!(w.append(b""), Err(AppendError::LogFull));
        let past = Resume { oldest_seq: top + 1, ..ok };
        assert_eq!(Writer::new(cfg, [b(), b()], past).err(), Some(ConfigError::Resume));
        let lsn0 = Resume { at: Position { next_lsn: 0, ..ok.at }, ..ok };
        assert_eq!(Writer::new(cfg, [b(), b()], lsn0).err(), Some(ConfigError::Resume));
        let ok =
            Resume { at: Position { seq: top, next_lsn: u64::MAX - 1, chain: 0 }, oldest_seq: top, pad_through: None };
        let mut w = Writer::new(cfg, [b(), b()], ok).unwrap();
        assert_eq!(w.append(b"last"), Ok(u64::MAX - 1));
        assert_eq!(w.append(b""), Err(AppendError::LogFull));
        let s = w.seal().unwrap().unwrap();
        assert_eq!((s.first_seq, s.end.seq, s.end.next_lsn), (top, top + 1, u64::MAX));
    }

    #[test]
    fn resume_pads_through_leftovers_even_when_empty() {
        let cfg = Config::new(512, 64, 8, 7, Crc32c::SOFTWARE).unwrap();
        let b = || vec![0u8; cfg.batch_bytes()];
        let at = Position { seq: 10, next_lsn: 5, chain: 3 };
        let bad = Resume { at, oldest_seq: 0, pad_through: Some(18) };
        assert_eq!(Writer::new(cfg, [b(), b()], bad).err(), Some(ConfigError::Resume));
        let bad = Resume { at, oldest_seq: 11, pad_through: None };
        assert_eq!(Writer::new(cfg, [b(), b()], bad).err(), Some(ConfigError::Resume));
        let short = Writer::new(cfg, [b(), vec![0; 100]], Resume::FRESH).err();
        assert_eq!(short, Some(ConfigError::Buffer { needed: 4096, got: 0 }));
        let mut w = Writer::new(cfg, [b(), b()], Resume { at, oldest_seq: 0, pad_through: Some(13) }).unwrap();
        let s = w.seal().unwrap().unwrap();
        assert_eq!((s.first_seq, s.sectors, s.records), (10, 4, 0));
        w.complete().unwrap();
        assert_eq!(w.seal(), Ok(None), "padding only once");
    }

    #[test]
    fn records_span_sectors_scattered_by_parts() {
        let mut w = writer(512, 16, 4);
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        w.append_parts(&[&data[..1], &data[1..700], &data[700..]]).unwrap();
        w.seal().unwrap().unwrap();
        let (_, buf) = w.in_flight().unwrap();
        let mut stream = Vec::new();
        for i in 0..3 {
            let s = buf.sector(i, 512);
            let h = check_sector(w.config(), s, i as u64).unwrap();
            stream.extend_from_slice(&s[32..32 + h.used]);
        }
        assert_eq!(stream.len(), 1016);
        assert_eq!(&stream[16..], &data[..]);
    }
}
