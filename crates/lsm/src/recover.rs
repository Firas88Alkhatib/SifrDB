//! Recovery, in two steps. [`recover`]: the manifest (both halves, the newest valid wins), the tables it names (each
//! footer checked against it, index and filter decoded), the extents rebuilt from them; this gives the [`Engine`]
//! and the checkpoint. [`replay`]: the write-ahead log from the checkpoint, each record handed to the caller with a
//! [`Resolver`] that reads the tables, so a record relative to an older value (APPEND) can find a base that lives
//! only in a table. Synchronous reads: it runs at boot, before anything is served.

use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;

use sstable::{Footer, PAGE};
use wal::{Config as WalConfig, superblock::WAL_SECTOR};

use crate::{
    Checkpoint, Config, ConfigError, Engine, GetError, GetStep, ManifestError, State,
    manifest::{Half, read_half},
    table::{Found, OpenError, OpenTable},
};

/// Reads a core's range: `buf.len()` bytes (whole device blocks) from block `lba` (from the range's start).
pub trait ReadDisk {
    type Error;
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
}

/// Why recovery refused the disk. Nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverError<E> {
    Io(E),
    Config(ConfigError),
    /// The newest manifest half is damaged (not torn), or the two halves claim one generation.
    Manifest(ManifestError),
    /// The manifest found is older than the log: the slot of a log position it trusts (its checkpoint, or the end
    /// of the log replayed from it) holds a sector of a later lap, `found`. A newer manifest half that moved the
    /// checkpoint on was lost (damaged); replaying from the older one would silently drop acknowledged writes.
    Stale {
        seq: u64,
        found: u64,
    },
    /// A table the manifest names does not open: damaged, or not the table it names.
    Table {
        id: u64,
        err: OpenError,
    },
    /// A read through a [`Resolver`] found a damaged table block.
    Get(GetError),
    /// The log from the checkpoint on is corrupt, or the checkpoint is out of its range.
    Wal(wal::RecoverError<E>),
    OutOfMemory,
}

/// What [`recover`] found: the engine, ready for [`replay`].
#[derive(Debug)]
pub struct Recovered {
    pub engine: Engine,
    /// The log's configuration.
    pub wal_config: WalConfig,
    /// Where the log is replayed from (the manifest's).
    pub checkpoint: Checkpoint,
    /// The manifest half in use and its generation (0: none written yet).
    pub manifest_half: usize,
    pub generation: u64,
    /// The highest generation either half's first page claims (a torn snapshot's included): the next snapshot's
    /// generation is above it.
    pub claimed_generation: u64,
}

/// What [`replay`] found.
#[derive(Debug)]
pub struct Replayed {
    /// Where the log ends and its writer resumes ([`wal::Recovered::resume`]).
    pub wal: wal::Recovered,
    /// Log records handed to the callback, and records skipped because the tables hold them.
    pub replayed: u64,
    pub skipped: u64,
}

/// The log region as a WAL sector source.
struct WalSource<'d, 'r, D> {
    disk: &'r RefCell<&'d mut D>,
    start: u64,
    per_sector: u64,
}

impl<D: ReadDisk> wal::SectorSource for WalSource<'_, '_, D> {
    type Error = D::Error;

    fn read(&mut self, slot: u64, buf: &mut [u8]) -> Result<(), D::Error> {
        // The log scan and the replay callback's reads take turns (the callback runs between sector reads): the
        // borrow is never held twice.
        self.disk.borrow_mut().read(self.start + slot * self.per_sector, buf)
    }
}

/// Whether the log ran a lap past `seq`: its slot holds a valid sector of the log with a later seq.
fn later_lap<D: ReadDisk>(
    w: &WalConfig,
    src: &mut WalSource<'_, '_, D>,
    seq: u64,
    sector: &mut [u8],
) -> Result<(), RecoverError<D::Error>> {
    use wal::SectorSource;
    let slot = seq % w.region_sectors();
    src.read(slot, sector).map_err(RecoverError::Io)?;
    match wal::sector_seq(w, sector) {
        Some(found) if found > seq && found % w.region_sectors() == slot => Err(RecoverError::Stale { seq, found }),
        _ => Ok(()),
    }
}

fn zeroed<E>(len: usize) -> Result<Vec<u8>, RecoverError<E>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| RecoverError::OutOfMemory)?;
    v.resize(len, 0);
    Ok(v)
}

/// Recovers a core's engine from its range: `cfg` from its superblock, `wal_batch` the largest batch any writer of
/// the log used (in sectors). Reads the manifest and the tables; the log is [`replay`]ed next.
///
/// A half that does not read as valid (damaged, or a snapshot torn before it was durable) leaves the other in charge,
/// unless it claims a generation at least the valid one's (two halves never share one; a torn snapshot always
/// claims a higher one). Damage to the first page of a newer half can hide its claim, so the half chosen is also
/// checked against the log: the log only reuses sectors at and after a checkpoint once a newer one is durable, so a
/// later lap's sector in the chosen checkpoint's slot means a newer half was lost ([`RecoverError::Stale`]).
pub fn recover<D: ReadDisk>(cfg: Config, wal_batch: u32, disk: &mut D) -> Result<Recovered, RecoverError<D::Error>> {
    cfg.check().map_err(RecoverError::Config)?;
    let l = cfg.layout;
    let wal_config = WalConfig::new(WAL_SECTOR, l.wal_sectors(), wal_batch, cfg.log_id, cfg.crc)
        .map_err(|_| RecoverError::Config(ConfigError::Region("log")))?;

    let Chosen { current, generation, state, claimed: claimed_max } = choose_half(&cfg, disk)?;
    let checkpoint = state.checkpoint;
    if !wal_config.start_ok(checkpoint.position) {
        return Err(RecoverError::Wal(wal::RecoverError::Start(checkpoint.position)));
    }
    {
        let cell = RefCell::new(&mut *disk);
        let mut src =
            WalSource { disk: &cell, start: l.wal.start, per_sector: u64::from(WAL_SECTOR) / u64::from(l.block_size) };
        let mut sector = zeroed(WAL_SECTOR as usize)?;
        later_lap(&wal_config, &mut src, checkpoint.position.seq, &mut sector)?;
    }

    let tables = open_tables(&cfg, &state, disk)?;
    let engine = Engine::from_parts(cfg, state, current, tables, claimed_max).map_err(RecoverError::Config)?;
    let manifest_half = engine.manifest().half();
    Ok(Recovered { engine, wal_config, checkpoint, manifest_half, generation, claimed_generation: claimed_max })
}

/// What [`choose_half`] found.
struct Chosen {
    /// The valid half and where its log resumes (`None`: neither is valid yet).
    current: Option<(usize, wal::Resume)>,
    generation: u64,
    state: State,
    /// The highest generation either half's first page claims.
    claimed: u64,
}

/// The manifest half recovery starts from: both halves read, the valid one of the highest generation (its half and
/// log resume point, generation, state), and the highest generation either claims. Its own frame (debug builds).
#[inline(never)]
fn choose_half<D: ReadDisk>(cfg: &Config, disk: &mut D) -> Result<Chosen, RecoverError<D::Error>> {
    let l = cfg.layout;
    let bpp = l.blocks_per_page();
    let table_pages = l.table_pages();
    let half_pages = l.manifest_pages() / 2;
    let mut buf = zeroed(half_pages as usize * PAGE)?;
    let mut first = zeroed(PAGE)?;
    let mut best: Option<(usize, u64, State, wal::Resume)> = None;
    // The highest generation a half that is not valid claims, the half, and why it is not (`None`: it reads as empty).
    let mut other: Option<(u64, usize, Option<ManifestError>)> = None;
    // The highest generation any half's first page claims (snapshots go above it).
    let mut claimed_max = 0;
    for half in 0..2 {
        disk.read(l.manifest.start + half as u64 * half_pages * bpp, &mut first).map_err(RecoverError::Io)?;
        let found = read_half(
            cfg.crc,
            cfg.log_id,
            disk,
            l.manifest.start,
            bpp,
            half_pages,
            half,
            &first,
            &mut buf,
            table_pages,
        )
        .map_err(RecoverError::Io)?;
        let (g, why) = match found {
            Half::Valid { generation, state, resume } => {
                claimed_max = claimed_max.max(generation);
                if best.as_ref().is_some_and(|b| b.1 == generation) {
                    return Err(RecoverError::Manifest(ManifestError::Log { half, seq: 0 }));
                }
                if best.as_ref().is_none_or(|b| b.1 < generation) {
                    best = Some((half, generation, state, resume));
                }
                continue;
            }
            Half::Empty { claimed } => (claimed, None),
            Half::Bad { claimed, why } => (claimed, Some(why)),
        };
        let g = g.unwrap_or(0);
        claimed_max = claimed_max.max(g);
        if other.as_ref().is_none_or(|o| o.0 < g) {
            other = Some((g, half, why));
        }
    }
    drop(buf);
    // A damaged half claiming a generation at least the valid one's is real damage: a torn snapshot reads as empty
    // (its log id is new) and claims a higher one; a stale half is older than the current one. An empty half
    // claiming the valid one's generation cannot be torn either (a snapshot takes a new generation).
    if let Some((g, half, why)) = other
        && best.as_ref().is_none_or(|b| b.1 <= g)
        && (why.is_some() || best.as_ref().is_some_and(|b| b.1 == g))
    {
        return Err(RecoverError::Manifest(why.unwrap_or(ManifestError::Log { half, seq: 0 })));
    }
    Ok(match best {
        Some((half, generation, state, resume)) => {
            Chosen { current: Some((half, resume)), generation, state, claimed: claimed_max }
        }
        None => Chosen { current: None, generation: 0, state: State::default(), claimed: claimed_max },
    })
}

/// The tables the manifest names: footer, index, filter of each, read and checked against it. Its own frame (debug
/// builds keep every temporary of the loop: `recover`'s frame stays small).
#[inline(never)]
fn open_tables<D: ReadDisk>(
    cfg: &Config,
    state: &State,
    disk: &mut D,
) -> Result<Vec<Rc<OpenTable>>, RecoverError<D::Error>> {
    let l = cfg.layout;
    let bpp = l.blocks_per_page();
    let mut tables = Vec::new();
    tables.try_reserve_exact(state.tables.len()).map_err(|_| RecoverError::OutOfMemory)?;
    for meta in state.tables.values() {
        let id = meta.id;
        let lba = |page: u64| l.tables.start + (meta.extent.page + page) * bpp;
        let mut foot = zeroed(PAGE)?;
        disk.read(lba(meta.extent.pages - 1), &mut foot).map_err(RecoverError::Io)?;
        let f = Footer::decode(cfg.crc, &foot).map_err(|e| RecoverError::Table { id, err: OpenError::Table(e) })?;
        if u64::from(f.total_pages) != meta.extent.pages {
            return Err(RecoverError::Table { id, err: OpenError::Mismatch });
        }
        let mut index = zeroed(f.index.pages as usize * PAGE)?;
        disk.read(lba(u64::from(f.index.page)), &mut index).map_err(RecoverError::Io)?;
        let mut filter = zeroed(f.filter.pages as usize * PAGE)?;
        disk.read(lba(u64::from(f.filter.page)), &mut filter).map_err(RecoverError::Io)?;
        let t = OpenTable::open(cfg.crc, meta.clone(), &foot, &index, &filter)
            .map_err(|err| RecoverError::Table { id, err })?;
        tables.push(Rc::new(t));
    }
    Ok(tables)
}

/// Replays the log of `rec` from its checkpoint: every record after the checkpoint's LSN goes to `on_record`, in LSN
/// order, with a [`Resolver`] for reads of the tables; the caller applies it to its memtable. The first error
/// `on_record` returns stops the replay and is returned. Also refuses a log that ran a lap past where it ends
/// ([`RecoverError::Stale`]).
///
/// Records relative to an older value (APPEND, INCRBY) that come after the checkpoint must find their base: in the
/// memtable when an earlier replayed record wrote it, else in the tables ([`Resolver::get`]); or they are logged as
/// absolute results (ADR 0010).
pub fn replay<D: ReadDisk>(
    rec: &Recovered,
    disk: &mut D,
    mut on_record: impl FnMut(&mut Resolver<'_, '_, D>, wal::Record<'_>) -> Result<(), RecoverError<D::Error>>,
) -> Result<Replayed, RecoverError<D::Error>> {
    let l = rec.engine.config().layout;
    let w = &rec.wal_config;
    let checkpoint = rec.checkpoint;
    let cell = RefCell::new(disk);
    let mut src =
        WalSource { disk: &cell, start: l.wal.start, per_sector: u64::from(WAL_SECTOR) / u64::from(l.block_size) };
    let mut batch = zeroed(w.batch_bytes())?;
    let mut resolver = Resolver { engine: &rec.engine, disk: &cell, block: Vec::new(), value: Vec::new() };
    let (mut replayed, mut skipped) = (0, 0);
    let mut failed = None;
    let wal = wal::recover(w, &mut src, checkpoint.position, &mut batch, |r| {
        if failed.is_some() {
            return;
        }
        if r.lsn() <= checkpoint.lsn {
            skipped += 1;
        } else {
            replayed += 1;
            if let Err(e) = on_record(&mut resolver, r) {
                failed = Some(e);
            }
        }
    })
    .map_err(RecoverError::Wal)?;
    if let Some(e) = failed {
        return Err(e);
    }
    let mut sector = zeroed(WAL_SECTOR as usize)?;
    later_lap(w, &mut src, wal.next.seq, &mut sector)?;
    Ok(Replayed { wal, replayed, skipped })
}

/// What [`Resolver::get`] found in the tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolved<'a> {
    /// The value and its expiry (0: none), returned as stored: replay never judges it (ADR 0013).
    Value { data: &'a [u8], expiry: u64 },
    /// The newest table that has the key holds a tombstone.
    Deleted,
    /// No table has the key.
    Absent,
}

/// Reads of the tables during [`replay`] (synchronous, like the rest of recovery).
pub struct Resolver<'d, 'r, D> {
    engine: &'r Engine,
    disk: &'r RefCell<&'d mut D>,
    block: Vec<u8>,
    value: Vec<u8>,
}

impl<D: ReadDisk> Resolver<'_, '_, D> {
    pub fn engine(&self) -> &Engine {
        self.engine
    }

    /// The newest state of `key` in the tables (the caller looked in its memtable first).
    pub fn get(&mut self, key: &[u8]) -> Result<Resolved<'_>, RecoverError<D::Error>> {
        let block_size = self.engine.config().layout.block_size as usize;
        let mut g = self.engine.get(key);
        loop {
            let (lba, blocks) = match g.step() {
                GetStep::Absent => return Ok(Resolved::Absent),
                GetStep::Read { lba, blocks } => (lba, blocks as usize),
            };
            let len = blocks.checked_mul(block_size).ok_or(RecoverError::OutOfMemory)?;
            if self.block.len() < len {
                self.block.try_reserve(len - self.block.len()).map_err(|_| RecoverError::OutOfMemory)?;
                self.block.resize(len, 0);
            }
            let buf = &mut self.block[..len];
            // Not borrowed elsewhere: the log scan is between sector reads while a callback runs.
            self.disk.borrow_mut().read(lba, buf).map_err(RecoverError::Io)?;
            match g.feed(buf).map_err(RecoverError::Get)? {
                None => continue,
                Some(Found::Deleted) => return Ok(Resolved::Deleted),
                Some(Found::Value { data, expiry }) => {
                    self.value.clear();
                    self.value.try_reserve(data.len()).map_err(|_| RecoverError::OutOfMemory)?;
                    self.value.extend_from_slice(data);
                    return Ok(Resolved::Value { data: &self.value, expiry });
                }
            }
        }
    }
}
