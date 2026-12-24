//! The manifest region: two halves, each a log in the WAL's format (`crates/wal`: 4 KiB sectors, CRC32C chained,
//! torn batches dropped whole) whose records are [`Edit`]s. A commit is one batch, so it lands whole or not at all.
//! A half starts with a snapshot (its generation, the next table id, the checkpoint, every live table) and then
//! takes commits; when one does not fit, the state with the commit applied is written as a snapshot of a new
//! generation into the other half (above every generation a half claimed at recovery: a snapshot retried after a torn
//! one never shares its log id with the torn one's leftovers). Recovery reads both and keeps the valid half of the
//! highest generation.
//!
//! Each half's log id is derived from the superblock's log id and the half's generation ([`half_log_id`]), so a
//! half's sectors from an older generation (or an older format of the disk) never pass as the current one's: a torn
//! snapshot leaves the older half in charge.

use alloc::{boxed::Box, vec::Vec};

use crc32c::Crc32c;
use wal::{Config, Position, RECORD_HEADER_LEN, Resume, SECTOR_HEADER_LEN, Sealed, SectorBuf, Writer};

use crate::{
    Io, PAGE,
    edit::{self, Change, DecodeError, Edit, State, StateError},
};

/// The highest generation a half may have: a first page claiming more is not a manifest half (so the generation
/// after any recovered or claimed one never overflows), and a snapshot that would need more is refused
/// ([`CommitError::Full`]); one snapshot a second takes 146 billion years to get there.
pub const MAX_GENERATION: u64 = (1 << 62) - 1;

/// The manifest's log sector: one page.
const SECTOR: u32 = PAGE as u32;
/// Payload bytes of a sector.
const PAYLOAD: usize = PAGE - SECTOR_HEADER_LEN;

/// The log id of a manifest half of `generation`, derived from the superblock's `base`.
pub fn half_log_id(crc: Crc32c, base: u32, generation: u64) -> u32 {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(b"SMAN");
    b[4..8].copy_from_slice(&base.to_le_bytes());
    b[8..].copy_from_slice(&generation.to_le_bytes());
    crc.checksum(&b)
}

/// The generation the first page of a half claims, read without any check (recovery then checks it with the log id
/// it gives): the first record's data starts at byte 48 with [`Edit::Generation`]'s tag and value. `None` if the page
/// is too short or holds no generation record there, or the claim is above [`MAX_GENERATION`].
pub fn claimed_generation(first_page: &[u8]) -> Option<u64> {
    let at = SECTOR_HEADER_LEN + RECORD_HEADER_LEN;
    let rec = first_page.get(at..at + 9)?;
    match edit::decode(rec) {
        Ok(Edit::Generation(g)) if g <= MAX_GENERATION => Some(g),
        _ => None,
    }
}

/// A batch buffer that grows as the writer reaches its sectors: a manifest batch can be a whole half (a snapshot)
/// but is usually one page. [`ensure`](Self::ensure) grows it (fallibly) before an append needs it.
#[derive(Debug)]
pub(crate) struct GrowBuf {
    bytes: Vec<u8>,
    sectors: usize,
}

static ZERO: [u8; PAGE] = [0; PAGE];

impl GrowBuf {
    fn new(sectors: usize) -> Self {
        GrowBuf { bytes: Vec::new(), sectors }
    }

    /// Backs sectors `0..n`.
    fn ensure(&mut self, n: usize) -> Result<(), ()> {
        let want = n.min(self.sectors) * PAGE;
        if self.bytes.len() < want {
            self.bytes.try_reserve_exact(want - self.bytes.len()).map_err(|_| ())?;
            self.bytes.resize(want, 0);
        }
        Ok(())
    }

    /// Gives back all but `keep` sectors.
    fn trim(&mut self, keep: usize) {
        self.bytes.truncate(keep * PAGE);
        self.bytes.shrink_to_fit();
    }
}

impl SectorBuf for GrowBuf {
    fn sectors(&self, _size: usize) -> usize {
        self.sectors
    }

    fn sector(&self, i: usize, size: usize) -> &[u8] {
        self.bytes.get(i * size..(i + 1) * size).unwrap_or(&ZERO[..size])
    }

    fn sector_mut(&mut self, i: usize, size: usize) -> &mut [u8] {
        // `Manifest::stage` backs every sector a batch reaches first; growing here only covers a caller bug.
        if self.bytes.len() < (i + 1) * size {
            self.bytes.resize((i + 1) * size, 0);
        }
        &mut self.bytes[i * size..(i + 1) * size]
    }
}

/// Why a manifest commit was refused. Nothing changed (in memory or on disk).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitError {
    /// The edits do not apply to the state (a caller bug).
    State(StateError),
    /// The state with the edits applied does not fit a half as a snapshot: too many tables (compaction, 7.4, must
    /// remove some first); or the snapshot's generation would pass [`MAX_GENERATION`].
    Full,
    /// Another commit is in flight.
    Busy,
    /// An earlier commit's I/O failed: the manifest on disk is unknown until a restart recovers it.
    Poisoned,
    OutOfMemory,
}

/// Where a staged commit is.
#[derive(Debug)]
enum Phase {
    /// Writing the batch's runs; the next is `run`.
    Write {
        run: usize,
    },
    Flush,
}

/// A commit between [`Manifest::stage`] and its durable end.
struct Staged {
    sealed: Sealed,
    /// The edits, checked against the state: applied once durable.
    changes: Vec<Change>,
    table_pages: u64,
    /// `Some` for a snapshot into the other half: its generation and writer, which replaces the current one.
    snapshot: Option<(u64, Box<Writer<GrowBuf>>)>,
    phase: Phase,
}

/// The manifest: its state and the writer of its current half (module docs). No I/O: a staged commit hands out its
/// writes and flush through [`io`](Self::io).
pub struct Manifest {
    crc: Crc32c,
    base: u32,
    /// First block of the region, blocks per page, pages per half.
    start: u64,
    bpp: u64,
    half_pages: u64,
    state: State,
    /// The current half (`None`: no half written yet, the first commit writes generation 1 into half 0).
    half: usize,
    writer: Option<Box<Writer<GrowBuf>>>,
    /// Padding the first batch of a resumed half needs (recovery found a torn commit's leftovers).
    pad_through: Option<u64>,
    staged: Option<Staged>,
    poisoned: bool,
    commits: u64,
    snapshots: u64,
    /// The generation the next snapshot gets: above every generation any half claimed at recovery, so a snapshot
    /// never shares its log id with the torn leftovers of an earlier attempt.
    next_generation: u64,
}

/// The state and position, not the buffers.
impl core::fmt::Debug for Manifest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Manifest")
            .field("generation", &self.state.generation)
            .field("half", &self.half)
            .field("tables", &self.state.tables.len())
            .field("at", &self.writer.as_ref().map(|w| w.durable_position()))
            .field("staged", &self.staged.as_ref().map(|s| s.sealed))
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

/// Records of a staged batch and their stream bytes.
fn stream_bytes<'a>(edits: impl Iterator<Item = Edit<'a>>) -> usize {
    edits.map(|e| RECORD_HEADER_LEN + edit::encoded_len(&e)).sum()
}

impl Manifest {
    /// The manifest of the engine `cfg` (checked) whose state is `state`, written in half `current.0` from
    /// `current.1` on (`None`: no half written yet); `claimed` is the highest generation a half claimed at recovery.
    pub(crate) fn new(
        cfg: &crate::Config,
        state: State,
        current: Option<(usize, Resume)>,
        claimed: u64,
    ) -> Result<Self, wal::ConfigError> {
        let l = &cfg.layout;
        // Both are at most `MAX_GENERATION` (recovery reads nothing above it): no overflow.
        let next_generation = state.generation.max(claimed).saturating_add(1);
        let mut m = Manifest {
            crc: cfg.crc,
            base: cfg.log_id,
            start: l.manifest.start,
            bpp: l.blocks_per_page(),
            half_pages: l.manifest_pages() / 2,
            state,
            half: 0,
            writer: None,
            pad_through: None,
            staged: None,
            poisoned: false,
            commits: 0,
            snapshots: 0,
            next_generation,
        };
        if let Some((half, resume)) = current {
            m.half = half;
            m.pad_through = resume.pad_through;
            m.writer = Some(Box::new(m.half_writer(m.state.generation, resume)?));
        }
        Ok(m)
    }

    fn config(&self, generation: u64) -> Result<Config, wal::ConfigError> {
        let sectors = self.half_pages as u32;
        Config::new(SECTOR, self.half_pages, sectors, half_log_id(self.crc, self.base, generation), self.crc)
    }

    fn half_writer(&self, generation: u64, resume: Resume) -> Result<Writer<GrowBuf>, wal::ConfigError> {
        let n = self.half_pages as usize;
        Writer::new(self.config(generation)?, [GrowBuf::new(n), GrowBuf::new(n)], resume)
    }

    /// The durable state (a staged commit's edits are not in it until it completes).
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The current half (meaningless before the first commit).
    pub fn half(&self) -> usize {
        self.half
    }

    /// Whether a commit is staged.
    pub fn is_busy(&self) -> bool {
        self.staged.is_some()
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Commits made, and how many of them were snapshots into the other half.
    pub fn commits(&self) -> (u64, u64) {
        (self.commits, self.snapshots)
    }

    /// Pages of the current half not yet written.
    pub fn free_pages(&self) -> u64 {
        self.writer.as_ref().map_or(self.half_pages, |w| w.free_sectors())
    }

    /// Stages `edits` as one commit: appended to the current half if they fit, else a snapshot of the resulting
    /// state into the other half. Then hand out [`io`](Self::io) until [`io_done`](Self::io_done) reports it durable.
    pub fn stage(&mut self, edits: &[Edit<'_>], table_pages: u64) -> Result<(), CommitError> {
        if self.poisoned {
            return Err(CommitError::Poisoned);
        }
        if self.staged.is_some() {
            return Err(CommitError::Busy);
        }
        let bytes = stream_bytes(edits.iter().copied());
        let fits = self.writer.as_ref().is_some_and(|w| {
            let pad = self.pad_through.map_or(0, |p| (p + 1).saturating_sub(w.durable_position().seq));
            let sectors = (bytes.div_ceil(PAYLOAD) as u64).max(pad);
            sectors <= w.free_sectors() && sectors <= self.half_pages
        });
        // The edits are checked against the state (applied, then reverted: no copy of it) before anything is sealed.
        let (sealed, changes, snapshot) = if fits {
            let ((), changes) = self.state.check(edits, table_pages, |_| ()).map_err(CommitError::State)?;
            let w = self.writer.as_deref_mut().ok_or(CommitError::Poisoned)?;
            let pad = self.pad_through.map_or(0, |p| (p + 1).saturating_sub(w.durable_position().seq));
            let sectors = (bytes.div_ceil(PAYLOAD) as u64).max(pad) as usize;
            w.active_buf_mut().ensure(sectors).map_err(|()| CommitError::OutOfMemory)?;
            (append_seal(w, edits.iter().copied())?, changes, None)
        } else {
            let generation = self.next_generation;
            if generation > MAX_GENERATION {
                return Err(CommitError::Full);
            }
            let mut w = Box::new(self.half_writer(generation, Resume::FRESH).map_err(|_| CommitError::Full)?);
            let half_pages = self.half_pages;
            let (sealed, changes) = self
                .state
                .check(edits, table_pages, |state| {
                    let bytes = stream_bytes(state.snapshot(generation));
                    if bytes.div_ceil(PAYLOAD) as u64 > half_pages {
                        return Err(CommitError::Full);
                    }
                    w.active_buf_mut().ensure(bytes.div_ceil(PAYLOAD)).map_err(|()| CommitError::OutOfMemory)?;
                    append_seal(&mut w, state.snapshot(generation))
                })
                .map_err(CommitError::State)?;
            (sealed?, changes, Some((generation, w)))
        };
        self.staged = Some(Staged { sealed, changes, table_pages, snapshot, phase: Phase::Write { run: 0 } });
        Ok(())
    }

    /// The next I/O of the staged commit: its writes (in device blocks from the range's start), then a flush. `None`
    /// without a staged commit.
    pub fn io(&self) -> Option<Io<'_>> {
        let s = self.staged.as_ref()?;
        match s.phase {
            Phase::Write { run } => {
                let r = s.sealed.runs()[run];
                let (half, w) = match &s.snapshot {
                    Some((_, w)) => (1 - self.half_or_none(), &**w),
                    None => (self.half, self.writer.as_deref()?),
                };
                let (_, buf) = w.in_flight()?;
                let first = r.first as usize;
                let bytes = &buf.bytes.get(first * PAGE..(first + r.sectors as usize) * PAGE)?;
                let page = half as u64 * self.half_pages + r.slot;
                Some(Io::Write { lba: self.start + page * self.bpp, bytes })
            }
            Phase::Flush => Some(Io::Flush),
        }
    }

    /// The half a snapshot goes to the other side of: the current one, or half 1 before any (so the first snapshot
    /// goes to half 0).
    fn half_or_none(&self) -> usize {
        if self.writer.is_some() { self.half } else { 1 }
    }

    /// The I/O [`io`](Self::io) gave is done. `true` once the commit is durable: its state is the manifest's.
    pub fn io_done(&mut self) -> bool {
        let Some(s) = self.staged.as_mut() else { return false };
        match s.phase {
            Phase::Write { run } if run + 1 < s.sealed.runs().len() => {
                s.phase = Phase::Write { run: run + 1 };
                false
            }
            Phase::Write { .. } => {
                s.phase = Phase::Flush;
                false
            }
            Phase::Flush => {
                let Some(s) = self.staged.take() else { return false };
                let mut w = match s.snapshot {
                    Some((generation, w)) => {
                        // `generation <= MAX_GENERATION` (checked at stage): no overflow.
                        self.state.generation = generation;
                        self.next_generation = generation + 1;
                        self.half = 1 - self.half_or_none();
                        self.snapshots += 1;
                        w
                    }
                    None => match self.writer.take() {
                        Some(w) => w,
                        None => return false,
                    },
                };
                // `complete` cannot fail here: the batch is in flight.
                let _ = w.complete();
                w.active_buf_mut().trim(1);
                self.writer = Some(w);
                self.pad_through = None;
                self.state.commit(s.changes, s.table_pages);
                self.commits += 1;
                true
            }
        }
    }

    /// The staged commit's I/O failed (or was given up after its first write): the manifest on disk is unknown, so
    /// every later commit is refused until a restart recovers it.
    pub fn fail(&mut self) {
        self.staged = None;
        self.poisoned = true;
    }
}

/// Appends `edits` to `w` as records and seals them as one batch (the caller checked they fit).
fn append_seal<'a>(w: &mut Writer<GrowBuf>, edits: impl Iterator<Item = Edit<'a>>) -> Result<Sealed, CommitError> {
    let mut rec = Vec::new();
    rec.try_reserve(edit::MAX_EDIT).map_err(|_| CommitError::OutOfMemory)?;
    for e in edits {
        rec.clear();
        edit::encode(&e, &mut rec);
        w.append(&rec).map_err(|_| CommitError::Full)?;
    }
    match w.seal() {
        Ok(Some(s)) => Ok(s),
        _ => Err(CommitError::Full),
    }
}

/// What reading one half found.
#[derive(Debug)]
pub(crate) enum Half {
    /// A valid log of this generation: its state and where its writer resumes.
    Valid { generation: u64, state: State, resume: Resume },
    /// No complete batch (blank, or a torn first commit); the generation its first page claims, if any.
    Empty { claimed: Option<u64> },
    /// The log claims generation `claimed` but is damaged (not a torn tail), or its edits do not apply.
    Bad { claimed: Option<u64>, why: ManifestError },
}

/// Why the manifest could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// The log of the half is corrupt (`wal::RecoverError::Corrupt`).
    Log {
        half: usize,
        seq: u64,
    },
    /// A record of the half does not decode.
    Decode {
        half: usize,
        lsn: u64,
        err: DecodeError,
    },
    /// A record does not apply to the state so far (or the first is not the half's generation).
    State {
        half: usize,
        lsn: u64,
        err: StateError,
    },
    OutOfMemory,
}

/// A manifest half as a WAL sector source: `read(slot, buf)` reads pages of the half.
pub(crate) struct HalfSource<'d, D> {
    pub disk: &'d mut D,
    pub start: u64,
    pub bpp: u64,
}

impl<D: crate::ReadDisk> wal::SectorSource for HalfSource<'_, D> {
    type Error = D::Error;

    fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), D::Error> {
        self.disk.read(self.start + slot * self.bpp, buf)
    }
}

/// Reads half `half` (whose first page is `first`) of a region at `start` with the claimed generation's log id.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_half<D: crate::ReadDisk>(
    crc: Crc32c,
    base: u32,
    disk: &mut D,
    start: u64,
    bpp: u64,
    half_pages: u64,
    half: usize,
    first: &[u8],
    buf: &mut [u8],
    table_pages: u64,
) -> Result<Half, D::Error> {
    let claimed = claimed_generation(first);
    let Some(generation) = claimed else {
        // Not even a generation record where the first one goes: blank, torn, or not a manifest. A half that holds a
        // complete batch always starts with one, so nothing durable is lost by treating it as empty.
        return Ok(Half::Empty { claimed: None });
    };
    let log_id = half_log_id(crc, base, generation);
    let Ok(cfg) = Config::new(SECTOR, half_pages, half_pages as u32, log_id, crc) else {
        return Ok(Half::Empty { claimed });
    };
    let mut src = HalfSource { disk, start: start + half as u64 * half_pages * bpp, bpp };
    let mut state = State { generation, ..State::default() };
    let mut err: Option<ManifestError> = None;
    let mut rec = Vec::new();
    let r = wal::recover(&cfg, &mut src, Position::GENESIS, buf, |r| {
        if err.is_some() {
            return;
        }
        let lsn = r.lsn();
        if rec.try_reserve(r.len().saturating_sub(rec.len())).is_err() {
            err = Some(ManifestError::OutOfMemory);
            return;
        }
        rec.resize(r.len(), 0);
        r.copy_to(&mut rec);
        let e = match edit::decode(&rec) {
            Ok(e) => e,
            Err(e) => {
                err = Some(ManifestError::Decode { half, lsn, err: e });
                return;
            }
        };
        let applied = match (lsn, e) {
            (1, Edit::Generation(g)) if g == generation => Ok(()),
            (1, _) | (_, Edit::Generation(_)) => Err(StateError::Generation),
            (_, e) => state.apply(&e, table_pages),
        };
        if let Err(e) = applied {
            err = Some(ManifestError::State { half, lsn, err: e });
        }
    });
    let recovered = match r {
        Ok(rec) => rec,
        Err(wal::RecoverError::Io(e)) => return Err(e),
        Err(wal::RecoverError::Corrupt { seq, .. }) => {
            return Ok(Half::Bad { claimed, why: ManifestError::Log { half, seq } });
        }
        Err(wal::RecoverError::Buffer { .. } | wal::RecoverError::Start(_)) => {
            return Ok(Half::Bad { claimed, why: ManifestError::OutOfMemory });
        }
    };
    if let Some(why) = err {
        return Ok(Half::Bad { claimed, why });
    }
    if recovered.batches == 0 {
        return Ok(Half::Empty { claimed });
    }
    Ok(Half::Valid { generation, state, resume: recovered.resume() })
}
